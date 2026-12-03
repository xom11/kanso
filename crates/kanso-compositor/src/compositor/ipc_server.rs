use std::collections::HashMap;
use std::env;
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};

use kanso_ipc::{decode_line, encode_line, Event, Request, Response, MAX_MESSAGE_BYTES};
use smithay::reexports::calloop::{generic::Generic, Interest, LoopHandle, Mode, PostAction};
use tracing::{debug, info, warn};

use super::backend::BackendOps;
use super::state::KansoState;

#[derive(Debug)]
struct IpcClientWriter {
    stream: UnixStream,
    subscribed: bool,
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
        let socket_path = resolve_bind_socket_path(wayland_display);

        if let Some(parent) = socket_path.parent() {
            if let Err(err) = fs::create_dir_all(parent) {
                return Err(format!(
                    "failed creating runtime dir `{}`: {err}",
                    parent.display()
                ));
            }
        }

        if socket_path.exists() {
            match UnixStream::connect(&socket_path) {
                Ok(_) => {
                    return Err(format!(
                        "IPC socket `{}` is already in use by another instance",
                        socket_path.display()
                    ));
                }
                Err(_) => {
                    let _ = fs::remove_file(&socket_path);
                }
            }
        }

        let listener = UnixListener::bind(&socket_path).map_err(|err| {
            format!(
                "failed binding IPC socket `{}`: {err}",
                socket_path.display()
            )
        })?;
        listener.set_nonblocking(true).map_err(|err| {
            format!(
                "failed setting nonblocking mode on `{}`: {err}",
                socket_path.display()
            )
        })?;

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
        if write_nonblocking(&mut client.stream, line.as_bytes()).is_err() {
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
            if write_nonblocking(&mut client.stream, bytes).is_err() {
                dead.push(id);
            }
        }
        for id in dead {
            self.clients.remove(&id);
        }
    }

    fn allocate_client(&mut self, stream: UnixStream) -> u64 {
        let id = self.next_client_id;
        self.next_client_id = self.next_client_id.saturating_add(1);
        self.clients.insert(
            id,
            IpcClientWriter {
                stream,
                subscribed: false,
            },
        );
        id
    }

    fn remove_client(&mut self, id: u64) {
        self.clients.remove(&id);
    }
}

impl Drop for IpcServerState {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.socket_path);
    }
}

fn resolve_bind_socket_path(wayland_display: &str) -> PathBuf {
    let runtime_dir = env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(env::temp_dir);
    runtime_dir.join(format!("kanso-{wayland_display}.sock"))
}

fn accept_pending_clients<B: BackendOps + 'static>(
    listener: &UnixListener,
    state: &mut KansoState<B>,
) {
    loop {
        match listener.accept() {
            Ok((stream, _addr)) => {
                if let Err(err) = stream.set_nonblocking(true) {
                    warn!(error = %err, "failed configuring accepted IPC stream");
                    continue;
                }
                let Ok(writer_clone) = stream.try_clone() else {
                    warn!("failed cloning accepted IPC stream");
                    continue;
                };
                let client_id = state.ipc.allocate_client(writer_clone);
                let mut read_buf: Vec<u8> = Vec::new();
                let source = Generic::new(stream, Interest::READ, Mode::Level);
                let handle = state.handle.clone();
                if let Err(err) = handle.insert_source(source, move |_, stream, state| {
                    Ok(handle_client_readable(
                        client_id,
                        stream,
                        &mut read_buf,
                        state,
                    ))
                }) {
                    warn!(error = %err, "failed inserting IPC client source");
                    state.ipc.remove_client(client_id);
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

fn handle_client_readable<B: BackendOps + 'static>(
    client_id: u64,
    stream: &UnixStream,
    read_buf: &mut Vec<u8>,
    state: &mut KansoState<B>,
) -> PostAction {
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

fn write_nonblocking(stream: &mut UnixStream, mut data: &[u8]) -> std::io::Result<()> {
    let mut retries = 0usize;
    while !data.is_empty() {
        match stream.write(data) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    ErrorKind::WriteZero,
                    "IPC client write zero",
                ));
            }
            Ok(n) => {
                data = &data[n..];
                retries = 0;
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) if err.kind() == ErrorKind::WouldBlock && retries < 8 => {
                retries += 1;
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            Err(err) => return Err(err),
        }
    }
    let _ = stream.flush();
    Ok(())
}
