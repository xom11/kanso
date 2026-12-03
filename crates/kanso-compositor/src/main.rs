mod cli;
#[cfg(target_os = "linux")]
mod compositor;
mod config_path;

use std::process::ExitCode;

use clap::Parser;
use tracing_subscriber::EnvFilter;

use cli::{run_msg, run_validate, validate_target_path, Cli, Command};

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}

fn main() -> ExitCode {
    init_tracing();

    let cli = Cli::parse();

    match cli.command {
        Some(Command::Validate { ref path }) => {
            let target = validate_target_path(cli.config.as_deref(), path.as_deref());
            run_validate(&target)
        }
        Some(Command::Msg(args)) => run_msg(args),
        None => run_compositor(cli),
    }
}

#[cfg(target_os = "linux")]
fn run_compositor(cli: Cli) -> ExitCode {
    match compositor::run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            tracing::error!("{err:#}");
            eprintln!("error: {err:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn run_compositor(cli: Cli) -> ExitCode {
    let _ = cli;
    eprintln!(
        "error: the Kanso Wayland compositor requires Linux (DRM/KMS, udev, libinput, Wayland). \
         Only `kanso validate`, `kanso msg`, and `--version`/`--help` are available on {}.",
        std::env::consts::OS
    );
    ExitCode::FAILURE
}
