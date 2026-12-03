mod cli;
#[cfg(target_os = "linux")]
mod compositor;
mod config_path;
mod desktop;

use std::process::ExitCode;

use clap::Parser;
use tracing_subscriber::EnvFilter;

use cli::{run_launcher, run_msg, run_validate, validate_target_path, Cli, Command};

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    if cli.command.is_none() || std::env::var_os("RUST_LOG").is_some() {
        init_tracing();
    }

    match cli.command {
        Some(Command::Validate { ref path }) => {
            let target = validate_target_path(cli.config.as_deref(), path.as_deref());
            run_validate(&target)
        }
        Some(Command::Msg(args)) => run_msg(args),
        Some(Command::Launcher(args)) => run_launcher(args),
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
         Only `kanso validate`, `kanso msg`, `kanso launcher`, and `--version`/`--help` are available on {}.",
        std::env::consts::OS
    );
    ExitCode::FAILURE
}
