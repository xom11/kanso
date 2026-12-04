use std::cell::Cell;
use std::collections::{HashMap, VecDeque};
use std::env;
use std::fmt;
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use kanso_ipc::{
    decode_line, encode_line, fallback_runtime_dir, Event, Request, Response, MAX_MESSAGE_BYTES,
};
use nix::sys::socket::{getsockopt, sockopt::PeerCredentials};
use nix::unistd::Uid;
use smithay::reexports::calloop::generic::{Generic, NoIoDrop};
use smithay::reexports::calloop::{
    EventSource, Interest, LoopHandle, Mode, Poll, PostAction, Readiness, Token, TokenFactory,
};
use tracing::{debug, info, warn};

use super::backend::BackendOps;
use super::state::KansoState;

const MAX_IPC_CLIENTS: usize = 64;
const MAX_IPC_WRITE_QUEUE_BYTES: usize = 4 * MAX_MESSAGE_BYTES;

struct IpcClientSource {
    inner: Generic<UnixStream>,
    want_write: Rc<Cell<bool>>,
}

impl IpcClientSource {
    fn new(stream: UnixStream, want_write: Rc<Cell<bool>>) -> Self {
        let interest = if want_write.get() {
            Interest::BOTH
        } else {
            Interest::READ
        };
        Self {
            inner: Generic::new(stream, interest, Mode::Level),
            want_write,
        }
    }

    fn sync_interest(&mut self) {
        self.inner.interest = if self.want_write.get() {
            Interest::BOTH
        } else {
            Interest::READ
        };
    }
}

impl EventSource for IpcClientSource {
    type Event = Readiness;
    type Metadata = NoIoDrop<UnixStream>;
    type Ret = std::io::Result<PostAction>;
    type Error = std::io::Error;

    fn process_events<F>(
        &mut self,
        readiness: Readiness,
        token: Token,
        callback: F,
    ) -> std::io::Result<PostAction>
    where
        F: FnMut(Self::Event, &mut Self::Metadata) -> Self::Ret,
    {
        let before = self.want_write.get();
        let mut action = self.inner.process_events(readiness, token, callback)?;
        let after = self.want_write.get();
        if before != after && matches!(action, PostAction::Continue) {
            action = PostAction::Reregister;
        }
        Ok(action)
    }

    fn register(
        &mut self,
        poll: &mut Poll,
        token_factory: &mut TokenFactory,
    ) -> smithay::reexports::calloop::Result<()> {
        self.sync_interest();
        self.inner.register(poll, token_factory)
    }

    fn reregister(
        &mut self,
        poll: &mut Poll,
        token_factory: &mut TokenFactory,
    ) -> smithay::reexports::calloop::Result<()> {
        self.sync_interest();
        self.inner.reregister(poll, token_factory)
    }

    fn unregister(&mut self, poll: &mut Poll) -> smithay::reexports::calloop::Result<()> {
        self.inner.unregister(poll)
    }
}

struct IpcClientWriter {
    stream: UnixStream,
    subscribed: bool,
    pending_write: VecDeque<u8>,
    want_write: Rc<Cell<bool>>,
    update_interest: Box<dyn Fn()>,
}

impl fmt::Debug for IpcClientWriter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IpcClientWriter")
            .field("subscribed", &self.subscribed)
            .field("pending_write_len", &self.pending_write.len())
            .field("want_write", &self.want_write.get())
            .finish_non_exhaustive()
    }
}

impl IpcClientWriter {
    fn enqueue_bytes(&mut self, bytes: &[u8]) -> bool {
        if bytes.is_empty() {
            return true;
        }
        let suffix = if self.pending_write.is_empty() {
            match write_nonblocking_partial(&mut self.stream, bytes) {
                Ok(written) if written >= bytes.len() => return true,
                Ok(written) => &bytes[written..],
                Err(err) => {
                    debug!(error = %err, "IPC client write error");
                    return false;
                }
            }
        } else {
            bytes
        };

        if self.pending_write.len().saturating_add(suffix.len()) > MAX_IPC_WRITE_QUEUE_BYTES {
            warn!(
                queued = self.pending_write.len(),
                incoming = suffix.len(),
                max = MAX_IPC_WRITE_QUEUE_BYTES,
                "IPC client write queue exceeded limit; dropping slow client"
            );
            return false;
        }

        self.pending_write.extend(suffix);
        if !self.want_write.get() {
            self.want_write.set(true);
            (self.update_interest)();
        }
        true
    }

    fn flush_pending(&mut self) -> bool {
        while !self.pending_write.is_empty() {
            let (head, _) = self.pending_write.as_slices();
            let head_len = head.len();
            match write_nonblocking_partial(&mut self.stream, head) {
                Ok(0) => break,
                Ok(n) => {
                    self.pending_write.drain(..n);
                    if n < head_len {
                        break;
                    }
                }
                Err(err) => {
                    debug!(error = %err, "IPC client buffered write error");
                    return false;
                }
            }
        }
        if self.pending_write.is_empty() && self.want_write.get() {
            self.want_write.set(false);
            (self.update_interest)();
        }
        true
    }
}

impl Drop for IpcClientWriter {
    fn drop(&mut self) {
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

/// Calloop-integrated Unix domain socket IPC server (`$XDG_RUNTIME_DIR/kanso-<display>.sock`).
#[derive(Debug)]
pub struct IpcServerState {
    socket_path: PathBuf,
    clients: HashMap<u64, IpcClientWriter>,
    next_client_id: u64,
}

impl IpcServerState {
    /// Bind the IPC Unix listener at `$XDG_RUNTIME_DIR/kanso-<wayland_display>.sock`
    /// and register it on `loop_handle`.
    pub fn bind_and_register<B: BackendOps + 'static>(
        loop_handle: &LoopHandle<'static, KansoState<B>>,
        wayland_display: &str,
    ) -> Result<Self, String> {
        let socket_path = resolve_bind_socket_path(wayland_display)?;
        let listener = bind_socket_checked(&socket_path)?;

        info!(socket = %socket_path.display(), "listening on Kanso IPC socket");

        let source = Generic::new(listener, Interest::READ, Mode::Level);
        loop_handle
            .insert_source(source, move |_, listener, state| {
                accept_pending_clients(listener, state);
                Ok(PostAction::Continue)
            })
            .map_err(|err| format!("failed registering IPC listener in calloop: {err}"))?;

        Ok(Self {
            socket_path,
            clients: HashMap::new(),
            next_client_id: 1,
        })
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub fn mark_subscribed(&mut self, client_id: u64) {
        if let Some(client) = self.clients.get_mut(&client_id) {
            client.subscribed = true;
        }
    }

    /// Write a [`Response`] frame to a specific client connection.
    pub fn send_response(&mut self, client_id: u64, response: &Response) -> bool {
        let Ok(line) = encode_line(response) else {
            return false;
        };
        let Some(client) = self.clients.get_mut(&client_id) else {
            return false;
        };
        if !client.enqueue_bytes(line.as_bytes()) {
            self.clients.remove(&client_id);
            return false;
        }
        true
    }

    /// Broadcast a live [`Event`] to all currently subscribed IPC clients.
    pub fn broadcast_event(&mut self, event: &Event) {
        let Ok(line) = encode_line(event) else {
            return;
        };
        let bytes = line.as_bytes();
        let mut dead = Vec::new();
        for (&id, client) in &mut self.clients {
            if !client.subscribed {
                continue;
            }
            if !client.enqueue_bytes(bytes) {
                dead.push(id);
            }
        }
        for id in dead {
            self.clients.remove(&id);
        }
    }

    fn flush_client_writes(&mut self, client_id: u64) -> bool {
        let Some(client) = self.clients.get_mut(&client_id) else {
            return false;
        };
        client.flush_pending()
    }

    fn reserve_client_id(&mut self) -> u64 {
        let id = self.next_client_id;
        self.next_client_id = self.next_client_id.saturating_add(1);
        id
    }

    fn insert_client(
        &mut self,
        id: u64,
        stream: UnixStream,
        want_write: Rc<Cell<bool>>,
        update_interest: Box<dyn Fn()>,
    ) {
        self.clients.insert(
            id,
            IpcClientWriter {
                stream,
                subscribed: false,
                pending_write: VecDeque::new(),
                want_write,
                update_interest,
            },
        );
    }

    fn remove_client(&mut self, id: u64) {
        self.clients.remove(&id);
    }

    fn has_client(&self, id: u64) -> bool {
        self.clients.contains_key(&id)
    }

    fn client_count(&self) -> usize {
        self.clients.len()
    }
}

impl Drop for IpcServerState {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.socket_path);
    }
}

fn resolve_bind_socket_path(wayland_display: &str) -> Result<PathBuf, String> {
    let xdg_runtime_dir = env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
    resolve_bind_socket_path_with(xdg_runtime_dir.as_deref(), wayland_display)
}

fn resolve_bind_socket_path_with(
    xdg_runtime_dir: Option<&Path>,
    wayland_display: &str,
) -> Result<PathBuf, String> {
    if wayland_display.is_empty()
        || wayland_display.contains('/')
        || wayland_display.contains('\\')
        || wayland_display.contains('\0')
    {
        return Err(format!("invalid Wayland display name `{wayland_display}`"));
    }

    let runtime_dir = xdg_runtime_dir
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(fallback_runtime_dir);

    Ok(runtime_dir.join(format!("kanso-{wayland_display}.sock")))
}

fn ensure_secure_runtime_dir(dir: &Path) -> Result<(), String> {
    let euid = Uid::effective().as_raw();
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "IPC runtime dir `{}` must not be a symlink",
                    dir.display()
                ));
            }
            if !meta.is_dir() {
                return Err(format!(
                    "IPC runtime path `{}` is not a directory",
                    dir.display()
                ));
            }
            if meta.uid() != euid {
                return Err(format!(
                    "IPC runtime dir `{}` is owned by uid {}, expected {}",
                    dir.display(),
                    meta.uid(),
                    euid
                ));
            }
            if (meta.permissions().mode() & 0o077) != 0 {
                fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(|err| {
                    format!(
                        "failed enforcing 0700 permissions on runtime dir `{}`: {err}",
                        dir.display()
                    )
                })?;
            }
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true).mode(0o700);
            builder
                .create(dir)
                .map_err(|err| format!("failed creating runtime dir `{}`: {err}", dir.display()))?;
            let meta = fs::symlink_metadata(dir).map_err(|err| {
                format!("failed inspecting runtime dir `{}`: {err}", dir.display())
            })?;
            if meta.file_type().is_symlink() || !meta.is_dir() || meta.uid() != euid {
                return Err(format!(
                    "IPC runtime dir `{}` failed ownership/symlink verification",
                    dir.display()
                ));
            }
            if (meta.permissions().mode() & 0o077) != 0 {
                fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(|err| {
                    format!(
                        "failed enforcing 0700 permissions on runtime dir `{}`: {err}",
                        dir.display()
                    )
                })?;
            }
        }
        Err(err) => {
            return Err(format!(
                "failed inspecting runtime dir `{}`: {err}",
                dir.display()
            ));
        }
    }
    Ok(())
}

fn bind_socket_checked(socket_path: &Path) -> Result<UnixListener, String> {
    if let Some(parent) = socket_path.parent() {
        if !parent.as_os_str().is_empty() {
            ensure_secure_runtime_dir(parent)?;
        }
    }

    match fs::symlink_metadata(socket_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "refusing symlink at IPC socket path `{}`",
                    socket_path.display()
                ));
            }
            if !meta.file_type().is_socket() {
                return Err(format!(
                    "refusing non-socket file at IPC socket path `{}`",
                    socket_path.display()
                ));
            }
            match UnixStream::connect(socket_path) {
                Ok(_) => {
                    return Err(format!(
                        "IPC socket `{}` is already in use by another instance",
                        socket_path.display()
                    ));
                }
                Err(_) => {
                    fs::remove_file(socket_path).map_err(|err| {
                        format!(
                            "failed removing stale IPC socket `{}`: {err}",
                            socket_path.display()
                        )
                    })?;
                }
            }
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => {
            return Err(format!(
                "failed inspecting IPC socket `{}`: {err}",
                socket_path.display()
            ));
        }
    }

    let listener = UnixListener::bind(socket_path).map_err(|err| {
        format!(
            "failed binding IPC socket `{}`: {err}",
            socket_path.display()
        )
    })?;
    fs::set_permissions(socket_path, fs::Permissions::from_mode(0o600)).map_err(|err| {
        let _ = fs::remove_file(socket_path);
        format!(
            "failed setting 0600 permissions on IPC socket `{}`: {err}",
            socket_path.display()
        )
    })?;
    listener.set_nonblocking(true).map_err(|err| {
        let _ = fs::remove_file(socket_path);
        format!(
            "failed setting nonblocking mode on `{}`: {err}",
            socket_path.display()
        )
    })?;
    Ok(listener)
}

fn verify_peer_uid(stream: &UnixStream) -> bool {
    let expected_uid = Uid::effective().as_raw();
    match getsockopt(stream, PeerCredentials) {
        Ok(creds) => {
            if creds.uid() != expected_uid {
                warn!(
                    peer_uid = creds.uid(),
                    expected_uid, "rejecting IPC client with mismatched UID"
                );
                return false;
            }
            true
        }
        Err(err) => {
            warn!(error = %err, "failed reading SO_PEERCRED on IPC client; rejecting");
            false
        }
    }
}

fn accept_pending_clients<B: BackendOps + 'static>(
    listener: &UnixListener,
    state: &mut KansoState<B>,
) {
    loop {
        match listener.accept() {
            Ok((stream, _addr)) => {
                if state.ipc.client_count() >= MAX_IPC_CLIENTS {
                    warn!(
                        max = MAX_IPC_CLIENTS,
                        "IPC client limit reached; dropping incoming connection"
                    );
                    continue;
                }
                if !verify_peer_uid(&stream) {
                    continue;
                }
                if let Err(err) = stream.set_nonblocking(true) {
                    warn!(error = %err, "failed configuring accepted IPC stream");
                    continue;
                }
                let Ok(writer_clone) = stream.try_clone() else {
                    warn!("failed cloning accepted IPC stream");
                    continue;
                };
                let client_id = state.ipc.reserve_client_id();
                let want_write = Rc::new(Cell::new(false));
                let mut read_buf: Vec<u8> = Vec::new();
                let source = IpcClientSource::new(stream, Rc::clone(&want_write));
                let handle = state.handle.clone();
                match handle.insert_source(source, move |readiness, stream, state| {
                    Ok(handle_client_events(
                        client_id,
                        readiness,
                        stream,
                        &mut read_buf,
                        state,
                    ))
                }) {
                    Ok(token) => {
                        let loop_h = handle.clone();
                        let update_interest: Box<dyn Fn()> = Box::new(move || {
                            let _ = loop_h.update(&token);
                        });
                        state.ipc.insert_client(
                            client_id,
                            writer_clone,
                            want_write,
                            update_interest,
                        );
                    }
                    Err(err) => {
                        warn!(error = %err, "failed inserting IPC client source");
                    }
                }
            }
            Err(err) if err.kind() == ErrorKind::WouldBlock => break,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => {
                warn!(error = %err, "IPC accept error");
                break;
            }
        }
    }
}

fn handle_client_events<B: BackendOps + 'static>(
    client_id: u64,
    readiness: Readiness,
    stream: &UnixStream,
    read_buf: &mut Vec<u8>,
    state: &mut KansoState<B>,
) -> PostAction {
    if !state.ipc.has_client(client_id) {
        return PostAction::Remove;
    }
    if readiness.writable && !state.ipc.flush_client_writes(client_id) {
        state.ipc.remove_client(client_id);
        return PostAction::Remove;
    }
    if readiness.readable || readiness.error {
        return handle_client_readable(client_id, stream, read_buf, state);
    }
    PostAction::Continue
}

fn handle_client_readable<B: BackendOps + 'static>(
    client_id: u64,
    stream: &UnixStream,
    read_buf: &mut Vec<u8>,
    state: &mut KansoState<B>,
) -> PostAction {
    if !state.ipc.has_client(client_id) {
        return PostAction::Remove;
    }
    let mut chunk = [0u8; 4096];
    let mut saw_eof = false;
    let mut reader = stream;

    loop {
        match reader.read(&mut chunk) {
            Ok(0) => {
                saw_eof = true;
                break;
            }
            Ok(n) => {
                if read_buf.len().saturating_add(n) > MAX_MESSAGE_BYTES {
                    let _ = state.ipc.send_response(
                        client_id,
                        &Response::Error {
                            message: format!(
                                "IPC message exceeded maximum frame size of {MAX_MESSAGE_BYTES} bytes"
                            ),
                        },
                    );
                    state.ipc.remove_client(client_id);
                    return PostAction::Remove;
                }
                read_buf.extend_from_slice(&chunk[..n]);
            }
            Err(err) if err.kind() == ErrorKind::WouldBlock => break,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => {
                debug!(client_id, error = %err, "IPC client read error");
                state.ipc.remove_client(client_id);
                return PostAction::Remove;
            }
        }
    }

    while let Some(newline_pos) = read_buf.iter().position(|&b| b == b'\n') {
        let mut line_bytes: Vec<u8> = read_buf.drain(..=newline_pos).collect();
        if line_bytes.last() == Some(&b'\n') {
            line_bytes.pop();
        }
        if line_bytes.last() == Some(&b'\r') {
            line_bytes.pop();
        }

        if !process_raw_ipc_line(client_id, &line_bytes, state) {
            state.ipc.remove_client(client_id);
            return PostAction::Remove;
        }
    }

    if saw_eof {
        if !read_buf.is_empty() {
            let line_bytes = std::mem::take(read_buf);
            let _ = process_raw_ipc_line(client_id, &line_bytes, state);
        }
        state.ipc.remove_client(client_id);
        return PostAction::Remove;
    }

    PostAction::Continue
}

fn process_raw_ipc_line<B: BackendOps + 'static>(
    client_id: u64,
    line_bytes: &[u8],
    state: &mut KansoState<B>,
) -> bool {
    let Ok(line) = std::str::from_utf8(line_bytes) else {
        return state.ipc.send_response(
            client_id,
            &Response::Error {
                message: "invalid UTF-8 in IPC request".to_string(),
            },
        );
    };

    if line.trim().is_empty() {
        return true;
    }

    let req = match decode_line::<Request>(line) {
        Ok(req) => req,
        Err(err) => {
            return state.ipc.send_response(
                client_id,
                &Response::Error {
                    message: format!("invalid IPC request: {err}"),
                },
            );
        }
    };

    let response = state.handle_ipc_request(client_id, req);
    state.ipc.send_response(client_id, &response)
}

fn write_nonblocking_partial(stream: &mut UnixStream, data: &[u8]) -> std::io::Result<usize> {
    let mut written = 0usize;
    while written < data.len() {
        match stream.write(&data[written..]) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    ErrorKind::WriteZero,
                    "IPC client write zero",
                ));
            }
            Ok(n) => {
                written += n;
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) if err.kind() == ErrorKind::WouldBlock => return Ok(written),
            Err(err) => return Err(err),
        }
    }
    Ok(written)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Instant;

    use super::*;

    static NEXT_TEST_ID: AtomicU64 = AtomicU64::new(1);

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(prefix: &str) -> Self {
            let id = NEXT_TEST_ID.fetch_add(1, Ordering::Relaxed);
            let path = env::temp_dir().join(format!(
                "kanso-ipc-srv-test-{prefix}-{}-{id}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            fs::set_permissions(&path, PermissionsExt::from_mode(0o700)).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn resolve_bind_path_uses_per_uid_fallback_and_rejects_traversal() {
        let uid = Uid::effective().as_raw();
        let fallback = resolve_bind_socket_path_with(None, "wayland-0").unwrap();
        assert_eq!(
            fallback,
            env::temp_dir()
                .join(format!("kanso-{uid}"))
                .join("kanso-wayland-0.sock")
        );
        assert!(resolve_bind_socket_path_with(None, "../escape").is_err());
        assert!(resolve_bind_socket_path_with(None, "a/b").is_err());
        assert!(resolve_bind_socket_path_with(None, "").is_err());
    }

    #[test]
    fn bind_socket_checked_enforces_0600_0700_and_refuses_symlinks() {
        let dir = TestDir::new("perms");
        let runtime = dir.0.join("runtime");
        fs::create_dir_all(&runtime).unwrap();
        fs::set_permissions(&runtime, PermissionsExt::from_mode(0o755)).unwrap();

        let sock_path = runtime.join("kanso-wayland-0.sock");
        let listener = bind_socket_checked(&sock_path).expect("bind hardened IPC socket");
        let dir_mode = fs::symlink_metadata(&runtime).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);
        let sock_mode = fs::symlink_metadata(&sock_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(sock_mode, 0o600);
        drop(listener);
        let _ = fs::remove_file(&sock_path);

        // Symlinked runtime directory is refused.
        let link_runtime = dir.0.join("link-runtime");
        symlink(&runtime, &link_runtime).unwrap();
        assert!(bind_socket_checked(&link_runtime.join("kanso-wayland-0.sock")).is_err());

        // Pre-existing symlink at socket path is refused without unlinking target.
        let victim = dir.0.join("victim.txt");
        fs::write(&victim, b"keep").unwrap();
        symlink(&victim, &sock_path).unwrap();
        assert!(bind_socket_checked(&sock_path).is_err());
        assert_eq!(fs::read(&victim).unwrap(), b"keep");

        // Regular non-socket file at socket path is refused.
        let regular_sock = runtime.join("kanso-wayland-1.sock");
        fs::write(&regular_sock, b"not a socket").unwrap();
        assert!(bind_socket_checked(&regular_sock).is_err());
    }

    #[test]
    fn write_nonblocking_returns_immediately_on_would_block() {
        let (mut writer, _reader) = UnixStream::pair().unwrap();
        writer.set_nonblocking(true).unwrap();

        let payload = vec![b'x'; 65536];
        let mut saw_would_block = false;
        let start = Instant::now();
        for _ in 0..128 {
            if let Ok(written) = write_nonblocking_partial(&mut writer, &payload) {
                if written < payload.len() {
                    saw_would_block = true;
                    break;
                }
            }
        }
        let elapsed = start.elapsed();
        assert!(
            saw_would_block,
            "expected WouldBlock when peer stops reading"
        );
        assert!(
            elapsed < std::time::Duration::from_millis(50),
            "write_nonblocking_partial should not sleep/block on WouldBlock (took {elapsed:?})"
        );
    }

    #[test]
    fn ipc_client_write_queue_buffers_would_block_preserves_order_and_enforces_bound() {
        use std::time::Duration;

        let (server_stream, mut client_stream) = UnixStream::pair().unwrap();
        server_stream.set_nonblocking(true).unwrap();
        client_stream.set_nonblocking(true).unwrap();
        let writer_clone = server_stream.try_clone().unwrap();

        let mut event_loop: smithay::reexports::calloop::EventLoop<'static, IpcClientWriter> =
            smithay::reexports::calloop::EventLoop::try_new().unwrap();
        let want_write = Rc::new(Cell::new(false));
        let source = IpcClientSource::new(server_stream, Rc::clone(&want_write));
        let token = event_loop
            .handle()
            .insert_source(source, |readiness, _, writer| {
                if readiness.writable {
                    assert!(writer.flush_pending());
                }
                Ok(PostAction::Continue)
            })
            .unwrap();
        let loop_h = event_loop.handle();
        let mut writer = IpcClientWriter {
            stream: writer_clone,
            subscribed: true,
            pending_write: VecDeque::new(),
            want_write: Rc::clone(&want_write),
            update_interest: Box::new(move || {
                let _ = loop_h.update(&token);
            }),
        };

        let mut expected = Vec::new();
        for idx in 0..256u32 {
            let mut frame = format!("FRAME-{idx:04}:").into_bytes();
            frame.resize(4096, b'0' + (idx % 10) as u8);
            frame.push(b'\n');
            expected.extend_from_slice(&frame);
            assert!(writer.enqueue_bytes(&frame));
            if !writer.pending_write.is_empty() {
                break;
            }
        }
        assert!(
            !writer.pending_write.is_empty(),
            "expected socket buffer saturation to queue remaining suffix"
        );
        assert!(writer.want_write.get());

        // Subsequent frames while queued must preserve strict FIFO byte ordering.
        for tag in ["TAIL-A", "TAIL-B", "TAIL-C"] {
            let frame = format!("{tag}:{}\n", "Z".repeat(2048)).into_bytes();
            expected.extend_from_slice(&frame);
            assert!(writer.enqueue_bytes(&frame));
        }

        let mut received = Vec::new();
        let mut buf = [0u8; 8192];
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            loop {
                match client_stream.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => received.extend_from_slice(&buf[..n]),
                    Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                    Err(err) => panic!("unexpected client read error: {err}"),
                }
            }
            if writer.pending_write.is_empty() && received.len() == expected.len() {
                break;
            }
            event_loop
                .dispatch(Some(Duration::from_millis(5)), &mut writer)
                .unwrap();
        }

        assert_eq!(received, expected);
        assert!(writer.pending_write.is_empty());
        assert!(!writer.want_write.get());

        // Re-saturate the kernel send buffer so subsequent bytes hit `pending_write`,
        // then verify overflowing `MAX_IPC_WRITE_QUEUE_BYTES` returns `false` atomically.
        for _ in 0..1024 {
            assert!(writer.enqueue_bytes(&[b's'; 8192]));
            if !writer.pending_write.is_empty() {
                break;
            }
        }
        assert!(
            !writer.pending_write.is_empty(),
            "expected kernel socket buffer saturation before testing queue overflow"
        );
        let prev_queued = writer.pending_write.len();
        let over_budget = MAX_IPC_WRITE_QUEUE_BYTES - prev_queued + 1;
        assert!(!writer.enqueue_bytes(&vec![b'q'; over_budget]));
        assert!(!writer.enqueue_bytes(&vec![b'q'; MAX_IPC_WRITE_QUEUE_BYTES + 1]));
        assert_eq!(writer.pending_write.len(), prev_queued);
    }
}
