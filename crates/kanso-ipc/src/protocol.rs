use std::io::{self, BufRead};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::socket::IpcError;

/// Current Kanso IPC protocol version.
pub const PROTOCOL_VERSION: u32 = 1;

/// Maximum allowed NDJSON frame size (1 MiB).
pub const MAX_MESSAGE_BYTES: usize = 1024 * 1024;

/// Output state snapshot exposed over IPC.
/// Deliberately omits raw monitor descriptions and EDID serial numbers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OutputInfo {
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub refresh_mhz: u32,
    pub scale: f64,
    pub x: i32,
    pub y: i32,
    pub enabled: bool,
    pub dpms_on: bool,
    pub is_internal: bool,
    pub focused: bool,
}

/// Window state snapshot exposed over IPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowInfo {
    pub id: u64,
    pub app_id: String,
    pub title: String,
    pub workspace: u8,
    pub output: Option<String>,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub focused: bool,
    pub maximized: bool,
    pub fullscreen: bool,
    pub minimized: bool,
    pub always_on_top: bool,
    pub is_xwayland: bool,
}

/// Workspace state snapshot exposed over IPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceInfo {
    pub id: u8,
    pub name: String,
    pub focused: bool,
    pub window_count: usize,
    pub output: Option<String>,
}

/// Client-to-compositor IPC request message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Request {
    GetVersion,
    GetStatus,
    GetOutputs,
    GetWindows,
    GetWorkspaces,
    GetFocusedWindow,
    FocusWindow {
        id: u64,
    },
    CloseWindow {
        #[serde(default)]
        id: Option<u64>,
    },
    SnapWindow {
        edge: String,
    },
    ToggleMaximize,
    ToggleFullscreen,
    UnminimizeLast,
    MruPingPong,
    NextWindow,
    PreviousWindow,
    GoToWorkspace {
        workspace: u8,
    },
    SendToWorkspace {
        workspace: u8,
        #[serde(default)]
        follow: bool,
    },
    SetOutputMode {
        mode: String,
    },
    SetDpms {
        enabled: bool,
    },
    SetCaffeine {
        #[serde(default)]
        enabled: Option<bool>,
    },
    Lock {
        #[serde(default)]
        skip_fade: bool,
    },
    LaunchApp {
        candidates: Vec<String>,
        #[serde(default)]
        launch_mode: Option<String>,
    },
    ReloadConfig,
    Quit,
    Subscribe,
}

#[derive(Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case", deny_unknown_fields)]
enum RawRequest {
    GetVersion,
    GetStatus,
    GetOutputs,
    GetWindows,
    GetWorkspaces,
    GetFocusedWindow,
    FocusWindow {
        id: u64,
    },
    CloseWindow {
        #[serde(default)]
        id: Option<u64>,
    },
    SnapWindow {
        edge: String,
    },
    ToggleMaximize,
    ToggleFullscreen,
    UnminimizeLast,
    MruPingPong,
    NextWindow,
    PreviousWindow,
    GoToWorkspace {
        workspace: u8,
    },
    SendToWorkspace {
        workspace: u8,
        #[serde(default)]
        follow: bool,
    },
    SetOutputMode {
        mode: String,
    },
    SetDpms {
        enabled: bool,
    },
    SetCaffeine {
        #[serde(default)]
        enabled: Option<bool>,
    },
    Lock {
        #[serde(default)]
        skip_fade: bool,
    },
    LaunchApp {
        candidates: Vec<String>,
        #[serde(default)]
        launch_mode: Option<String>,
    },
    ReloadConfig,
    Quit,
    Subscribe,
}

impl From<RawRequest> for Request {
    fn from(raw: RawRequest) -> Self {
        match raw {
            RawRequest::GetVersion => Self::GetVersion,
            RawRequest::GetStatus => Self::GetStatus,
            RawRequest::GetOutputs => Self::GetOutputs,
            RawRequest::GetWindows => Self::GetWindows,
            RawRequest::GetWorkspaces => Self::GetWorkspaces,
            RawRequest::GetFocusedWindow => Self::GetFocusedWindow,
            RawRequest::FocusWindow { id } => Self::FocusWindow { id },
            RawRequest::CloseWindow { id } => Self::CloseWindow { id },
            RawRequest::SnapWindow { edge } => Self::SnapWindow { edge },
            RawRequest::ToggleMaximize => Self::ToggleMaximize,
            RawRequest::ToggleFullscreen => Self::ToggleFullscreen,
            RawRequest::UnminimizeLast => Self::UnminimizeLast,
            RawRequest::MruPingPong => Self::MruPingPong,
            RawRequest::NextWindow => Self::NextWindow,
            RawRequest::PreviousWindow => Self::PreviousWindow,
            RawRequest::GoToWorkspace { workspace } => Self::GoToWorkspace { workspace },
            RawRequest::SendToWorkspace { workspace, follow } => {
                Self::SendToWorkspace { workspace, follow }
            }
            RawRequest::SetOutputMode { mode } => Self::SetOutputMode { mode },
            RawRequest::SetDpms { enabled } => Self::SetDpms { enabled },
            RawRequest::SetCaffeine { enabled } => Self::SetCaffeine { enabled },
            RawRequest::Lock { skip_fade } => Self::Lock { skip_fade },
            RawRequest::LaunchApp {
                candidates,
                launch_mode,
            } => Self::LaunchApp {
                candidates,
                launch_mode,
            },
            RawRequest::ReloadConfig => Self::ReloadConfig,
            RawRequest::Quit => Self::Quit,
            RawRequest::Subscribe => Self::Subscribe,
        }
    }
}

impl<'de> Deserialize<'de> for Request {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let map = serde_json::Map::<String, serde_json::Value>::deserialize(deserializer)?;
        let raw: RawRequest = serde_json::from_value(serde_json::Value::Object(map.clone()))
            .map_err(serde::de::Error::custom)?;
        let req = Self::from(raw);

        // Serde's internally-tagged unit variant deserializer ignores unknown keys;
        // enforce `deny_unknown_fields` explicitly for unit variants as well.
        let is_unit_variant = matches!(
            req,
            Self::GetVersion
                | Self::GetStatus
                | Self::GetOutputs
                | Self::GetWindows
                | Self::GetWorkspaces
                | Self::GetFocusedWindow
                | Self::ToggleMaximize
                | Self::ToggleFullscreen
                | Self::UnminimizeLast
                | Self::MruPingPong
                | Self::NextWindow
                | Self::PreviousWindow
                | Self::ReloadConfig
                | Self::Quit
                | Self::Subscribe
        );
        if is_unit_variant {
            if let Some(extra) = map.keys().find(|k| k.as_str() != "cmd") {
                return Err(serde::de::Error::custom(format!(
                    "unknown field `{extra}` in request"
                )));
            }
        }

        Ok(req)
    }
}

/// Compositor-to-client IPC response message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    Ok,
    Version {
        protocol_version: u32,
        kanso_version: String,
    },
    Status {
        locked: bool,
        dpms_on: bool,
        caffeine: bool,
        output_mode: String,
    },
    Outputs {
        outputs: Vec<OutputInfo>,
    },
    Windows {
        windows: Vec<WindowInfo>,
    },
    Workspaces {
        workspaces: Vec<WorkspaceInfo>,
    },
    FocusedWindow {
        window: Option<WindowInfo>,
    },
    Error {
        message: String,
    },
}

/// Live streaming event emitted after a successful `Request::Subscribe`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    WindowFocusChanged {
        id: Option<u64>,
        app_id: Option<String>,
        title: Option<String>,
    },
    WindowOpened {
        window: WindowInfo,
    },
    WindowClosed {
        id: u64,
    },
    WorkspaceChanged {
        workspace: u8,
        previous: Option<u8>,
        output: Option<String>,
    },
    OutputChanged {
        outputs: Vec<OutputInfo>,
    },
    OutputHotplugged {
        name: String,
        is_internal: bool,
        connected: bool,
    },
    LockStateChanged {
        locked: bool,
    },
    ConfigReloaded {
        ok: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    CaffeineChanged {
        enabled: bool,
    },
    LaunchConfirmPending {
        app: String,
        timeout_ms: u64,
    },
}

/// Serialize a message as a single newline-delimited JSON frame.
pub fn encode_line<T: Serialize>(value: &T) -> Result<String, serde_json::Error> {
    let mut json = serde_json::to_string(value)?;
    json.push('\n');
    Ok(json)
}

/// Deserialize a single JSON line into `T`.
pub fn decode_line<T: DeserializeOwned>(line: &str) -> Result<T, serde_json::Error> {
    serde_json::from_str(line.trim_end_matches(['\r', '\n']))
}

/// Read one newline-delimited frame from `reader`, enforcing a hard `max_bytes` bound.
/// Returns `Ok(None)` on clean EOF before any bytes of the next frame arrive.
pub fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Option<String>, IpcError> {
    let mut buf = Vec::new();
    loop {
        let available = match reader.fill_buf() {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(IpcError::Io(err)),
        };

        if available.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            if buf.last() == Some(&b'\r') {
                buf.pop();
            }
            return Ok(Some(String::from_utf8(buf)?));
        }

        if let Some(newline_pos) = available.iter().position(|&b| b == b'\n') {
            let consume_len = newline_pos + 1;
            if buf.len().saturating_add(consume_len) > max_bytes {
                return Err(IpcError::MessageTooLarge { limit: max_bytes });
            }
            buf.extend_from_slice(&available[..newline_pos]);
            reader.consume(consume_len);
            if buf.last() == Some(&b'\r') {
                buf.pop();
            }
            return Ok(Some(String::from_utf8(buf)?));
        }

        if buf.len().saturating_add(available.len()) > max_bytes {
            return Err(IpcError::MessageTooLarge { limit: max_bytes });
        }
        buf.extend_from_slice(available);
        let consumed = available.len();
        reader.consume(consumed);
    }
}
