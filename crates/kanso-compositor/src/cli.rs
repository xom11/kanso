use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use kanso_config::{format_errors, load_and_validate};
use kanso_ipc::{format_response, IpcClient, MsgArgs, MsgCommand, Response};

use crate::config_path::resolve_config_path;

/// Kanso — modern stacking Wayland compositor.
#[derive(Debug, Clone, Parser)]
#[command(
    name = "kanso",
    version = env!("KANSO_VERSION_STRING"),
    about = "Modern stacking Wayland compositor"
)]
pub struct Cli {
    /// Path to configuration TOML file.
    #[arg(short = 'c', long = "config", value_name = "PATH", global = true)]
    pub config: Option<PathBuf>,

    /// Run headless Wayland + IPC backend (no GPU/TTY required).
    #[arg(long, conflicts_with_all = ["winit", "drm"])]
    pub headless: bool,

    /// Run nested inside an existing Wayland/X11 compositor using winit.
    #[arg(long, conflicts_with_all = ["headless", "drm"])]
    pub winit: bool,

    /// Run directly on DRM/KMS hardware (TTY / seat session).
    #[arg(long, conflicts_with_all = ["headless", "winit"])]
    pub drm: bool,

    /// Optional automatic exit timeout in milliseconds (primarily for headless testing).
    #[arg(long, value_name = "MS")]
    pub exit_after_ms: Option<u64>,

    #[command(subcommand)]
    pub command: Option<Command>,
}

/// Top-level subcommands for `kanso`.
#[derive(Debug, Clone, Subcommand)]
pub enum Command {
    /// Load and strictly validate a Kanso configuration file.
    Validate {
        /// Optional path to the config file (falls back to `--config` or XDG default).
        path: Option<PathBuf>,
    },
    /// Send an IPC request to a running Kanso instance.
    Msg(MsgArgs),
}

/// Execute `kanso validate`.
pub fn run_validate(path: &Path) -> ExitCode {
    match load_and_validate(path) {
        Ok(validated) => {
            println!(
                "valid: {} ({} file(s), {} keybind(s), {} window rule(s))",
                path.display(),
                validated.loaded_files.len(),
                validated.keybinds.len(),
                validated.window_rules.len()
            );
            ExitCode::SUCCESS
        }
        Err(errors) => {
            eprintln!("{}", format_errors(&errors));
            ExitCode::FAILURE
        }
    }
}

/// Resolve the effective path for `kanso validate`.
pub fn validate_target_path(cli_config: Option<&Path>, positional: Option<&Path>) -> PathBuf {
    match positional {
        Some(p) => p.to_path_buf(),
        None => resolve_config_path(cli_config),
    }
}

/// Execute `kanso msg`.
pub fn run_msg(args: MsgArgs) -> ExitCode {
    let socket_path = args
        .socket
        .clone()
        .unwrap_or_else(kanso_ipc::default_socket_path);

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

#[cfg(test)]
mod tests {
    use clap::Parser;
    use kanso_ipc::MsgCommand;

    use super::*;

    #[test]
    fn cli_parses_validate_positional_and_flag() {
        let pos = Cli::try_parse_from(["kanso", "validate", "examples/config.toml"]).unwrap();
        match pos.command {
            Some(Command::Validate { path }) => {
                assert_eq!(path.as_deref(), Some(Path::new("examples/config.toml")));
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let flag =
            Cli::try_parse_from(["kanso", "validate", "--config", "examples/config.toml"]).unwrap();
        assert_eq!(
            flag.config.as_deref(),
            Some(Path::new("examples/config.toml"))
        );
        match flag.command {
            Some(Command::Validate { path }) => {
                assert!(path.is_none());
                assert_eq!(
                    validate_target_path(flag.config.as_deref(), path.as_deref()),
                    Path::new("examples/config.toml")
                );
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn cli_parses_msg_subcommand_and_json_flag() {
        let cli = Cli::try_parse_from(["kanso", "msg", "--json", "get-outputs"]).unwrap();
        match cli.command {
            Some(Command::Msg(msg)) => {
                assert!(msg.json);
                assert_eq!(msg.command, MsgCommand::GetOutputs);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn cli_parses_headless_and_rejects_conflicting_backends() {
        let cli = Cli::try_parse_from(["kanso", "--headless", "--exit-after-ms", "500"]).unwrap();
        assert!(cli.headless);
        assert!(!cli.winit);
        assert!(!cli.drm);
        assert_eq!(cli.exit_after_ms, Some(500));

        assert!(Cli::try_parse_from(["kanso", "--headless", "--winit"]).is_err());
        assert!(Cli::try_parse_from(["kanso", "--winit", "--drm"]).is_err());
        assert!(Cli::try_parse_from(["kanso", "--headless", "--drm"]).is_err());
    }
}
