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

/// Return the per-UID fallback IPC runtime directory (`<temp_dir>/kanso-<uid>`).
pub fn fallback_runtime_dir() -> PathBuf {
    #[cfg(unix)]
    {
        env::temp_dir().join(format!("kanso-{}", current_euid()))
    }
    #[cfg(not(unix))]
    {
        env::temp_dir().join("kanso")
    }
}

#[cfg(unix)]
fn current_euid() -> u32 {
    nix::unistd::Uid::effective().as_raw()
}

fn is_secure_runtime_dir(dir: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if meta.uid() != current_euid() {
            return false;
        }
        if (meta.permissions().mode() & 0o077) != 0 {
            return false;
        }
    }
    true
}

fn is_safe_socket_entry(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.uid() != current_euid() {
            return false;
        }
    }
    true
}

/// Resolve the Kanso IPC Unix socket path from explicit inputs.
///
/// Precedence:
/// 1. `kanso_socket` (`KANSO_SOCKET`) if non-empty.
/// 2. `<runtime_dir>/kanso-<WAYLAND_DISPLAY>.sock` (default display `"wayland-0"`) if it exists.
/// 3. First lexicographical `<runtime_dir>/kanso-*.sock` found via directory scan.
/// 4. Primary `<runtime_dir>/kanso-<WAYLAND_DISPLAY>.sock` fallback path.
///
/// `<runtime_dir>` uses `xdg_runtime_dir` only if it does not exist yet or passes `0o700`,
/// same-UID, non-symlink checks; otherwise it falls back to `<temp_dir>/kanso-<uid>`.
pub fn discover_socket_path(
    kanso_socket: Option<&str>,
    xdg_runtime_dir: Option<&Path>,
    wayland_display: Option<&str>,
) -> PathBuf {
    if let Some(explicit) = kanso_socket.filter(|s| !s.trim().is_empty()) {
        return PathBuf::from(explicit);
    }

    let fallback_dir = fallback_runtime_dir();
    let runtime_dir = match xdg_runtime_dir.filter(|p| !p.as_os_str().is_empty()) {
        Some(dir) => {
            if fs::symlink_metadata(dir).is_ok() && !is_secure_runtime_dir(dir) {
                fallback_dir
            } else {
                dir.to_path_buf()
            }
        }
        None => fallback_dir,
    };

    let display = wayland_display
        .filter(|s| {
            !s.trim().is_empty() && !s.contains('/') && !s.contains('\\') && !s.contains('\0')
        })
        .unwrap_or("wayland-0");

    let primary = runtime_dir.join(format!("kanso-{display}.sock"));
    if is_secure_runtime_dir(&runtime_dir) {
        if is_safe_socket_entry(&primary) {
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
                    let path = entry.path();
                    if is_safe_socket_entry(&path) {
                        candidates.push(path);
                    }
                }
            }
            candidates.sort();
            if let Some(found) = candidates.into_iter().next() {
                return found;
            }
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
