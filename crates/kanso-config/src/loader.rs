use std::collections::{BTreeMap, HashSet};
use std::env;
use std::fs;
use std::path::{Component, Path, PathBuf};

use regex::Regex;

use crate::error::ConfigError;
use crate::keybind::{KeyCombo, TriggerPhase};
use crate::launcher::{load_launcher_toml, LauncherTable};
use crate::schema::{
    ActionConfig, AutostartCommand, AutostartConfig, Config, ValidatedConfig, ValidatedKeybind,
    ValidatedWindowRule,
};

/// Expand a leading `~` or `~/` using `HOME` (or `USERPROFILE` on Windows).
pub fn expand_tilde(raw: &str) -> PathBuf {
    let home = env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(PathBuf::from);
    expand_tilde_with_home(raw, home.as_deref())
}

/// Expand a leading `~` or `~/` against an explicit home directory.
pub fn expand_tilde_with_home(raw: &str, home: Option<&Path>) -> PathBuf {
    if raw == "~" {
        if let Some(h) = home {
            return h.to_path_buf();
        }
    } else if let Some(rest) = raw.strip_prefix("~/") {
        if let Some(h) = home {
            return h.join(rest);
        }
    }
    PathBuf::from(raw)
}

fn resolve_relative_path(raw: &str, base_dir: &Path) -> PathBuf {
    let expanded = expand_tilde(raw);
    if expanded.is_absolute() {
        expanded
    } else {
        base_dir.join(expanded)
    }
}

fn is_glob_pattern(pattern: &str) -> bool {
    pattern.contains('*') || pattern.contains('?') || pattern.contains('[')
}

fn absolutize_without_symlinks(path: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = env::current_dir() {
        cwd.join(path)
    } else {
        path.to_path_buf()
    };
    let mut stack: Vec<Component<'_>> = Vec::new();
    for comp in joined.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => match stack.last() {
                Some(Component::Normal(_)) => {
                    stack.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                _ => stack.push(comp),
            },
            other => stack.push(other),
        }
    }
    if stack.is_empty() {
        PathBuf::from(".")
    } else {
        stack.iter().collect()
    }
}

fn record_watch_alias(watch_aliases: &mut Vec<PathBuf>, pre_canonical: &Path, canonical: &Path) {
    let alias = absolutize_without_symlinks(pre_canonical);
    if alias != canonical && !watch_aliases.contains(&alias) {
        watch_aliases.push(alias);
    }
}

struct LoadState {
    visit_stack: Vec<PathBuf>,
    completed: HashSet<PathBuf>,
    loaded_files: Vec<PathBuf>,
    watch_aliases: Vec<PathBuf>,
    merged: toml::Table,
    env_sources: BTreeMap<String, PathBuf>,
    autostart_sources: Vec<PathBuf>,
    keybinds_sources: BTreeMap<String, PathBuf>,
    keybind_sources: Vec<PathBuf>,
    rule_sources: Vec<PathBuf>,
    errors: Vec<ConfigError>,
}

/// Load a TOML config file (read-only), resolve recursive `include` directives with
/// cycle detection, deep-merge sections, and validate all fields, keybinds, regexes,
/// and optional launcher config.
pub fn load_and_validate(path: &Path) -> Result<ValidatedConfig, Vec<ConfigError>> {
    let canonical_root = match fs::canonicalize(path) {
        Ok(p) => p,
        Err(source) => {
            return Err(vec![ConfigError::Io {
                path: path.to_path_buf(),
                source,
            }]);
        }
    };

    let mut state = LoadState {
        visit_stack: Vec::new(),
        completed: HashSet::new(),
        loaded_files: Vec::new(),
        watch_aliases: Vec::new(),
        merged: toml::Table::new(),
        env_sources: BTreeMap::new(),
        autostart_sources: Vec::new(),
        keybinds_sources: BTreeMap::new(),
        keybind_sources: Vec::new(),
        rule_sources: Vec::new(),
        errors: Vec::new(),
    };

    record_watch_alias(&mut state.watch_aliases, path, &canonical_root);
    load_file_recursive(&canonical_root, true, &mut state);

    if !state.errors.is_empty() {
        return Err(state.errors);
    }

    finalize_and_validate(
        state.merged,
        &canonical_root,
        state.loaded_files,
        state.watch_aliases,
        state.env_sources,
        state.autostart_sources,
        state.keybinds_sources,
        state.keybind_sources,
        state.rule_sources,
        state.errors,
    )
}

/// Validate a standalone TOML config string using `virtual_path` for diagnostics
/// and relative path resolution (non-empty `include` entries resolve against `virtual_path.parent()`).
pub fn load_from_str(
    content: &str,
    virtual_path: &Path,
) -> Result<ValidatedConfig, Vec<ConfigError>> {
    let table: toml::Table = match toml::from_str(content) {
        Ok(t) => t,
        Err(err) => {
            return Err(vec![ConfigError::TomlParse {
                path: virtual_path.to_path_buf(),
                message: err.to_string(),
            }]);
        }
    };

    if let Err(err) = toml::Value::Table(table.clone()).try_into::<Config>() {
        return Err(vec![ConfigError::Schema {
            path: virtual_path.to_path_buf(),
            message: err.to_string(),
        }]);
    }

    let mut state = LoadState {
        visit_stack: vec![virtual_path.to_path_buf()],
        completed: HashSet::new(),
        loaded_files: vec![virtual_path.to_path_buf()],
        watch_aliases: Vec::new(),
        merged: toml::Table::new(),
        env_sources: BTreeMap::new(),
        autostart_sources: Vec::new(),
        keybinds_sources: BTreeMap::new(),
        keybind_sources: Vec::new(),
        rule_sources: Vec::new(),
        errors: Vec::new(),
    };

    process_includes(&table, virtual_path, &mut state);
    state.visit_stack.pop();

    record_env_sources(&table, virtual_path, &mut state.env_sources);
    record_keybinds_sources(&table, virtual_path, &mut state.keybinds_sources);
    let autostart_count = count_array_len(&table, "autostart");
    let keybind_count = count_array_len(&table, "keybind");
    let rule_count = count_array_len(&table, "window_rule");
    deep_merge_tables(&mut state.merged, table, true, true);
    state.autostart_sources.extend(std::iter::repeat_n(
        virtual_path.to_path_buf(),
        autostart_count,
    ));
    state.keybind_sources.extend(std::iter::repeat_n(
        virtual_path.to_path_buf(),
        keybind_count,
    ));
    state
        .rule_sources
        .extend(std::iter::repeat_n(virtual_path.to_path_buf(), rule_count));

    if !state.errors.is_empty() {
        return Err(state.errors);
    }

    finalize_and_validate(
        state.merged,
        virtual_path,
        state.loaded_files,
        state.watch_aliases,
        state.env_sources,
        state.autostart_sources,
        state.keybinds_sources,
        state.keybind_sources,
        state.rule_sources,
        state.errors,
    )
}

fn load_file_recursive(canonical_path: &Path, is_root: bool, state: &mut LoadState) {
    if let Some(pos) = state.visit_stack.iter().position(|p| p == canonical_path) {
        let mut chain = state.visit_stack[pos..].to_vec();
        chain.push(canonical_path.to_path_buf());
        state.errors.push(ConfigError::IncludeCycle { chain });
        return;
    }

    if state.completed.contains(canonical_path) {
        return;
    }

    let content = match fs::read_to_string(canonical_path) {
        Ok(c) => c,
        Err(source) => {
            state.errors.push(ConfigError::Io {
                path: canonical_path.to_path_buf(),
                source,
            });
            return;
        }
    };

    let table: toml::Table = match toml::from_str(&content) {
        Ok(t) => t,
        Err(err) => {
            state.errors.push(ConfigError::TomlParse {
                path: canonical_path.to_path_buf(),
                message: err.to_string(),
            });
            return;
        }
    };

    // Validate each file individually so unknown fields point straight at the offending file.
    if let Err(err) = toml::Value::Table(table.clone()).try_into::<Config>() {
        state.errors.push(ConfigError::Schema {
            path: canonical_path.to_path_buf(),
            message: err.to_string(),
        });
        return;
    }

    state.visit_stack.push(canonical_path.to_path_buf());
    process_includes(&table, canonical_path, state);
    state.visit_stack.pop();

    state.completed.insert(canonical_path.to_path_buf());
    state.loaded_files.push(canonical_path.to_path_buf());

    record_env_sources(&table, canonical_path, &mut state.env_sources);
    record_keybinds_sources(&table, canonical_path, &mut state.keybinds_sources);
    let autostart_count = count_array_len(&table, "autostart");
    let keybind_count = count_array_len(&table, "keybind");
    let rule_count = count_array_len(&table, "window_rule");
    deep_merge_tables(&mut state.merged, table, is_root, true);
    state.autostart_sources.extend(std::iter::repeat_n(
        canonical_path.to_path_buf(),
        autostart_count,
    ));
    state.keybind_sources.extend(std::iter::repeat_n(
        canonical_path.to_path_buf(),
        keybind_count,
    ));
    state.rule_sources.extend(std::iter::repeat_n(
        canonical_path.to_path_buf(),
        rule_count,
    ));
}

fn process_includes(table: &toml::Table, current_file: &Path, state: &mut LoadState) {
    let Some(raw_include) = table.get("include") else {
        return;
    };

    let patterns: Vec<String> = match raw_include.clone().try_into() {
        Ok(list) => list,
        Err(err) => {
            state.errors.push(ConfigError::InvalidIncludeField {
                path: current_file.to_path_buf(),
                message: err.to_string(),
            });
            return;
        }
    };

    let base_dir = current_file.parent().unwrap_or_else(|| Path::new("."));

    for raw_pattern in patterns {
        if raw_pattern.trim().is_empty() {
            state.errors.push(ConfigError::InvalidIncludeField {
                path: current_file.to_path_buf(),
                message: "include pattern must not be empty".to_string(),
            });
            continue;
        }

        let resolved = resolve_relative_path(&raw_pattern, base_dir);
        if is_glob_pattern(&raw_pattern) {
            let pattern_str = resolved.to_string_lossy().to_string();
            let paths_iter = match glob::glob(&pattern_str) {
                Ok(it) => it,
                Err(err) => {
                    state.errors.push(ConfigError::InvalidGlob {
                        path: current_file.to_path_buf(),
                        pattern: raw_pattern,
                        message: err.msg.to_string(),
                    });
                    continue;
                }
            };

            let mut matched = Vec::new();
            for entry in paths_iter {
                match entry {
                    Ok(p) => matched.push(p),
                    Err(err) => {
                        state.errors.push(ConfigError::Io {
                            path: err.path().to_path_buf(),
                            source: err.into(),
                        });
                    }
                }
            }
            matched.sort();

            for path in matched {
                match fs::canonicalize(&path) {
                    Ok(canonical) => {
                        record_watch_alias(&mut state.watch_aliases, &path, &canonical);
                        load_file_recursive(&canonical, false, state);
                    }
                    Err(source) => state.errors.push(ConfigError::Io { path, source }),
                }
            }
        } else {
            match fs::canonicalize(&resolved) {
                Ok(canonical) => {
                    record_watch_alias(&mut state.watch_aliases, &resolved, &canonical);
                    load_file_recursive(&canonical, false, state);
                }
                Err(_) => state.errors.push(ConfigError::IncludeNotFound {
                    path: resolved,
                    included_from: current_file.to_path_buf(),
                }),
            }
        }
    }
}

fn record_env_sources(
    table: &toml::Table,
    source: &Path,
    env_sources: &mut BTreeMap<String, PathBuf>,
) {
    if let Some(toml::Value::Table(env_tbl)) = table.get("env") {
        for key in env_tbl.keys() {
            env_sources.insert(key.clone(), source.to_path_buf());
        }
    }
}

fn record_keybinds_sources(
    table: &toml::Table,
    source: &Path,
    keybinds_sources: &mut BTreeMap<String, PathBuf>,
) {
    if let Some(toml::Value::Table(kb_tbl)) = table.get("keybinds") {
        for key in kb_tbl.keys() {
            keybinds_sources.insert(key.clone(), source.to_path_buf());
        }
    }
}

fn count_array_len(table: &toml::Table, key: &str) -> usize {
    match table.get(key) {
        Some(toml::Value::Array(items)) => items.len(),
        _ => 0,
    }
}

fn deep_merge_tables(
    base: &mut toml::Table,
    overlay: toml::Table,
    keep_include: bool,
    is_top_level: bool,
) {
    for (key, value) in overlay {
        if is_top_level && key == "include" && !keep_include {
            continue;
        }

        if is_top_level
            && (key == "keybind" || key == "window_rule" || key == "autostart")
            && value.is_array()
        {
            match (base.get_mut(&key), value) {
                (Some(toml::Value::Array(existing)), toml::Value::Array(extra)) => {
                    existing.extend(extra);
                    continue;
                }
                (_, val) => {
                    base.insert(key, val);
                    continue;
                }
            }
        }

        // Replace per-key values in `[keybinds]` wholesale so overriding a table action
        // (e.g. `{ snap = ... }`) with another table action (`{ exec = ... }`) never merges fields.
        if is_top_level && key == "keybinds" && value.is_table() {
            match (base.get_mut(&key), value) {
                (Some(toml::Value::Table(existing)), toml::Value::Table(overlay_map)) => {
                    for (kb_key, kb_val) in overlay_map {
                        existing.insert(kb_key, kb_val);
                    }
                    continue;
                }
                (_, val) => {
                    base.insert(key, val);
                    continue;
                }
            }
        }

        match (base.get_mut(&key), value) {
            (Some(toml::Value::Table(existing_tbl)), toml::Value::Table(overlay_tbl)) => {
                deep_merge_tables(existing_tbl, overlay_tbl, keep_include, false);
            }
            (_, val) => {
                base.insert(key, val);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn finalize_and_validate(
    merged: toml::Table,
    root_path: &Path,
    loaded_files: Vec<PathBuf>,
    mut watch_aliases: Vec<PathBuf>,
    env_sources: BTreeMap<String, PathBuf>,
    autostart_sources: Vec<PathBuf>,
    keybinds_sources: BTreeMap<String, PathBuf>,
    keybind_sources: Vec<PathBuf>,
    rule_sources: Vec<PathBuf>,
    mut errors: Vec<ConfigError>,
) -> Result<ValidatedConfig, Vec<ConfigError>> {
    let autostart_explicit_exec: Vec<bool> = match merged.get("autostart") {
        Some(toml::Value::Array(items)) => items
            .iter()
            .map(|item| item.as_table().is_some_and(|t| t.contains_key("exec")))
            .collect(),
        _ => Vec::new(),
    };

    let mut config: Config = match toml::Value::Table(merged).try_into() {
        Ok(cfg) => cfg,
        Err(err) => {
            errors.push(ConfigError::Schema {
                path: root_path.to_path_buf(),
                message: err.to_string(),
            });
            return Err(errors);
        }
    };

    validate_scalar_sections(&mut config, root_path, &mut errors);
    validate_env(&config.env, &env_sources, root_path, &mut errors);

    let mut autostart = Vec::with_capacity(config.autostart.len());
    for (idx, entry) in config.autostart.iter().enumerate() {
        let source_file = autostart_sources
            .get(idx)
            .cloned()
            .unwrap_or_else(|| root_path.to_path_buf());
        let explicit_exec = autostart_explicit_exec.get(idx).copied().unwrap_or(false);

        match validate_autostart(entry, explicit_exec) {
            Ok(cmd) => autostart.push(cmd),
            Err((field, message)) => errors.push(ConfigError::InvalidValue {
                path: source_file,
                field,
                message,
            }),
        }
    }

    let (launcher_file, launcher_table, inline_launcher_chords) =
        resolve_and_load_launcher(&config, root_path, &mut watch_aliases, &mut errors);

    let launcher_len = launcher_table.as_ref().map_or(0, |t| t.entries.len());
    let mut keybinds =
        Vec::with_capacity(launcher_len + config.keybinds.len() + config.keybind.len());
    let mut keybind_index: BTreeMap<(KeyCombo, TriggerPhase), usize> = BTreeMap::new();

    if let Some(ref table) = launcher_table {
        for entry in table.entries.values() {
            let entry_source = if inline_launcher_chords.contains(&entry.chord) {
                root_path.to_path_buf()
            } else {
                launcher_file
                    .clone()
                    .unwrap_or_else(|| root_path.to_path_buf())
            };
            let combo = match KeyCombo::parse(&entry.chord) {
                Ok(c) => c,
                Err(message) => {
                    errors.push(ConfigError::InvalidLauncherEntry {
                        path: entry_source,
                        chord: entry.chord.clone(),
                        message,
                    });
                    continue;
                }
            };
            let pos = keybinds.len();
            keybinds.push(ValidatedKeybind {
                combo: combo.clone(),
                on: TriggerPhase::Press,
                action: ActionConfig::LaunchApp {
                    candidates: entry.candidates.clone(),
                    launch_mode: entry.launch,
                },
                source_file: entry_source,
            });
            keybind_index.insert((combo, TriggerPhase::Press), pos);
        }
    }

    let mut map_keybinds: Vec<(usize, &String, &ActionConfig, PathBuf)> =
        Vec::with_capacity(config.keybinds.len());
    for (raw_key, action) in &config.keybinds {
        let source_file = keybinds_sources
            .get(raw_key)
            .cloned()
            .unwrap_or_else(|| root_path.to_path_buf());
        let file_rank = loaded_files
            .iter()
            .position(|p| p == &source_file)
            .unwrap_or(usize::MAX);
        map_keybinds.push((file_rank, raw_key, action, source_file));
    }
    map_keybinds.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));

    for (_, raw_key, action, source_file) in map_keybinds {
        let combo = match KeyCombo::parse(raw_key) {
            Ok(c) => c,
            Err(message) => {
                errors.push(ConfigError::InvalidKeybind {
                    path: source_file,
                    key: raw_key.clone(),
                    message,
                });
                continue;
            }
        };

        if let Err(message) = validate_action(action, config.general.workspaces) {
            errors.push(ConfigError::InvalidAction {
                path: source_file,
                key: raw_key.clone(),
                message,
            });
            continue;
        }

        let pos = keybinds.len();
        keybinds.push(ValidatedKeybind {
            combo: combo.clone(),
            on: TriggerPhase::Press,
            action: action.clone(),
            source_file,
        });
        keybind_index.insert((combo, TriggerPhase::Press), pos);
    }

    for (idx, kb) in config.keybind.iter().enumerate() {
        let source_file = keybind_sources
            .get(idx)
            .cloned()
            .unwrap_or_else(|| root_path.to_path_buf());

        let combo = match KeyCombo::parse(&kb.key) {
            Ok(c) => c,
            Err(message) => {
                errors.push(ConfigError::InvalidKeybind {
                    path: source_file.clone(),
                    key: kb.key.clone(),
                    message,
                });
                continue;
            }
        };

        if let Err(message) = validate_action(&kb.action, config.general.workspaces) {
            errors.push(ConfigError::InvalidAction {
                path: source_file.clone(),
                key: kb.key.clone(),
                message,
            });
            continue;
        }

        let pos = keybinds.len();
        keybinds.push(ValidatedKeybind {
            combo: combo.clone(),
            on: kb.on,
            action: kb.action.clone(),
            source_file,
        });
        // Independent `(combo, TriggerPhase)` key keeps press & release bindings distinct.
        keybind_index.insert((combo, kb.on), pos);
    }

    let mut window_rules = Vec::with_capacity(config.window_rule.len());
    for (idx, rule) in config.window_rule.iter().enumerate() {
        let source_file = rule_sources
            .get(idx)
            .cloned()
            .unwrap_or_else(|| root_path.to_path_buf());

        if rule.app_id.is_none() && rule.title.is_none() {
            errors.push(ConfigError::InvalidValue {
                path: source_file.clone(),
                field: "window_rule",
                message: "window_rule must specify at least one of `app_id` or `title`".to_string(),
            });
            continue;
        }

        if let Some(ws) = rule.workspace {
            if ws == 0 || ws > config.general.workspaces {
                errors.push(ConfigError::InvalidValue {
                    path: source_file.clone(),
                    field: "window_rule.workspace",
                    message: format!(
                        "workspace {ws} out of range 1..={}",
                        config.general.workspaces
                    ),
                });
            }
        }

        let compiled_app_id = match &rule.app_id {
            Some(pat) => match Regex::new(pat) {
                Ok(re) => Some(re),
                Err(err) => {
                    errors.push(ConfigError::InvalidRegex {
                        path: source_file.clone(),
                        field: "app_id",
                        pattern: pat.clone(),
                        message: err.to_string(),
                    });
                    None
                }
            },
            None => None,
        };

        let compiled_title = match &rule.title {
            Some(pat) => match Regex::new(pat) {
                Ok(re) => Some(re),
                Err(err) => {
                    errors.push(ConfigError::InvalidRegex {
                        path: source_file.clone(),
                        field: "title",
                        pattern: pat.clone(),
                        message: err.to_string(),
                    });
                    None
                }
            },
            None => None,
        };

        window_rules.push(ValidatedWindowRule {
            app_id: compiled_app_id,
            title: compiled_title,
            workspace: rule.workspace,
            always_on_top: rule.always_on_top,
            decoration: rule.decoration,
            inhibit_idle: rule.inhibit_idle,
            source_file,
        });
    }

    if !errors.is_empty() {
        return Err(errors);
    }

    Ok(ValidatedConfig {
        config,
        autostart,
        keybinds,
        keybind_index,
        window_rules,
        launcher_table,
        launcher_file,
        loaded_files,
        watch_aliases,
    })
}

fn validate_env(
    env_map: &BTreeMap<String, String>,
    env_sources: &BTreeMap<String, PathBuf>,
    root_path: &Path,
    errors: &mut Vec<ConfigError>,
) {
    for (key, value) in env_map {
        let source_file = env_sources
            .get(key)
            .cloned()
            .unwrap_or_else(|| root_path.to_path_buf());

        if key.trim().is_empty() {
            errors.push(ConfigError::InvalidValue {
                path: source_file,
                field: "env",
                message: "environment variable name must not be empty".to_string(),
            });
            continue;
        }
        if key.contains('=') || key.contains('\0') {
            errors.push(ConfigError::InvalidValue {
                path: source_file,
                field: "env",
                message: format!("environment variable name `{key}` must not contain `=` or NUL"),
            });
            continue;
        }
        if value.contains('\0') {
            errors.push(ConfigError::InvalidValue {
                path: source_file,
                field: "env",
                message: format!("environment variable `{key}` value must not contain NUL"),
            });
        }
    }
}

fn validate_autostart(
    entry: &AutostartConfig,
    explicit_exec: bool,
) -> Result<AutostartCommand, (&'static str, String)> {
    let has_exec = !entry.exec.is_empty() || explicit_exec;

    match (has_exec, entry.exec_shell.as_deref()) {
        (true, Some(_)) => Err((
            "autostart",
            "autostart entry cannot specify both `exec` and `exec_shell`".to_string(),
        )),
        (false, None) => Err((
            "autostart",
            "autostart entry must specify exactly one of `exec` or `exec_shell`".to_string(),
        )),
        (true, None) => {
            if entry.exec.is_empty() || entry.exec[0].trim().is_empty() {
                return Err((
                    "autostart.exec",
                    "`exec` requires a non-empty argv with a non-blank program".to_string(),
                ));
            }
            Ok(AutostartCommand::Exec(entry.exec.clone()))
        }
        (false, Some(cmd)) => {
            if cmd.trim().is_empty() {
                return Err((
                    "autostart.exec_shell",
                    "`exec_shell` command must not be empty".to_string(),
                ));
            }
            Ok(AutostartCommand::ExecShell(cmd.to_string()))
        }
    }
}

fn validate_scalar_sections(config: &mut Config, root_path: &Path, errors: &mut Vec<ConfigError>) {
    if config.general.workspaces == 0 {
        errors.push(ConfigError::InvalidValue {
            path: root_path.to_path_buf(),
            field: "general.workspaces",
            message: "must be at least 1".to_string(),
        });
    }
    if config.general.gap < 0 {
        errors.push(ConfigError::InvalidValue {
            path: root_path.to_path_buf(),
            field: "general.gap",
            message: "must be >= 0".to_string(),
        });
    }
    if config.general.cursor_size == 0 {
        errors.push(ConfigError::InvalidValue {
            path: root_path.to_path_buf(),
            field: "general.cursor_size",
            message: "must be > 0".to_string(),
        });
    }
    if config.general.cursor_theme.trim().is_empty() {
        errors.push(ConfigError::InvalidValue {
            path: root_path.to_path_buf(),
            field: "general.cursor_theme",
            message: "must not be empty".to_string(),
        });
    }

    validate_accel(
        config.input.touchpad.accel_speed,
        "input.touchpad.accel_speed",
        root_path,
        errors,
    );
    validate_accel(
        config.input.pointer.accel_speed,
        "input.pointer.accel_speed",
        root_path,
        errors,
    );

    if config.input.keyboard.repeat_rate < 0 {
        errors.push(ConfigError::InvalidValue {
            path: root_path.to_path_buf(),
            field: "input.keyboard.repeat_rate",
            message: "must be >= 0".to_string(),
        });
    }
    if config.input.keyboard.repeat_delay <= 0 {
        errors.push(ConfigError::InvalidValue {
            path: root_path.to_path_buf(),
            field: "input.keyboard.repeat_delay",
            message: "must be > 0".to_string(),
        });
    }
    if config.input.keyboard.xkb_layout.trim().is_empty() {
        errors.push(ConfigError::InvalidValue {
            path: root_path.to_path_buf(),
            field: "input.keyboard.xkb_layout",
            message: "must not be empty".to_string(),
        });
    }

    let mut seen_widths = HashSet::new();
    for rule in &config.outputs.scale_rules {
        if !rule.scale.is_finite() || rule.scale <= 0.0 || rule.scale > 10.0 {
            errors.push(ConfigError::InvalidValue {
                path: root_path.to_path_buf(),
                field: "outputs.scale_rules.scale",
                message: format!("scale `{}` must be finite and in (0.0, 10.0]", rule.scale),
            });
        }
        if !seen_widths.insert(rule.min_width) {
            errors.push(ConfigError::InvalidValue {
                path: root_path.to_path_buf(),
                field: "outputs.scale_rules.min_width",
                message: format!("duplicate min_width threshold `{}`", rule.min_width),
            });
        }
    }
    config
        .outputs
        .scale_rules
        .sort_by_key(|rule| std::cmp::Reverse(rule.min_width));

    validate_optional_non_empty(
        config.outputs.on_external_connected_cmd.as_deref(),
        "outputs.on_external_connected_cmd",
        root_path,
        errors,
    );
    validate_optional_non_empty(
        config.idle.fade_cmd.as_deref(),
        "idle.fade_cmd",
        root_path,
        errors,
    );

    for dev in &config.hardware.drm_devices {
        if dev.trim().is_empty() {
            errors.push(ConfigError::InvalidValue {
                path: root_path.to_path_buf(),
                field: "hardware.drm_devices",
                message: "DRM device path must not be empty".to_string(),
            });
        }
    }

    if config.xwayland.enabled && config.xwayland.binary.trim().is_empty() {
        errors.push(ConfigError::InvalidValue {
            path: root_path.to_path_buf(),
            field: "xwayland.binary",
            message: "binary path must not be empty when xwayland is enabled".to_string(),
        });
    }

    if let Some(ref launcher) = config.launcher {
        if launcher.confirm_timeout_ms == 0 {
            errors.push(ConfigError::InvalidValue {
                path: root_path.to_path_buf(),
                field: "launcher.confirm_timeout_ms",
                message: "must be > 0".to_string(),
            });
        }
        validate_optional_non_empty(
            launcher.command_template.as_deref(),
            "launcher.command_template",
            root_path,
            errors,
        );
        validate_optional_non_empty(
            launcher.confirm_notify_cmd.as_deref(),
            "launcher.confirm_notify_cmd",
            root_path,
            errors,
        );
    }
}

fn validate_optional_non_empty(
    value: Option<&str>,
    field: &'static str,
    root_path: &Path,
    errors: &mut Vec<ConfigError>,
) {
    if let Some(raw) = value {
        if raw.trim().is_empty() {
            errors.push(ConfigError::InvalidValue {
                path: root_path.to_path_buf(),
                field,
                message: "must not be empty".to_string(),
            });
        }
    }
}

fn validate_accel(
    value: f64,
    field: &'static str,
    root_path: &Path,
    errors: &mut Vec<ConfigError>,
) {
    if !value.is_finite() || !(-1.0..=1.0).contains(&value) {
        errors.push(ConfigError::InvalidValue {
            path: root_path.to_path_buf(),
            field,
            message: format!("acceleration speed `{value}` must be finite and within -1.0..=1.0"),
        });
    }
}

fn validate_action(action: &ActionConfig, max_workspaces: u8) -> Result<(), String> {
    match action {
        ActionConfig::Exec(argv) => {
            if argv.is_empty() || argv[0].trim().is_empty() {
                return Err("`exec` requires a non-empty argv with a non-blank program".to_string());
            }
        }
        ActionConfig::ExecShell(cmd) => {
            if cmd.trim().is_empty() {
                return Err("`exec_shell` command must not be empty".to_string());
            }
        }
        ActionConfig::GoToWorkspace(ws) => {
            if *ws == 0 || *ws > max_workspaces {
                return Err(format!("workspace {ws} out of range 1..={max_workspaces}"));
            }
        }
        ActionConfig::SendToWorkspace { workspace, .. } => {
            if *workspace == 0 || *workspace > max_workspaces {
                return Err(format!(
                    "workspace {workspace} out of range 1..={max_workspaces}"
                ));
            }
        }
        ActionConfig::LaunchApp { candidates, .. } => {
            if candidates.is_empty() || candidates.iter().any(|c| c.trim().is_empty()) {
                return Err(
                    "`launch_app` requires a non-empty list of non-blank candidate names"
                        .to_string(),
                );
            }
        }
        ActionConfig::Close
        | ActionConfig::ToggleMaximize
        | ActionConfig::ToggleFullscreen
        | ActionConfig::Minimize
        | ActionConfig::UnminimizeLast
        | ActionConfig::ToggleAlwaysOnTop
        | ActionConfig::Snap { .. }
        | ActionConfig::MruPingPong
        | ActionConfig::NextWindow
        | ActionConfig::PreviousWindow
        | ActionConfig::NextWorkspace
        | ActionConfig::PreviousWorkspace
        | ActionConfig::SetOutputMode(_)
        | ActionConfig::Lock { .. }
        | ActionConfig::ReloadConfig
        | ActionConfig::Quit
        | ActionConfig::ToggleCaffeine => {}
    }
    Ok(())
}

fn resolve_and_load_launcher(
    config: &Config,
    root_path: &Path,
    watch_aliases: &mut Vec<PathBuf>,
    errors: &mut Vec<ConfigError>,
) -> (Option<PathBuf>, Option<LauncherTable>, HashSet<String>) {
    let base_dir = root_path.parent().unwrap_or_else(|| Path::new("."));

    let launcher_section_file = config.launcher.as_ref().and_then(|l| l.file.as_deref());
    let outputs_launcher_file = config.outputs.launcher_file.as_deref();

    if let Some(raw) = launcher_section_file {
        if raw.trim().is_empty() {
            errors.push(ConfigError::InvalidValue {
                path: root_path.to_path_buf(),
                field: "launcher.file",
                message: "launcher file path must not be empty".to_string(),
            });
        }
    }
    if let Some(raw) = outputs_launcher_file {
        if raw.trim().is_empty() {
            errors.push(ConfigError::InvalidValue {
                path: root_path.to_path_buf(),
                field: "outputs.launcher_file",
                message: "launcher file path must not be empty".to_string(),
            });
        }
    }

    let resolved_launcher = launcher_section_file
        .filter(|s| !s.trim().is_empty())
        .map(|raw| resolve_relative_path(raw, base_dir));
    let resolved_outputs = outputs_launcher_file
        .filter(|s| !s.trim().is_empty())
        .map(|raw| resolve_relative_path(raw, base_dir));

    let mut launcher_aliases = Vec::new();
    let chosen = match (resolved_launcher, resolved_outputs) {
        (Some(a), Some(b)) => {
            let a_cmp = fs::canonicalize(&a).unwrap_or_else(|_| a.clone());
            let b_cmp = fs::canonicalize(&b).unwrap_or_else(|_| b.clone());
            if a_cmp != b_cmp {
                errors.push(ConfigError::InvalidValue {
                    path: root_path.to_path_buf(),
                    field: "outputs.launcher_file",
                    message: format!(
                        "conflicts with `[launcher].file`: `{}` vs `{}`",
                        a.display(),
                        b.display()
                    ),
                });
                None
            } else {
                launcher_aliases.push(a);
                launcher_aliases.push(b);
                Some(a_cmp)
            }
        }
        (Some(a), None) => {
            launcher_aliases.push(a.clone());
            Some(a)
        }
        (None, Some(b)) => {
            launcher_aliases.push(b.clone());
            Some(b)
        }
        (None, None) => None,
    };

    let (launcher_file, base_table) = match chosen {
        Some(launcher_path) => match load_launcher_toml(&launcher_path) {
            Ok(table) => {
                let canonical = fs::canonicalize(&launcher_path).unwrap_or(launcher_path);
                for raw_alias in &launcher_aliases {
                    record_watch_alias(watch_aliases, raw_alias, &canonical);
                }
                (Some(canonical), Some(table))
            }
            Err(err) => {
                errors.push(err);
                (None, None)
            }
        },
        None => (None, None),
    };

    let mut inline_entries = BTreeMap::new();
    let mut inline_chords = HashSet::new();
    if let Some(ref launcher) = config.launcher {
        for (chord, spec) in &launcher.apps {
            if chord.trim().is_empty() {
                errors.push(ConfigError::InvalidLauncherEntry {
                    path: root_path.to_path_buf(),
                    chord: chord.clone(),
                    message: "chord key must not be empty".to_string(),
                });
                continue;
            }
            match spec.into_entry(chord, launcher.default_launch) {
                Ok(entry) => {
                    inline_chords.insert(chord.clone());
                    inline_entries.insert(chord.clone(), entry);
                }
                Err(message) => {
                    errors.push(ConfigError::InvalidLauncherEntry {
                        path: root_path.to_path_buf(),
                        chord: chord.clone(),
                        message,
                    });
                }
            }
        }
    }

    let launcher_table = match base_table {
        Some(mut table) => {
            if !inline_entries.is_empty() {
                // Remove external entries matching an inline chord even under alternate KeyCombo spelling.
                let inline_combos: Vec<KeyCombo> = inline_entries
                    .keys()
                    .filter_map(|chord| KeyCombo::parse(chord).ok())
                    .collect();
                if !inline_combos.is_empty() {
                    table.entries.retain(|existing_chord, _| {
                        match KeyCombo::parse(existing_chord) {
                            Ok(existing_combo) => !inline_combos.contains(&existing_combo),
                            Err(_) => true,
                        }
                    });
                }
                for (chord, entry) in inline_entries {
                    table.entries.insert(chord, entry);
                }
            }
            Some(table)
        }
        None => {
            if inline_entries.is_empty() {
                None
            } else {
                let default_launch = config
                    .launcher
                    .as_ref()
                    .map(|l| l.default_launch)
                    .unwrap_or_default();
                Some(LauncherTable {
                    default_launch,
                    entries: inline_entries,
                })
            }
        }
    };

    (launcher_file, launcher_table, inline_chords)
}
