use std::fmt::Write as _;
use std::path::PathBuf;

use clap::{Parser, Subcommand};

use crate::protocol::{Request, Response};
use crate::socket::IpcError;

/// CLI arguments for `cairn msg <subcommand>`.
#[derive(Debug, Clone, PartialEq, Eq, Parser)]
#[command(name = "msg", about = "Send an IPC command to Cairn")]
pub struct MsgArgs {
    /// Emit machine-readable JSON output.
    #[arg(long, global = true)]
    pub json: bool,

    /// Override the Cairn IPC Unix socket path.
    #[arg(long, value_name = "PATH", global = true)]
    pub socket: Option<PathBuf>,

    #[command(subcommand)]
    pub command: MsgCommand,
}

impl MsgArgs {
    /// Convert the parsed CLI arguments into an IPC [`Request`].
    pub fn to_request(&self) -> Request {
        self.command.clone().into_request()
    }
}

/// Subcommands supported by `cairn msg`.
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum MsgCommand {
    /// Query compositor and IPC protocol version.
    #[command(visible_alias = "version")]
    GetVersion,
    /// List outputs and their geometry/DPMS state.
    #[command(visible_alias = "outputs")]
    GetOutputs,
    /// List tracked windows.
    #[command(visible_alias = "windows")]
    GetWindows,
    /// List workspaces.
    #[command(visible_alias = "workspaces")]
    GetWorkspaces,
    /// Query the currently focused window, if any.
    #[command(visible_alias = "focused")]
    GetFocusedWindow,
    /// Focus a window by ID.
    FocusWindow { id: u64 },
    /// Close a window by ID (or the focused window if omitted).
    CloseWindow { id: Option<u64> },
    /// Snap the focused window to a screen edge.
    SnapWindow {
        #[arg(value_parser = ["left", "right", "up", "down"])]
        edge: String,
    },
    /// Toggle maximize on the focused window.
    ToggleMaximize,
    /// Toggle fullscreen on the focused window.
    ToggleFullscreen,
    /// Switch to the most recently used previous window.
    MruPingPong,
    /// Switch active workspace (1-based).
    GoToWorkspace { workspace: u8 },
    /// Move the focused window to another workspace (1-based).
    SendToWorkspace {
        workspace: u8,
        #[arg(long)]
        follow: bool,
    },
    /// Set multi-monitor output mode (`extend`, `external`, or `internal`).
    SetOutputMode {
        #[arg(value_parser = ["extend", "external", "internal"])]
        mode: String,
    },
    /// Turn display power (DPMS) on or off (`on`/`off`/`true`/`false`).
    SetDpms {
        #[arg(action = clap::ArgAction::Set, value_parser = parse_on_off, value_name = "on|off")]
        enabled: bool,
    },
    /// Set or toggle caffeine mode (`on`/`off`, or omit to toggle).
    SetCaffeine {
        #[arg(action = clap::ArgAction::Set, value_parser = parse_on_off, value_name = "on|off")]
        enabled: Option<bool>,
    },
    /// Reload configuration atomically.
    #[command(visible_alias = "reload")]
    ReloadConfig,
    /// Ask Cairn to exit cleanly.
    Quit,
    /// Subscribe to live compositor events (NDJSON stream).
    Subscribe,
}

impl MsgCommand {
    /// Convert this CLI subcommand into the wire [`Request`].
    pub fn into_request(self) -> Request {
        match self {
            Self::GetVersion => Request::GetVersion,
            Self::GetOutputs => Request::GetOutputs,
            Self::GetWindows => Request::GetWindows,
            Self::GetWorkspaces => Request::GetWorkspaces,
            Self::GetFocusedWindow => Request::GetFocusedWindow,
            Self::FocusWindow { id } => Request::FocusWindow { id },
            Self::CloseWindow { id } => Request::CloseWindow { id },
            Self::SnapWindow { edge } => Request::SnapWindow { edge },
            Self::ToggleMaximize => Request::ToggleMaximize,
            Self::ToggleFullscreen => Request::ToggleFullscreen,
            Self::MruPingPong => Request::MruPingPong,
            Self::GoToWorkspace { workspace } => Request::GoToWorkspace { workspace },
            Self::SendToWorkspace { workspace, follow } => {
                Request::SendToWorkspace { workspace, follow }
            }
            Self::SetOutputMode { mode } => Request::SetOutputMode { mode },
            Self::SetDpms { enabled } => Request::SetDpms { enabled },
            Self::SetCaffeine { enabled } => Request::SetCaffeine { enabled },
            Self::ReloadConfig => Request::ReloadConfig,
            Self::Quit => Request::Quit,
            Self::Subscribe => Request::Subscribe,
        }
    }
}

fn parse_on_off(raw: &str) -> Result<bool, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "on" | "true" | "1" | "yes" => Ok(true),
        "off" | "false" | "0" | "no" => Ok(false),
        _ => Err(format!(
            "expected boolean (`on`/`off`, `true`/`false`, `1`/`0`), got `{raw}`"
        )),
    }
}

/// Format an IPC [`Response`] for terminal display (`json = false`) or machine JSON (`json = true`).
pub fn format_response(response: &Response, json: bool) -> Result<String, IpcError> {
    if json {
        return Ok(serde_json::to_string_pretty(response)?);
    }

    let mut out = String::new();
    match response {
        Response::Ok => out.push_str("ok"),
        Response::Version {
            protocol_version,
            cairn_version,
        } => {
            let _ = write!(out, "cairn {cairn_version} (ipc v{protocol_version})");
        }
        Response::Outputs { outputs } => {
            if outputs.is_empty() {
                out.push_str("no outputs");
            } else {
                for (i, o) in outputs.iter().enumerate() {
                    if i > 0 {
                        out.push('\n');
                    }
                    let _ = write!(
                        out,
                        "{}: {}x{}@{}mHz scale={} pos=({},{}) enabled={} dpms={} focused={}",
                        o.name,
                        o.width,
                        o.height,
                        o.refresh_mhz,
                        o.scale,
                        o.x,
                        o.y,
                        o.enabled,
                        o.dpms_on,
                        o.focused
                    );
                }
            }
        }
        Response::Windows { windows } => {
            if windows.is_empty() {
                out.push_str("no windows");
            } else {
                for (i, w) in windows.iter().enumerate() {
                    if i > 0 {
                        out.push('\n');
                    }
                    let _ = write!(
                        out,
                        "[{}] ws={} app_id={} title={:?} {}x{}+{},{} focused={}",
                        w.id,
                        w.workspace,
                        w.app_id,
                        w.title,
                        w.width,
                        w.height,
                        w.x,
                        w.y,
                        w.focused
                    );
                }
            }
        }
        Response::Workspaces { workspaces } => {
            if workspaces.is_empty() {
                out.push_str("no workspaces");
            } else {
                for (i, ws) in workspaces.iter().enumerate() {
                    if i > 0 {
                        out.push('\n');
                    }
                    let _ = write!(
                        out,
                        "ws {} ({}): windows={} focused={}",
                        ws.id, ws.name, ws.window_count, ws.focused
                    );
                }
            }
        }
        Response::FocusedWindow { window } => match window {
            Some(w) => {
                let _ = write!(
                    out,
                    "[{}] ws={} app_id={} title={:?}",
                    w.id, w.workspace, w.app_id, w.title
                );
            }
            None => out.push_str("none"),
        },
        Response::Error { message } => {
            let _ = write!(out, "error: {message}");
        }
    }
    Ok(out)
}
