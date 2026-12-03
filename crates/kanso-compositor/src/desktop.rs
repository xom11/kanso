use std::collections::HashSet;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use kanso_config::expand_tilde;
use serde::Serialize;

const CATALOG_TTL: Duration = Duration::from_secs(30);
const MAX_SCAN_DEPTH: usize = 4;
const TERMINAL_FALLBACKS: &[&str] = &["kitty", "foot", "alacritty", "wezterm", "xterm"];
const FIELD_CODE_ARGS: &[&str] = &[
    "%f", "%F", "%u", "%U", "%d", "%D", "%n", "%N", "%i", "%c", "%k", "%v", "%m",
];

/// Parsed freedesktop `.desktop` application entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DesktopEntry {
    pub stem: String,
    pub name: String,
    pub startup_wm_class: Option<String>,
    pub exec_raw: String,
    pub argv: Vec<String>,
    pub exec_basename: Option<String>,
    pub working_dir: Option<PathBuf>,
    pub terminal: bool,
    pub no_display: bool,
    pub is_browser_app_mode: bool,
    pub desktop_file: PathBuf,
}

/// Resolution tier by which a candidate matched a [`DesktopEntry`] or `PATH` binary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum MatchTier {
    ExactId,
    ExactName,
    ExactWmClass,
    ExactExec,
    PrefixName,
    SubstringName,
    PathExecutable,
}

/// Resolved application ready to launch or match against running windows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResolvedApp {
    pub id: String,
    pub name: String,
    pub startup_wm_class: Option<String>,
    pub exec_basename: Option<String>,
    pub argv: Vec<String>,
    pub working_dir: Option<PathBuf>,
    pub is_browser_app_mode: bool,
    pub tier: MatchTier,
    pub desktop_file: Option<PathBuf>,
}

/// Freedesktop `.desktop` catalog and candidate resolver.
#[derive(Debug, Clone)]
pub struct DesktopCatalog {
    scan_dirs: Vec<PathBuf>,
    entries: Vec<DesktopEntry>,
    dir_mtimes: Vec<Option<SystemTime>>,
    last_scanned: Instant,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    dirty: bool,
    path_env: Option<OsString>,
    terminal_env: Option<String>,
}

impl Default for DesktopCatalog {
    fn default() -> Self {
        Self::discover()
    }
}

impl DesktopCatalog {
    /// Discover `.desktop` entries across XDG, NixOS, and standard system directories.
    pub fn discover() -> Self {
        let scan_dirs = default_scan_dirs();
        Self::from_dirs(scan_dirs)
    }

    /// Build a catalog from an explicit ordered list of `applications` directories.
    pub fn from_dirs(dirs: Vec<PathBuf>) -> Self {
        let path_env = env::var_os("PATH");
        let terminal_env = env::var("TERMINAL").ok();
        Self::from_dirs_with_env(dirs, path_env, terminal_env)
    }

    fn from_dirs_with_env(
        dirs: Vec<PathBuf>,
        path_env: Option<OsString>,
        terminal_env: Option<String>,
    ) -> Self {
        let scan_dirs = deduplicate_dirs(dirs);
        let mut catalog = Self {
            scan_dirs,
            entries: Vec::new(),
            dir_mtimes: Vec::new(),
            last_scanned: Instant::now(),
            dirty: false,
            path_env,
            terminal_env,
        };
        catalog.reload();
        catalog
    }

    /// Reload catalog entries if invalidated, a scanned directory mtime changed, or 30s elapsed.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn refresh_if_stale(&mut self) {
        if self.dirty || self.last_scanned.elapsed() >= CATALOG_TTL {
            self.path_env = env::var_os("PATH");
            self.terminal_env = env::var("TERMINAL").ok();
            self.reload();
            return;
        }

        let current_mtimes = collect_dir_mtimes(&self.scan_dirs);
        if current_mtimes != self.dir_mtimes {
            self.path_env = env::var_os("PATH");
            self.terminal_env = env::var("TERMINAL").ok();
            self.reload();
        }
    }

    /// Mark the catalog dirty so the next refresh forces a full directory rescan.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn invalidate(&mut self) {
        self.dirty = true;
    }

    /// Return all parsed `.desktop` entries in discovery precedence order.
    pub fn entries(&self) -> &[DesktopEntry] {
        &self.entries
    }

    /// Resolve a single candidate string against the catalog and `PATH`.
    pub fn resolve_candidate(&self, candidate: &str) -> Option<ResolvedApp> {
        let trimmed = candidate.trim();
        if trimmed.is_empty() {
            return None;
        }

        let needle_lower = trimmed.to_ascii_lowercase();
        let needle_id = needle_lower
            .strip_suffix(".desktop")
            .unwrap_or(&needle_lower);

        // 1. Exact stem match (case-insensitive, stripping optional `.desktop` suffix).
        if let Some(entry) = self
            .entries
            .iter()
            .find(|e| e.stem.to_ascii_lowercase() == needle_id)
        {
            return Some(resolved_from_entry(entry, MatchTier::ExactId));
        }

        // 2. Exact `Name=` match (case-insensitive).
        if let Some(entry) = self
            .entries
            .iter()
            .find(|e| e.name.to_ascii_lowercase() == needle_lower)
        {
            return Some(resolved_from_entry(entry, MatchTier::ExactName));
        }

        // 3. Exact `StartupWMClass=` match (case-insensitive).
        if let Some(entry) = self.entries.iter().find(|e| {
            e.startup_wm_class
                .as_ref()
                .is_some_and(|wm| wm.to_ascii_lowercase() == needle_lower)
        }) {
            return Some(resolved_from_entry(entry, MatchTier::ExactWmClass));
        }

        // 4. Exact `exec_basename` match (skipping browser `--app-id=` / `--app=` PWAs).
        if let Some(entry) = self.entries.iter().find(|e| {
            !e.is_browser_app_mode
                && e.exec_basename
                    .as_ref()
                    .is_some_and(|eb| eb == &needle_lower)
        }) {
            return Some(resolved_from_entry(entry, MatchTier::ExactExec));
        }

        // 5. Prefix `Name=` match (shortest `name.len()`, then `stem`).
        let mut prefix_matches: Vec<&DesktopEntry> = self
            .entries
            .iter()
            .filter(|e| e.name.to_ascii_lowercase().starts_with(&needle_lower))
            .collect();
        if !prefix_matches.is_empty() {
            prefix_matches
                .sort_by(|a, b| a.name.len().cmp(&b.name.len()).then(a.stem.cmp(&b.stem)));
            return Some(resolved_from_entry(
                prefix_matches[0],
                MatchTier::PrefixName,
            ));
        }

        // 6. Substring `Name=` match (shortest `name.len()`, then `stem`).
        let mut substring_matches: Vec<&DesktopEntry> = self
            .entries
            .iter()
            .filter(|e| e.name.to_ascii_lowercase().contains(&needle_lower))
            .collect();
        if !substring_matches.is_empty() {
            substring_matches
                .sort_by(|a, b| a.name.len().cmp(&b.name.len()).then(a.stem.cmp(&b.stem)));
            return Some(resolved_from_entry(
                substring_matches[0],
                MatchTier::SubstringName,
            ));
        }

        // 7. Direct executable fallback in `PATH` (no whitespace, no `!` Windows AUMIDs, no relative path).
        if !trimmed.chars().any(char::is_whitespace)
            && !trimmed.contains('!')
            && is_safe_program_name(trimmed)
            && executable_in_path_env(trimmed, self.path_env.as_deref())
        {
            let resolved_prog = if trimmed.starts_with("~/") {
                expand_tilde(trimmed).to_string_lossy().into_owned()
            } else {
                trimmed.to_string()
            };
            let display = Path::new(trimmed)
                .file_name()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(trimmed)
                .to_string();
            let id = display.to_ascii_lowercase();
            return Some(ResolvedApp {
                id: id.clone(),
                name: display,
                startup_wm_class: None,
                exec_basename: Some(id),
                argv: vec![resolved_prog],
                working_dir: None,
                is_browser_app_mode: false,
                tier: MatchTier::PathExecutable,
                desktop_file: None,
            });
        }

        None
    }

    /// Resolve the first matching candidate from an ordered fallback chain.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn resolve_chain(&self, candidates: &[String]) -> Option<ResolvedApp> {
        for cand in candidates {
            if let Some(resolved) = self.resolve_candidate(cand) {
                return Some(resolved);
            }
        }
        None
    }

    fn reload(&mut self) {
        let mut entries = Vec::new();
        let mut seen_stems = HashSet::new();

        for dir in &self.scan_dirs {
            if !dir.is_dir() {
                continue;
            }
            let mut visited_dirs = HashSet::new();
            scan_applications_dir(
                dir,
                dir,
                0,
                &mut visited_dirs,
                &mut seen_stems,
                &mut entries,
                self.path_env.as_deref(),
                self.terminal_env.as_deref(),
            );
        }

        self.entries = entries;
        self.dir_mtimes = collect_dir_mtimes(&self.scan_dirs);
        self.last_scanned = Instant::now();
        self.dirty = false;
    }
}

fn resolved_from_entry(entry: &DesktopEntry, tier: MatchTier) -> ResolvedApp {
    ResolvedApp {
        id: entry.stem.clone(),
        name: entry.name.clone(),
        startup_wm_class: entry.startup_wm_class.clone(),
        exec_basename: entry.exec_basename.clone(),
        argv: entry.argv.clone(),
        working_dir: entry.working_dir.clone(),
        is_browser_app_mode: entry.is_browser_app_mode,
        tier,
        desktop_file: Some(entry.desktop_file.clone()),
    }
}

/// Build the default freedesktop + NixOS application directory scan list.
pub fn default_scan_dirs() -> Vec<PathBuf> {
    let xdg_data_home = env::var_os("XDG_DATA_HOME");
    let home = env::var_os("HOME");
    let xdg_data_dirs = env::var_os("XDG_DATA_DIRS");
    let user = env::var("USER").ok();

    build_scan_dirs(
        xdg_data_home.as_deref(),
        home.as_deref(),
        xdg_data_dirs.as_deref(),
        user.as_deref(),
    )
}

fn build_scan_dirs(
    xdg_data_home: Option<&OsStr>,
    home: Option<&OsStr>,
    xdg_data_dirs: Option<&OsStr>,
    user: Option<&str>,
) -> Vec<PathBuf> {
    let mut dirs = Vec::new();

    // 1. `$XDG_DATA_HOME/applications` (fallback `$HOME/.local/share/applications`).
    if let Some(data_home) = xdg_data_home.filter(|v| !v.is_empty()) {
        dirs.push(PathBuf::from(data_home).join("applications"));
    } else if let Some(home_dir) = home.filter(|v| !v.is_empty()) {
        dirs.push(
            PathBuf::from(home_dir)
                .join(".local")
                .join("share")
                .join("applications"),
        );
    }

    // 2. Each dir in `$XDG_DATA_DIRS` + `/applications`.
    if let Some(data_dirs) = xdg_data_dirs.filter(|v| !v.is_empty()) {
        for base in env::split_paths(data_dirs) {
            if !base.as_os_str().is_empty() {
                dirs.push(base.join("applications"));
            }
        }
    }

    // 3. NixOS profile paths and standard system fallback paths.
    if let Some(username) = user.map(str::trim).filter(|u| !u.is_empty()) {
        dirs.push(
            PathBuf::from("/etc/profiles/per-user")
                .join(username)
                .join("share")
                .join("applications"),
        );
    }
    if let Some(home_dir) = home.filter(|v| !v.is_empty()) {
        dirs.push(
            PathBuf::from(home_dir)
                .join(".nix-profile")
                .join("share")
                .join("applications"),
        );
    }
    dirs.push(PathBuf::from("/run/current-system/sw/share/applications"));
    dirs.push(PathBuf::from("/usr/local/share/applications"));
    dirs.push(PathBuf::from("/usr/share/applications"));

    deduplicate_dirs(dirs)
}

fn deduplicate_dirs(dirs: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut out = Vec::with_capacity(dirs.len());
    let mut seen = HashSet::new();
    for dir in dirs {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let normalized: PathBuf = dir.components().collect();
        if seen.insert(normalized.clone()) {
            out.push(normalized);
        }
    }
    out
}

fn collect_dir_mtimes(dirs: &[PathBuf]) -> Vec<Option<SystemTime>> {
    dirs.iter()
        .map(|d| fs::metadata(d).ok().and_then(|m| m.modified().ok()))
        .collect()
}

fn scan_applications_dir(
    root: &Path,
    dir: &Path,
    depth: usize,
    visited_dirs: &mut HashSet<PathBuf>,
    seen_stems: &mut HashSet<String>,
    out: &mut Vec<DesktopEntry>,
    path_env: Option<&OsStr>,
    terminal_env: Option<&str>,
) {
    if depth > MAX_SCAN_DEPTH {
        return;
    }

    if let Ok(canon) = fs::canonicalize(dir) {
        if !visited_dirs.insert(canon) {
            return;
        }
    }

    let Ok(read_dir) = fs::read_dir(dir) else {
        return;
    };

    let mut paths: Vec<PathBuf> = read_dir
        .filter_map(|res| res.ok().map(|entry| entry.path()))
        .collect();
    paths.sort();

    let mut subdirs = Vec::new();
    for path in paths {
        if path.is_dir() {
            if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
                if !name.starts_with('.') {
                    subdirs.push(path);
                }
            }
            continue;
        }

        if !path.is_file() {
            continue;
        }

        if path.extension().and_then(|e| e.to_str()) != Some("desktop") {
            continue;
        }

        let Some(stem) = desktop_stem(root, &path) else {
            continue;
        };
        if seen_stems.contains(&stem) {
            continue;
        }

        match parse_desktop_file(&path, &stem, path_env, terminal_env) {
            ParseResult::Entry(entry) => {
                seen_stems.insert(stem);
                out.push(entry);
            }
            ParseResult::HiddenMask => {
                // Hidden=true in a higher-priority directory masks lower-priority files.
                seen_stems.insert(stem);
            }
            ParseResult::Skip => {}
        }
    }

    for sub in subdirs {
        scan_applications_dir(
            root,
            &sub,
            depth + 1,
            visited_dirs,
            seen_stems,
            out,
            path_env,
            terminal_env,
        );
    }
}

fn desktop_stem(root: &Path, file_path: &Path) -> Option<String> {
    let rel = file_path.strip_prefix(root).ok()?;
    let rel_str = rel.to_str()?;
    let without_ext = rel_str.strip_suffix(".desktop")?;
    if without_ext.is_empty() {
        return None;
    }
    Some(without_ext.replace(['/', '\\'], "-"))
}

enum ParseResult {
    Entry(DesktopEntry),
    HiddenMask,
    Skip,
}

fn parse_desktop_file(
    path: &Path,
    stem: &str,
    path_env: Option<&OsStr>,
    terminal_env: Option<&str>,
) -> ParseResult {
    let Ok(bytes) = fs::read(path) else {
        return ParseResult::Skip;
    };
    let content = String::from_utf8_lossy(&bytes);

    let mut in_desktop_entry = false;
    let mut entry_type: Option<String> = None;
    let mut hidden = false;
    let mut no_display = false;
    let mut name: Option<String> = None;
    let mut exec_raw: Option<String> = None;
    let mut try_exec: Option<String> = None;
    let mut working_dir: Option<PathBuf> = None;
    let mut terminal = false;
    let mut startup_wm_class: Option<String> = None;
    let mut invalid_working_dir = false;

    for raw_line in content.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed.starts_with('[') {
            if in_desktop_entry {
                // Stop when the next group (e.g. `[Desktop Action ...]`) begins.
                break;
            }
            if trimmed == "[Desktop Entry]" {
                in_desktop_entry = true;
            }
            continue;
        }
        if !in_desktop_entry {
            continue;
        }

        let Some((raw_key, raw_val)) = raw_line.split_once('=') else {
            continue;
        };
        let key = raw_key.trim();
        let val = raw_val.trim();

        match key {
            "Type" => entry_type = Some(val.to_string()),
            "Hidden" => hidden = parse_desktop_bool(val),
            "NoDisplay" => no_display = parse_desktop_bool(val),
            "Name" => {
                let unescaped = unescape_desktop_string(val);
                if !unescaped.is_empty() {
                    name = Some(unescaped);
                }
            }
            "Exec" => {
                if !val.is_empty() {
                    exec_raw = Some(val.to_string());
                }
            }
            "TryExec" => {
                if !val.is_empty() {
                    try_exec = Some(unescape_exec_try(val));
                }
            }
            "Path" => {
                let unescaped = unescape_desktop_string(val);
                if !unescaped.is_empty() {
                    let candidate = PathBuf::from(&unescaped);
                    if candidate.is_absolute() {
                        working_dir = Some(candidate);
                    } else {
                        invalid_working_dir = true;
                    }
                }
            }
            "Terminal" => terminal = parse_desktop_bool(val),
            "StartupWMClass" => {
                let unescaped = unescape_desktop_string(val);
                if !unescaped.is_empty() {
                    startup_wm_class = Some(unescaped);
                }
            }
            _ => {}
        }
    }

    if !in_desktop_entry {
        return ParseResult::Skip;
    }
    if hidden {
        return ParseResult::HiddenMask;
    }
    if !entry_type
        .as_deref()
        .is_some_and(|ty| ty.eq_ignore_ascii_case("Application"))
    {
        return ParseResult::Skip;
    }
    if invalid_working_dir {
        return ParseResult::Skip;
    }

    let Some(exec_raw) = exec_raw else {
        return ParseResult::Skip;
    };

    if let Some(ref try_bin) = try_exec {
        if !try_bin.is_empty()
            && (!is_safe_program_name(try_bin) || !executable_in_path_env(try_bin, path_env))
        {
            return ParseResult::Skip;
        }
    }

    let parsed_argv = parse_exec_argv(&exec_raw);
    if parsed_argv
        .first()
        .is_none_or(|prog| prog.trim().is_empty() || !is_safe_program_name(prog))
    {
        return ParseResult::Skip;
    }

    let exec_basename = parsed_argv.first().and_then(|s| basename_lower(s));
    let is_browser_app_mode = parsed_argv
        .iter()
        .any(|arg| arg.starts_with("--app-id=") || arg.starts_with("--app="));

    let argv = if terminal {
        let term = select_terminal(terminal_env, path_env);
        wrap_terminal_command(&term, parsed_argv)
    } else {
        parsed_argv
    };

    let display_name = name.unwrap_or_else(|| stem.to_string());

    ParseResult::Entry(DesktopEntry {
        stem: stem.to_string(),
        name: display_name,
        startup_wm_class,
        exec_raw,
        argv,
        exec_basename,
        working_dir,
        terminal,
        no_display,
        is_browser_app_mode,
        desktop_file: path.to_path_buf(),
    })
}

fn parse_desktop_bool(val: &str) -> bool {
    val.trim().eq_ignore_ascii_case("true")
}

fn unescape_desktop_string(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('s') => out.push(' '),
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn unescape_exec_try(raw: &str) -> String {
    let trimmed = raw.trim();
    let parsed = tokenize_exec(trimmed);
    parsed
        .into_iter()
        .next()
        .unwrap_or_else(|| trimmed.to_string())
}

fn is_safe_program_name(program: &str) -> bool {
    let trimmed = program.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('-')
        || trimmed == "."
        || trimmed == ".."
        || trimmed.chars().any(char::is_control)
    {
        return false;
    }
    if trimmed.starts_with("~/") {
        return expand_tilde(trimmed).is_absolute();
    }
    if trimmed.contains('/') || trimmed.contains('\\') {
        return Path::new(trimmed).is_absolute();
    }
    true
}

fn is_safe_terminal_env(term: &str) -> bool {
    if term.is_empty()
        || term.chars().any(|c| c.is_whitespace() || c.is_control())
        || term.chars().any(|c| {
            matches!(
                c,
                ';' | '&'
                    | '|'
                    | '$'
                    | '`'
                    | '<'
                    | '>'
                    | '('
                    | ')'
                    | '{'
                    | '}'
                    | '*'
                    | '?'
                    | '['
                    | ']'
                    | '~'
                    | '!'
                    | '#'
                    | '\\'
                    | '\''
                    | '"'
            )
        })
    {
        return false;
    }
    is_safe_program_name(term)
}

fn wrap_terminal_command(term: &str, parsed_argv: Vec<String>) -> Vec<String> {
    let base = basename_lower(term);
    let mut wrapped = Vec::with_capacity(parsed_argv.len() + 3);
    wrapped.push(term.to_string());
    match base.as_deref() {
        Some("kitty" | "foot" | "footclient") => {
            wrapped.push("--".to_string());
        }
        Some("wezterm") => {
            wrapped.push("start".to_string());
            wrapped.push("--".to_string());
        }
        _ => {
            wrapped.push("-e".to_string());
        }
    }
    wrapped.extend(parsed_argv);
    wrapped
}

fn select_terminal(terminal_env: Option<&str>, path_env: Option<&OsStr>) -> String {
    if let Some(term) = terminal_env.map(str::trim).filter(|s| !s.is_empty()) {
        if is_safe_terminal_env(term) && executable_in_path_env(term, path_env) {
            return term.to_string();
        }
    }
    for candidate in TERMINAL_FALLBACKS {
        if executable_in_path_env(candidate, path_env) {
            return (*candidate).to_string();
        }
    }
    "xterm".to_string()
}

fn basename_lower(program: &str) -> Option<String> {
    let trimmed = program.trim();
    if trimmed.is_empty() {
        return None;
    }
    let name = Path::new(trimmed)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(trimmed);
    if name.is_empty() {
        None
    } else {
        Some(name.to_ascii_lowercase())
    }
}

/// Tokenize a freedesktop `Exec=` command string and strip field codes.
pub fn parse_exec_argv(exec_raw: &str) -> Vec<String> {
    let tokens = tokenize_exec(exec_raw);
    let mut out = Vec::with_capacity(tokens.len());

    for token in tokens {
        if FIELD_CODE_ARGS.contains(&token.as_str()) {
            continue;
        }
        let cleaned = clean_field_codes(&token);
        if cleaned.is_empty() && !token.is_empty() {
            continue;
        }
        out.push(cleaned);
    }

    out
}

fn tokenize_exec(raw: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_arg = false;
    let mut in_double_quote = false;
    let mut chars = raw.chars().peekable();

    while let Some(ch) = chars.next() {
        if in_double_quote {
            match ch {
                '"' => {
                    in_double_quote = false;
                }
                '\\' => match chars.peek().copied() {
                    Some(next @ ('"' | '\\' | '$' | '`')) => {
                        chars.next();
                        current.push(next);
                    }
                    Some(_) => {
                        current.push('\\');
                    }
                    None => {
                        current.push('\\');
                    }
                },
                other => {
                    current.push(other);
                }
            }
        } else {
            match ch {
                c if c.is_ascii_whitespace() => {
                    if in_arg {
                        args.push(std::mem::take(&mut current));
                        in_arg = false;
                    }
                }
                '"' => {
                    in_double_quote = true;
                    in_arg = true;
                }
                '\\' => {
                    in_arg = true;
                    if let Some(next) = chars.next() {
                        current.push(next);
                    } else {
                        current.push('\\');
                    }
                }
                other => {
                    in_arg = true;
                    current.push(other);
                }
            }
        }
    }

    if in_arg {
        args.push(current);
    }

    args
}

fn clean_field_codes(token: &str) -> String {
    if !token.contains('%') {
        return token.to_string();
    }

    let mut out = String::with_capacity(token.len());
    let mut chars = token.chars().peekable();
    let mut prev_char: Option<char> = None;

    while let Some(ch) = chars.next() {
        if ch == '%' {
            match chars.peek().copied() {
                Some('%') => {
                    chars.next();
                    out.push('%');
                    prev_char = Some('%');
                    continue;
                }
                Some(
                    'f' | 'F' | 'u' | 'U' | 'i' | 'c' | 'k' | 'd' | 'D' | 'n' | 'N' | 'v' | 'm',
                ) => {
                    // Only strip embedded desktop field codes when standalone at a boundary,
                    // never touching URL percent-escapes like `%F0%9F` or `%D0%9F` inside args.
                    let mut lookahead = chars.clone();
                    lookahead.next();
                    let next_after_code = lookahead.peek().copied();
                    let prev_ok = prev_char.is_none_or(|p| !p.is_ascii_alphanumeric());
                    let next_ok = next_after_code.is_none_or(|n| !n.is_ascii_alphanumeric());
                    if prev_ok && next_ok {
                        chars.next();
                        continue;
                    }
                }
                _ => {}
            }
        }
        out.push(ch);
        prev_char = Some(ch);
    }

    out
}

fn executable_in_path_env(program: &str, path_env: Option<&OsStr>) -> bool {
    let trimmed = program.trim();
    if trimmed.is_empty() {
        return false;
    }

    let p = Path::new(trimmed);
    if p.components().count() > 1 || trimmed.starts_with("~/") || trimmed == "~" {
        let resolved = expand_tilde(trimmed);
        return is_executable_file(&resolved);
    }

    let Some(path_var) = path_env else {
        return false;
    };
    for dir in env::split_paths(path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(trimmed);
        if is_executable_file(&candidate) {
            return true;
        }
    }
    false
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    static NEXT_TEST_ID: AtomicU64 = AtomicU64::new(1);

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new(prefix: &str) -> Self {
            let id = NEXT_TEST_ID.fetch_add(1, Ordering::Relaxed);
            let path = env::temp_dir().join(format!(
                "kanso-desktop-test-{prefix}-{}-{id}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }

        fn write(&self, rel: &str, bytes: &[u8]) -> PathBuf {
            let full = self.path.join(rel);
            if let Some(parent) = full.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&full, bytes).unwrap();
            full
        }

        fn write_exec(&self, rel: &str) -> PathBuf {
            let full = self.write(rel, b"#!/bin/sh\nexit 0\n");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mut perms = fs::metadata(&full).unwrap().permissions();
                perms.set_mode(0o755);
                fs::set_permissions(&full, perms).unwrap();
            }
            full
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn parses_hidden_pwa_and_isolates_from_plain_browser_exec() {
        let dir = TestDir::new("pwa");
        dir.write(
            "brave-browser.desktop",
            b"[Desktop Entry]\nType=Application\nName=Brave Web Browser\nExec=/usr/bin/brave %U\nStartupWMClass=brave-browser\n",
        );
        dir.write(
            "brave-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-Default.desktop",
            b"[Desktop Entry]\nType=Application\nName=Example Chat\nExec=/usr/bin/brave --profile-directory=Default --app-id=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa \"--app-launch-url=https://example.org/?q=%D0%9F%F0%9F\"\nStartupWMClass=crx_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\nNoDisplay=true\n",
        );
        dir.write(
            "alt-browser.desktop",
            b"[Desktop Entry]\nType=Application\nName=Alt Web Browser\nExec=/usr/bin/alt-browser %U\n",
        );

        let cat = DesktopCatalog::from_dirs(vec![dir.path().to_path_buf()]);
        assert_eq!(cat.entries().len(), 3);

        // Hidden PWA (`NoDisplay=true`) still resolves cleanly by Name and WMClass.
        let chat = cat.resolve_candidate("Example Chat").unwrap();
        assert_eq!(chat.id, "brave-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-Default");
        assert!(chat.is_browser_app_mode);
        assert_eq!(chat.tier, MatchTier::ExactName);
        assert!(chat
            .argv
            .contains(&"--app-launch-url=https://example.org/?q=%D0%9F%F0%9F".to_string()));

        let chat_by_wm = cat
            .resolve_candidate("crx_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
            .unwrap();
        assert_eq!(chat_by_wm.name, "Example Chat");
        assert_eq!(chat_by_wm.tier, MatchTier::ExactWmClass);

        // Plain browser name `"brave"` MUST resolve to Brave Web Browser, not the PWA!
        let browser = cat.resolve_candidate("brave").unwrap();
        assert_eq!(browser.id, "brave-browser");
        assert_eq!(browser.name, "Brave Web Browser");
        assert!(!browser.is_browser_app_mode);
        assert_eq!(browser.tier, MatchTier::ExactExec);

        // Prefix `"Alt Web"` matches `"Alt Web Browser"` via PrefixName.
        let by_prefix = cat.resolve_candidate("Alt Web").unwrap();
        assert_eq!(by_prefix.id, "alt-browser");
        assert_eq!(by_prefix.tier, MatchTier::PrefixName);

        // Fallback chain selects first resolvable candidate.
        let chained = cat
            .resolve_chain(&[
                "MissingBrowserXYZ".to_string(),
                "Example Chat".to_string(),
                "Alt Web".to_string(),
            ])
            .unwrap();
        assert_eq!(chained.name, "Example Chat");
    }

    #[test]
    fn isolates_desktop_entry_group_from_desktop_actions() {
        let dir = TestDir::new("actions");
        dir.write(
            "kitty.desktop",
            b"# leading comment\n[Desktop Entry]\nType=Application\nName=kitty\nExec=/usr/bin/kitty %u\n\n[Desktop Action new_os_window]\nName=New Kitty OS Window\nExec=/usr/bin/kitty --single-instance\n",
        );

        let cat = DesktopCatalog::from_dirs(vec![dir.path().to_path_buf()]);
        assert_eq!(cat.entries().len(), 1);
        let entry = &cat.entries()[0];
        assert_eq!(entry.name, "kitty");
        assert_eq!(entry.argv, vec!["/usr/bin/kitty"]);
    }

    #[test]
    fn parses_exec_quoting_escaping_and_field_codes() {
        let parsed = parse_exec_argv(
            r#""/opt/My App/bin" --arg="hello \"world\" \$USER \\100%%" /tmp/with\ space --file=%f %U %F %i %c %k"#,
        );
        assert_eq!(
            parsed,
            vec![
                "/opt/My App/bin",
                "--arg=hello \"world\" $USER \\100%",
                "/tmp/with space",
                "--file=",
            ]
        );

        let preserved = parse_exec_argv(
            r#"browser "--app-launch-url=https://example.org/a%20b/%F0%9F" --flag=%%u %u"#,
        );
        assert_eq!(
            preserved,
            vec![
                "browser",
                "--app-launch-url=https://example.org/a%20b/%F0%9F",
                "--flag=%u",
            ]
        );
    }

    #[test]
    fn skips_try_exec_missing_non_application_hidden_and_non_utf8_safely() {
        let dir = TestDir::new("filtering");
        let existing_bin = dir.write_exec("bin/ok-tool");

        let valid_content = format!(
            "[Desktop Entry]\nType=Application\nName=Valid Tool\nTryExec={}\nExec={} --ok\n",
            existing_bin.display(),
            existing_bin.display()
        );
        dir.write("valid.desktop", valid_content.as_bytes());
        dir.write(
            "missing-tryexec.desktop",
            b"[Desktop Entry]\nType=Application\nName=Missing Tool\nTryExec=definitely-missing-binary-xyz-999\nExec=sh\n",
        );
        dir.write(
            "link-entry.desktop",
            b"[Desktop Entry]\nType=Link\nName=Docs\nURL=https://example.org\nExec=sh\n",
        );
        dir.write(
            "hidden-entry.desktop",
            b"[Desktop Entry]\nType=Application\nHidden=true\nName=Hidden App\nExec=sh\n",
        );
        // Malformed non-UTF8 bytes inside localized comment should not panic.
        let mut non_utf8 =
            b"[Desktop Entry]\nType=Application\nName=NonUtf8 App\nComment[xx]=".to_vec();
        non_utf8.extend_from_slice(&[0xff, 0xfe, 0x80]);
        non_utf8.extend_from_slice(b"\nExec=sh\n");
        dir.write("nonutf8.desktop", &non_utf8);

        let cat = DesktopCatalog::from_dirs(vec![dir.path().to_path_buf()]);
        let stems: Vec<&str> = cat.entries().iter().map(|e| e.stem.as_str()).collect();
        assert_eq!(stems, vec!["nonutf8", "valid"]);
    }

    #[test]
    fn resolution_priority_and_no_false_substring_or_aumid_match() {
        let dir = TestDir::new("priority");
        dir.write(
            "nvidia-settings.desktop",
            b"[Desktop Entry]\nType=Application\nName=NVIDIA X Server Settings\nExec=nvidia-settings\n",
        );
        dir.write(
            "alpha-long.desktop",
            b"[Desktop Entry]\nType=Application\nName=Alpha Workspace Suite\nExec=alpha-suite\n",
        );
        dir.write(
            "alpha-pad.desktop",
            b"[Desktop Entry]\nType=Application\nName=Alpha Pad\nExec=alpha-pad\n",
        );
        dir.write(
            "exact-stem.desktop",
            b"[Desktop Entry]\nType=Application\nName=Custom Display Name\nStartupWMClass=MyWmClass\nExec=custom-exec\n",
        );

        let cat = DesktopCatalog::from_dirs(vec![dir.path().to_path_buf()]);

        assert_eq!(
            cat.resolve_candidate("exact-stem.desktop").unwrap().tier,
            MatchTier::ExactId
        );
        assert_eq!(
            cat.resolve_candidate("Custom Display Name").unwrap().tier,
            MatchTier::ExactName
        );
        assert_eq!(
            cat.resolve_candidate("mywmclass").unwrap().tier,
            MatchTier::ExactWmClass
        );
        assert_eq!(
            cat.resolve_candidate("custom-exec").unwrap().tier,
            MatchTier::ExactExec
        );
        // Shortest prefix wins (`Alpha Pad` shorter than `Alpha Workspace Suite`).
        let prefix = cat.resolve_candidate("Alpha").unwrap();
        assert_eq!(prefix.name, "Alpha Pad");
        assert_eq!(prefix.tier, MatchTier::PrefixName);

        // Substring match sorts by shortest name.
        let sub = cat.resolve_candidate("Server").unwrap();
        assert_eq!(sub.name, "NVIDIA X Server Settings");
        assert_eq!(sub.tier, MatchTier::SubstringName);

        // "System Settings" MUST NOT match "NVIDIA X Server Settings".
        assert!(cat.resolve_candidate("System Settings").is_none());

        // Windows AUMIDs cleanly fail.
        assert!(cat.resolve_candidate("Example.Package_12345!App").is_none());

        // PATH fallback resolves standalone executable.
        let path_app = cat.resolve_candidate("sh").unwrap();
        assert_eq!(path_app.tier, MatchTier::PathExecutable);
        assert_eq!(path_app.argv, vec!["sh"]);

        // Candidate with whitespace does not trigger PATH fallback.
        assert!(cat.resolve_candidate("sh -c true").is_none());
    }

    #[test]
    fn xdg_and_nixos_scan_dir_precedence_and_hidden_mask() {
        let xdg_home = TestDir::new("xdg-home");
        let nix_user = TestDir::new("nix-user");
        let sys_apps = TestDir::new("sys-apps");

        xdg_home.write(
            "applications/app-a.desktop",
            b"[Desktop Entry]\nType=Application\nName=User Override App\nExec=user-app\n",
        );
        xdg_home.write(
            "applications/masked.desktop",
            b"[Desktop Entry]\nType=Application\nHidden=true\nName=Masked\nExec=sh\n",
        );
        sys_apps.write(
            "applications/app-a.desktop",
            b"[Desktop Entry]\nType=Application\nName=System App\nExec=sys-app\n",
        );
        sys_apps.write(
            "applications/masked.desktop",
            b"[Desktop Entry]\nType=Application\nName=Masked System App\nExec=sh\n",
        );
        nix_user.write(
            "applications/nix-tool.desktop",
            b"[Desktop Entry]\nType=Application\nName=Nix Tool\nExec=nix-tool\n",
        );

        let scan_dirs = build_scan_dirs(
            Some(xdg_home.path().as_os_str()),
            Some(OsStr::new("/tmp/mock-home")),
            Some(nix_user.path().as_os_str()),
            Some("testuser"),
        );
        assert_eq!(scan_dirs[0], xdg_home.path().join("applications"));
        assert_eq!(scan_dirs[1], nix_user.path().join("applications"));
        assert!(scan_dirs.contains(&PathBuf::from(
            "/etc/profiles/per-user/testuser/share/applications"
        )));
        assert!(scan_dirs.contains(&PathBuf::from(
            "/tmp/mock-home/.nix-profile/share/applications"
        )));
        assert!(scan_dirs.contains(&PathBuf::from("/run/current-system/sw/share/applications")));

        let cat = DesktopCatalog::from_dirs(vec![
            xdg_home.path().join("applications"),
            nix_user.path().join("applications"),
            sys_apps.path().join("applications"),
            sys_apps.path().join("applications"), // duplicate skipped
            PathBuf::from("/tmp/definitely-missing-desktop-dir"),
        ]);

        // First stem wins (`app-a` from xdg_home overrides sys_apps).
        let app_a = cat.resolve_candidate("app-a").unwrap();
        assert_eq!(app_a.name, "User Override App");
        // Hidden=true in xdg_home masks `masked.desktop` in sys_apps.
        assert!(cat.resolve_candidate("masked").is_none());
        assert!(cat.resolve_candidate("Masked System App").is_none());
        // Nix dir entry discovered cleanly.
        assert!(cat.resolve_candidate("Nix Tool").is_some());
    }

    #[test]
    fn wraps_terminal_true_and_supports_invalidate_refresh() {
        let dir = TestDir::new("terminal");
        let term_bin = dir.write_exec("bin/myterm");
        let mut path_str = OsString::from(term_bin.parent().unwrap().as_os_str());
        if let Some(existing) = env::var_os("PATH") {
            path_str.push(":");
            path_str.push(existing);
        }

        dir.write(
            "htop.desktop",
            b"[Desktop Entry]\nType=Application\nName=Htop\nTerminal=true\nExec=htop --sort-key=PERCENT_CPU\nPath=/tmp\n",
        );

        let mut cat = DesktopCatalog::from_dirs_with_env(
            vec![dir.path().to_path_buf()],
            Some(path_str),
            Some("myterm".to_string()),
        );
        let htop = cat.resolve_candidate("htop").unwrap();
        assert_eq!(htop.exec_basename.as_deref(), Some("htop"));
        assert_eq!(
            htop.argv,
            vec!["myterm", "-e", "htop", "--sort-key=PERCENT_CPU"]
        );
        assert_eq!(htop.working_dir, Some(PathBuf::from("/tmp")));

        // Writing a new file and calling invalidate + refresh picks it up cleanly.
        dir.write(
            "newapp.desktop",
            b"[Desktop Entry]\nType=Application\nName=New App\nExec=sh\n",
        );
        cat.invalidate();
        cat.refresh_if_stale();
        assert!(cat.resolve_candidate("New App").is_some());
    }

    #[test]
    fn rejects_missing_type_empty_exec_relative_path_and_flag_exec() {
        let dir = TestDir::new("hygiene");
        dir.write(
            "missing-type.desktop",
            b"[Desktop Entry]\nName=No Type\nExec=sh\n",
        );
        dir.write(
            "empty-exec.desktop",
            b"[Desktop Entry]\nType=Application\nName=Empty Exec\nExec=\"\"\n",
        );
        dir.write(
            "blank-exec.desktop",
            b"[Desktop Entry]\nType=Application\nName=Blank Exec\nExec=\"   \"\n",
        );
        dir.write(
            "flag-exec.desktop",
            b"[Desktop Entry]\nType=Application\nName=Flag Exec\nExec=-evil --arg\n",
        );
        dir.write(
            "rel-exec.desktop",
            b"[Desktop Entry]\nType=Application\nName=Rel Exec\nExec=./evil\n",
        );
        dir.write(
            "rel-path.desktop",
            b"[Desktop Entry]\nType=Application\nName=Rel Path\nPath=relative/dir\nExec=sh\n",
        );
        dir.write(
            "valid.desktop",
            b"[Desktop Entry]\nType=Application\nName=Valid\nPath=/tmp\nExec=sh --icon=%i --name=%c --file=%k --dir=%d,%D,%n,%N,%v,%m\n",
        );

        let cat = DesktopCatalog::from_dirs(vec![dir.path().to_path_buf()]);
        assert_eq!(cat.entries().len(), 1);
        assert_eq!(cat.entries()[0].stem, "valid");
        assert_eq!(
            cat.entries()[0].argv,
            vec!["sh", "--icon=", "--name=", "--file=", "--dir=,,,,,"]
        );
        assert!(cat.resolve_candidate("./evil").is_none());
        assert!(cat.resolve_candidate("../evil").is_none());
    }

    #[test]
    fn terminal_wrapping_handles_known_terminals_and_rejects_unsafe_env() {
        let dir = TestDir::new("term-wrap");
        let kitty = dir.write_exec("bin/kitty");
        let foot = dir.write_exec("bin/foot");
        let alacritty = dir.write_exec("bin/alacritty");
        let wezterm = dir.write_exec("bin/wezterm");
        let xterm = dir.write_exec("bin/xterm");
        let _ = (&foot, &alacritty, &wezterm, &xterm);

        let bin_dir = OsString::from(kitty.parent().unwrap().as_os_str());
        dir.write(
            "htop.desktop",
            b"[Desktop Entry]\nType=Application\nName=Htop\nTerminal=true\nExec=htop --sort-key=PERCENT_CPU\n",
        );

        let cases: &[(&str, &[&str])] = &[
            ("kitty", &["kitty", "--", "htop", "--sort-key=PERCENT_CPU"]),
            ("foot", &["foot", "--", "htop", "--sort-key=PERCENT_CPU"]),
            (
                "wezterm",
                &["wezterm", "start", "--", "htop", "--sort-key=PERCENT_CPU"],
            ),
            (
                "alacritty",
                &["alacritty", "-e", "htop", "--sort-key=PERCENT_CPU"],
            ),
            ("xterm", &["xterm", "-e", "htop", "--sort-key=PERCENT_CPU"]),
            // Unsafe `$TERMINAL` values are rejected and fall back cleanly to `kitty`.
            (
                "kitty; rm -rf /",
                &["kitty", "--", "htop", "--sort-key=PERCENT_CPU"],
            ),
            (
                "kitty --hold",
                &["kitty", "--", "htop", "--sort-key=PERCENT_CPU"],
            ),
            (
                "./kitty",
                &["kitty", "--", "htop", "--sort-key=PERCENT_CPU"],
            ),
        ];

        for &(term_env, expected_argv) in cases {
            let cat = DesktopCatalog::from_dirs_with_env(
                vec![dir.path().to_path_buf()],
                Some(bin_dir.clone()),
                Some(term_env.to_string()),
            );
            let resolved = cat.resolve_candidate("htop").unwrap();
            let actual: Vec<&str> = resolved.argv.iter().map(String::as_str).collect();
            assert_eq!(actual, expected_argv, "TERMINAL={term_env:?}");
        }
    }
}
