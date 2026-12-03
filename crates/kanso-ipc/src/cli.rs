use std::fmt::Write as _;
use std::io::Write as _;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{CommandFactory as _, FromArgMatches as _, Parser, Subcommand};

use crate::client::IpcClient;
use crate::protocol::{Request, Response};
use crate::socket::{default_socket_path, IpcError};

/// CLI arguments for `kanso msg <subcommand>`.
#[derive(Debug, Clone, PartialEq, Eq, Parser)]
#[command(name = "msg", about = "Send an IPC command to Kanso")]
pub struct MsgArgs {
    /// Emit machine-readable JSON output.
    #[arg(long, global = true)]
    pub json: bool,

    /// Override the Kanso IPC Unix socket path.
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

    /// Build a standalone [`clap::Command`] configured for the `kanso-msg` binary.
    pub fn standalone_command() -> clap::Command {
        Self::command()
            .name("kanso-msg")
            .bin_name("kanso-msg")
            .version(env!("CARGO_PKG_VERSION"))
    }

    /// Parse standalone `kanso-msg` arguments from an explicit argv iterator.
    pub fn try_parse_standalone_from<I, T>(itr: I) -> Result<Self, clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<std::ffi::OsString> + Clone,
    {
        let matches = Self::standalone_command().try_get_matches_from(itr)?;
        Self::from_arg_matches(&matches)
    }

    /// Parse standalone `kanso-msg` arguments from process `argv`, exiting on parse/help/version errors.
    pub fn parse_standalone() -> Self {
        match Self::try_parse_standalone_from(std::env::args_os()) {
            Ok(args) => args,
            Err(err) => err.exit(),
        }
    }
}

/// Subcommands supported by `kanso msg`.
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum MsgCommand {
    /// Query compositor and IPC protocol version.
    #[command(visible_alias = "version")]
    GetVersion,
    /// Query compositor lock, DPMS, caffeine, and output mode status.
    #[command(visible_alias = "status")]
    GetStatus,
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
    /// Restore the most recently minimized window.
    UnminimizeLast,
    /// Switch to the most recently used previous window.
    MruPingPong,
    /// Step forward through MRU windows.
    NextWindow,
    /// Step backward through MRU windows.
    PreviousWindow,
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
    /// Lock the session immediately (`--now` skips the fade timer).
    Lock {
        #[arg(long = "now")]
        skip_fade: bool,
    },
    /// Focus, cycle, toggle, or launch an application using Kanso's built-in launcher.
    LaunchApp {
        /// Candidate name or fallback chain (e.g. `"Brave || Brave Browser"`).
        chain: String,
        /// Override launch mode to `confirm` (press twice within timeout to launch).
        #[arg(long, conflicts_with_all = ["always", "never"])]
        confirm: bool,
        /// Override launch mode to `always` (launch immediately if not running).
        #[arg(long, conflicts_with_all = ["confirm", "never"])]
        always: bool,
        /// Override launch mode to `never` (focus/cycle existing windows only).
        #[arg(long, conflicts_with_all = ["confirm", "always"])]
        never: bool,
    },
    /// Reload configuration atomically.
    #[command(visible_alias = "reload")]
    ReloadConfig,
    /// Ask Kanso to exit cleanly.
    Quit,
    /// Subscribe to live compositor events (NDJSON stream).
    Subscribe,
}

impl MsgCommand {
    /// Convert this CLI subcommand into the wire [`Request`].
    pub fn into_request(self) -> Request {
        match self {
            Self::GetVersion => Request::GetVersion,
            Self::GetStatus => Request::GetStatus,
            Self::GetOutputs => Request::GetOutputs,
            Self::GetWindows => Request::GetWindows,
            Self::GetWorkspaces => Request::GetWorkspaces,
            Self::GetFocusedWindow => Request::GetFocusedWindow,
            Self::FocusWindow { id } => Request::FocusWindow { id },
            Self::CloseWindow { id } => Request::CloseWindow { id },
            Self::SnapWindow { edge } => Request::SnapWindow { edge },
            Self::ToggleMaximize => Request::ToggleMaximize,
            Self::ToggleFullscreen => Request::ToggleFullscreen,
            Self::UnminimizeLast => Request::UnminimizeLast,
            Self::MruPingPong => Request::MruPingPong,
            Self::NextWindow => Request::NextWindow,
            Self::PreviousWindow => Request::PreviousWindow,
            Self::GoToWorkspace { workspace } => Request::GoToWorkspace { workspace },
            Self::SendToWorkspace { workspace, follow } => {
                Request::SendToWorkspace { workspace, follow }
            }
            Self::SetOutputMode { mode } => Request::SetOutputMode { mode },
            Self::SetDpms { enabled } => Request::SetDpms { enabled },
            Self::SetCaffeine { enabled } => Request::SetCaffeine { enabled },
            Self::Lock { skip_fade } => Request::Lock { skip_fade },
            Self::LaunchApp {
                chain,
                confirm,
                always,
                never,
            } => {
                let candidates = chain
                    .split("||")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect();
                let launch_mode = if confirm {
                    Some("confirm".to_string())
                } else if always {
                    Some("always".to_string())
                } else if never {
                    Some("never".to_string())
                } else {
                    None
                };
                Request::LaunchApp {
                    candidates,
                    launch_mode,
                }
            }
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
            kanso_version,
        } => {
            let _ = write!(out, "kanso {kanso_version} (ipc v{protocol_version})");
        }
        Response::Status {
            locked,
            dpms_on,
            caffeine,
            output_mode,
        } => {
            let _ = write!(
                out,
                "locked={locked} dpms_on={dpms_on} caffeine={caffeine} output_mode={output_mode}"
            );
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

/// Execute `kanso msg` / standalone `kanso-msg` CLI against the compositor IPC socket.
pub fn run_msg(args: MsgArgs) -> ExitCode {
    let socket_path = args.socket.clone().unwrap_or_else(default_socket_path);

    let mut client = match IpcClient::connect(&socket_path) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::FAILURE;
        }
    };

    if matches!(args.command, MsgCommand::Subscribe) {
        let stream = match client.subscribe() {
            Ok(s) => s,
            Err(err) => {
                eprintln!("error: {err}");
                return ExitCode::FAILURE;
            }
        };

        let mut stdout = std::io::stdout().lock();
        for item in stream {
            match item {
                Ok(event) => match serde_json::to_string(&event) {
                    Ok(line) => {
                        if let Err(err) = writeln!(stdout, "{line}") {
                            eprintln!("error: failed writing event to stdout: {err}");
                            return ExitCode::FAILURE;
                        }
                        if let Err(err) = stdout.flush() {
                            eprintln!("error: failed flushing stdout: {err}");
                            return ExitCode::FAILURE;
                        }
                    }
                    Err(err) => {
                        eprintln!("error: failed serializing event: {err}");
                        return ExitCode::FAILURE;
                    }
                },
                Err(err) => {
                    eprintln!("error: {err}");
                    return ExitCode::FAILURE;
                }
            }
        }
        return ExitCode::SUCCESS;
    }

    let request = args.to_request();
    let response = match client.send(&request) {
        Ok(resp) => resp,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::FAILURE;
        }
    };

    match format_response(&response, args.json) {
        Ok(formatted) => {
            if matches!(response, Response::Error { .. }) {
                eprintln!("{formatted}");
                ExitCode::FAILURE
            } else {
                println!("{formatted}");
                ExitCode::SUCCESS
            }
        }
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}
