//! Linux headless E2E tests for `kanso` CLI validation, Wayland globals,
//! IPC commands/events/reload, and real `xdg_toplevel` window lifecycle.
#![cfg(target_os = "linux")]

use std::collections::HashMap;
use std::env;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::io::{AsFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use kanso_ipc::{
    Event, EventStream, IpcClient, IpcError, Request, Response, WindowInfo, PROTOCOL_VERSION,
};
use tempfile::TempDir;
use wayland_client::backend::ObjectId;
use wayland_client::protocol::{
    wl_buffer, wl_callback, wl_compositor, wl_keyboard, wl_output, wl_pointer, wl_registry,
    wl_seat, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{delegate_noop, Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum};
use wayland_protocols::ext::session_lock::v1::client::{
    ext_session_lock_manager_v1, ext_session_lock_v1,
};
use wayland_protocols::wp::security_context::v1::client::{
    wp_security_context_manager_v1, wp_security_context_v1,
};
use wayland_protocols::wp::text_input::zv3::client::{
    zwp_text_input_manager_v3, zwp_text_input_v3,
};
use wayland_protocols::xdg::shell::client::{
    xdg_popup, xdg_positioner, xdg_surface, xdg_toplevel, xdg_wm_base,
};
use wayland_protocols_misc::zwp_input_method_v2::client::{
    zwp_input_method_keyboard_grab_v2, zwp_input_method_manager_v2, zwp_input_method_v2,
};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1, zwp_virtual_keyboard_v1,
};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1, zwlr_screencopy_manager_v1,
};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1, zwlr_virtual_pointer_v1,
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
    "zwlr_virtual_pointer_manager_v1",
    "zwp_pointer_gestures_v1",
    "zwlr_foreign_toplevel_manager_v1",
    "ext_foreign_toplevel_list_v1",
    "zwlr_data_control_manager_v1",
    "ext_data_control_manager_v1",
    "zwlr_screencopy_manager_v1",
    "wp_security_context_manager_v1",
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

    fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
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
        Self::spawn_with_env(initial_config, &[])
    }

    fn spawn_with_env(initial_config: &str, extra_env: &[(&str, &str)]) -> Result<Self> {
        let runtime_dir = tempfile::Builder::new()
            .prefix("kanso-e2e-")
            .tempdir()
            .context("create isolated XDG_RUNTIME_DIR")?;
        fs::set_permissions(runtime_dir.path(), PermissionsExt::from_mode(0o700))
            .context("chmod 0700 XDG_RUNTIME_DIR")?;

        let config_path = runtime_dir.path().join("config.toml");
        fs::write(&config_path, initial_config).context("write headless test config")?;
        Self::spawn_in_runtime_with_config_path(runtime_dir, config_path, extra_env)
    }

    fn spawn_in_runtime_with_config_path(
        runtime_dir: TempDir,
        config_path: PathBuf,
        extra_env: &[(&str, &str)],
    ) -> Result<Self> {
        let bin = find_or_build_kanso_binary();
        fs::set_permissions(runtime_dir.path(), PermissionsExt::from_mode(0o700))
            .context("chmod 0700 XDG_RUNTIME_DIR")?;

        let log_path = runtime_dir.path().join("compositor.log");
        let stdout_file = File::create(&log_path).context("create compositor log")?;
        let stderr_file = stdout_file
            .try_clone()
            .context("clone compositor log handle")?;

        let mut cmd = Command::new(bin);
        cmd.args(["--headless", "--config"])
            .arg(&config_path)
            .env("XDG_RUNTIME_DIR", runtime_dir.path())
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("KANSO_SOCKET")
            .env_remove("DISPLAY")
            .stdout(Stdio::from(stdout_file))
            .stderr(Stdio::from(stderr_file));
        for &(key, value) in extra_env {
            cmd.env(key, value);
        }
        let child = cmd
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

    fn pid(&self) -> Option<u32> {
        self.guard.pid()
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
    configure_events: Vec<(i32, i32, Vec<u32>)>,
    shm_file: Option<File>,
    pool: Option<wl_shm_pool::WlShmPool>,
    buffer: Option<wl_buffer::WlBuffer>,
}

fn create_1x1_argb_buffer<D>(
    shm: &wl_shm::WlShm,
    qh: &QueueHandle<D>,
) -> (File, wl_shm_pool::WlShmPool, wl_buffer::WlBuffer)
where
    D: Dispatch<wl_shm_pool::WlShmPool, ()> + Dispatch<wl_buffer::WlBuffer, ()> + 'static,
{
    let mut file = tempfile::tempfile().expect("create shm tempfile");
    file.write_all(&[0u8; 4]).expect("write 1x1 ARGB pixel");
    file.flush().expect("flush shm tempfile");
    let pool = shm.create_pool(file.as_fd(), 4, qh, ());
    let buffer = pool.create_buffer(0, 1, 1, 4, wl_shm::Format::Argb8888, qh, ());
    (file, pool, buffer)
}

fn has_toplevel_state(states: &[u32], target: xdg_toplevel::State) -> bool {
    states.contains(&u32::from(target))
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
            configure_events: Vec::new(),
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
                let (file, pool, buffer) = create_1x1_argb_buffer(&shm, qh);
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
        match event {
            xdg_toplevel::Event::Configure {
                width,
                height,
                states,
            } => {
                if let Some(win) = state.windows.get_mut(*idx) {
                    let parsed_states = states
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|chunk| u32::from_le_bytes(*chunk))
                        .collect();
                    win.configure_events.push((width, height, parsed_states));
                }
            }
            xdg_toplevel::Event::Close => {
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
            _ => {}
        }
    }
}

fn wait_for_mapped_windows(
    ipc: &mut IpcClient,
    event_queue: &mut EventQueue<XdgClientState>,
    state: &mut XdgClientState,
    expected_count: usize,
) -> Result<Vec<WindowInfo>> {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        event_queue.roundtrip(state)?;
        if let Response::Windows { windows } = ipc.send(&Request::GetWindows)? {
            if windows.len() == expected_count {
                return Ok(windows);
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    let current = ipc.send(&Request::GetWindows)?;
    bail!("timed out waiting for {expected_count} mapped windows; last GetWindows={current:?}");
}

fn find_window_id_by_title(windows: &[WindowInfo], title: &str) -> Result<u64> {
    windows
        .iter()
        .find(|w| w.title == title)
        .map(|w| w.id)
        .with_context(|| format!("missing window with title `{title}`"))
}

fn focused_window_id(ipc: &mut IpcClient) -> Result<Option<u64>> {
    match ipc.send(&Request::GetFocusedWindow)? {
        Response::FocusedWindow { window } => Ok(window.map(|w| w.id)),
        other => bail!("expected Response::FocusedWindow, got {other:?}"),
    }
}

fn focus_window_and_wait(
    ipc: &mut IpcClient,
    events: &mut EventStream,
    event_queue: &mut EventQueue<XdgClientState>,
    state: &mut XdgClientState,
    target_id: u64,
) -> Result<()> {
    let already_focused = focused_window_id(ipc)? == Some(target_id);
    assert_eq!(
        ipc.send(&Request::FocusWindow { id: target_id })?,
        Response::Ok
    );
    event_queue.roundtrip(state)?;
    if !already_focused {
        wait_for_event(
            events,
            Duration::from_secs(5),
            &format!("WindowFocusChanged({target_id})"),
            |ev| matches!(ev, Event::WindowFocusChanged { id: Some(id), .. } if *id == target_id),
        )?;
    }
    assert_eq!(
        focused_window_id(ipc)?,
        Some(target_id),
        "expected focused window {target_id}"
    );
    Ok(())
}

struct LayerShellClientState {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    output: Option<wl_output::WlOutput>,
    seat: Option<wl_seat::WlSeat>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    pointer: Option<wl_pointer::WlPointer>,
    layer_shell: Option<zwlr_layer_shell_v1::ZwlrLayerShellV1>,
    layer_configures: Vec<(u32, u32, u32)>,
    layer_closed: bool,
    keyboard_enters: Vec<ObjectId>,
    current_keyboard_focus: Option<ObjectId>,
    pointer_enters: Vec<(ObjectId, f64, f64)>,
    pointer_motions: Vec<(u32, f64, f64)>,
    frame_callbacks_done: usize,
}

impl LayerShellClientState {
    fn new() -> Self {
        Self {
            compositor: None,
            shm: None,
            output: None,
            seat: None,
            keyboard: None,
            pointer: None,
            layer_shell: None,
            layer_configures: Vec::new(),
            layer_closed: false,
            keyboard_enters: Vec::new(),
            current_keyboard_focus: None,
            pointer_enters: Vec::new(),
            pointer_motions: Vec::new(),
            frame_callbacks_done: 0,
        }
    }
}

delegate_noop!(LayerShellClientState: ignore wl_compositor::WlCompositor);
delegate_noop!(LayerShellClientState: ignore wl_shm::WlShm);
delegate_noop!(LayerShellClientState: ignore wl_shm_pool::WlShmPool);
delegate_noop!(LayerShellClientState: ignore wl_buffer::WlBuffer);
delegate_noop!(LayerShellClientState: ignore wl_surface::WlSurface);
delegate_noop!(LayerShellClientState: ignore wl_output::WlOutput);
delegate_noop!(LayerShellClientState: ignore zwlr_layer_shell_v1::ZwlrLayerShellV1);

impl Dispatch<wl_registry::WlRegistry, ()> for LayerShellClientState {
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
                "wl_output" if state.output.is_none() => {
                    state.output = Some(registry.bind(name, version.min(4), qh, ()));
                }
                "wl_seat" if state.seat.is_none() => {
                    state.seat = Some(registry.bind(name, version.min(7), qh, ()));
                }
                "zwlr_layer_shell_v1" => {
                    state.layer_shell = Some(registry.bind(name, version.min(4), qh, ()));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for LayerShellClientState {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities { capabilities } = event {
            if let WEnum::Value(caps) = capabilities {
                if caps.contains(wl_seat::Capability::Keyboard) && state.keyboard.is_none() {
                    state.keyboard = Some(seat.get_keyboard(qh, ()));
                }
                if caps.contains(wl_seat::Capability::Pointer) && state.pointer.is_none() {
                    state.pointer = Some(seat.get_pointer(qh, ()));
                }
            }
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for LayerShellClientState {
    fn event(
        state: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Enter { surface, .. } => {
                let id = surface.id();
                state.keyboard_enters.push(id.clone());
                state.current_keyboard_focus = Some(id);
            }
            wl_keyboard::Event::Leave { surface, .. } => {
                if state.current_keyboard_focus.as_ref() == Some(&surface.id()) {
                    state.current_keyboard_focus = None;
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for LayerShellClientState {
    fn event(
        state: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter {
                surface,
                surface_x,
                surface_y,
                ..
            } => {
                state
                    .pointer_enters
                    .push((surface.id(), surface_x, surface_y));
            }
            wl_pointer::Event::Motion {
                time,
                surface_x,
                surface_y,
            } => {
                state.pointer_motions.push((time, surface_x, surface_y));
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for LayerShellClientState {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, wl_callback::Event::Done { .. }) {
            state.frame_callbacks_done += 1;
        }
    }
}

impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, ()> for LayerShellClientState {
    fn event(
        state: &mut Self,
        _: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure {
                serial,
                width,
                height,
            } => {
                state.layer_configures.push((serial, width, height));
            }
            zwlr_layer_surface_v1::Event::Closed => {
                state.layer_closed = true;
            }
            _ => {}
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
    assert_eq!(
        state
            .globals
            .get("zwlr_virtual_pointer_manager_v1")
            .copied(),
        Some(2),
        "expected zwlr_virtual_pointer_manager_v1 v2"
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

#[test]
fn headless_toplevel_receives_configure_sizes_for_snap_maximize_fullscreen_and_restore(
) -> Result<()> {
    let compositor = HeadlessCompositor::spawn(&minimal_headless_config(0))?;
    let mut ipc = compositor.connect_ipc()?;

    let conn = compositor.connect_wayland()?;
    let mut event_queue: EventQueue<XdgClientState> = conn.new_event_queue();
    let qh = event_queue.handle();
    let mut state = XdgClientState::new();
    let _registry = conn.display().get_registry(&qh, ());
    event_queue.roundtrip(&mut state)?;

    let idx = state.spawn_window(&mut event_queue, "org.kanso.test.resize", "Resize Test")?;
    let mapped = wait_for_mapped_windows(&mut ipc, &mut event_queue, &mut state, 1)?;
    assert_eq!(mapped[0].app_id, "org.kanso.test.resize");
    event_queue.roundtrip(&mut state)?;

    let send_and_capture = |ipc: &mut IpcClient,
                            eq: &mut EventQueue<XdgClientState>,
                            st: &mut XdgClientState,
                            req: Request,
                            label: &str|
     -> Result<(i32, i32, Vec<u32>)> {
        st.windows[idx].configure_events.clear();
        assert_eq!(ipc.send(&req)?, Response::Ok);
        eq.roundtrip(st)?;
        eq.roundtrip(st)?;
        st.windows[idx]
            .configure_events
            .last()
            .cloned()
            .with_context(|| format!("expected xdg_toplevel::configure event after {label}"))
    };

    // 1) Snap left -> logical half of HEADLESS-1 (1536x864 -> 768x864) + TiledLeft.
    let (snap_w, snap_h, snap_states) = send_and_capture(
        &mut ipc,
        &mut event_queue,
        &mut state,
        Request::SnapWindow {
            edge: "left".to_owned(),
        },
        "SnapWindow(left)",
    )?;
    assert!(
        snap_w > 0 && snap_h > 0 && snap_w < 1536,
        "expected left-snapped configure width in (0, 1536) and height > 0, got {snap_w}x{snap_h}"
    );
    assert_eq!((snap_w, snap_h), (768, 864));
    assert!(
        has_toplevel_state(&snap_states, xdg_toplevel::State::TiledLeft),
        "expected TiledLeft state after SnapWindow(left), got {snap_states:?}"
    );

    // 2) ToggleMaximize on -> 1536x864 + Maximized.
    let (max_w, max_h, max_states) = send_and_capture(
        &mut ipc,
        &mut event_queue,
        &mut state,
        Request::ToggleMaximize,
        "ToggleMaximize(on)",
    )?;
    assert_eq!((max_w, max_h), (1536, 864));
    assert!(
        has_toplevel_state(&max_states, xdg_toplevel::State::Maximized),
        "expected Maximized state after ToggleMaximize(on), got {max_states:?}"
    );

    // 3) ToggleMaximize off -> restores snapped pre-max size (< 1536, non-zero) with Maximized unset.
    let (unmax_w, unmax_h, unmax_states) = send_and_capture(
        &mut ipc,
        &mut event_queue,
        &mut state,
        Request::ToggleMaximize,
        "ToggleMaximize(off)",
    )?;
    assert!(
        unmax_w > 0 && unmax_w < 1536 && unmax_h > 0,
        "expected restored configure size < 1536 and > 0 after unmaximize, got {unmax_w}x{unmax_h}"
    );
    assert!(
        !has_toplevel_state(&unmax_states, xdg_toplevel::State::Maximized),
        "expected Maximized unset after ToggleMaximize(off), got {unmax_states:?}"
    );

    // 4) ToggleFullscreen on -> 1536x864 + Fullscreen.
    let (fs_w, fs_h, fs_states) = send_and_capture(
        &mut ipc,
        &mut event_queue,
        &mut state,
        Request::ToggleFullscreen,
        "ToggleFullscreen(on)",
    )?;
    assert_eq!((fs_w, fs_h), (1536, 864));
    assert!(
        has_toplevel_state(&fs_states, xdg_toplevel::State::Fullscreen),
        "expected Fullscreen state after ToggleFullscreen(on), got {fs_states:?}"
    );

    // 5) ToggleFullscreen off -> restores size (< 1536) with Fullscreen unset.
    let (unfs_w, unfs_h, unfs_states) = send_and_capture(
        &mut ipc,
        &mut event_queue,
        &mut state,
        Request::ToggleFullscreen,
        "ToggleFullscreen(off)",
    )?;
    assert!(
        unfs_w > 0 && unfs_w < 1536 && unfs_h > 0,
        "expected restored configure size < 1536 and > 0 after unfullscreen, got {unfs_w}x{unfs_h}"
    );
    assert!(
        !has_toplevel_state(&unfs_states, xdg_toplevel::State::Fullscreen),
        "expected Fullscreen unset after ToggleFullscreen(off), got {unfs_states:?}"
    );

    drop(ipc);
    drop(event_queue);
    drop(conn);

    let status = compositor.quit_and_wait()?;
    assert!(status.success(), "expected clean exit 0, got {status}");
    Ok(())
}

#[test]
fn headless_layer_shell_zero_size_full_edge_and_exclusive_keyboard_focus() -> Result<()> {
    let compositor = HeadlessCompositor::spawn(&minimal_headless_config(0))?;
    let conn = compositor.connect_wayland()?;
    let mut event_queue: EventQueue<LayerShellClientState> = conn.new_event_queue();
    let qh = event_queue.handle();

    let mut state = LayerShellClientState::new();
    let _registry = conn.display().get_registry(&qh, ());
    event_queue.roundtrip(&mut state)?;
    for _ in 0..10 {
        event_queue.roundtrip(&mut state)?;
        if state.keyboard.is_some() {
            break;
        }
    }
    event_queue.roundtrip(&mut state)?;

    let wl_comp = state
        .compositor
        .as_ref()
        .context("wl_compositor global missing")?
        .clone();
    let shm = state.shm.as_ref().context("wl_shm global missing")?.clone();
    let output = state
        .output
        .as_ref()
        .context("wl_output global missing")?
        .clone();
    let layer_shell = state
        .layer_shell
        .as_ref()
        .context("zwlr_layer_shell_v1 global missing")?
        .clone();
    anyhow::ensure!(
        state.seat.is_some() && state.keyboard.is_some(),
        "wl_seat did not advertise Keyboard capability"
    );

    let surface = wl_comp.create_surface(&qh, ());
    let layer_surface = layer_shell.get_layer_surface(
        &surface,
        Some(&output),
        zwlr_layer_shell_v1::Layer::Overlay,
        "kanso-e2e-layer".to_owned(),
        &qh,
        (),
    );
    layer_surface.set_size(0, 0);
    layer_surface.set_anchor(
        zwlr_layer_surface_v1::Anchor::Top
            | zwlr_layer_surface_v1::Anchor::Bottom
            | zwlr_layer_surface_v1::Anchor::Left
            | zwlr_layer_surface_v1::Anchor::Right,
    );
    layer_surface
        .set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive);
    surface.commit();

    for _ in 0..20 {
        event_queue.roundtrip(&mut state)?;
        if !state.layer_configures.is_empty() || state.layer_closed {
            break;
        }
    }
    assert!(
        !state.layer_closed,
        "layer surface unexpectedly closed before configure"
    );
    assert!(
        !state.layer_configures.is_empty(),
        "layer surface did not receive initial configure event"
    );

    let (_, first_w, first_h) = state.layer_configures[0];
    assert_eq!(
        (first_w, first_h),
        (1536, 864),
        "expected FIRST layer configure to have non-zero HEADLESS-1 logical dimensions 1536x864, got {first_w}x{first_h}"
    );

    let (ack_serial, _, _) = *state
        .layer_configures
        .last()
        .context("missing layer_surface configure")?;
    layer_surface.ack_configure(ack_serial);
    let (shm_file, pool, buffer) = create_1x1_argb_buffer(&shm, &qh);
    surface.attach(Some(&buffer), 0, 0);
    surface.damage(0, 0, 1, 1);
    surface.commit();

    let layer_surf_id = surface.id();
    for _ in 0..20 {
        event_queue.roundtrip(&mut state)?;
        if state.keyboard_enters.contains(&layer_surf_id) {
            break;
        }
    }
    assert!(
        state.keyboard_enters.contains(&layer_surf_id),
        "expected wl_keyboard::Event::Enter targeting exclusive layer surface ({layer_surf_id:?}); enters={:?}",
        state.keyboard_enters
    );
    assert_eq!(
        state.current_keyboard_focus.as_ref(),
        Some(&layer_surf_id),
        "expected active keyboard focus on exclusive layer surface"
    );

    layer_surface.destroy();
    surface.destroy();
    buffer.destroy();
    pool.destroy();
    drop(shm_file);
    event_queue.roundtrip(&mut state)?;

    drop(event_queue);
    drop(conn);

    let status = compositor.quit_and_wait()?;
    assert!(status.success(), "expected clean exit 0, got {status}");
    Ok(())
}

#[test]
fn headless_next_prev_window_cycles_three_windows_get_status_and_app_id_updates() -> Result<()> {
    let compositor = HeadlessCompositor::spawn(&minimal_headless_config(0))?;
    let mut events = compositor.connect_ipc()?.subscribe()?;
    let mut ipc = compositor.connect_ipc()?;

    let conn = compositor.connect_wayland()?;
    let mut event_queue: EventQueue<XdgClientState> = conn.new_event_queue();
    let qh = event_queue.handle();
    let mut state = XdgClientState::new();
    let _registry = conn.display().get_registry(&qh, ());
    event_queue.roundtrip(&mut state)?;

    let idx_a = state.spawn_window(&mut event_queue, "org.kanso.placeholder", "Window A")?;
    let _idx_b = state.spawn_window(&mut event_queue, "org.kanso.placeholder", "Window B")?;
    let _idx_c = state.spawn_window(&mut event_queue, "org.kanso.placeholder", "Window C")?;

    let windows = wait_for_mapped_windows(&mut ipc, &mut event_queue, &mut state, 3)?;
    let id_a = find_window_id_by_title(&windows, "Window A")?;
    let id_b = find_window_id_by_title(&windows, "Window B")?;
    let id_c = find_window_id_by_title(&windows, "Window C")?;

    // Dynamic `set_app_id` persists in compositor state.
    state.windows[idx_a]
        .toplevel
        .set_app_id("org.kanso.dynamic.updated".to_owned());
    event_queue.roundtrip(&mut state)?;
    match ipc.send(&Request::GetWindows)? {
        Response::Windows { windows: updated } => {
            let win_a = updated
                .iter()
                .find(|w| w.id == id_a)
                .context("missing window A after app_id update")?;
            assert_eq!(win_a.app_id, "org.kanso.dynamic.updated");
        }
        other => bail!("expected Response::Windows after set_app_id, got {other:?}"),
    }

    // `GetStatus` reflects initial state and caffeine updates.
    match ipc.send(&Request::GetStatus)? {
        Response::Status {
            locked,
            dpms_on,
            caffeine,
            output_mode,
        } => {
            assert!(!locked);
            assert!(dpms_on);
            assert!(!caffeine);
            assert_eq!(output_mode, "extend");
        }
        other => bail!("expected Response::Status, got {other:?}"),
    }
    assert_eq!(
        ipc.send(&Request::SetCaffeine {
            enabled: Some(true),
        })?,
        Response::Ok
    );
    match ipc.send(&Request::GetStatus)? {
        Response::Status { caffeine, .. } => assert!(caffeine, "expected caffeine=true"),
        other => bail!("expected Response::Status after SetCaffeine(true), got {other:?}"),
    }

    // Focus A, then B, then C -> MRU is [C, B, A].
    focus_window_and_wait(&mut ipc, &mut events, &mut event_queue, &mut state, id_a)?;
    focus_window_and_wait(&mut ipc, &mut events, &mut event_queue, &mut state, id_b)?;
    focus_window_and_wait(&mut ipc, &mut events, &mut event_queue, &mut state, id_c)?;

    // NextWindow 3x visits C -> B -> A -> C across all 3 distinct windows.
    let mut forward_visited = Vec::with_capacity(3);
    for expected in [id_b, id_a, id_c] {
        assert_eq!(ipc.send(&Request::NextWindow)?, Response::Ok);
        event_queue.roundtrip(&mut state)?;
        let focused = focused_window_id(&mut ipc)?.context("expected focused window")?;
        assert_eq!(
            focused, expected,
            "NextWindow expected {expected} in C -> B -> A -> C sequence, got {focused}"
        );
        forward_visited.push(focused);
    }
    assert_eq!(forward_visited, [id_b, id_a, id_c]);

    // PreviousWindow reverses traversal back through C -> A -> B -> C.
    let mut reverse_visited = Vec::with_capacity(3);
    for expected in [id_a, id_b, id_c] {
        assert_eq!(ipc.send(&Request::PreviousWindow)?, Response::Ok);
        event_queue.roundtrip(&mut state)?;
        let focused = focused_window_id(&mut ipc)?.context("expected focused window")?;
        assert_eq!(
            focused, expected,
            "PreviousWindow expected {expected} in C -> A -> B -> C reverse sequence, got {focused}"
        );
        reverse_visited.push(focused);
    }
    assert_eq!(reverse_visited, [id_a, id_b, id_c]);

    drop(events);
    drop(ipc);
    drop(event_queue);
    drop(conn);

    let status = compositor.quit_and_wait()?;
    assert!(status.success(), "expected clean exit 0, got {status}");
    Ok(())
}

#[test]
fn headless_native_launcher_focus_cycle_toggle_and_confirm_launch() -> Result<()> {
    let xdg_data_dir = tempfile::Builder::new()
        .prefix("kanso-e2e-xdg-")
        .tempdir()
        .context("create temporary XDG_DATA_HOME")?;
    let apps_dir = xdg_data_dir.path().join("applications");
    fs::create_dir_all(&apps_dir).context("create applications dir")?;

    let marker_file = xdg_data_dir.path().join("launched.txt");
    let script_path = xdg_data_dir.path().join("launch-marker.sh");
    let marker_escaped = marker_file.to_string_lossy().replace('\'', "'\\''");
    fs::write(
        &script_path,
        format!("#!/bin/sh\nprintf 'launched\\n' > '{marker_escaped}'\n"),
    )
    .context("write launch-marker.sh")?;
    fs::set_permissions(&script_path, PermissionsExt::from_mode(0o755))
        .context("chmod 0755 launch-marker.sh")?;

    let script_exec_escaped = script_path
        .to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    let desktop_entry = format!(
        "[Desktop Entry]\nType=Application\nName=Demo Marker\nNoDisplay=true\nExec=/bin/sh \"{script_exec_escaped}\"\n"
    );
    fs::write(apps_dir.join("demo-marker.desktop"), desktop_entry)
        .context("write demo-marker.desktop")?;

    let config = format!(
        "{}\n[launcher]\ndefault_launch = \"confirm\"\nconfirm_timeout_ms = 2000\ntoggle_to_previous = true\nconfirm_notify = false\n",
        minimal_headless_config(0)
    );
    let xdg_data_str = xdg_data_dir
        .path()
        .to_str()
        .context("xdg_data_dir path is not valid UTF-8")?;
    let compositor =
        HeadlessCompositor::spawn_with_env(&config, &[("XDG_DATA_HOME", xdg_data_str)])?;

    let mut events = compositor.connect_ipc()?.subscribe()?;
    let mut ipc = compositor.connect_ipc()?;

    let conn = compositor.connect_wayland()?;
    let mut event_queue: EventQueue<XdgClientState> = conn.new_event_queue();
    let qh = event_queue.handle();
    let mut state = XdgClientState::new();
    let _registry = conn.display().get_registry(&qh, ());
    event_queue.roundtrip(&mut state)?;

    state.spawn_window(&mut event_queue, "org.kanso.term", "Term 1")?;
    state.spawn_window(&mut event_queue, "org.kanso.term", "Term 2")?;
    state.spawn_window(&mut event_queue, "org.kanso.browser", "Browser 1")?;

    let windows = wait_for_mapped_windows(&mut ipc, &mut event_queue, &mut state, 3)?;
    let id_t1 = find_window_id_by_title(&windows, "Term 1")?;
    let id_t2 = find_window_id_by_title(&windows, "Term 2")?;
    let id_b1 = find_window_id_by_title(&windows, "Browser 1")?;

    assert_eq!(
        focused_window_id(&mut ipc)?,
        Some(id_b1),
        "expected last-mapped browser B1 to start focused"
    );

    // 1) LaunchApp focuses one of {T1, T2}.
    assert_eq!(
        ipc.send(&Request::LaunchApp {
            candidates: vec!["org.kanso.term".into()],
            launch_mode: Some("never".into()),
        })?,
        Response::Ok
    );
    event_queue.roundtrip(&mut state)?;
    let first_term = focused_window_id(&mut ipc)?.context("expected focused terminal window")?;
    assert!(
        first_term == id_t1 || first_term == id_t2,
        "expected focus on T1 ({id_t1}) or T2 ({id_t2}), got {first_term}"
    );

    // 2) Repeating LaunchApp cycles to the OTHER terminal window.
    assert_eq!(
        ipc.send(&Request::LaunchApp {
            candidates: vec!["org.kanso.term".into()],
            launch_mode: Some("never".into()),
        })?,
        Response::Ok
    );
    event_queue.roundtrip(&mut state)?;
    let second_term = focused_window_id(&mut ipc)?.context("expected cycled terminal window")?;
    assert!(
        (second_term == id_t1 || second_term == id_t2) && second_term != first_term,
        "expected cycle to other terminal != {first_term}, got {second_term}"
    );

    // 3) Focus single-window B1, then LaunchApp toggles back to previous MRU window.
    focus_window_and_wait(&mut ipc, &mut events, &mut event_queue, &mut state, id_b1)?;
    assert_eq!(
        ipc.send(&Request::LaunchApp {
            candidates: vec!["org.kanso.browser".into()],
            launch_mode: Some("never".into()),
        })?,
        Response::Ok
    );
    event_queue.roundtrip(&mut state)?;
    let toggled_id = focused_window_id(&mut ipc)?.context("expected toggled window")?;
    assert_ne!(
        toggled_id, id_b1,
        "expected toggle_to_previous to switch focus away from B1 ({id_b1})"
    );
    assert_eq!(toggled_id, second_term);

    // 4) 2s double-press `confirm` cold launch for "Demo Marker".
    assert_eq!(
        ipc.send(&Request::LaunchApp {
            candidates: vec!["Demo Marker".into()],
            launch_mode: Some("confirm".into()),
        })?,
        Response::Ok
    );
    let pending_ev = wait_for_event(
        &mut events,
        Duration::from_secs(5),
        "LaunchConfirmPending(Demo Marker)",
        |ev| matches!(ev, Event::LaunchConfirmPending { .. }),
    )?;
    match pending_ev {
        Event::LaunchConfirmPending { app, timeout_ms } => {
            assert_eq!(app, "Demo Marker");
            assert_eq!(timeout_ms, 2000);
        }
        other => bail!("unexpected event: {other:?}"),
    }
    assert!(
        !marker_file.exists(),
        "marker file should not exist before second confirmation press"
    );

    // Second press within 2s confirms and executes demo-marker.desktop.
    assert_eq!(
        ipc.send(&Request::LaunchApp {
            candidates: vec!["Demo Marker".into()],
            launch_mode: Some("confirm".into()),
        })?,
        Response::Ok
    );
    let launch_deadline = Instant::now() + Duration::from_secs(3);
    let mut launched = false;
    while Instant::now() < launch_deadline {
        if let Ok(contents) = fs::read_to_string(&marker_file) {
            if contents.contains("launched") {
                launched = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        launched,
        "expected `{}` to appear with \"launched\" after second confirm press",
        marker_file.display()
    );

    // Verify every compositor thread blocks SIGINT | SIGTERM | SIGCHLD (0x14002)
    // and the exited Demo Marker child is reaped without leaving zombies.
    let kanso_pid = compositor.pid().context("compositor pid missing")?;
    const EXPECTED_SIGBLK: u64 = 0x14002;
    let task_dir = PathBuf::from(format!("/proc/{kanso_pid}/task"));
    let mut thread_count = 0usize;
    for entry in fs::read_dir(&task_dir)
        .with_context(|| format!("read compositor threads in `{}`", task_dir.display()))?
    {
        let entry = entry?;
        let status_path = entry.path().join("status");
        let status_text = fs::read_to_string(&status_path)
            .with_context(|| format!("read `{}`", status_path.display()))?;
        let sigblk_hex = status_text
            .lines()
            .find_map(|line| line.strip_prefix("SigBlk:"))
            .map(str::trim)
            .with_context(|| format!("SigBlk missing in `{}`", status_path.display()))?;
        let mask = u64::from_str_radix(sigblk_hex, 16).with_context(|| {
            format!("parse SigBlk `{sigblk_hex}` in `{}`", status_path.display())
        })?;
        assert_eq!(
            mask & EXPECTED_SIGBLK,
            EXPECTED_SIGBLK,
            "thread `{}` has unblocked compositor signal(s) (SigBlk={sigblk_hex})",
            entry.file_name().to_string_lossy()
        );
        thread_count += 1;
    }
    assert!(thread_count > 0, "expected at least one compositor thread");

    // Allow the fast shell script a brief window to finish exit(0) and verify
    // zero zombie children (and no lingering `/bin/sh` child) remain under kanso.
    thread::sleep(Duration::from_millis(75));
    let reap_deadline = Instant::now() + Duration::from_secs(2);
    let mut leftover_children = Vec::new();
    while Instant::now() < reap_deadline {
        leftover_children.clear();
        for entry in fs::read_dir("/proc").context("scan /proc for child states")? {
            let entry = match entry {
                Ok(e) => e,
                Err(_) => continue,
            };
            let name = entry.file_name();
            let Some(pid_str) = name.to_str() else {
                continue;
            };
            if !pid_str.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            let Ok(stat) = fs::read_to_string(entry.path().join("stat")) else {
                continue;
            };
            let Some(rparen) = stat.rfind(')') else {
                continue;
            };
            let comm = stat
                .find('(')
                .map(|lparen| &stat[lparen + 1..rparen])
                .unwrap_or("");
            let mut rest = stat[rparen + 1..].split_whitespace();
            let Some(proc_state) = rest.next() else {
                continue;
            };
            let Some(Ok(ppid)) = rest.next().map(str::parse::<u32>) else {
                continue;
            };
            if ppid == kanso_pid && (proc_state == "Z" || comm == "sh") {
                leftover_children.push(format!("{pid_str}:{comm}:{proc_state}"));
            }
        }
        if leftover_children.is_empty() {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        leftover_children.is_empty(),
        "expected launched children of kanso (pid {kanso_pid}) to be reaped cleanly, found {leftover_children:?}"
    );

    drop(events);
    drop(ipc);
    drop(event_queue);
    drop(conn);

    let status = compositor.quit_and_wait()?;
    assert!(status.success(), "expected clean exit 0, got {status}");
    Ok(())
}

struct SecurityContextCreatorState {
    manager: Option<wp_security_context_manager_v1::WpSecurityContextManagerV1>,
}

delegate_noop!(
    SecurityContextCreatorState: ignore wp_security_context_manager_v1::WpSecurityContextManagerV1
);
delegate_noop!(SecurityContextCreatorState: ignore wp_security_context_v1::WpSecurityContextV1);

impl Dispatch<wl_registry::WlRegistry, ()> for SecurityContextCreatorState {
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
            if interface == "wp_security_context_manager_v1" {
                state.manager = Some(registry.bind(name, version.min(1), qh, ()));
            }
        }
    }
}

#[test]
fn headless_security_context_hides_privileged_globals_and_ipc_socket_is_0600() -> Result<()> {
    let compositor = HeadlessCompositor::spawn(&minimal_headless_config(0))?;

    // Verify IPC socket permissions are strictly 0600 and runtime directory has no group/world perms.
    let sock_mode = fs::symlink_metadata(&compositor.ipc_socket)?
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(
        sock_mode, 0o600,
        "expected IPC socket mode 0600, got {sock_mode:#o}"
    );
    let dir_mode = fs::symlink_metadata(compositor.runtime_dir.path())?
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(dir_mode & 0o077, 0);

    // Connect as unrestricted client and create a sandboxed security-context Wayland socket.
    let conn = compositor.connect_wayland()?;
    let mut eq: EventQueue<SecurityContextCreatorState> = conn.new_event_queue();
    let qh = eq.handle();
    let mut creator = SecurityContextCreatorState { manager: None };
    let _registry = conn.display().get_registry(&qh, ());
    eq.roundtrip(&mut creator)?;

    let sec_mgr = creator
        .manager
        .as_ref()
        .context("wp_security_context_manager_v1 missing for unrestricted client")?
        .clone();
    let sandbox_sock = compositor.runtime_dir.path().join("sandbox-wayland.sock");
    let listener = UnixListener::bind(&sandbox_sock)?;
    let (close_keepalive, close_fd) = UnixStream::pair()?;

    let sec_ctx = sec_mgr.create_listener(listener.as_fd(), close_fd.as_fd(), &qh, ());
    sec_ctx.set_sandbox_engine("org.flatpak".to_owned());
    sec_ctx.set_app_id("org.example.Sandboxed".to_owned());
    sec_ctx.set_instance_id("inst-1".to_owned());
    sec_ctx.commit();
    eq.roundtrip(&mut creator)?;
    drop(listener);
    drop(close_fd);

    // Connect a sandboxed client through the security-context listener and inspect globals.
    let sandbox_stream = UnixStream::connect(&sandbox_sock)?;
    let sandbox_conn = Connection::from_socket(sandbox_stream)?;
    let mut sandbox_eq: EventQueue<GlobalsState> = sandbox_conn.new_event_queue();
    let sandbox_qh = sandbox_eq.handle();
    let mut sandbox_globals = GlobalsState {
        globals: HashMap::new(),
        outputs: Vec::new(),
    };
    let _sandbox_registry = sandbox_conn.display().get_registry(&sandbox_qh, ());
    sandbox_eq.roundtrip(&mut sandbox_globals)?;

    for core_iface in [
        "wl_compositor",
        "wl_shm",
        "wl_seat",
        "wl_output",
        "xdg_wm_base",
    ] {
        assert!(
            sandbox_globals.globals.contains_key(core_iface),
            "sandboxed client should still see `{core_iface}`"
        );
    }

    for hidden_iface in [
        "zwlr_data_control_manager_v1",
        "ext_data_control_manager_v1",
        "zwlr_layer_shell_v1",
        "ext_session_lock_manager_v1",
        "zwp_input_method_manager_v2",
        "zwp_virtual_keyboard_manager_v1",
        "zwlr_virtual_pointer_manager_v1",
        "ext_foreign_toplevel_list_v1",
        "zwlr_foreign_toplevel_manager_v1",
        "zwlr_screencopy_manager_v1",
        "wp_security_context_manager_v1",
    ] {
        assert!(
            !sandbox_globals.globals.contains_key(hidden_iface),
            "sandboxed client MUST NOT see privileged global `{hidden_iface}`"
        );
    }

    drop(sandbox_eq);
    drop(sandbox_conn);
    drop(close_keepalive);
    drop(eq);
    drop(conn);

    let status = compositor.quit_and_wait()?;
    assert!(status.success(), "expected clean exit 0, got {status}");
    Ok(())
}

struct LockProbeState {
    lock_manager: Option<ext_session_lock_manager_v1::ExtSessionLockManagerV1>,
    output: Option<wl_output::WlOutput>,
    shm: Option<wl_shm::WlShm>,
    screencopy: Option<zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1>,
    locked: bool,
    finished: bool,
    frames: Vec<ScreencopyFrameProbe>,
}

impl LockProbeState {
    fn new() -> Self {
        Self {
            lock_manager: None,
            output: None,
            shm: None,
            screencopy: None,
            locked: false,
            finished: false,
            frames: Vec::new(),
        }
    }
}

delegate_noop!(LockProbeState: ignore ext_session_lock_manager_v1::ExtSessionLockManagerV1);
delegate_noop!(LockProbeState: ignore wl_output::WlOutput);
delegate_noop!(LockProbeState: ignore wl_shm::WlShm);
delegate_noop!(LockProbeState: ignore wl_shm_pool::WlShmPool);
delegate_noop!(LockProbeState: ignore wl_buffer::WlBuffer);
delegate_noop!(LockProbeState: ignore zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1);

impl Dispatch<wl_registry::WlRegistry, ()> for LockProbeState {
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
                "ext_session_lock_manager_v1" => {
                    state.lock_manager = Some(registry.bind(name, version.min(1), qh, ()));
                }
                "wl_output" if state.output.is_none() => {
                    state.output = Some(registry.bind(name, version.min(4), qh, ()));
                }
                "wl_shm" => {
                    state.shm = Some(registry.bind(name, version.min(1), qh, ()));
                }
                "zwlr_screencopy_manager_v1" => {
                    state.screencopy = Some(registry.bind(name, version.min(3), qh, ()));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<ext_session_lock_v1::ExtSessionLockV1, ()> for LockProbeState {
    fn event(
        state: &mut Self,
        _: &ext_session_lock_v1::ExtSessionLockV1,
        event: ext_session_lock_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_session_lock_v1::Event::Locked => state.locked = true,
            ext_session_lock_v1::Event::Finished => state.finished = true,
            _ => {}
        }
    }
}

impl Dispatch<zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1, usize> for LockProbeState {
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

#[test]
fn headless_session_lock_rejects_sensitive_ipc_screencopy_and_suppresses_events() -> Result<()> {
    let compositor = HeadlessCompositor::spawn(&minimal_headless_config(0))?;
    let mut events = compositor.connect_ipc()?.subscribe()?;
    let mut ipc = compositor.connect_ipc()?;

    let lock_conn = compositor.connect_wayland()?;
    let mut lock_eq: EventQueue<LockProbeState> = lock_conn.new_event_queue();
    let lock_qh = lock_eq.handle();
    let mut lock_state = LockProbeState::new();
    let _registry = lock_conn.display().get_registry(&lock_qh, ());
    lock_eq.roundtrip(&mut lock_state)?;
    lock_eq.roundtrip(&mut lock_state)?;

    let lock_mgr = lock_state
        .lock_manager
        .as_ref()
        .context("ext_session_lock_manager_v1 missing")?
        .clone();
    let output = lock_state
        .output
        .as_ref()
        .context("wl_output missing")?
        .clone();
    let screencopy = lock_state
        .screencopy
        .as_ref()
        .context("zwlr_screencopy_manager_v1 missing")?
        .clone();

    let session_lock = lock_mgr.lock(&lock_qh, ());
    for _ in 0..20 {
        lock_eq.roundtrip(&mut lock_state)?;
        if lock_state.locked {
            break;
        }
    }
    assert!(lock_state.locked && !lock_state.finished);
    wait_for_event(
        &mut events,
        Duration::from_secs(5),
        "LockStateChanged(true)",
        |ev| matches!(ev, Event::LockStateChanged { locked: true }),
    )?;

    // Allowed while locked: GetVersion & GetStatus.
    assert!(matches!(
        ipc.send(&Request::GetVersion)?,
        Response::Version { .. }
    ));
    assert!(matches!(
        ipc.send(&Request::GetStatus)?,
        Response::Status { locked: true, .. }
    ));

    // Blocked while locked: window listing, subscribe, power/output/reload/launch mutations.
    for blocked_req in [
        Request::GetWindows,
        Request::GetWorkspaces,
        Request::GetFocusedWindow,
        Request::GetOutputs,
        Request::Subscribe,
        Request::SetCaffeine {
            enabled: Some(true),
        },
        Request::SetDpms { enabled: false },
        Request::SetOutputMode {
            mode: "external".to_owned(),
        },
        Request::LaunchApp {
            candidates: vec!["true".to_owned()],
            launch_mode: Some("always".to_owned()),
        },
        Request::ReloadConfig,
    ] {
        match ipc.send(&blocked_req)? {
            Response::Error { message } => {
                assert_eq!(message, "session is locked", "req={blocked_req:?}");
            }
            other => bail!("expected session-locked error for {blocked_req:?}, got {other:?}"),
        }
    }

    // Screencopy must fail immediately while locked.
    let locked_frame_idx = lock_state.frames.len();
    lock_state.frames.push(ScreencopyFrameProbe::default());
    let locked_frame = screencopy.capture_output(0, &output, &lock_qh, locked_frame_idx);
    lock_eq.roundtrip(&mut lock_state)?;
    assert!(
        lock_state.frames[locked_frame_idx].failed && !lock_state.frames[locked_frame_idx].ready,
        "screencopy must fail while locked"
    );
    locked_frame.destroy();

    // Mapping an xdg_toplevel while locked must NOT emit WindowOpened or WindowFocusChanged.
    let xdg_conn = compositor.connect_wayland()?;
    let mut xdg_eq: EventQueue<XdgClientState> = xdg_conn.new_event_queue();
    let xdg_qh = xdg_eq.handle();
    let mut xdg_state = XdgClientState::new();
    let _xdg_reg = xdg_conn.display().get_registry(&xdg_qh, ());
    xdg_eq.roundtrip(&mut xdg_state)?;
    xdg_state.spawn_window(&mut xdg_eq, "org.kanso.secret", "Secret Title")?;
    assert!(matches!(
        ipc.send(&Request::GetStatus)?,
        Response::Status { locked: true, .. }
    ));

    // Unlock and verify normal screencopy & event flow resumes cleanly.
    session_lock.unlock_and_destroy();
    lock_eq.roundtrip(&mut lock_state)?;
    let unlock_ev = wait_for_event(
        &mut events,
        Duration::from_secs(5),
        "LockStateChanged(false)",
        |ev| {
            assert!(
                !matches!(
                    ev,
                    Event::WindowOpened { .. } | Event::WindowFocusChanged { .. }
                ),
                "unexpected window event leaked before unlock: {ev:?}"
            );
            matches!(ev, Event::LockStateChanged { locked: false })
        },
    )?;
    assert_eq!(unlock_ev, Event::LockStateChanged { locked: false });

    // Post-unlock screencopy succeeds again.
    let unlocked_idx = lock_state.frames.len();
    lock_state.frames.push(ScreencopyFrameProbe::default());
    let unlocked_frame = screencopy.capture_output(0, &output, &lock_qh, unlocked_idx);
    for _ in 0..20 {
        lock_eq.roundtrip(&mut lock_state)?;
        if lock_state.frames[unlocked_idx].buffer_done || lock_state.frames[unlocked_idx].failed {
            break;
        }
    }
    assert!(
        lock_state.frames[unlocked_idx].buffer_done && !lock_state.frames[unlocked_idx].failed,
        "screencopy should succeed after unlock"
    );
    unlocked_frame.destroy();

    drop(xdg_eq);
    drop(xdg_conn);
    drop(lock_eq);
    drop(lock_conn);
    drop(events);
    drop(ipc);

    let status = compositor.quit_and_wait()?;
    assert!(status.success(), "expected clean exit 0, got {status}");
    Ok(())
}

struct ImeAppSurface {
    wl_surface: wl_surface::WlSurface,
    xdg_surface: xdg_surface::XdgSurface,
    _toplevel: Option<xdg_toplevel::XdgToplevel>,
    configured: bool,
    buffer_storage: Option<(File, wl_shm_pool::WlShmPool, wl_buffer::WlBuffer)>,
}

struct ImeAppClient {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    wm_base: Option<xdg_wm_base::XdgWmBase>,
    seat: Option<wl_seat::WlSeat>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    text_input_mgr: Option<zwp_text_input_manager_v3::ZwpTextInputManagerV3>,
    text_input: Option<zwp_text_input_v3::ZwpTextInputV3>,
    surfaces: Vec<ImeAppSurface>,
    popup: Option<xdg_popup::XdgPopup>,
    positioner: Option<xdg_positioner::XdgPositioner>,
    keyboard_enters: Vec<(ObjectId, u32)>,
    received_keys: Vec<(u32, u32)>,
    ti_enters: Vec<ObjectId>,
    ti_leaves: Vec<ObjectId>,
    popup_done_count: usize,
}

impl ImeAppClient {
    fn new() -> Self {
        Self {
            compositor: None,
            shm: None,
            wm_base: None,
            seat: None,
            keyboard: None,
            text_input_mgr: None,
            text_input: None,
            surfaces: Vec::new(),
            popup: None,
            positioner: None,
            keyboard_enters: Vec::new(),
            received_keys: Vec::new(),
            ti_enters: Vec::new(),
            ti_leaves: Vec::new(),
            popup_done_count: 0,
        }
    }

    fn spawn_toplevel(&mut self, qh: &QueueHandle<Self>, title: &str) -> Result<usize> {
        let comp = self
            .compositor
            .as_ref()
            .context("missing wl_compositor")?
            .clone();
        let wm_base = self
            .wm_base
            .as_ref()
            .context("missing xdg_wm_base")?
            .clone();
        let idx = self.surfaces.len();
        let wl_surface = comp.create_surface(qh, ());
        let xdg_surface = wm_base.get_xdg_surface(&wl_surface, qh, idx);
        let toplevel = xdg_surface.get_toplevel(qh, ());
        toplevel.set_app_id("org.kanso.ime-e2e".to_string());
        toplevel.set_title(title.to_string());
        wl_surface.commit();
        self.surfaces.push(ImeAppSurface {
            wl_surface,
            xdg_surface,
            _toplevel: Some(toplevel),
            configured: false,
            buffer_storage: None,
        });
        Ok(idx)
    }

    fn spawn_grabbed_popup(
        &mut self,
        qh: &QueueHandle<Self>,
        parent_idx: usize,
        enter_serial: u32,
    ) -> Result<usize> {
        let comp = self
            .compositor
            .as_ref()
            .context("missing wl_compositor")?
            .clone();
        let wm_base = self
            .wm_base
            .as_ref()
            .context("missing xdg_wm_base")?
            .clone();
        let seat = self.seat.as_ref().context("missing wl_seat")?.clone();
        let parent_xdg = self.surfaces[parent_idx].xdg_surface.clone();

        let positioner = wm_base.create_positioner(qh, ());
        positioner.set_size(120, 60);
        positioner.set_anchor_rect(10, 10, 80, 30);

        let idx = self.surfaces.len();
        let wl_surface = comp.create_surface(qh, ());
        let xdg_surface = wm_base.get_xdg_surface(&wl_surface, qh, idx);
        let popup = xdg_surface.get_popup(Some(&parent_xdg), &positioner, qh, ());
        popup.grab(&seat, enter_serial);
        wl_surface.commit();

        self.positioner = Some(positioner);
        self.popup = Some(popup);
        self.surfaces.push(ImeAppSurface {
            wl_surface,
            xdg_surface,
            _toplevel: None,
            configured: false,
            buffer_storage: None,
        });
        Ok(idx)
    }

    fn commit_configured_buffers(&mut self, qh: &QueueHandle<Self>) -> Result<()> {
        let shm = self.shm.as_ref().context("missing wl_shm")?.clone();
        for surf in &mut self.surfaces {
            if surf.configured && surf.buffer_storage.is_none() {
                let buf = create_1x1_argb_buffer(&shm, qh);
                surf.wl_surface.attach(Some(&buf.2), 0, 0);
                surf.wl_surface.damage_buffer(0, 0, 1, 1);
                surf.wl_surface.commit();
                surf.buffer_storage = Some(buf);
            }
        }
        Ok(())
    }
}

delegate_noop!(ImeAppClient: ignore wl_compositor::WlCompositor);
delegate_noop!(ImeAppClient: ignore wl_surface::WlSurface);
delegate_noop!(ImeAppClient: ignore wl_shm::WlShm);
delegate_noop!(ImeAppClient: ignore wl_shm_pool::WlShmPool);
delegate_noop!(ImeAppClient: ignore wl_buffer::WlBuffer);
delegate_noop!(ImeAppClient: ignore xdg_toplevel::XdgToplevel);
delegate_noop!(ImeAppClient: ignore xdg_positioner::XdgPositioner);
delegate_noop!(ImeAppClient: ignore zwp_text_input_manager_v3::ZwpTextInputManagerV3);

impl Dispatch<wl_registry::WlRegistry, ()> for ImeAppClient {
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
                    state.compositor = Some(registry.bind(name, version.min(5), qh, ()));
                }
                "wl_shm" => {
                    state.shm = Some(registry.bind(name, version.min(1), qh, ()));
                }
                "xdg_wm_base" => {
                    state.wm_base = Some(registry.bind(name, version.min(4), qh, ()));
                }
                "wl_seat" if state.seat.is_none() => {
                    state.seat = Some(registry.bind(name, version.min(7), qh, ()));
                }
                "zwp_text_input_manager_v3" => {
                    state.text_input_mgr = Some(registry.bind(name, version.min(1), qh, ()));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for ImeAppClient {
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

impl Dispatch<xdg_surface::XdgSurface, usize> for ImeAppClient {
    fn event(
        state: &mut Self,
        xdg_surface: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        idx: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            xdg_surface.ack_configure(serial);
            if let Some(surf) = state.surfaces.get_mut(*idx) {
                surf.configured = true;
            }
        }
    }
}

impl Dispatch<xdg_popup::XdgPopup, ()> for ImeAppClient {
    fn event(
        state: &mut Self,
        _: &xdg_popup::XdgPopup,
        event: xdg_popup::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, xdg_popup::Event::PopupDone) {
            state.popup_done_count += 1;
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for ImeAppClient {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = event
        {
            if caps.contains(wl_seat::Capability::Keyboard) && state.keyboard.is_none() {
                state.keyboard = Some(seat.get_keyboard(qh, ()));
            }
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for ImeAppClient {
    fn event(
        state: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Enter {
                serial, surface, ..
            } => {
                state.keyboard_enters.push((surface.id(), serial));
            }
            wl_keyboard::Event::Key {
                key,
                state: WEnum::Value(ks),
                ..
            } => {
                state.received_keys.push((key, ks as u32));
            }
            _ => {}
        }
    }
}

impl Dispatch<zwp_text_input_v3::ZwpTextInputV3, ()> for ImeAppClient {
    fn event(
        state: &mut Self,
        _: &zwp_text_input_v3::ZwpTextInputV3,
        event: zwp_text_input_v3::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_text_input_v3::Event::Enter { surface } => {
                state.ti_enters.push(surface.id());
            }
            zwp_text_input_v3::Event::Leave { surface } => {
                state.ti_leaves.push(surface.id());
            }
            _ => {}
        }
    }
}

struct ImeMethodClient {
    seat: Option<wl_seat::WlSeat>,
    im_mgr: Option<zwp_input_method_manager_v2::ZwpInputMethodManagerV2>,
    vk_mgr: Option<zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1>,
    input_method: Option<zwp_input_method_v2::ZwpInputMethodV2>,
    grab: Option<zwp_input_method_keyboard_grab_v2::ZwpInputMethodKeyboardGrabV2>,
    vk: Option<zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1>,
    activated_pending: bool,
    active_count: usize,
    grab_keymap: Option<(u32, OwnedFd, u32)>,
    grab_keys: Vec<(u32, u32)>,
}

impl ImeMethodClient {
    fn new() -> Self {
        Self {
            seat: None,
            im_mgr: None,
            vk_mgr: None,
            input_method: None,
            grab: None,
            vk: None,
            activated_pending: false,
            active_count: 0,
            grab_keymap: None,
            grab_keys: Vec::new(),
        }
    }
}

delegate_noop!(ImeMethodClient: ignore wl_seat::WlSeat);
delegate_noop!(ImeMethodClient: ignore zwp_input_method_manager_v2::ZwpInputMethodManagerV2);
delegate_noop!(ImeMethodClient: ignore zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1);
delegate_noop!(ImeMethodClient: ignore zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1);

impl Dispatch<wl_registry::WlRegistry, ()> for ImeMethodClient {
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
                "wl_seat" if state.seat.is_none() => {
                    state.seat = Some(registry.bind(name, version.min(7), qh, ()));
                }
                "zwp_input_method_manager_v2" => {
                    state.im_mgr = Some(registry.bind(name, version.min(1), qh, ()));
                }
                "zwp_virtual_keyboard_manager_v1" => {
                    state.vk_mgr = Some(registry.bind(name, version.min(1), qh, ()));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<zwp_input_method_v2::ZwpInputMethodV2, ()> for ImeMethodClient {
    fn event(
        state: &mut Self,
        _: &zwp_input_method_v2::ZwpInputMethodV2,
        event: zwp_input_method_v2::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_input_method_v2::Event::Activate => {
                state.activated_pending = true;
            }
            zwp_input_method_v2::Event::Done => {
                if state.activated_pending {
                    state.active_count += 1;
                    state.activated_pending = false;
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<zwp_input_method_keyboard_grab_v2::ZwpInputMethodKeyboardGrabV2, ()>
    for ImeMethodClient
{
    fn event(
        state: &mut Self,
        _: &zwp_input_method_keyboard_grab_v2::ZwpInputMethodKeyboardGrabV2,
        event: zwp_input_method_keyboard_grab_v2::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_input_method_keyboard_grab_v2::Event::Keymap { format, fd, size } => {
                state.grab_keymap = Some((u32::from(format), fd, size));
            }
            zwp_input_method_keyboard_grab_v2::Event::Key { key, state: ks, .. } => {
                state.grab_keys.push((key, u32::from(ks)));
            }
            _ => {}
        }
    }
}

fn pump_ime_and_app_until<F>(
    app_eq: &mut EventQueue<ImeAppClient>,
    app: &mut ImeAppClient,
    app_qh: &QueueHandle<ImeAppClient>,
    ime_eq: &mut EventQueue<ImeMethodClient>,
    ime: &mut ImeMethodClient,
    label: &str,
    mut cond: F,
) -> Result<()>
where
    F: FnMut(&ImeAppClient, &ImeMethodClient) -> bool,
{
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        app_eq.roundtrip(app)?;
        app.commit_configured_buffers(app_qh)?;
        ime_eq.roundtrip(ime)?;
        if cond(app, ime) {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(10));
    }
    bail!("timed out waiting for `{label}`")
}

#[test]
fn headless_ime_grab_virtual_keyboard_and_popup_grab_coexist() -> Result<()> {
    let compositor = HeadlessCompositor::spawn(&minimal_headless_config(0))?;

    let app_conn = compositor.connect_wayland()?;
    let mut app_eq: EventQueue<ImeAppClient> = app_conn.new_event_queue();
    let app_qh = app_eq.handle();
    let _app_reg = app_conn.display().get_registry(&app_qh, ());
    let mut app = ImeAppClient::new();
    app_eq.roundtrip(&mut app)?;
    app_eq.roundtrip(&mut app)?;

    let ti = app
        .text_input_mgr
        .as_ref()
        .context("missing zwp_text_input_manager_v3")?
        .get_text_input(app.seat.as_ref().context("missing app seat")?, &app_qh, ());
    app.text_input = Some(ti.clone());
    app_eq.roundtrip(&mut app)?;

    let ime_conn = compositor.connect_wayland()?;
    let mut ime_eq: EventQueue<ImeMethodClient> = ime_conn.new_event_queue();
    let ime_qh = ime_eq.handle();
    let _ime_reg = ime_conn.display().get_registry(&ime_qh, ());
    let mut ime = ImeMethodClient::new();
    ime_eq.roundtrip(&mut ime)?;

    let ime_seat = ime.seat.as_ref().context("missing ime seat")?.clone();
    let im = ime
        .im_mgr
        .as_ref()
        .context("missing zwp_input_method_manager_v2")?
        .get_input_method(&ime_seat, &ime_qh, ());
    ime.input_method = Some(im.clone());
    let vk = ime
        .vk_mgr
        .as_ref()
        .context("missing zwp_virtual_keyboard_manager_v1")?
        .create_virtual_keyboard(&ime_seat, &ime_qh, ());
    ime.vk = Some(vk.clone());
    ime_eq.roundtrip(&mut ime)?;

    // Map window W1 and wait until both wl_keyboard and zwp_text_input_v3 enter it.
    let w1_idx = app.spawn_toplevel(&app_qh, "IME App W1")?;
    let w1_id = app.surfaces[w1_idx].wl_surface.id();
    pump_ime_and_app_until(
        &mut app_eq,
        &mut app,
        &app_qh,
        &mut ime_eq,
        &mut ime,
        "W1 keyboard and text_input enter",
        |a, _| a.keyboard_enters.iter().any(|(id, _)| *id == w1_id) && a.ti_enters.contains(&w1_id),
    )?;

    let enter_serial = app
        .keyboard_enters
        .iter()
        .rev()
        .find(|(id, _)| *id == w1_id)
        .map(|(_, s)| *s)
        .context("missing W1 keyboard enter serial")?;

    // Enable text-input-v3 so compositor activates the input method, then grab keyboard.
    ti.enable();
    ti.commit();
    pump_ime_and_app_until(
        &mut app_eq,
        &mut app,
        &app_qh,
        &mut ime_eq,
        &mut ime,
        "input method activation",
        |_, i| i.active_count >= 1,
    )?;

    ime.grab = Some(im.grab_keyboard(&ime_qh, ()));
    pump_ime_and_app_until(
        &mut app_eq,
        &mut app,
        &app_qh,
        &mut ime_eq,
        &mut ime,
        "IME grab keymap",
        |_, i| i.grab_keymap.is_some(),
    )?;

    let (km_format, km_fd, km_size) = ime.grab_keymap.take().context("missing IME grab keymap")?;
    vk.keymap(km_format, km_fd.as_fd(), km_size);
    vk.key(10, 30, 1);
    vk.key(20, 30, 0);

    pump_ime_and_app_until(
        &mut app_eq,
        &mut app,
        &app_qh,
        &mut ime_eq,
        &mut ime,
        "virtual keyboard bypasses IME grab cleanly",
        |a, _| a.received_keys.len() >= 2,
    )?;
    assert_eq!(app.received_keys, vec![(30, 1), (30, 0)]);
    assert!(
        ime.grab_keys.is_empty(),
        "grabbing IME virtual keyboard must bypass IME keyboard grab, got {:?}",
        ime.grab_keys
    );

    // Open a grabbed xdg_popup on W1 while the IME keyboard grab is active.
    let popup_idx = app.spawn_grabbed_popup(&app_qh, w1_idx, enter_serial)?;
    pump_ime_and_app_until(
        &mut app_eq,
        &mut app,
        &app_qh,
        &mut ime_eq,
        &mut ime,
        "popup configured while IME grab active",
        |a, _| a.surfaces[popup_idx].buffer_storage.is_some(),
    )?;
    assert_eq!(
        app.popup_done_count, 0,
        "grabbed popup must stay open while IME grab is active"
    );

    // Virtual key input from IME continues reaching focused client with IME grab un-clobbered.
    vk.key(30, 31, 1);
    vk.key(40, 31, 0);
    pump_ime_and_app_until(
        &mut app_eq,
        &mut app,
        &app_qh,
        &mut ime_eq,
        &mut ime,
        "virtual key roundtrip during active popup grab",
        |a, _| a.received_keys.len() >= 4,
    )?;
    assert_eq!(app.received_keys, vec![(30, 1), (30, 0), (31, 1), (31, 0)]);
    assert!(ime.grab_keys.is_empty());

    // Opening a second toplevel shifts focus from W1 and must dismiss the grabbed popup.
    let w2_idx = app.spawn_toplevel(&app_qh, "IME App W2")?;
    let w2_id = app.surfaces[w2_idx].wl_surface.id();
    pump_ime_and_app_until(
        &mut app_eq,
        &mut app,
        &app_qh,
        &mut ime_eq,
        &mut ime,
        "focus switch dismisses grabbed popup",
        |a, _| a.popup_done_count >= 1 && a.keyboard_enters.iter().any(|(id, _)| *id == w2_id),
    )?;

    if let Some(popup) = app.popup.take() {
        popup.destroy();
    }
    if let Some(grab) = ime.grab.take() {
        grab.release();
    }
    if let Some(im_obj) = ime.input_method.take() {
        im_obj.destroy();
    }
    if let Some(vk_obj) = ime.vk.take() {
        vk_obj.destroy();
    }
    drop(ime_eq);
    drop(ime_conn);
    drop(app_eq);
    drop(app_conn);

    let status = compositor.quit_and_wait()?;
    assert!(status.success(), "expected clean exit 0, got {status}");
    Ok(())
}

#[test]
fn headless_exclusive_layer_receives_frame_callbacks_without_spurious_pointer_motion() -> Result<()>
{
    let compositor = HeadlessCompositor::spawn(&minimal_headless_config(0))?;
    let mut ipc = compositor.connect_ipc()?;
    let conn = compositor.connect_wayland()?;
    let mut event_queue: EventQueue<LayerShellClientState> = conn.new_event_queue();
    let qh = event_queue.handle();

    let mut state = LayerShellClientState::new();
    let _registry = conn.display().get_registry(&qh, ());
    event_queue.roundtrip(&mut state)?;
    for _ in 0..10 {
        event_queue.roundtrip(&mut state)?;
        if state.keyboard.is_some() && state.pointer.is_some() {
            break;
        }
    }
    event_queue.roundtrip(&mut state)?;

    let wl_comp = state
        .compositor
        .as_ref()
        .context("wl_compositor global missing")?
        .clone();
    let shm = state.shm.as_ref().context("wl_shm global missing")?.clone();
    let output = state
        .output
        .as_ref()
        .context("wl_output global missing")?
        .clone();
    let layer_shell = state
        .layer_shell
        .as_ref()
        .context("zwlr_layer_shell_v1 global missing")?
        .clone();
    anyhow::ensure!(
        state.pointer.is_some(),
        "wl_seat did not advertise Pointer capability"
    );

    let surface = wl_comp.create_surface(&qh, ());
    let layer_surface = layer_shell.get_layer_surface(
        &surface,
        Some(&output),
        zwlr_layer_shell_v1::Layer::Overlay,
        "dim".to_owned(),
        &qh,
        (),
    );
    layer_surface.set_size(0, 0);
    layer_surface.set_anchor(
        zwlr_layer_surface_v1::Anchor::Top
            | zwlr_layer_surface_v1::Anchor::Bottom
            | zwlr_layer_surface_v1::Anchor::Left
            | zwlr_layer_surface_v1::Anchor::Right,
    );
    layer_surface
        .set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive);
    layer_surface.set_exclusive_zone(-1);
    surface.commit();

    for _ in 0..20 {
        event_queue.roundtrip(&mut state)?;
        if !state.layer_configures.is_empty() {
            break;
        }
    }
    let (ack_serial, _, _) = *state
        .layer_configures
        .last()
        .context("missing layer_surface configure")?;
    layer_surface.ack_configure(ack_serial);

    let (shm_file, pool, buffer) = create_1x1_argb_buffer(&shm, &qh);
    let _cb1 = surface.frame(&qh, ());
    surface.attach(Some(&buffer), 0, 0);
    surface.damage(0, 0, 1, 1);
    surface.commit();

    let layer_surf_id = surface.id();
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        event_queue.roundtrip(&mut state)?;
        if state.frame_callbacks_done >= 1
            && state
                .pointer_enters
                .iter()
                .any(|(id, _, _)| *id == layer_surf_id)
        {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    anyhow::ensure!(
        state.frame_callbacks_done >= 1,
        "expected headless frame callback #1 to fire"
    );
    anyhow::ensure!(
        state
            .pointer_enters
            .iter()
            .any(|(id, _, _)| *id == layer_surf_id),
        "expected wl_pointer.enter on exclusive layer surface"
    );
    assert!(
        state.pointer_motions.is_empty(),
        "unexpected wl_pointer.motion after initial map: {:?}",
        state.pointer_motions
    );

    // Subsequent frame-driven commits must advance callbacks at ~60Hz with zero spurious motion.
    for frame_num in 2..=4 {
        let _cb = surface.frame(&qh, ());
        surface.attach(Some(&buffer), 0, 0);
        surface.damage(0, 0, 1, 1);
        surface.commit();
        let frame_deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < frame_deadline {
            event_queue.roundtrip(&mut state)?;
            if state.frame_callbacks_done >= frame_num {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        anyhow::ensure!(
            state.frame_callbacks_done >= frame_num,
            "timed out waiting for headless frame callback #{frame_num}"
        );
    }

    // Even an explicit `ReloadConfig` (`sync_wm_to_wayland`) must not emit spurious motion.
    assert_eq!(ipc.send(&Request::ReloadConfig)?, Response::Ok);
    for _ in 0..5 {
        event_queue.roundtrip(&mut state)?;
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        state.pointer_motions.is_empty(),
        "spurious wl_pointer.motion emitted while hover was unchanged: {:?}",
        state.pointer_motions
    );

    layer_surface.destroy();
    surface.destroy();
    buffer.destroy();
    pool.destroy();
    drop(shm_file);
    event_queue.roundtrip(&mut state)?;
    drop(event_queue);
    drop(conn);
    drop(ipc);

    let status = compositor.quit_and_wait()?;
    assert!(status.success(), "expected clean exit 0, got {status}");
    Ok(())
}

#[test]
fn headless_home_manager_symlink_swap_triggers_atomic_auto_reload() -> Result<()> {
    let runtime_dir = tempfile::Builder::new()
        .prefix("kanso-e2e-hm-")
        .tempdir()
        .context("create isolated XDG_RUNTIME_DIR")?;
    let store_dir = runtime_dir.path().join("store");
    let hm_dir = runtime_dir.path().join("hm");
    fs::create_dir_all(&store_dir)?;
    fs::create_dir_all(&hm_dir)?;

    let v1 = store_dir.join("v1.toml");
    let v2 = store_dir.join("v2.toml");
    let v3_invalid = store_dir.join("v3_invalid.toml");
    fs::write(&v1, minimal_headless_config(0))?;
    fs::write(
        &v2,
        minimal_headless_config(14).replace("workspaces = 4", "workspaces = 6"),
    )?;
    fs::write(&v3_invalid, "[general]\nunknown_hm_field = 123\n")?;

    let hm_config = hm_dir.join("config.toml");
    std::os::unix::fs::symlink(&v1, &hm_config)?;

    let compositor =
        HeadlessCompositor::spawn_in_runtime_with_config_path(runtime_dir, hm_config.clone(), &[])?;
    let sub_client = compositor.connect_ipc()?;
    let mut events = sub_client.subscribe()?;
    let mut client = compositor.connect_ipc()?;

    // Home Manager style atomic `mv -Tf` symlink swap (`symlink` + `rename`) must auto-reload.
    let next_link = hm_dir.join("config.toml.next");
    std::os::unix::fs::symlink(&v2, &next_link)?;
    fs::rename(&next_link, &hm_config)?;

    wait_for_event(
        &mut events,
        Duration::from_secs(5),
        "auto ConfigReloaded(ok=true) on symlink swap",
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

    match client.send(&Request::GetWorkspaces)? {
        Response::Workspaces { workspaces } => assert_eq!(workspaces.len(), 6),
        other => bail!("expected Response::Workspaces, got {other:?}"),
    }

    // Atomic symlink swap to an invalid config emits ConfigReloaded(ok=false) and preserves v2.
    std::os::unix::fs::symlink(&v3_invalid, &next_link)?;
    fs::rename(&next_link, &hm_config)?;

    wait_for_event(
        &mut events,
        Duration::from_secs(5),
        "auto ConfigReloaded(ok=false) on invalid symlink swap",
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

    match client.send(&Request::GetWorkspaces)? {
        Response::Workspaces { workspaces } => assert_eq!(workspaces.len(), 6),
        other => bail!("expected Response::Workspaces, got {other:?}"),
    }

    drop(events);
    drop(client);
    let status = compositor.quit_and_wait()?;
    assert!(status.success(), "expected clean exit 0, got {status}");
    Ok(())
}

#[test]
fn headless_set_dpms_under_caffeine_stays_consistent_and_emits_single_output_changed() -> Result<()>
{
    let compositor = HeadlessCompositor::spawn(&minimal_headless_config(0))?;
    let sub_client = compositor.connect_ipc()?;
    let mut events = sub_client.subscribe()?;
    let mut client = compositor.connect_ipc()?;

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

    // Turn DPMS off while caffeine=true; use CaffeineChanged(false) as a strict FIFO sentinel.
    assert_eq!(
        client.send(&Request::SetDpms { enabled: false })?,
        Response::Ok
    );
    match client.send(&Request::GetStatus)? {
        Response::Status {
            dpms_on, caffeine, ..
        } => {
            assert!(!dpms_on, "status.dpms_on must become false under caffeine");
            assert!(caffeine);
        }
        other => bail!("expected Response::Status, got {other:?}"),
    }
    match client.send(&Request::GetOutputs)? {
        Response::Outputs { outputs } => {
            assert!(!outputs.is_empty());
            assert!(outputs.iter().all(|o| !o.dpms_on));
        }
        other => bail!("expected Response::Outputs, got {other:?}"),
    }
    // Idempotent second SetDpms(false) should emit zero extra OutputChanged events.
    assert_eq!(
        client.send(&Request::SetDpms { enabled: false })?,
        Response::Ok
    );
    assert_eq!(
        client.send(&Request::SetCaffeine {
            enabled: Some(false),
        })?,
        Response::Ok
    );

    let mut off_output_events = Vec::new();
    wait_for_event(
        &mut events,
        Duration::from_secs(5),
        "CaffeineChanged(false) sentinel after SetDpms(false)",
        |ev| {
            if let Event::OutputChanged { outputs } = ev {
                off_output_events.push(outputs.clone());
            }
            matches!(ev, Event::CaffeineChanged { enabled: false })
        },
    )?;
    assert_eq!(
        off_output_events.len(),
        1,
        "expected exactly one OutputChanged event for SetDpms(false), got {}",
        off_output_events.len()
    );
    assert!(off_output_events[0].iter().all(|o| !o.dpms_on));

    // Re-enable caffeine and turn DPMS back on.
    assert_eq!(
        client.send(&Request::SetCaffeine {
            enabled: Some(true),
        })?,
        Response::Ok
    );
    wait_for_event(
        &mut events,
        Duration::from_secs(5),
        "CaffeineChanged(true) before SetDpms(true)",
        |ev| matches!(ev, Event::CaffeineChanged { enabled: true }),
    )?;

    assert_eq!(
        client.send(&Request::SetDpms { enabled: true })?,
        Response::Ok
    );
    match client.send(&Request::GetStatus)? {
        Response::Status {
            dpms_on, caffeine, ..
        } => {
            assert!(dpms_on, "status.dpms_on must become true under caffeine");
            assert!(caffeine);
        }
        other => bail!("expected Response::Status, got {other:?}"),
    }
    match client.send(&Request::GetOutputs)? {
        Response::Outputs { outputs } => {
            assert!(!outputs.is_empty());
            assert!(outputs.iter().all(|o| o.dpms_on));
        }
        other => bail!("expected Response::Outputs, got {other:?}"),
    }
    assert_eq!(
        client.send(&Request::SetCaffeine {
            enabled: Some(false),
        })?,
        Response::Ok
    );

    let mut on_output_events = Vec::new();
    wait_for_event(
        &mut events,
        Duration::from_secs(5),
        "CaffeineChanged(false) sentinel after SetDpms(true)",
        |ev| {
            if let Event::OutputChanged { outputs } = ev {
                on_output_events.push(outputs.clone());
            }
            matches!(ev, Event::CaffeineChanged { enabled: false })
        },
    )?;
    assert_eq!(
        on_output_events.len(),
        1,
        "expected exactly one OutputChanged event for SetDpms(true), got {}",
        on_output_events.len()
    );
    assert!(on_output_events[0].iter().all(|o| o.dpms_on));

    drop(events);
    drop(client);
    let status = compositor.quit_and_wait()?;
    assert!(status.success(), "expected clean exit 0, got {status}");
    Ok(())
}

#[test]
fn headless_reload_config_resizes_workspaces_migrates_windows_and_clamps_active() -> Result<()> {
    let compositor = HeadlessCompositor::spawn(&minimal_headless_config(0))?;
    let sub_client = compositor.connect_ipc()?;
    let mut events = sub_client.subscribe()?;
    let mut ipc = compositor.connect_ipc()?;

    let conn = compositor.connect_wayland()?;
    let mut event_queue: EventQueue<XdgClientState> = conn.new_event_queue();
    let qh = event_queue.handle();
    let mut client = XdgClientState::new();
    let _registry = conn.display().get_registry(&qh, ());
    event_queue.roundtrip(&mut client)?;
    event_queue.roundtrip(&mut client)?;

    let _w1_idx = client.spawn_window(&mut event_queue, "app.one", "W1")?;
    let _w4_idx = client.spawn_window(&mut event_queue, "app.four", "W4")?;
    let windows = wait_for_mapped_windows(&mut ipc, &mut event_queue, &mut client, 2)?;
    let w1_id = find_window_id_by_title(&windows, "W1")?;
    let w4_id = find_window_id_by_title(&windows, "W4")?;

    focus_window_and_wait(&mut ipc, &mut events, &mut event_queue, &mut client, w4_id)?;
    assert_eq!(
        ipc.send(&Request::SendToWorkspace {
            workspace: 4,
            follow: true,
        })?,
        Response::Ok
    );
    wait_for_event(
        &mut events,
        Duration::from_secs(5),
        "WorkspaceChanged(4)",
        |ev| matches!(ev, Event::WorkspaceChanged { workspace: 4, .. }),
    )?;

    // Grow workspaces 4 -> 6 via reload-config.
    fs::write(
        &compositor.config_path,
        minimal_headless_config(0).replace("workspaces = 4", "workspaces = 6"),
    )?;
    assert_eq!(ipc.send(&Request::ReloadConfig)?, Response::Ok);
    wait_for_event(
        &mut events,
        Duration::from_secs(5),
        "ConfigReloaded(ok=true) grow 4->6",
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

    match ipc.send(&Request::GetWorkspaces)? {
        Response::Workspaces { workspaces } => assert_eq!(workspaces.len(), 6),
        other => bail!("expected Response::Workspaces, got {other:?}"),
    }
    assert_eq!(
        ipc.send(&Request::SendToWorkspace {
            workspace: 6,
            follow: true,
        })?,
        Response::Ok
    );
    wait_for_event(
        &mut events,
        Duration::from_secs(5),
        "WorkspaceChanged(6)",
        |ev| matches!(ev, Event::WorkspaceChanged { workspace: 6, .. }),
    )?;

    // Shrink workspaces 6 -> 2: migrates W4 onto workspace 2 and clamps active workspace 6 -> 2.
    fs::write(
        &compositor.config_path,
        minimal_headless_config(0).replace("workspaces = 4", "workspaces = 2"),
    )?;
    assert_eq!(ipc.send(&Request::ReloadConfig)?, Response::Ok);
    wait_for_event(
        &mut events,
        Duration::from_secs(5),
        "WorkspaceChanged(6 -> 2)",
        |ev| {
            matches!(
                ev,
                Event::WorkspaceChanged {
                    workspace: 2,
                    previous: Some(6),
                    ..
                }
            )
        },
    )?;
    wait_for_event(
        &mut events,
        Duration::from_secs(5),
        "ConfigReloaded(ok=true) shrink 6->2",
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

    match ipc.send(&Request::GetWorkspaces)? {
        Response::Workspaces { workspaces } => {
            assert_eq!(workspaces.len(), 2);
            assert!(workspaces[1].focused);
        }
        other => bail!("expected Response::Workspaces, got {other:?}"),
    }
    match ipc.send(&Request::GetWindows)? {
        Response::Windows { windows } => {
            let w1 = windows
                .iter()
                .find(|w| w.id == w1_id)
                .context("missing W1")?;
            let w4 = windows
                .iter()
                .find(|w| w.id == w4_id)
                .context("missing W4")?;
            assert_eq!(w1.workspace, 1);
            assert_eq!(w4.workspace, 2);
        }
        other => bail!("expected Response::Windows, got {other:?}"),
    }

    // Invalid reload (rule referencing workspace 5 when workspaces = 2) rejects atomically.
    let invalid_cfg = format!(
        "{}\n[[window_rule]]\napp_id = \"^app\\\\.four$\"\nworkspace = 5\n",
        minimal_headless_config(0).replace("workspaces = 4", "workspaces = 2")
    );
    fs::write(&compositor.config_path, invalid_cfg)?;
    match ipc.send(&Request::ReloadConfig)? {
        Response::Error { .. } => {}
        other => bail!("expected Response::Error for out-of-range rule workspace, got {other:?}"),
    }
    match ipc.send(&Request::GetWorkspaces)? {
        Response::Workspaces { workspaces } => assert_eq!(workspaces.len(), 2),
        other => bail!("expected Response::Workspaces, got {other:?}"),
    }

    drop(event_queue);
    drop(conn);
    drop(events);
    drop(ipc);

    let status = compositor.quit_and_wait()?;
    assert!(status.success(), "expected clean exit 0, got {status}");
    Ok(())
}

fn create_argb_buffer<D>(
    shm: &wl_shm::WlShm,
    qh: &QueueHandle<D>,
    width: i32,
    height: i32,
) -> (File, wl_shm_pool::WlShmPool, wl_buffer::WlBuffer)
where
    D: Dispatch<wl_shm_pool::WlShmPool, ()> + Dispatch<wl_buffer::WlBuffer, ()> + 'static,
{
    let stride = width * 4;
    let byte_len = usize::try_from(stride * height).expect("valid SHM buffer byte size");
    let mut file = tempfile::tempfile().expect("create shm tempfile");
    file.set_len(byte_len as u64)
        .expect("size shm tempfile for buffer");
    file.flush().expect("flush shm tempfile");
    let pool = shm.create_pool(file.as_fd(), stride * height, qh, ());
    let buffer = pool.create_buffer(0, width, height, stride, wl_shm::Format::Argb8888, qh, ());
    (file, pool, buffer)
}

struct VirtualPointerClientState {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    wm_base: Option<xdg_wm_base::XdgWmBase>,
    output: Option<wl_output::WlOutput>,
    seat: Option<wl_seat::WlSeat>,
    pointer: Option<wl_pointer::WlPointer>,
    vptr_mgr: Option<zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1>,
    configured_size: Option<(i32, i32)>,
    surface_configured: bool,
    pointer_enters: Vec<(ObjectId, f64, f64)>,
    pointer_motions: Vec<(u32, f64, f64)>,
    pointer_buttons: Vec<(u32, wl_pointer::ButtonState)>,
    pointer_axes: Vec<(wl_pointer::Axis, f64)>,
    pointer_axis_sources: Vec<wl_pointer::AxisSource>,
    pointer_axis_v120: Vec<(wl_pointer::Axis, i32)>,
    pointer_frames: usize,
}

impl VirtualPointerClientState {
    fn new() -> Self {
        Self {
            compositor: None,
            shm: None,
            wm_base: None,
            output: None,
            seat: None,
            pointer: None,
            vptr_mgr: None,
            configured_size: None,
            surface_configured: false,
            pointer_enters: Vec::new(),
            pointer_motions: Vec::new(),
            pointer_buttons: Vec::new(),
            pointer_axes: Vec::new(),
            pointer_axis_sources: Vec::new(),
            pointer_axis_v120: Vec::new(),
            pointer_frames: 0,
        }
    }
}

delegate_noop!(VirtualPointerClientState: ignore wl_compositor::WlCompositor);
delegate_noop!(VirtualPointerClientState: ignore wl_shm::WlShm);
delegate_noop!(VirtualPointerClientState: ignore wl_shm_pool::WlShmPool);
delegate_noop!(VirtualPointerClientState: ignore wl_buffer::WlBuffer);
delegate_noop!(VirtualPointerClientState: ignore wl_surface::WlSurface);
delegate_noop!(VirtualPointerClientState: ignore wl_output::WlOutput);
delegate_noop!(VirtualPointerClientState: ignore zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1);
delegate_noop!(VirtualPointerClientState: ignore zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1);

impl Dispatch<wl_registry::WlRegistry, ()> for VirtualPointerClientState {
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
                "wl_output" if state.output.is_none() => {
                    state.output = Some(registry.bind(name, version.min(4), qh, ()));
                }
                "wl_seat" if state.seat.is_none() => {
                    state.seat = Some(registry.bind(name, version.min(8), qh, ()));
                }
                "zwlr_virtual_pointer_manager_v1" => {
                    state.vptr_mgr = Some(registry.bind(name, version.min(2), qh, ()));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for VirtualPointerClientState {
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

impl Dispatch<xdg_surface::XdgSurface, ()> for VirtualPointerClientState {
    fn event(
        state: &mut Self,
        xdg_surface: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            xdg_surface.ack_configure(serial);
            state.surface_configured = true;
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for VirtualPointerClientState {
    fn event(
        state: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        event: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_toplevel::Event::Configure { width, height, .. } = event {
            if width > 0 && height > 0 {
                state.configured_size = Some((width, height));
            }
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for VirtualPointerClientState {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities { capabilities } = event {
            if let WEnum::Value(caps) = capabilities {
                if caps.contains(wl_seat::Capability::Pointer) && state.pointer.is_none() {
                    state.pointer = Some(seat.get_pointer(qh, ()));
                }
            }
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for VirtualPointerClientState {
    fn event(
        state: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter {
                surface,
                surface_x,
                surface_y,
                ..
            } => {
                state
                    .pointer_enters
                    .push((surface.id(), surface_x, surface_y));
            }
            wl_pointer::Event::Motion {
                time,
                surface_x,
                surface_y,
            } => {
                state.pointer_motions.push((time, surface_x, surface_y));
            }
            wl_pointer::Event::Button {
                button, state: st, ..
            } => {
                if let WEnum::Value(btn_state) = st {
                    state.pointer_buttons.push((button, btn_state));
                }
            }
            wl_pointer::Event::Axis { axis, value, .. } => {
                if let WEnum::Value(ax) = axis {
                    state.pointer_axes.push((ax, value));
                }
            }
            wl_pointer::Event::AxisSource { axis_source } => {
                if let WEnum::Value(src) = axis_source {
                    state.pointer_axis_sources.push(src);
                }
            }
            wl_pointer::Event::AxisValue120 { axis, value120 } => {
                if let WEnum::Value(ax) = axis {
                    state.pointer_axis_v120.push((ax, value120));
                }
            }
            wl_pointer::Event::Frame => {
                state.pointer_frames += 1;
            }
            _ => {}
        }
    }
}

fn pump_vp_until<F>(
    event_queue: &mut EventQueue<VirtualPointerClientState>,
    state: &mut VirtualPointerClientState,
    description: &str,
    mut pred: F,
) -> Result<()>
where
    F: FnMut(&VirtualPointerClientState) -> bool,
{
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        event_queue.roundtrip(state)?;
        if pred(state) {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(5));
    }
    bail!(
        "timed out waiting for {description}; enters={:?}, motions={:?}, buttons={:?}, axes={:?}, sources={:?}, v120={:?}",
        state.pointer_enters,
        state.pointer_motions,
        state.pointer_buttons,
        state.pointer_axes,
        state.pointer_axis_sources,
        state.pointer_axis_v120,
    );
}

#[test]
fn headless_virtual_pointer_moves_clicks_and_scrolls() -> Result<()> {
    let compositor = HeadlessCompositor::spawn(&minimal_headless_config(0))?;
    let mut ipc = IpcClient::connect(&compositor.ipc_socket)?;
    let (logical_w, logical_h) = match ipc.send(&Request::GetOutputs)? {
        Response::Outputs { outputs } => {
            let out = outputs
                .into_iter()
                .find(|o| o.enabled)
                .context("expected enabled headless output")?;
            (
                (f64::from(out.width) / out.scale).round() as i32,
                (f64::from(out.height) / out.scale).round() as i32,
            )
        }
        other => bail!("expected Response::Outputs, got {other:?}"),
    };

    let conn = compositor.connect_wayland()?;
    let mut event_queue = conn.new_event_queue::<VirtualPointerClientState>();
    let qh = event_queue.handle();
    let mut state = VirtualPointerClientState::new();
    let _registry = conn.display().get_registry(&qh, ());
    event_queue.roundtrip(&mut state)?;
    event_queue.roundtrip(&mut state)?;

    let wl_comp = state
        .compositor
        .as_ref()
        .context("missing wl_compositor")?
        .clone();
    let shm = state.shm.as_ref().context("missing wl_shm")?.clone();
    let wm_base = state
        .wm_base
        .as_ref()
        .context("missing xdg_wm_base")?
        .clone();
    let output = state.output.as_ref().context("missing wl_output")?.clone();
    let seat = state.seat.as_ref().context("missing wl_seat")?.clone();
    let vptr_mgr = state
        .vptr_mgr
        .as_ref()
        .context("missing zwlr_virtual_pointer_manager_v1")?
        .clone();
    anyhow::ensure!(
        state.pointer.is_some(),
        "wl_seat did not advertise Pointer capability"
    );

    let surface = wl_comp.create_surface(&qh, ());
    let xdg_surface = wm_base.get_xdg_surface(&surface, &qh, ());
    let toplevel = xdg_surface.get_toplevel(&qh, ());
    toplevel.set_app_id("org.kanso.virtual-pointer-e2e".to_string());
    toplevel.set_title("virtual-pointer-e2e".to_string());
    toplevel.set_fullscreen(Some(&output));
    surface.commit();

    pump_vp_until(&mut event_queue, &mut state, "xdg_surface configure", |s| {
        s.surface_configured
    })?;
    let (buf_w, buf_h) = state.configured_size.unwrap_or((logical_w, logical_h));
    let (shm_file, pool, buffer) = create_argb_buffer(&shm, &qh, buf_w, buf_h);
    surface.attach(Some(&buffer), 0, 0);
    surface.damage(0, 0, buf_w, buf_h);
    surface.commit();
    event_queue.roundtrip(&mut state)?;

    let surf_id = surface.id();
    let vptr = vptr_mgr.create_virtual_pointer(Some(&seat), &qh, ());
    let abs_x = f64::from(logical_w) * 0.5;
    let abs_y = f64::from(logical_h) * 0.25;
    vptr.motion_absolute(10, 500, 250, 1000, 1000);
    vptr.frame();
    let _ = conn.flush();

    pump_vp_until(
        &mut event_queue,
        &mut state,
        "absolute virtual pointer move",
        |s| {
            s.pointer_enters.iter().any(|(id, x, y)| {
                *id == surf_id && (*x - abs_x).abs() <= 2.0 && (*y - abs_y).abs() <= 2.0
            }) || s
                .pointer_motions
                .iter()
                .any(|(_, x, y)| (*x - abs_x).abs() <= 2.0 && (*y - abs_y).abs() <= 2.0)
        },
    )?;

    // Relative motion from current position.
    let rel_x = abs_x + 40.0;
    let rel_y = abs_y - 20.0;
    vptr.motion(20, 40.0, -20.0);
    vptr.frame();
    let _ = conn.flush();
    pump_vp_until(
        &mut event_queue,
        &mut state,
        "relative virtual pointer motion",
        |s| {
            s.pointer_motions
                .iter()
                .any(|(_, x, y)| (*x - rel_x).abs() <= 2.0 && (*y - rel_y).abs() <= 2.0)
        },
    )?;

    // Left click press + release.
    const BTN_LEFT: u32 = 0x110;
    const BTN_RIGHT: u32 = 0x111;
    vptr.button(30, BTN_LEFT, wl_pointer::ButtonState::Pressed);
    vptr.button(31, BTN_LEFT, wl_pointer::ButtonState::Released);
    vptr.frame();
    let _ = conn.flush();
    pump_vp_until(
        &mut event_queue,
        &mut state,
        "left click press and release",
        |s| {
            s.pointer_buttons
                .contains(&(BTN_LEFT, wl_pointer::ButtonState::Pressed))
                && s.pointer_buttons
                    .contains(&(BTN_LEFT, wl_pointer::ButtonState::Released))
        },
    )?;

    // Continuous smooth scroll.
    vptr.axis_source(wl_pointer::AxisSource::Continuous);
    vptr.axis(40, wl_pointer::Axis::VerticalScroll, 15.0);
    vptr.frame();
    let _ = conn.flush();
    pump_vp_until(
        &mut event_queue,
        &mut state,
        "continuous vertical scroll",
        |s| {
            s.pointer_axis_sources
                .contains(&wl_pointer::AxisSource::Continuous)
                && s.pointer_axes.iter().any(|(ax, v)| {
                    *ax == wl_pointer::Axis::VerticalScroll && (*v - 15.0).abs() <= 0.1
                })
        },
    )?;

    // Discrete wheel scroll.
    vptr.axis_source(wl_pointer::AxisSource::Wheel);
    vptr.axis_discrete(50, wl_pointer::Axis::VerticalScroll, 15.0, 1);
    vptr.frame();
    let _ = conn.flush();
    pump_vp_until(&mut event_queue, &mut state, "discrete wheel scroll", |s| {
        s.pointer_axis_sources
            .contains(&wl_pointer::AxisSource::Wheel)
            && s.pointer_axis_v120
                .contains(&(wl_pointer::Axis::VerticalScroll, 120))
    })?;

    vptr.destroy();

    // Output-bound virtual pointer + automatic button release on destroy.
    let vptr_out = vptr_mgr.create_virtual_pointer_with_output(Some(&seat), Some(&output), &qh, ());
    let out_x = f64::from(logical_w) * 0.25;
    let out_y = f64::from(logical_h) * 0.5;
    vptr_out.motion_absolute(60, 250, 500, 1000, 1000);
    vptr_out.frame();
    let _ = conn.flush();
    pump_vp_until(
        &mut event_queue,
        &mut state,
        "output-bound absolute virtual pointer motion",
        |s| {
            s.pointer_motions
                .iter()
                .any(|(_, x, y)| (*x - out_x).abs() <= 2.0 && (*y - out_y).abs() <= 2.0)
        },
    )?;

    vptr_out.button(70, BTN_RIGHT, wl_pointer::ButtonState::Pressed);
    vptr_out.frame();
    let _ = conn.flush();
    pump_vp_until(&mut event_queue, &mut state, "right button pressed", |s| {
        s.pointer_buttons
            .contains(&(BTN_RIGHT, wl_pointer::ButtonState::Pressed))
    })?;

    vptr_out.destroy();
    let _ = conn.flush();
    pump_vp_until(
        &mut event_queue,
        &mut state,
        "automatic right button release on destroy",
        |s| {
            s.pointer_buttons
                .contains(&(BTN_RIGHT, wl_pointer::ButtonState::Released))
        },
    )?;
    assert!(
        state.pointer_frames >= 1,
        "expected wl_pointer.frame notifications"
    );

    toplevel.destroy();
    xdg_surface.destroy();
    surface.destroy();
    buffer.destroy();
    pool.destroy();
    drop(shm_file);
    event_queue.roundtrip(&mut state)?;
    drop(event_queue);
    drop(conn);
    drop(ipc);

    let status = compositor.quit_and_wait()?;
    assert!(status.success(), "expected clean exit 0, got {status}");
    Ok(())
}
