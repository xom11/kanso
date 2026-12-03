//! Linux headless E2E tests for `kanso` CLI validation, Wayland globals,
//! IPC commands/events/reload, and real `xdg_toplevel` window lifecycle.
#![cfg(target_os = "linux")]

use std::collections::HashMap;
use std::env;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::io::AsFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use kanso_ipc::{Event, EventStream, IpcClient, IpcError, Request, Response, PROTOCOL_VERSION};
use tempfile::TempDir;
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_output, wl_registry, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{delegate_noop, Connection, Dispatch, EventQueue, QueueHandle, WEnum};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1, zwlr_screencopy_manager_v1,
};

const REQUIRED_GLOBALS: &[&str] = &[
    "wl_compositor",
    "wl_shm",
    "wl_seat",
    "wl_output",
    "xdg_wm_base",
    "zxdg_decoration_manager_v1",
    "wp_fractional_scale_manager_v1",
    "wp_viewporter",
    "zwlr_layer_shell_v1",
    "ext_session_lock_manager_v1",
    "ext_idle_notifier_v1",
    "zwp_text_input_manager_v3",
    "zwp_input_method_manager_v2",
    "zwp_virtual_keyboard_manager_v1",
    "zwlr_foreign_toplevel_manager_v1",
    "zwlr_data_control_manager_v1",
    "zwlr_screencopy_manager_v1",
];

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("workspace root should resolve cleanly")
}

fn find_or_build_kanso_binary() -> &'static Path {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        if let Some(explicit) = env::var_os("KANSO_BIN").filter(|v| !v.is_empty()) {
            let path = PathBuf::from(explicit);
            assert!(
                path.is_file(),
                "KANSO_BIN points to missing binary: `{}`",
                path.display()
            );
            return path;
        }

        let exe_dir = env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf));
        let mut candidates = Vec::new();
        if let Some(ref dir) = exe_dir {
            if let Some(parent) = dir.parent() {
                candidates.push(parent.join("kanso"));
            }
            candidates.push(dir.join("kanso"));
        }
        if let Some(found) = candidates.iter().find(|p| p.is_file()) {
            return found.clone();
        }

        let root = workspace_root();
        let mut cmd = Command::new(env!("CARGO"));
        cmd.current_dir(&root)
            .args(["build", "-p", "kanso-compositor", "--bin", "kanso"]);
        if cfg!(not(debug_assertions)) {
            cmd.arg("--release");
        }
        let output = cmd
            .output()
            .expect("failed to invoke cargo build for kanso-compositor");
        assert!(
            output.status.success(),
            "building kanso binary failed ({:?}):\nstdout:\n{}\nstderr:\n{}",
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );

        let profile = if cfg!(not(debug_assertions)) {
            "release"
        } else {
            "debug"
        };
        let target_base = env::var_os("CARGO_TARGET_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| root.join("target"));
        candidates.push(target_base.join(profile).join("kanso"));

        candidates
            .into_iter()
            .find(|p| p.is_file())
            .expect("kanso binary not found after cargo build -p kanso-compositor --bin kanso")
    })
    .as_path()
}

fn minimal_headless_config(gap: i32) -> String {
    format!(
        r#"[general]
decoration = "client"
gap = {gap}
workspaces = 4
animations = false
mru_scope = "global"

[outputs]
mode = "extend"
lid_closed_external_only = true
scale_rules = [
    {{ min_width = 3840, scale = 2.0 }},
    {{ min_width = 0, scale = 1.25 }},
]
"#
    )
}

struct ChildGuard {
    child: Option<Child>,
}

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }

    fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        match self.child.as_mut() {
            Some(child) => child.try_wait(),
            None => Ok(None),
        }
    }

    fn take(&mut self) -> Option<Child> {
        self.child.take()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

struct HeadlessCompositor {
    runtime_dir: TempDir,
    config_path: PathBuf,
    log_path: PathBuf,
    wayland_socket: PathBuf,
    ipc_socket: PathBuf,
    guard: ChildGuard,
}

impl HeadlessCompositor {
    fn spawn(initial_config: &str) -> Result<Self> {
        let bin = find_or_build_kanso_binary();
        let runtime_dir = tempfile::Builder::new()
            .prefix("kanso-e2e-")
            .tempdir()
            .context("create isolated XDG_RUNTIME_DIR")?;
        fs::set_permissions(runtime_dir.path(), PermissionsExt::from_mode(0o700))
            .context("chmod 0700 XDG_RUNTIME_DIR")?;

        let config_path = runtime_dir.path().join("config.toml");
        fs::write(&config_path, initial_config).context("write headless test config")?;

        let log_path = runtime_dir.path().join("compositor.log");
        let stdout_file = File::create(&log_path).context("create compositor log")?;
        let stderr_file = stdout_file
            .try_clone()
            .context("clone compositor log handle")?;

        let child = Command::new(bin)
            .args(["--headless", "--config"])
            .arg(&config_path)
            .env("XDG_RUNTIME_DIR", runtime_dir.path())
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("KANSO_SOCKET")
            .env_remove("DISPLAY")
            .stdout(Stdio::from(stdout_file))
            .stderr(Stdio::from(stderr_file))
            .spawn()
            .with_context(|| format!("spawn headless compositor `{}`", bin.display()))?;

        let mut guard = ChildGuard::new(child);
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut wayland_socket: Option<PathBuf> = None;
        let mut ipc_socket: Option<PathBuf> = None;

        while Instant::now() < deadline {
            if let Some(status) = guard.try_wait().context("poll compositor child")? {
                let log = fs::read_to_string(&log_path).unwrap_or_default();
                bail!("compositor exited prematurely with {status};\nlog:\n{log}");
            }

            if let Ok(entries) = fs::read_dir(runtime_dir.path()) {
                for entry in entries.flatten() {
                    let file_name = entry.file_name();
                    let Some(name) = file_name.to_str() else {
                        continue;
                    };
                    let Ok(ft) = entry.file_type() else {
                        continue;
                    };
                    if !ft.is_socket() {
                        continue;
                    }
                    if name.starts_with("wayland-") && !name.ends_with(".lock") {
                        wayland_socket = Some(entry.path());
                    } else if name.starts_with("kanso-") && name.ends_with(".sock") {
                        let candidate = entry.path();
                        if let Ok(mut client) = IpcClient::connect(&candidate) {
                            let _ = client.set_read_timeout(Some(Duration::from_secs(1)));
                            if matches!(
                                client.send(&Request::GetVersion),
                                Ok(Response::Version { .. })
                            ) {
                                ipc_socket = Some(candidate);
                            }
                        }
                    }
                }
            }

            if let (Some(wl), Some(ipc)) = (&wayland_socket, &ipc_socket) {
                return Ok(Self {
                    runtime_dir,
                    config_path,
                    log_path,
                    wayland_socket: wl.clone(),
                    ipc_socket: ipc.clone(),
                    guard,
                });
            }

            thread::sleep(Duration::from_millis(25));
        }

        let log = fs::read_to_string(&log_path).unwrap_or_default();
        bail!(
            "timed out waiting for Wayland/IPC sockets in `{}`;\nwayland={:?}\nipc={:?}\nlog:\n{log}",
            runtime_dir.path().display(),
            wayland_socket,
            ipc_socket
        );
    }

    fn read_log(&self) -> String {
        fs::read_to_string(&self.log_path).unwrap_or_default()
    }

    fn connect_ipc(&self) -> Result<IpcClient> {
        let client = IpcClient::connect(&self.ipc_socket)
            .with_context(|| format!("connect IPC `{}`", self.ipc_socket.display()))?;
        client.set_read_timeout(Some(Duration::from_secs(5)))?;
        client.set_write_timeout(Some(Duration::from_secs(5)))?;
        Ok(client)
    }

    fn connect_wayland(&self) -> Result<Connection> {
        let stream = UnixStream::connect(&self.wayland_socket).with_context(|| {
            format!("connect Wayland socket `{}`", self.wayland_socket.display())
        })?;
        Connection::from_socket(stream).context("create Wayland Connection from UnixStream")
    }

    fn quit_and_wait(mut self) -> Result<ExitStatus> {
        let mut client = self.connect_ipc()?;
        match client.send(&Request::Quit) {
            Ok(Response::Ok) | Err(IpcError::Disconnected) => {}
            Ok(Response::Error { message }) => bail!("IPC Quit returned error: {message}"),
            Ok(other) => bail!("unexpected IPC Quit response: {other:?}"),
            Err(err) => return Err(err).context("send IPC Quit"),
        }
        drop(client);

        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Some(status) = self.guard.try_wait()? {
                let _ = self.guard.take();
                return Ok(status);
            }
            thread::sleep(Duration::from_millis(20));
        }

        let log = self.read_log();
        bail!("timed out waiting for compositor to exit after Quit;\nlog:\n{log}");
    }
}

fn wait_for_event<F>(
    stream: &mut EventStream,
    timeout: Duration,
    description: &str,
    mut predicate: F,
) -> Result<Event>
where
    F: FnMut(&Event) -> bool,
{
    let deadline = Instant::now() + timeout;
    let mut seen = Vec::new();
    loop {
        if Instant::now() >= deadline {
            bail!("timed out waiting for event ({description}); received: {seen:?}");
        }
        match stream.next_event() {
            Ok(Some(ev)) => {
                if predicate(&ev) {
                    return Ok(ev);
                }
                seen.push(ev);
            }
            Ok(None) => {
                bail!("IPC event stream ended before ({description}); received: {seen:?}");
            }
            Err(IpcError::Io(err))
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                if Instant::now() >= deadline {
                    bail!("timed out waiting for event ({description}); received: {seen:?}");
                }
            }
            Err(err) => return Err(err).context("read IPC event stream"),
        }
    }
}

#[derive(Default)]
struct OutputProbe {
    mode: Option<(i32, i32)>,
    scale: Option<i32>,
    done: bool,
}

struct GlobalsState {
    globals: HashMap<String, u32>,
    outputs: Vec<OutputProbe>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for GlobalsState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            if interface == "wl_output" {
                let idx = state.outputs.len();
                state.outputs.push(OutputProbe::default());
                let _ = registry.bind::<wl_output::WlOutput, _, _>(name, version.min(4), qh, idx);
            }
            state.globals.insert(interface, version);
        }
    }
}

impl Dispatch<wl_output::WlOutput, usize> for GlobalsState {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        idx: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(probe) = state.outputs.get_mut(*idx) else {
            return;
        };
        match event {
            wl_output::Event::Mode { width, height, .. } => {
                probe.mode = Some((width, height));
            }
            wl_output::Event::Scale { factor } => {
                probe.scale = Some(factor);
            }
            wl_output::Event::Done => {
                probe.done = true;
            }
            _ => {}
        }
    }
}

struct TestWindow {
    surface: wl_surface::WlSurface,
    xdg_surface: xdg_surface::XdgSurface,
    toplevel: xdg_toplevel::XdgToplevel,
    configured: bool,
    closed: bool,
    shm_file: Option<File>,
    pool: Option<wl_shm_pool::WlShmPool>,
    buffer: Option<wl_buffer::WlBuffer>,
}

struct XdgClientState {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    wm_base: Option<xdg_wm_base::XdgWmBase>,
    windows: Vec<TestWindow>,
}

impl XdgClientState {
    fn new() -> Self {
        Self {
            compositor: None,
            shm: None,
            wm_base: None,
            windows: Vec::new(),
        }
    }

    fn spawn_window(
        &mut self,
        event_queue: &mut EventQueue<Self>,
        app_id: &str,
        title: &str,
    ) -> Result<usize> {
        let qh = event_queue.handle();
        let compositor = self
            .compositor
            .as_ref()
            .context("wl_compositor global missing")?
            .clone();
        let wm_base = self
            .wm_base
            .as_ref()
            .context("xdg_wm_base global missing")?
            .clone();

        let idx = self.windows.len();
        let surface = compositor.create_surface(&qh, ());
        let xdg_surface = wm_base.get_xdg_surface(&surface, &qh, idx);
        let toplevel = xdg_surface.get_toplevel(&qh, idx);
        toplevel.set_app_id(app_id.to_owned());
        toplevel.set_title(title.to_owned());
        surface.commit();

        self.windows.push(TestWindow {
            surface,
            xdg_surface,
            toplevel,
            configured: false,
            closed: false,
            shm_file: None,
            pool: None,
            buffer: None,
        });

        for _ in 0..20 {
            event_queue.roundtrip(self)?;
            if self.windows[idx].configured {
                break;
            }
        }
        anyhow::ensure!(
            self.windows[idx].configured,
            "xdg_surface for `{app_id}` did not receive configure"
        );
        // Roundtrip once more so the buffer commit from configure is processed by the compositor.
        event_queue.roundtrip(self)?;
        Ok(idx)
    }
}

delegate_noop!(XdgClientState: ignore wl_compositor::WlCompositor);
delegate_noop!(XdgClientState: ignore wl_shm::WlShm);
delegate_noop!(XdgClientState: ignore wl_shm_pool::WlShmPool);
delegate_noop!(XdgClientState: ignore wl_buffer::WlBuffer);
delegate_noop!(XdgClientState: ignore wl_surface::WlSurface);

impl Dispatch<wl_registry::WlRegistry, ()> for XdgClientState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_compositor" => {
                    state.compositor = Some(registry.bind(name, version.min(6), qh, ()));
                }
                "wl_shm" => {
                    state.shm = Some(registry.bind(name, version.min(1), qh, ()));
                }
                "xdg_wm_base" => {
                    state.wm_base = Some(registry.bind(name, version.min(5), qh, ()));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for XdgClientState {
    fn event(
        _: &mut Self,
        wm_base: &xdg_wm_base::XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm_base.pong(serial);
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, usize> for XdgClientState {
    fn event(
        state: &mut Self,
        xdg_surface: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        idx: &usize,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            let Some(shm) = state.shm.as_ref().cloned() else {
                return;
            };
            let Some(win) = state.windows.get_mut(*idx) else {
                return;
            };
            if win.closed {
                return;
            }
            xdg_surface.ack_configure(serial);
            if win.buffer.is_none() {
                let mut file = tempfile::tempfile().expect("create shm tempfile");
                file.write_all(&[0u8; 4]).expect("write 1x1 ARGB pixel");
                file.flush().expect("flush shm tempfile");
                let pool = shm.create_pool(file.as_fd(), 4, qh, ());
                let buffer = pool.create_buffer(0, 1, 1, 4, wl_shm::Format::Argb8888, qh, ());
                win.surface.attach(Some(&buffer), 0, 0);
                win.surface.damage(0, 0, 1, 1);
                win.shm_file = Some(file);
                win.pool = Some(pool);
                win.buffer = Some(buffer);
            }
            win.surface.commit();
            win.configured = true;
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, usize> for XdgClientState {
    fn event(
        state: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        event: xdg_toplevel::Event,
        idx: &usize,
        conn: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_toplevel::Event::Close = event {
            if let Some(win) = state.windows.get_mut(*idx) {
                if !win.closed {
                    win.closed = true;
                    win.toplevel.destroy();
                    win.xdg_surface.destroy();
                    win.surface.destroy();
                    let _ = conn.flush();
                }
            }
        }
    }
}

#[test]
fn cli_validate_accepts_example_and_rejects_invalid_toml() -> Result<()> {
    let bin = find_or_build_kanso_binary();
    let example_path = workspace_root().join("examples/config.toml");

    let ok_out = Command::new(bin)
        .args(["validate", "--config"])
        .arg(&example_path)
        .output()
        .context("run kanso validate on examples/config.toml")?;
    if !ok_out.status.success() {
        // Also verify positional form if compositor accepts `kanso validate <path>`
        let positional = Command::new(bin)
            .arg("validate")
            .arg(&example_path)
            .output()
            .context("run positional kanso validate on examples/config.toml")?;
        anyhow::ensure!(
            positional.status.success(),
            "kanso validate rejected valid examples/config.toml:\n--config stderr:\n{}\npositional stderr:\n{}",
            String::from_utf8_lossy(&ok_out.stderr),
            String::from_utf8_lossy(&positional.stderr)
        );
    }

    let tmp = TempDir::new()?;
    let bad_unknown = tmp.path().join("bad_unknown_field.toml");
    fs::write(
        &bad_unknown,
        "[general]\ngap = 0\nunknown_test_field = true\n",
    )?;
    let bad_out = Command::new(bin)
        .arg("validate")
        .arg(&bad_unknown)
        .output()
        .context("run kanso validate on invalid config")?;
    assert!(
        !bad_out.status.success(),
        "expected non-zero exit code for unknown config field"
    );
    let bad_stderr = String::from_utf8_lossy(&bad_out.stderr);
    assert!(
        !bad_stderr.trim().is_empty(),
        "expected diagnostic message on stderr for invalid config"
    );

    let bad_regex = tmp.path().join("bad_regex.toml");
    fs::write(
        &bad_regex,
        "[[window_rule]]\napp_id = \"[unclosed\"\nworkspace = 1\n",
    )?;
    let regex_out = Command::new(bin)
        .arg("validate")
        .arg(&bad_regex)
        .output()
        .context("run kanso validate on invalid window_rule regex")?;
    assert!(
        !regex_out.status.success(),
        "expected non-zero exit code for invalid regex"
    );
    assert!(
        !String::from_utf8_lossy(&regex_out.stderr).trim().is_empty(),
        "expected diagnostic on stderr for invalid regex"
    );

    Ok(())
}

#[test]
fn headless_advertises_core_and_desktop_globals() -> Result<()> {
    let compositor = HeadlessCompositor::spawn(&minimal_headless_config(0))?;
    let conn = compositor.connect_wayland()?;
    let mut event_queue = conn.new_event_queue();
    let qh = event_queue.handle();

    let mut state = GlobalsState {
        globals: HashMap::new(),
        outputs: Vec::new(),
    };
    let _registry = conn.display().get_registry(&qh, ());

    event_queue
        .roundtrip(&mut state)
        .context("initial wl_registry roundtrip")?;
    event_queue
        .roundtrip(&mut state)
        .context("wl_output properties roundtrip")?;

    for iface in REQUIRED_GLOBALS {
        assert!(
            state.globals.contains_key(*iface),
            "missing required Wayland global `{iface}`; advertised: {:?}",
            state.globals
        );
    }
    assert_eq!(
        state.globals.get("zwlr_screencopy_manager_v1").copied(),
        Some(3),
        "expected zwlr_screencopy_manager_v1 v3"
    );

    assert!(
        !state.outputs.is_empty(),
        "expected at least one wl_output global in headless mode"
    );
    for (idx, output) in state.outputs.iter().enumerate() {
        let (width, height) = output
            .mode
            .with_context(|| format!("wl_output[{idx}] missing Mode event"))?;
        assert!(
            width > 0 && height > 0,
            "invalid wl_output mode: {width}x{height}"
        );
        let scale = output
            .scale
            .with_context(|| format!("wl_output[{idx}] missing Scale event"))?;
        assert!(scale >= 1, "invalid wl_output scale factor: {scale}");
        if state.globals.get("wl_output").copied().unwrap_or(1) >= 2 {
            assert!(output.done, "wl_output[{idx}] missing Done event");
        }
    }

    drop(event_queue);
    drop(conn);

    let status = compositor.quit_and_wait()?;
    assert!(status.success(), "expected clean exit 0, got {status}");
    Ok(())
}

#[test]
fn headless_ipc_commands_and_event_stream_and_reload() -> Result<()> {
    let compositor = HeadlessCompositor::spawn(&minimal_headless_config(0))?;
    let bin = find_or_build_kanso_binary();

    let cli_out = Command::new(bin)
        .arg("msg")
        .arg("--socket")
        .arg(&compositor.ipc_socket)
        .args(["--json", "get-version"])
        .env("XDG_RUNTIME_DIR", compositor.runtime_dir.path())
        .env("KANSO_SOCKET", &compositor.ipc_socket)
        .output()
        .context("run kanso msg --json get-version")?;
    anyhow::ensure!(
        cli_out.status.success(),
        "kanso msg get-version failed ({}):\nstderr:\n{}",
        cli_out.status,
        String::from_utf8_lossy(&cli_out.stderr)
    );
    let cli_resp: Response = serde_json::from_slice(&cli_out.stdout)
        .context("parse kanso msg --json get-version stdout")?;
    match cli_resp {
        Response::Version {
            protocol_version,
            kanso_version,
        } => {
            assert_eq!(protocol_version, PROTOCOL_VERSION);
            assert!(!kanso_version.trim().is_empty());
        }
        other => bail!("expected Response::Version, got {other:?}"),
    }

    let sub_client = compositor.connect_ipc()?;
    let mut events = sub_client.subscribe().context("subscribe to IPC events")?;
    let mut client = compositor.connect_ipc()?;

    match client.send(&Request::GetOutputs)? {
        Response::Outputs { outputs } => {
            assert!(!outputs.is_empty(), "expected at least one headless output");
            assert!(outputs
                .iter()
                .any(|o| o.enabled && o.width > 0 && o.height > 0 && o.scale > 0.0));
        }
        other => bail!("expected Response::Outputs, got {other:?}"),
    }

    match client.send(&Request::GetWorkspaces)? {
        Response::Workspaces { workspaces } => {
            assert_eq!(workspaces.len(), 4);
            assert_eq!(workspaces.iter().filter(|w| w.focused).count(), 1);
        }
        other => bail!("expected Response::Workspaces, got {other:?}"),
    }

    assert_eq!(
        client.send(&Request::GetWindows)?,
        Response::Windows {
            windows: Vec::new()
        }
    );

    assert_eq!(
        client.send(&Request::SetOutputMode {
            mode: "external".to_owned(),
        })?,
        Response::Ok
    );
    assert_eq!(
        client.send(&Request::SetOutputMode {
            mode: "extend".to_owned(),
        })?,
        Response::Ok
    );

    assert_eq!(
        client.send(&Request::SetCaffeine {
            enabled: Some(true),
        })?,
        Response::Ok
    );
    wait_for_event(
        &mut events,
        Duration::from_secs(5),
        "CaffeineChanged(true)",
        |ev| matches!(ev, Event::CaffeineChanged { enabled: true }),
    )?;

    assert_eq!(
        client.send(&Request::SetCaffeine {
            enabled: Some(false),
        })?,
        Response::Ok
    );
    wait_for_event(
        &mut events,
        Duration::from_secs(5),
        "CaffeineChanged(false)",
        |ev| matches!(ev, Event::CaffeineChanged { enabled: false }),
    )?;

    // Valid config reload succeeds and emits ConfigReloaded { ok: true, error: None }.
    fs::write(&compositor.config_path, minimal_headless_config(8))?;
    assert_eq!(client.send(&Request::ReloadConfig)?, Response::Ok);
    wait_for_event(
        &mut events,
        Duration::from_secs(5),
        "ConfigReloaded(ok=true)",
        |ev| {
            matches!(
                ev,
                Event::ConfigReloaded {
                    ok: true,
                    error: None
                }
            )
        },
    )?;

    // Invalid config reload returns Response::Error atomically without crashing compositor.
    fs::write(
        &compositor.config_path,
        "[general]\nunknown_reload_field = 123\n",
    )?;
    match client.send(&Request::ReloadConfig)? {
        Response::Error { message } => {
            assert!(!message.trim().is_empty());
        }
        other => bail!("expected Response::Error on invalid ReloadConfig, got {other:?}"),
    }
    wait_for_event(
        &mut events,
        Duration::from_secs(5),
        "ConfigReloaded(ok=false)",
        |ev| {
            matches!(
                ev,
                Event::ConfigReloaded {
                    ok: false,
                    error: Some(msg)
                } if !msg.is_empty()
            )
        },
    )?;

    assert!(matches!(
        client.send(&Request::GetVersion)?,
        Response::Version { .. }
    ));

    drop(events);
    drop(client);

    let status = compositor.quit_and_wait()?;
    assert!(status.success(), "expected clean exit 0, got {status}");
    Ok(())
}

#[test]
fn headless_xdg_toplevel_window_lifecycle_and_mru() -> Result<()> {
    let compositor = HeadlessCompositor::spawn(&minimal_headless_config(0))?;
    let mut events = compositor.connect_ipc()?.subscribe()?;
    let mut ipc = compositor.connect_ipc()?;

    let conn = compositor.connect_wayland()?;
    let mut event_queue: EventQueue<XdgClientState> = conn.new_event_queue();
    let qh = event_queue.handle();
    let mut state = XdgClientState::new();
    let _registry = conn.display().get_registry(&qh, ());
    event_queue.roundtrip(&mut state)?;

    state.spawn_window(&mut event_queue, "org.kanso.test.a", "Window A")?;
    state.spawn_window(&mut event_queue, "org.kanso.test.b", "Window B")?;
    state.spawn_window(&mut event_queue, "org.kanso.test.c", "Window C")?;

    let mut windows = Vec::new();
    let map_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < map_deadline {
        event_queue.roundtrip(&mut state)?;
        if let Response::Windows { windows: list } = ipc.send(&Request::GetWindows)? {
            if list.len() == 3 {
                windows = list;
                break;
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(windows.len(), 3, "expected 3 mapped Wayland windows");

    let id_by_app = |app: &str| -> Result<u64> {
        windows
            .iter()
            .find(|w| w.app_id == app)
            .map(|w| w.id)
            .with_context(|| format!("missing window with app_id `{app}`"))
    };
    let id_a = id_by_app("org.kanso.test.a")?;
    let id_b = id_by_app("org.kanso.test.b")?;
    let id_c = id_by_app("org.kanso.test.c")?;

    let pump_and_focus = |ipc: &mut IpcClient,
                          events: &mut EventStream,
                          eq: &mut EventQueue<XdgClientState>,
                          st: &mut XdgClientState,
                          target_id: u64|
     -> Result<()> {
        assert_eq!(
            ipc.send(&Request::FocusWindow { id: target_id })?,
            Response::Ok
        );
        eq.roundtrip(st)?;
        wait_for_event(
            events,
            Duration::from_secs(5),
            &format!("WindowFocusChanged({target_id})"),
            |ev| matches!(ev, Event::WindowFocusChanged { id: Some(id), .. } if *id == target_id),
        )?;
        match ipc.send(&Request::GetFocusedWindow)? {
            Response::FocusedWindow { window: Some(win) } => {
                assert_eq!(win.id, target_id);
            }
            other => bail!("expected focused window {target_id}, got {other:?}"),
        }
        Ok(())
    };

    pump_and_focus(&mut ipc, &mut events, &mut event_queue, &mut state, id_a)?;
    pump_and_focus(&mut ipc, &mut events, &mut event_queue, &mut state, id_b)?;

    // True MRU ping-pong toggles strictly B -> A -> B -> A without touching C.
    for expected_id in [id_a, id_b, id_a] {
        assert_eq!(ipc.send(&Request::MruPingPong)?, Response::Ok);
        event_queue.roundtrip(&mut state)?;
        wait_for_event(
            &mut events,
            Duration::from_secs(5),
            &format!("MruPingPong focus({expected_id})"),
            |ev| matches!(ev, Event::WindowFocusChanged { id: Some(id), .. } if *id == expected_id),
        )?;
        assert_ne!(expected_id, id_c);
        match ipc.send(&Request::GetFocusedWindow)? {
            Response::FocusedWindow { window: Some(win) } => assert_eq!(win.id, expected_id),
            other => bail!("unexpected focused window after MruPingPong: {other:?}"),
        }
    }

    // Snap left then right and verify geometry updates.
    assert_eq!(
        ipc.send(&Request::SnapWindow {
            edge: "left".to_owned(),
        })?,
        Response::Ok
    );
    event_queue.roundtrip(&mut state)?;
    event_queue.roundtrip(&mut state)?;
    let left_rect = match ipc.send(&Request::GetFocusedWindow)? {
        Response::FocusedWindow { window: Some(win) } => {
            assert!(!win.maximized);
            assert!(win.width > 0 && win.height > 0);
            win
        }
        other => bail!("unexpected GetFocusedWindow after Snap left: {other:?}"),
    };

    assert_eq!(
        ipc.send(&Request::SnapWindow {
            edge: "right".to_owned(),
        })?,
        Response::Ok
    );
    event_queue.roundtrip(&mut state)?;
    event_queue.roundtrip(&mut state)?;
    let right_rect = match ipc.send(&Request::GetFocusedWindow)? {
        Response::FocusedWindow { window: Some(win) } => {
            assert!(!win.maximized);
            assert!(win.width > 0 && win.height > 0);
            win
        }
        other => bail!("unexpected GetFocusedWindow after Snap right: {other:?}"),
    };
    assert!(
        right_rect.x > left_rect.x,
        "expected snapped right window x ({}) > left window x ({})",
        right_rect.x,
        left_rect.x
    );

    // ToggleMaximize on & off.
    assert_eq!(ipc.send(&Request::ToggleMaximize)?, Response::Ok);
    event_queue.roundtrip(&mut state)?;
    event_queue.roundtrip(&mut state)?;
    match ipc.send(&Request::GetFocusedWindow)? {
        Response::FocusedWindow { window: Some(win) } => assert!(win.maximized),
        other => bail!("unexpected GetFocusedWindow after ToggleMaximize on: {other:?}"),
    }

    assert_eq!(ipc.send(&Request::ToggleMaximize)?, Response::Ok);
    event_queue.roundtrip(&mut state)?;
    event_queue.roundtrip(&mut state)?;
    match ipc.send(&Request::GetFocusedWindow)? {
        Response::FocusedWindow { window: Some(win) } => assert!(!win.maximized),
        other => bail!("unexpected GetFocusedWindow after ToggleMaximize off: {other:?}"),
    }

    // GoToWorkspace 2 -> 1.
    assert_eq!(
        ipc.send(&Request::GoToWorkspace { workspace: 2 })?,
        Response::Ok
    );
    match ipc.send(&Request::GetWorkspaces)? {
        Response::Workspaces { workspaces } => {
            assert!(workspaces.iter().any(|w| w.id == 2 && w.focused));
        }
        other => bail!("unexpected GetWorkspaces after GoToWorkspace(2): {other:?}"),
    }
    assert_eq!(
        ipc.send(&Request::GoToWorkspace { workspace: 1 })?,
        Response::Ok
    );
    match ipc.send(&Request::GetWorkspaces)? {
        Response::Workspaces { workspaces } => {
            assert!(workspaces.iter().any(|w| w.id == 1 && w.focused));
        }
        other => bail!("unexpected GetWorkspaces after GoToWorkspace(1): {other:?}"),
    }

    // Close window C via IPC and dispatch Wayland close event on the client.
    assert_eq!(
        ipc.send(&Request::CloseWindow { id: Some(id_c) })?,
        Response::Ok
    );
    let close_deadline = Instant::now() + Duration::from_secs(5);
    let mut remaining = Vec::new();
    while Instant::now() < close_deadline {
        event_queue.roundtrip(&mut state)?;
        if let Response::Windows { windows: list } = ipc.send(&Request::GetWindows)? {
            if list.len() == 2 && list.iter().all(|w| w.id != id_c) {
                remaining = list;
                break;
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(remaining.len(), 2, "expected window C to close cleanly");
    assert!(
        state.windows[2].closed,
        "expected client xdg_toplevel C to receive Close"
    );

    drop(events);
    drop(ipc);
    drop(event_queue);
    drop(conn);

    let status = compositor.quit_and_wait()?;
    assert!(status.success(), "expected clean exit 0, got {status}");
    Ok(())
}

#[derive(Default)]
struct ScreencopyFrameProbe {
    buffer_info: Option<(WEnum<wl_shm::Format>, u32, u32, u32)>,
    buffer_done: bool,
    flags: Option<WEnum<zwlr_screencopy_frame_v1::Flags>>,
    damage: Option<(u32, u32, u32, u32)>,
    ready: bool,
    failed: bool,
}

struct ScreencopyClientState {
    shm: Option<wl_shm::WlShm>,
    output: Option<wl_output::WlOutput>,
    manager: Option<zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1>,
    frames: Vec<ScreencopyFrameProbe>,
}

impl ScreencopyClientState {
    fn new() -> Self {
        Self {
            shm: None,
            output: None,
            manager: None,
            frames: Vec::new(),
        }
    }
}

delegate_noop!(ScreencopyClientState: ignore wl_shm::WlShm);
delegate_noop!(ScreencopyClientState: ignore wl_shm_pool::WlShmPool);
delegate_noop!(ScreencopyClientState: ignore wl_buffer::WlBuffer);
delegate_noop!(ScreencopyClientState: ignore wl_output::WlOutput);
delegate_noop!(ScreencopyClientState: ignore zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1);

impl Dispatch<wl_registry::WlRegistry, ()> for ScreencopyClientState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_shm" => {
                    state.shm = Some(registry.bind(name, version.min(1), qh, ()));
                }
                "wl_output" if state.output.is_none() => {
                    state.output = Some(registry.bind(name, version.min(4), qh, ()));
                }
                "zwlr_screencopy_manager_v1" => {
                    state.manager = Some(registry.bind(name, version.min(3), qh, ()));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1, usize> for ScreencopyClientState {
    fn event(
        state: &mut Self,
        _: &zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1,
        event: zwlr_screencopy_frame_v1::Event,
        idx: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(probe) = state.frames.get_mut(*idx) else {
            return;
        };
        match event {
            zwlr_screencopy_frame_v1::Event::Buffer {
                format,
                width,
                height,
                stride,
            } => {
                probe.buffer_info = Some((format, width, height, stride));
            }
            zwlr_screencopy_frame_v1::Event::BufferDone => {
                probe.buffer_done = true;
            }
            zwlr_screencopy_frame_v1::Event::Flags { flags } => {
                probe.flags = Some(flags);
            }
            zwlr_screencopy_frame_v1::Event::Damage {
                x,
                y,
                width,
                height,
            } => {
                probe.damage = Some((x, y, width, height));
            }
            zwlr_screencopy_frame_v1::Event::Ready { .. } => {
                probe.ready = true;
            }
            zwlr_screencopy_frame_v1::Event::Failed => {
                probe.failed = true;
            }
            _ => {}
        }
    }
}

fn assert_argb8888_matches_clear_color(bytes: &[u8], width: usize, height: usize, stride: usize) {
    assert_eq!(bytes.len(), height * stride);
    assert!(
        bytes.iter().any(|&b| b != 0),
        "screencopy buffer should contain rendered non-zero pixels"
    );

    // `DEFAULT_CLEAR_COLOR` is RGBA (0.08, 0.09, 0.12, 1.0) -> ARGB8888 little-endian [B, G, R, A] = [31, 23, 20, 255].
    let expected = [31u8, 23u8, 20u8, 255u8];
    let sample_coords = [(0, 0), (width / 2, height / 2), (width - 1, height - 1)];
    for (x, y) in sample_coords {
        let offset = y * stride + x * 4;
        let px = &bytes[offset..offset + 4];
        for c in 0..4 {
            let diff = px[c].abs_diff(expected[c]);
            assert!(
                diff <= 2,
                "pixel ({x}, {y}) channel {c} expected ~{} got {} (pixel={px:?})",
                expected[c],
                px[c]
            );
        }
    }
}

#[test]
fn headless_screencopy_captures_frame() -> Result<()> {
    let compositor = HeadlessCompositor::spawn(&minimal_headless_config(0))?;
    let conn = compositor.connect_wayland()?;
    let mut event_queue: EventQueue<ScreencopyClientState> = conn.new_event_queue();
    let qh = event_queue.handle();

    let mut state = ScreencopyClientState::new();
    let _registry = conn.display().get_registry(&qh, ());
    event_queue.roundtrip(&mut state)?;
    event_queue.roundtrip(&mut state)?;

    let shm = state.shm.as_ref().context("wl_shm global missing")?.clone();
    let output = state
        .output
        .as_ref()
        .context("wl_output global missing")?
        .clone();
    let manager = state
        .manager
        .as_ref()
        .context("zwlr_screencopy_manager_v1 global missing")?
        .clone();

    // 1) Full-output capture (`HEADLESS-1` is 1920x1080).
    let full_idx = state.frames.len();
    state.frames.push(ScreencopyFrameProbe::default());
    let full_frame = manager.capture_output(0, &output, &qh, full_idx);

    for _ in 0..20 {
        event_queue.roundtrip(&mut state)?;
        if state.frames[full_idx].buffer_done || state.frames[full_idx].failed {
            break;
        }
    }
    assert!(
        !state.frames[full_idx].failed,
        "full capture unexpectedly failed before copy"
    );
    assert!(
        state.frames[full_idx].buffer_done,
        "full capture missing buffer_done event"
    );
    let (fmt, width, height, stride) = state.frames[full_idx]
        .buffer_info
        .context("full capture missing buffer event")?;
    assert_eq!(fmt, WEnum::Value(wl_shm::Format::Argb8888));
    assert_eq!((width, height, stride), (1920, 1080, 1920 * 4));

    let total_bytes = (height as usize) * (stride as usize);
    let mut full_file = tempfile::tempfile().context("create screencopy shm tempfile")?;
    full_file.set_len(total_bytes as u64)?;
    let full_pool = shm.create_pool(full_file.as_fd(), total_bytes as i32, &qh, ());
    let full_buffer = full_pool.create_buffer(
        0,
        width as i32,
        height as i32,
        stride as i32,
        wl_shm::Format::Argb8888,
        &qh,
        (),
    );
    full_frame.copy(&full_buffer);

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        event_queue.roundtrip(&mut state)?;
        if state.frames[full_idx].ready || state.frames[full_idx].failed {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        state.frames[full_idx].ready && !state.frames[full_idx].failed,
        "full screencopy did not complete cleanly (ready={}, failed={})",
        state.frames[full_idx].ready,
        state.frames[full_idx].failed
    );
    assert!(
        state.frames[full_idx].flags.is_some(),
        "expected flags event before ready"
    );

    full_file.seek(SeekFrom::Start(0))?;
    let mut full_pixels = Vec::with_capacity(total_bytes);
    full_file.read_to_end(&mut full_pixels)?;
    assert_argb8888_matches_clear_color(
        &full_pixels,
        width as usize,
        height as usize,
        stride as usize,
    );

    full_frame.destroy();
    full_buffer.destroy();
    full_pool.destroy();
    drop(full_file);

    // 2) Region capture with `copy_with_damage` (scale 1.25 -> 250x126 physical pixels).
    let reg_idx = state.frames.len();
    state.frames.push(ScreencopyFrameProbe::default());
    let reg_frame = manager.capture_output_region(0, &output, 100, 50, 200, 100, &qh, reg_idx);

    for _ in 0..20 {
        event_queue.roundtrip(&mut state)?;
        if state.frames[reg_idx].buffer_done || state.frames[reg_idx].failed {
            break;
        }
    }
    assert!(state.frames[reg_idx].buffer_done && !state.frames[reg_idx].failed);
    let (rfmt, rw, rh, rstride) = state.frames[reg_idx]
        .buffer_info
        .context("region capture missing buffer event")?;
    assert_eq!(rfmt, WEnum::Value(wl_shm::Format::Argb8888));
    assert_eq!((rw, rh, rstride), (250, 126, 250 * 4));

    let reg_bytes = (rh as usize) * (rstride as usize);
    let mut reg_file = tempfile::tempfile().context("create region shm tempfile")?;
    reg_file.set_len(reg_bytes as u64)?;
    let reg_pool = shm.create_pool(reg_file.as_fd(), reg_bytes as i32, &qh, ());
    let reg_buffer = reg_pool.create_buffer(
        0,
        rw as i32,
        rh as i32,
        rstride as i32,
        wl_shm::Format::Argb8888,
        &qh,
        (),
    );
    reg_frame.copy_with_damage(&reg_buffer);

    let reg_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < reg_deadline {
        event_queue.roundtrip(&mut state)?;
        if state.frames[reg_idx].ready || state.frames[reg_idx].failed {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        state.frames[reg_idx].ready && !state.frames[reg_idx].failed,
        "region screencopy did not complete cleanly"
    );
    assert_eq!(state.frames[reg_idx].damage, Some((0, 0, rw, rh)));

    reg_file.seek(SeekFrom::Start(0))?;
    let mut reg_pixels = Vec::with_capacity(reg_bytes);
    reg_file.read_to_end(&mut reg_pixels)?;
    assert_argb8888_matches_clear_color(&reg_pixels, rw as usize, rh as usize, rstride as usize);

    reg_frame.destroy();
    reg_buffer.destroy();
    reg_pool.destroy();
    drop(reg_file);

    // 3) Out-of-bounds region fails cleanly without crashing the compositor.
    let oob_idx = state.frames.len();
    state.frames.push(ScreencopyFrameProbe::default());
    let oob_frame = manager.capture_output_region(0, &output, 50000, 50000, 100, 100, &qh, oob_idx);
    event_queue.roundtrip(&mut state)?;
    assert!(
        state.frames[oob_idx].failed,
        "expected out-of-bounds capture_output_region to emit failed"
    );
    oob_frame.destroy();

    drop(event_queue);
    drop(conn);

    let status = compositor.quit_and_wait()?;
    assert!(status.success(), "expected clean exit 0, got {status}");
    Ok(())
}
