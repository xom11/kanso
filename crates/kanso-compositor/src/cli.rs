use std::fmt::Write as _;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use kanso_config::{format_errors, load_and_validate};
use kanso_ipc::{format_response, IpcClient, MsgArgs, MsgCommand, Response};
use serde::Serialize;

use crate::config_path::resolve_config_path;
use crate::desktop::{DesktopCatalog, DesktopEntry, MatchTier, ResolvedApp};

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
    /// Inspect discovered `.desktop` entries and test candidate resolution.
    Launcher(LauncherArgs),
}

/// CLI arguments for `kanso launcher <subcommand>`.
#[derive(Debug, Clone, PartialEq, Eq, Parser)]
#[command(
    name = "launcher",
    about = "Inspect discovered desktop entries and test candidate resolution"
)]
pub struct LauncherArgs {
    /// Emit machine-readable JSON output.
    #[arg(long, global = true)]
    pub json: bool,

    #[command(subcommand)]
    pub command: LauncherCommand,
}

/// Subcommands supported by `kanso launcher`.
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum LauncherCommand {
    /// Resolve a candidate name or `||` fallback chain against `.desktop` entries and `PATH`.
    Resolve {
        /// Candidate name or fallback chain (e.g. `"Brave || Brave Browser"`).
        chain: String,
    },
    /// List discovered `.desktop` application entries.
    List {
        /// Include hidden `NoDisplay=true` entries (e.g., browser PWAs).
        #[arg(long)]
        all: bool,
    },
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

/// Execute `kanso launcher`.
pub fn run_launcher(args: LauncherArgs) -> ExitCode {
    let catalog = DesktopCatalog::discover();
    run_launcher_with_catalog(args, &catalog)
}

#[derive(Serialize)]
struct ResolveCandidateRow<'a> {
    candidate: &'a str,
    resolved: Option<&'a ResolvedApp>,
}

#[derive(Serialize)]
struct ResolveOutput<'a> {
    chain: &'a str,
    selected: Option<&'a ResolvedApp>,
    candidates: Vec<ResolveCandidateRow<'a>>,
}

fn match_tier_label(tier: MatchTier) -> &'static str {
    match tier {
        MatchTier::ExactId => "ExactId",
        MatchTier::ExactName => "ExactName",
        MatchTier::ExactWmClass => "ExactWmClass",
        MatchTier::ExactExec => "ExactExec",
        MatchTier::PrefixName => "PrefixName",
        MatchTier::SubstringName => "SubstringName",
        MatchTier::PathExecutable => "PathExecutable",
    }
}

fn run_launcher_with_catalog(args: LauncherArgs, catalog: &DesktopCatalog) -> ExitCode {
    match args.command {
        LauncherCommand::Resolve { chain } => {
            let candidates: Vec<&str> = chain
                .split("||")
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();

            let mut resolved_pairs: Vec<(&str, Option<ResolvedApp>)> =
                Vec::with_capacity(candidates.len());
            let mut selected_idx: Option<usize> = None;

            for (idx, cand) in candidates.iter().enumerate() {
                let res = catalog.resolve_candidate(cand);
                if selected_idx.is_none() && res.is_some() {
                    selected_idx = Some(idx);
                }
                resolved_pairs.push((cand, res));
            }

            let output = format_resolve_output(&chain, &resolved_pairs, selected_idx, args.json);
            match output {
                Ok(text) => {
                    println!("{text}");
                    if selected_idx.is_some() {
                        ExitCode::SUCCESS
                    } else {
                        ExitCode::FAILURE
                    }
                }
                Err(err) => {
                    eprintln!("error: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        LauncherCommand::List { all } => {
            let entries: Vec<&DesktopEntry> = catalog
                .entries()
                .iter()
                .filter(|entry| all || !entry.no_display)
                .collect();

            match format_list_output(&entries, args.json) {
                Ok(text) => {
                    println!("{text}");
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("error: {err}");
                    ExitCode::FAILURE
                }
            }
        }
    }
}

fn format_resolve_output(
    chain: &str,
    resolved_pairs: &[(&str, Option<ResolvedApp>)],
    selected_idx: Option<usize>,
    json: bool,
) -> Result<String, serde_json::Error> {
    if json {
        let selected = selected_idx.and_then(|idx| resolved_pairs[idx].1.as_ref());
        let candidates = resolved_pairs
            .iter()
            .map(|(cand, res)| ResolveCandidateRow {
                candidate: cand,
                resolved: res.as_ref(),
            })
            .collect();
        let payload = ResolveOutput {
            chain,
            selected,
            candidates,
        };
        return serde_json::to_string_pretty(&payload);
    }

    if resolved_pairs.is_empty() {
        return Ok("no candidates provided".to_string());
    }

    let mut out = String::new();
    let _ = writeln!(
        out,
        "{:<3} {:<24} {:<15} {:<28} {:<24} ARGV",
        "SEL", "CANDIDATE", "TIER", "ID", "NAME"
    );
    for (idx, (cand, res)) in resolved_pairs.iter().enumerate() {
        let marker = if Some(idx) == selected_idx { "*" } else { "" };
        match res {
            Some(app) => {
                let _ = writeln!(
                    out,
                    "{:<3} {:<24} {:<15} {:<28} {:<24} {}",
                    marker,
                    cand,
                    match_tier_label(app.tier),
                    app.id,
                    app.name,
                    app.argv.join(" ")
                );
            }
            None => {
                let _ = writeln!(
                    out,
                    "{:<3} {:<24} {:<15} {:<28} {:<24} -",
                    "", cand, "-", "-", "(unresolved)"
                );
            }
        }
    }
    Ok(out.trim_end().to_string())
}

fn format_list_output(entries: &[&DesktopEntry], json: bool) -> Result<String, serde_json::Error> {
    if json {
        return serde_json::to_string_pretty(entries);
    }

    if entries.is_empty() {
        return Ok("no desktop entries found".to_string());
    }

    let mut out = String::new();
    let _ = writeln!(
        out,
        "{:<32} {:<24} {:<10} {:<5} {:<24} EXEC",
        "STEM", "NAME", "NO_DISPLAY", "PWA", "WM_CLASS"
    );
    for entry in entries {
        let _ = writeln!(
            out,
            "{:<32} {:<24} {:<10} {:<5} {:<24} {}",
            entry.stem,
            entry.name,
            entry.no_display,
            entry.is_browser_app_mode,
            entry.startup_wm_class.as_deref().unwrap_or("-"),
            entry.argv.join(" ")
        );
    }
    Ok(out.trim_end().to_string())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    use clap::Parser;
    use kanso_ipc::MsgCommand;

    use super::*;

    static NEXT_CLI_TEST_ID: AtomicU64 = AtomicU64::new(1);

    struct TestDesktopDir(PathBuf);

    impl TestDesktopDir {
        fn new() -> Self {
            let id = NEXT_CLI_TEST_ID.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("kanso-cli-test-{}-{id}", std::process::id()));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn write(&self, name: &str, content: &str) {
            fs::write(self.0.join(name), content).unwrap();
        }
    }

    impl Drop for TestDesktopDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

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
    fn cli_parses_launcher_resolve_and_list_subcommands() {
        let resolve = Cli::try_parse_from([
            "kanso",
            "launcher",
            "resolve",
            "Brave || Brave Browser",
            "--json",
        ])
        .unwrap();
        match resolve.command {
            Some(Command::Launcher(args)) => {
                assert!(args.json);
                assert_eq!(
                    args.command,
                    LauncherCommand::Resolve {
                        chain: "Brave || Brave Browser".to_string(),
                    }
                );
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let list = Cli::try_parse_from(["kanso", "launcher", "--json", "list", "--all"]).unwrap();
        match list.command {
            Some(Command::Launcher(args)) => {
                assert!(args.json);
                assert_eq!(args.command, LauncherCommand::List { all: true });
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let list_default = Cli::try_parse_from(["kanso", "launcher", "list"]).unwrap();
        match list_default.command {
            Some(Command::Launcher(args)) => {
                assert!(!args.json);
                assert_eq!(args.command, LauncherCommand::List { all: false });
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn launcher_cli_resolve_and_list_format_and_exit_codes() {
        let dir = TestDesktopDir::new();
        dir.write(
            "brave-browser.desktop",
            "[Desktop Entry]\nType=Application\nName=Brave Web Browser\nExec=brave %U\n",
        );
        dir.write(
            "hidden-pwa.desktop",
            "[Desktop Entry]\nType=Application\nName=Example PWA\nExec=brave --app-id=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\nNoDisplay=true\n",
        );
        let cat = DesktopCatalog::from_dirs(vec![dir.0.clone()]);

        // List excludes NoDisplay by default, includes with --all.
        let visible_only: Vec<&DesktopEntry> =
            cat.entries().iter().filter(|e| !e.no_display).collect();
        assert_eq!(visible_only.len(), 1);
        let all_entries: Vec<&DesktopEntry> = cat.entries().iter().collect();
        assert_eq!(all_entries.len(), 2);

        let list_json = format_list_output(&all_entries, true).unwrap();
        let parsed_list: serde_json::Value = serde_json::from_str(&list_json).unwrap();
        assert_eq!(parsed_list.as_array().unwrap().len(), 2);

        // Resolve chain returns SUCCESS when at least one candidate resolves.
        let ok_code = run_launcher_with_catalog(
            LauncherArgs {
                json: true,
                command: LauncherCommand::Resolve {
                    chain: "MissingAppXYZ || Brave".to_string(),
                },
            },
            &cat,
        );
        assert_eq!(ok_code, ExitCode::SUCCESS);

        // Resolve chain returns FAILURE when nothing resolves.
        let fail_code = run_launcher_with_catalog(
            LauncherArgs {
                json: false,
                command: LauncherCommand::Resolve {
                    chain: "MissingAppXYZ || AlsoMissingXYZ".to_string(),
                },
            },
            &cat,
        );
        assert_eq!(fail_code, ExitCode::FAILURE);

        let pairs = vec![
            ("MissingAppXYZ", cat.resolve_candidate("MissingAppXYZ")),
            ("Brave", cat.resolve_candidate("Brave")),
        ];
        let resolve_json =
            format_resolve_output("MissingAppXYZ || Brave", &pairs, Some(1), true).unwrap();
        let parsed_resolve: serde_json::Value = serde_json::from_str(&resolve_json).unwrap();
        assert_eq!(parsed_resolve["selected"]["id"], "brave-browser");
        assert!(parsed_resolve["candidates"][0]["resolved"].is_null());
        assert_eq!(
            parsed_resolve["candidates"][1]["resolved"]["tier"],
            "ExactExec"
        );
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
