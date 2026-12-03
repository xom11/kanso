use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use thiserror::Error;

/// Errors produced by IPC framing, Unix socket transport, or server responses.
#[derive(Debug, Error)]
pub enum IpcError {
    #[error("failed to connect to Kanso IPC socket `{path}`: {source}")]
    Connect {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("IPC I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("IPC JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("IPC message is not valid UTF-8: {0}")]
    Utf8(#[from] std::string::FromUtf8Error),

    #[error("IPC peer disconnected unexpectedly")]
    Disconnected,

    #[error("IPC message exceeded maximum frame size of {limit} bytes")]
    MessageTooLarge { limit: usize },

    #[error("Kanso IPC error: {0}")]
    ServerError(String),

    #[error("unexpected IPC response: {0}")]
    UnexpectedResponse(String),
}

/// Resolve the Kanso IPC Unix socket path from explicit inputs.
///
/// Precedence:
/// 1. `kanso_socket` (`KANSO_SOCKET`) if non-empty.
/// 2. `<runtime_dir>/kanso-<WAYLAND_DISPLAY>.sock` (default display `"wayland-0"`) if it exists.
/// 3. First lexicographical `<runtime_dir>/kanso-*.sock` found via directory scan.
/// 4. Primary `<runtime_dir>/kanso-<WAYLAND_DISPLAY>.sock` fallback path.
pub fn discover_socket_path(
    kanso_socket: Option<&str>,
    xdg_runtime_dir: Option<&Path>,
    wayland_display: Option<&str>,
) -> PathBuf {
    if let Some(explicit) = kanso_socket.filter(|s| !s.trim().is_empty()) {
        return PathBuf::from(explicit);
    }

    let runtime_dir = xdg_runtime_dir
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(env::temp_dir);

    let display = wayland_display
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("wayland-0");

    let primary = runtime_dir.join(format!("kanso-{display}.sock"));
    if primary.exists() {
        return primary;
    }

    if let Ok(entries) = fs::read_dir(&runtime_dir) {
        let mut candidates = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if name_str.starts_with("kanso-") && name_str.ends_with(".sock") {
                candidates.push(entry.path());
            }
        }
        candidates.sort();
        if let Some(found) = candidates.into_iter().next() {
            return found;
        }
    }

    primary
}

/// Discover the default Kanso IPC socket path from process environment variables.
pub fn default_socket_path() -> PathBuf {
    let kanso_socket = env::var("KANSO_SOCKET").ok();
    let xdg_runtime_dir = env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
    let wayland_display = env::var("WAYLAND_DISPLAY").ok();

    discover_socket_path(
        kanso_socket.as_deref(),
        xdg_runtime_dir.as_deref(),
        wayland_display.as_deref(),
    )
}
