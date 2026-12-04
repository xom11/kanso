use std::env;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, ErrorKind, Write as _};
use std::os::fd::{AsRawFd, BorrowedFd, RawFd};
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use kanso_config::XwaylandConfig;
use nix::errno::Errno;
use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;
use smithay::reexports::calloop::generic::Generic;
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::reexports::calloop::{Interest, LoopHandle, Mode, PostAction, RegistrationToken};
use smithay::reexports::rustix::io::{fcntl_getfd, fcntl_setfd, FdFlags};
use smithay::reexports::wayland_server::DisplayHandle;
use tracing::{debug, info, warn};

use super::backend::BackendOps;
use super::state::{ClientState, KansoState};

const MAX_DISPLAY_NUM: u32 = 32;
const RESPAWN_WINDOW: Duration = Duration::from_secs(60);
const MAX_RESPAWNS_IN_WINDOW: usize = 5;

#[derive(Debug)]
struct ReservedX11Display {
    display: String,
    lock_path: PathBuf,
    fs_socket_path: PathBuf,
    listeners: Vec<Arc<UnixListener>>,
}

impl ReservedX11Display {
    fn cleanup_files(&mut self) {
        // Drop listeners first so sockets release before unlinking paths.
        self.listeners.clear();
        let _ = fs::remove_file(&self.fs_socket_path);
        let _ = fs::remove_file(&self.lock_path);
    }
}

impl Drop for ReservedX11Display {
    fn drop(&mut self) {
        self.cleanup_files();
    }
}

/// Supervises a socket-activated rootless `xwayland-satellite` bridge for non-headless sessions.
///
/// Pre-binds the X11 display lockfile and Unix listeners immediately at startup so `DISPLAY`
/// is exported cleanly while spawning `xwayland-satellite -listenfd` lazily only when an X11
/// client actually connects.
#[derive(Debug)]
pub struct XwaylandSupervisor {
    reserved: Option<ReservedX11Display>,
    listener_tokens: Vec<RegistrationToken>,
    backoff_timer: Option<RegistrationToken>,
    child: Option<Child>,
    recent_respawns: Vec<Instant>,
}

impl XwaylandSupervisor {
    /// Reserve an X11 display (`DISPLAY=:N`) and watch its pre-bound X11 sockets in `calloop`
    /// without eagerly spawning `xwayland-satellite`.
    pub fn start<B: BackendOps + 'static>(
        cfg: &XwaylandConfig,
        loop_handle: &LoopHandle<'static, KansoState<B>>,
    ) -> Option<Self> {
        if !cfg.enabled || !cfg.satellite {
            return None;
        }
        if !binary_available(&cfg.binary) {
            warn!(
                binary = %cfg.binary,
                "xwayland-satellite binary not found in PATH; X11 bridge disabled"
            );
            return None;
        }

        let reserved = reserve_x11_display_in(
            Path::new("/tmp"),
            Path::new("/tmp/.X11-unix"),
            0..=MAX_DISPLAY_NUM,
            true,
        )?;
        let display_name = reserved.display.clone();
        let mut listener_tokens = Vec::with_capacity(reserved.listeners.len());

        for (idx, listener) in reserved.listeners.iter().enumerate() {
            let source = Generic::new(Arc::clone(listener), Interest::READ, Mode::Level);
            match loop_handle.insert_source(source, move |_, _, state| {
                Ok(state.on_xwayland_socket_ready(idx))
            }) {
                Ok(tok) => listener_tokens.push(tok),
                Err(err) => {
                    warn!(
                        display = %display_name,
                        error = %err,
                        "failed registering X11 activation listener"
                    );
                    for tok in listener_tokens {
                        loop_handle.remove(tok);
                    }
                    return None;
                }
            }
        }

        info!(
            display = %display_name,
            binary = %cfg.binary,
            listeners = reserved.listeners.len(),
            "armed lazy socket-activated xwayland-satellite"
        );

        Some(Self {
            reserved: Some(reserved),
            listener_tokens,
            backoff_timer: None,
            child: None,
            recent_respawns: Vec::new(),
        })
    }

    /// Returns the reserved X11 `DISPLAY` string (e.g. `":0"`), if configured.
    pub fn display_name(&self) -> Option<&str> {
        self.reserved.as_ref().map(|r| r.display.as_str())
    }

    /// Returns the OS process ID of the supervised `xwayland-satellite` child, if currently running.
    pub fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
    }

    /// Invoked when a client connects to one of the pre-bound X11 listeners.
    pub(crate) fn on_socket_ready<B: BackendOps + 'static>(
        &mut self,
        active_idx: usize,
        cfg: &XwaylandConfig,
        display_handle: &mut DisplayHandle,
        loop_handle: &LoopHandle<'static, KansoState<B>>,
    ) -> PostAction {
        for (idx, tok) in self.listener_tokens.iter().enumerate() {
            if idx != active_idx {
                let _ = loop_handle.disable(tok);
            }
        }

        if !cfg.enabled || !cfg.satellite {
            return PostAction::Disable;
        }

        if !self.is_child_running() && !self.spawn_with_rate_limit(cfg, display_handle) {
            let delay = self
                .rate_limit_remaining()
                .unwrap_or_else(|| Duration::from_secs(1));
            self.schedule_rearm_backoff(loop_handle, delay);
        }

        // Keep listener sources disabled while xwayland-satellite owns accepting X11 connections
        // or while spawn backoff is active (`active_idx` is disabled by returning PostAction::Disable).
        PostAction::Disable
    }

    /// Reap an exited `xwayland-satellite` child on `SIGCHLD` and re-arm X11 socket activation.
    pub fn reap_and_rearm<B: BackendOps + 'static>(
        &mut self,
        loop_handle: &LoopHandle<'static, KansoState<B>>,
    ) {
        let Some(ref mut child) = self.child else {
            return;
        };
        match child.try_wait() {
            Ok(None) => return,
            Ok(Some(status)) => {
                warn!(
                    ?status,
                    display = ?self.display_name(),
                    "xwayland-satellite exited; re-arming X11 socket activation"
                );
            }
            Err(err) => {
                warn!(
                    error = %err,
                    display = ?self.display_name(),
                    "failed polling xwayland-satellite exit status"
                );
            }
        }
        self.child = None;

        self.rearm_listeners(loop_handle);
    }

    fn schedule_rearm_backoff<B: BackendOps + 'static>(
        &mut self,
        loop_handle: &LoopHandle<'static, KansoState<B>>,
        delay: Duration,
    ) {
        if let Some(tok) = self.backoff_timer.take() {
            loop_handle.remove(tok);
        }
        if let Ok(tok) = loop_handle.insert_source(Timer::from_duration(delay), |_, _, state| {
            if let Some(ref mut xw) = state.xwayland {
                xw.backoff_timer = None;
                xw.rearm_listeners(&state.handle);
            }
            TimeoutAction::Drop
        }) {
            self.backoff_timer = Some(tok);
        }
    }

    fn rearm_listeners<B: BackendOps + 'static>(
        &mut self,
        loop_handle: &LoopHandle<'static, KansoState<B>>,
    ) {
        if self.child.is_some() {
            return;
        }
        if let Some(delay) = self.rate_limit_remaining() {
            self.schedule_rearm_backoff(loop_handle, delay);
            return;
        }
        if let Some(tok) = self.backoff_timer.take() {
            loop_handle.remove(tok);
        }
        for tok in &self.listener_tokens {
            let _ = loop_handle.enable(tok);
        }
    }

    fn rate_limit_remaining(&mut self) -> Option<Duration> {
        let now = Instant::now();
        self.recent_respawns
            .retain(|ts| now.duration_since(*ts) < RESPAWN_WINDOW);
        if self.recent_respawns.len() < MAX_RESPAWNS_IN_WINDOW {
            return None;
        }
        self.recent_respawns.iter().min().map(|oldest| {
            RESPAWN_WINDOW
                .saturating_sub(now.duration_since(*oldest))
                .saturating_add(Duration::from_millis(50))
        })
    }

    fn is_child_running(&mut self) -> bool {
        let Some(ref mut child) = self.child else {
            return false;
        };
        match child.try_wait() {
            Ok(None) => true,
            Ok(Some(status)) => {
                warn!(?status, display = ?self.display_name(), "xwayland-satellite exited");
                self.child = None;
                false
            }
            Err(err) => {
                warn!(
                    error = %err,
                    display = ?self.display_name(),
                    "failed polling xwayland-satellite status"
                );
                self.child = None;
                false
            }
        }
    }

    fn rate_limit_exhausted(&mut self) -> bool {
        self.rate_limit_remaining().is_some()
    }

    fn spawn_with_rate_limit(
        &mut self,
        cfg: &XwaylandConfig,
        display_handle: &mut DisplayHandle,
    ) -> bool {
        if self.rate_limit_exhausted() {
            warn!(
                limit = MAX_RESPAWNS_IN_WINDOW,
                window_secs = RESPAWN_WINDOW.as_secs(),
                "xwayland-satellite respawn rate limit reached; backing off"
            );
            return false;
        }
        self.recent_respawns.push(Instant::now());

        let Some(ref reserved) = self.reserved else {
            return false;
        };
        if reserved.listeners.is_empty() {
            return false;
        }

        let (server_stream, client_stream) = match UnixStream::pair() {
            Ok(pair) => pair,
            Err(err) => {
                warn!(error = %err, "failed creating Wayland socketpair for xwayland-satellite");
                return false;
            }
        };

        if let Err(err) =
            display_handle.insert_client(server_stream, Arc::new(ClientState::xwayland()))
        {
            warn!(error = %err, "failed inserting xwayland-satellite Wayland client");
            return false;
        }

        let wayland_fd = client_stream.as_raw_fd();
        let listen_fds: Vec<RawFd> = reserved.listeners.iter().map(|l| l.as_raw_fd()).collect();
        let passed_fds: Vec<RawFd> = std::iter::once(wayland_fd)
            .chain(listen_fds.iter().copied())
            .collect();

        let mut cmd = Command::new(&cfg.binary);
        cmd.arg(&reserved.display);
        for fd in &listen_fds {
            cmd.arg("-listenfd").arg(fd.to_string());
        }
        cmd.env("WAYLAND_SOCKET", wayland_fd.to_string())
            .env_remove("WAYLAND_DISPLAY")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());

        super::util::reset_child_signal_mask(&mut cmd);
        // Safety: `pre_exec` runs between `fork` and `exec` while `client_stream` and
        // `reserved.listeners` remain open in the parent; `fcntl_getfd`/`fcntl_setfd` are
        // async-signal-safe and clear `FD_CLOEXEC` solely on the explicitly passed FDs.
        unsafe {
            cmd.pre_exec(move || {
                for &raw_fd in &passed_fds {
                    let bfd = BorrowedFd::borrow_raw(raw_fd);
                    let flags = fcntl_getfd(bfd)
                        .map_err(|err| std::io::Error::from_raw_os_error(err.raw_os_error()))?;
                    fcntl_setfd(bfd, flags.difference(FdFlags::CLOEXEC))
                        .map_err(|err| std::io::Error::from_raw_os_error(err.raw_os_error()))?;
                }
                Ok(())
            });
        }

        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(err) => {
                warn!(
                    binary = %cfg.binary,
                    display = %reserved.display,
                    error = %err,
                    "failed to spawn xwayland-satellite on socket activation"
                );
                return false;
            }
        };

        // Close the child side of the Wayland socketpair in the parent process immediately.
        drop(client_stream);

        if let Some(stderr) = child.stderr.take() {
            let disp_tag = reserved.display.clone();
            let _ = std::thread::Builder::new()
                .name("kanso-xwayland-stderr".to_string())
                .spawn(move || {
                    let reader = BufReader::new(stderr);
                    for line in reader.lines() {
                        match line {
                            Ok(text) if !text.trim().is_empty() => {
                                let lower = text.to_ascii_lowercase();
                                if lower.contains("error")
                                    || lower.contains("fatal")
                                    || lower.contains("panic")
                                    || lower.contains("failed")
                                {
                                    warn!(display = %disp_tag, line = %text, "xwayland-satellite stderr");
                                } else {
                                    debug!(display = %disp_tag, line = %text, "xwayland-satellite stderr");
                                }
                            }
                            Ok(_) => {}
                            Err(err) => {
                                debug!(display = %disp_tag, error = %err, "xwayland-satellite stderr closed");
                                break;
                            }
                        }
                    }
                });
        }

        info!(
            pid = child.id(),
            display = %reserved.display,
            binary = %cfg.binary,
            "spawned lazy xwayland-satellite on first X11 connection"
        );
        self.child = Some(child);
        true
    }

    /// Remove X11 activation event sources from `calloop`.
    pub fn shutdown_sources<B: BackendOps + 'static>(
        &mut self,
        loop_handle: &LoopHandle<'static, KansoState<B>>,
    ) {
        if let Some(tok) = self.backoff_timer.take() {
            loop_handle.remove(tok);
        }
        for tok in self.listener_tokens.drain(..) {
            loop_handle.remove(tok);
        }
    }

    /// Gracefully terminate `xwayland-satellite` and clean up pre-bound X11 socket/lock files.
    pub fn shutdown(&mut self) {
        if let Some(mut child) = self.child.take() {
            let pid_raw = i32::try_from(child.id()).ok();
            if let Some(raw) = pid_raw {
                let _ = kill(Pid::from_raw(raw), Signal::SIGTERM);
            }

            let deadline = Instant::now() + Duration::from_millis(50);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) => {
                        let now = Instant::now();
                        if now >= deadline {
                            let _ = child.kill();
                            let _ = child.wait();
                            break;
                        }
                        let step =
                            Duration::from_millis(5).min(deadline.saturating_duration_since(now));
                        std::thread::sleep(step);
                    }
                    Err(_) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                }
            }
        }
        if let Some(mut reserved) = self.reserved.take() {
            reserved.cleanup_files();
        }
    }
}

impl Drop for XwaylandSupervisor {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn binary_available(binary: &str) -> bool {
    if binary.contains('/') {
        return Path::new(binary).is_file();
    }
    env::var_os("PATH")
        .is_some_and(|path| env::split_paths(&path).any(|dir| dir.join(binary).is_file()))
}

#[cfg(target_os = "linux")]
fn bind_abstract_x11_socket(display_num: u32) -> std::io::Result<UnixListener> {
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::net::SocketAddr;

    let name = format!("/tmp/.X11-unix/X{display_num}");
    let addr = SocketAddr::from_abstract_name(name.as_bytes())?;
    let listener = UnixListener::bind_addr(&addr)?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

#[cfg(not(target_os = "linux"))]
fn bind_abstract_x11_socket(_display_num: u32) -> std::io::Result<UnixListener> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "abstract Unix sockets require Linux",
    ))
}

fn ensure_x11_socket_dir(socket_dir: &Path) -> std::io::Result<()> {
    if socket_dir.exists() {
        return Ok(());
    }
    fs::create_dir_all(socket_dir)?;
    let _ = fs::set_permissions(socket_dir, fs::Permissions::from_mode(0o1777));
    Ok(())
}

fn try_create_x11_lockfile(lock_path: &Path) -> std::io::Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o444)
        .open(lock_path)?;
    writeln!(file, "{:10}", std::process::id())?;
    Ok(())
}

fn try_reclaim_stale_x11_display(lock_path: &Path, fs_socket_path: &Path) -> bool {
    let Ok(lock_meta) = fs::symlink_metadata(lock_path) else {
        return false;
    };
    if lock_meta.file_type().is_symlink()
        || !lock_meta.file_type().is_file()
        || lock_meta.len() > 128
    {
        return false;
    }
    let Ok(body) = fs::read_to_string(lock_path) else {
        return false;
    };
    let Ok(pid) = body.trim().parse::<i32>() else {
        return false;
    };
    if pid <= 0 {
        return false;
    }

    match kill(Pid::from_raw(pid), None) {
        Err(Errno::ESRCH) => {}
        Ok(()) | Err(Errno::EPERM) | Err(_) => return false,
    }

    let socket_present = match fs::symlink_metadata(fs_socket_path) {
        Err(err) if err.kind() == ErrorKind::NotFound => false,
        Ok(sock_meta) => {
            if sock_meta.file_type().is_symlink() || !sock_meta.file_type().is_socket() {
                return false;
            }
            match UnixStream::connect(fs_socket_path) {
                Ok(_) => return false,
                Err(err)
                    if matches!(
                        err.kind(),
                        ErrorKind::ConnectionRefused | ErrorKind::NotFound
                    ) =>
                {
                    true
                }
                Err(_) => return false,
            }
        }
        Err(_) => return false,
    };

    if socket_present {
        let _ = fs::remove_file(fs_socket_path);
    }
    let _ = fs::remove_file(lock_path);
    true
}

fn reserve_x11_display_in(
    base_tmp: &Path,
    socket_dir: &Path,
    range: std::ops::RangeInclusive<u32>,
    bind_abstract: bool,
) -> Option<ReservedX11Display> {
    if let Err(err) = ensure_x11_socket_dir(socket_dir) {
        warn!(dir = %socket_dir.display(), error = %err, "failed preparing X11 socket directory");
        return None;
    }

    for n in range {
        let lock_path = base_tmp.join(format!(".X{n}-lock"));
        let fs_socket_path = socket_dir.join(format!("X{n}"));
        let _ = try_reclaim_stale_x11_display(&lock_path, &fs_socket_path);
        if !matches!(
            fs::symlink_metadata(&fs_socket_path),
            Err(err) if err.kind() == ErrorKind::NotFound
        ) {
            continue;
        }
        if try_create_x11_lockfile(&lock_path).is_err() {
            continue;
        }

        let mut listeners = Vec::new();
        let fs_listener = match UnixListener::bind(&fs_socket_path)
            .and_then(|l| l.set_nonblocking(true).map(|()| l))
        {
            Ok(l) => Arc::new(l),
            Err(_) => {
                let _ = fs::remove_file(&fs_socket_path);
                let _ = fs::remove_file(&lock_path);
                continue;
            }
        };
        listeners.push(fs_listener);

        if bind_abstract {
            match bind_abstract_x11_socket(n) {
                Ok(abs_listener) => listeners.push(Arc::new(abs_listener)),
                Err(_) => {
                    listeners.clear();
                    let _ = fs::remove_file(&fs_socket_path);
                    let _ = fs::remove_file(&lock_path);
                    continue;
                }
            }
        }

        return Some(ReservedX11Display {
            display: format!(":{n}"),
            lock_path,
            fs_socket_path,
            listeners,
        });
    }

    warn!("no free X11 display numbers available for xwayland-satellite");
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TestTempDir(PathBuf);

    impl TestTempDir {
        fn new(prefix: &str) -> Self {
            static NEXT_ID: AtomicU64 = AtomicU64::new(0);
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let path = env::temp_dir().join(format!("{prefix}{}-{id}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestTempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn disabled_config_skips_xwayland_setup() {
        let cfg = XwaylandConfig {
            enabled: false,
            satellite: true,
            binary: "xwayland-satellite".to_string(),
        };
        let event_loop: smithay::reexports::calloop::EventLoop<
            'static,
            KansoState<crate::compositor::backend::headless::HeadlessBackend>,
        > = smithay::reexports::calloop::EventLoop::try_new().unwrap();
        assert!(XwaylandSupervisor::start(&cfg, &event_loop.handle()).is_none());
    }

    #[test]
    fn reserve_x11_display_creates_lockfile_skips_occupied_and_cleans_on_drop() {
        let tmp = TestTempDir::new("kanso-x11-");
        let sock_dir = tmp.path().join(".X11-unix");

        // Pre-occupy display :0 with a live PID lockfile.
        fs::write(
            tmp.path().join(".X0-lock"),
            format!("{:10}\n", std::process::id()),
        )
        .unwrap();

        let first = reserve_x11_display_in(tmp.path(), &sock_dir, 0..=4, false).unwrap();
        assert_eq!(first.display, ":1");
        assert!(tmp.path().join(".X1-lock").exists());
        assert!(sock_dir.join("X1").exists());
        let lock_body = fs::read_to_string(tmp.path().join(".X1-lock")).unwrap();
        assert_eq!(lock_body.trim(), std::process::id().to_string());

        // Second reservation must skip :0 and :1 cleanly via O_CREAT|O_EXCL.
        let second = reserve_x11_display_in(tmp.path(), &sock_dir, 0..=4, false).unwrap();
        assert_eq!(second.display, ":2");

        drop(first);
        assert!(!tmp.path().join(".X1-lock").exists());
        assert!(!sock_dir.join("X1").exists());
        drop(second);
        assert!(!tmp.path().join(".X2-lock").exists());
        assert!(!sock_dir.join("X2").exists());
    }

    fn dead_pid_for_test() -> i32 {
        let mut child = Command::new("sh")
            .args(["-c", "exit 0"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        let _ = child.wait();
        assert_eq!(kill(Pid::from_raw(pid), None), Err(Errno::ESRCH));
        pid
    }

    #[test]
    fn reserve_x11_display_reclaims_dead_locks_and_respects_symlinks_and_live_pids() {
        use std::os::unix::fs::symlink;

        let tmp = TestTempDir::new("kanso-x11-reclaim-");
        let sock_dir = tmp.path().join(".X11-unix");
        fs::create_dir_all(&sock_dir).unwrap();
        let dead_pid = dead_pid_for_test();

        // :0 has a symlink lockfile -> must never be unlinked or reclaimed.
        let victim = tmp.path().join("victim");
        fs::write(&victim, format!("{:10}\n", dead_pid)).unwrap();
        symlink(&victim, tmp.path().join(".X0-lock")).unwrap();

        // :1 has a dead PID lockfile AND a symlink at socket path -> must never be reclaimed.
        fs::write(tmp.path().join(".X1-lock"), format!("{:10}\n", dead_pid)).unwrap();
        symlink(&victim, sock_dir.join("X1")).unwrap();

        // :2 has a live PID lockfile -> must never be reclaimed.
        fs::write(
            tmp.path().join(".X2-lock"),
            format!("{:10}\n", std::process::id()),
        )
        .unwrap();

        // :3 has a dead PID lockfile AND an unbound stale socket -> MUST be reclaimed!
        fs::write(tmp.path().join(".X3-lock"), format!("{:10}\n", dead_pid)).unwrap();
        {
            let stale_listener = UnixListener::bind(sock_dir.join("X3")).unwrap();
            drop(stale_listener);
        }

        let reserved = reserve_x11_display_in(tmp.path(), &sock_dir, 0..=4, false).unwrap();
        assert_eq!(reserved.display, ":3");
        assert!(fs::symlink_metadata(tmp.path().join(".X0-lock"))
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(fs::symlink_metadata(sock_dir.join("X1"))
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(
            fs::read_to_string(&victim).unwrap().trim(),
            dead_pid.to_string()
        );
    }

    #[test]
    fn socket_activation_respects_respawn_backoff() {
        let mut sup = XwaylandSupervisor {
            reserved: None,
            listener_tokens: Vec::new(),
            backoff_timer: None,
            child: None,
            recent_respawns: Vec::new(),
        };
        for _ in 0..MAX_RESPAWNS_IN_WINDOW {
            assert!(!sup.rate_limit_exhausted());
            assert!(sup.rate_limit_remaining().is_none());
            sup.recent_respawns.push(Instant::now());
        }
        assert!(sup.rate_limit_exhausted());
        let rem = sup
            .rate_limit_remaining()
            .expect("remaining backoff duration");
        assert!(rem > Duration::ZERO && rem <= RESPAWN_WINDOW + Duration::from_millis(50));

        // Failed spawn on socket activation must schedule backoff_timer instead of permanent deadlock.
        let event_loop: smithay::reexports::calloop::EventLoop<
            'static,
            KansoState<crate::compositor::backend::headless::HeadlessBackend>,
        > = smithay::reexports::calloop::EventLoop::try_new().unwrap();
        let display: smithay::reexports::wayland_server::Display<
            KansoState<crate::compositor::backend::headless::HeadlessBackend>,
        > = smithay::reexports::wayland_server::Display::new().unwrap();
        let mut dh = display.handle();
        let cfg = XwaylandConfig {
            enabled: true,
            satellite: true,
            binary: "/nonexistent/xwayland-satellite".to_string(),
        };
        let action = sup.on_socket_ready(0, &cfg, &mut dh, &event_loop.handle());
        assert!(matches!(action, PostAction::Disable));
        assert!(sup.backoff_timer.is_some());
        sup.shutdown_sources(&event_loop.handle());
        assert!(sup.backoff_timer.is_none());
    }
}
