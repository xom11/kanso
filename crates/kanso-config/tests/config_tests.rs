use std::fs;
use std::path::{Path, PathBuf};

use kanso_config::{
    expand_tilde_with_home, format_errors, load_and_validate, load_from_str, load_launcher_toml,
    parse_candidate_chain, parse_launcher_toml, ActionConfig, AutostartCommand, AutostartConfig,
    ConfigError, DecorationMode, EdgeConfig, KeyCombo, LaunchMode, LauncherAppDetails,
    LauncherAppSpec, LauncherConfig, Modifiers, MruScope, OutputModeConfig, ScrollMethod,
    TriggerPhase,
};
use tempfile::TempDir;

fn write_file(dir: &Path, rel: &str, content: &str) -> PathBuf {
    let path = dir.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(&path, content).unwrap();
    path
}

#[test]
fn empty_config_uses_exact_defaults() {
    let validated = load_from_str("", Path::new("/tmp/virtual/config.toml")).unwrap();
    let cfg = &validated.config;

    assert_eq!(cfg.general.decoration, DecorationMode::Client);
    assert_eq!(cfg.general.gap, 0);
    assert_eq!(cfg.general.workspaces, 4);
    assert!(!cfg.general.animations);
    assert_eq!(cfg.general.cursor_theme, "Adwaita");
    assert_eq!(cfg.general.cursor_size, 24);
    assert_eq!(cfg.general.mru_scope, MruScope::Global);

    assert!(cfg.input.touchpad.natural_scroll);
    assert!(cfg.input.touchpad.tap);
    assert!(cfg.input.touchpad.disable_while_typing);
    assert!(cfg.input.touchpad.middle_emulation);
    assert_eq!(cfg.input.touchpad.scroll_method, ScrollMethod::TwoFinger);
    assert!((cfg.input.touchpad.accel_speed - (-0.3)).abs() < f64::EPSILON);
    assert!((cfg.input.pointer.accel_speed - (-0.2)).abs() < f64::EPSILON);
    assert_eq!(cfg.input.keyboard.repeat_rate, 30);
    assert_eq!(cfg.input.keyboard.repeat_delay, 300);
    assert_eq!(cfg.input.keyboard.xkb_layout, "us");
    assert_eq!(cfg.input.keyboard.xkb_variant, "");

    assert_eq!(cfg.outputs.mode, OutputModeConfig::Extend);
    assert!(cfg.outputs.lid_closed_external_only);
    assert_eq!(cfg.outputs.scale_rules.len(), 2);
    assert_eq!(cfg.outputs.scale_rules[0].min_width, 3840);
    assert!((cfg.outputs.scale_rules[0].scale - 2.0).abs() < f64::EPSILON);
    assert_eq!(cfg.outputs.scale_rules[1].min_width, 0);
    assert!((cfg.outputs.scale_rules[1].scale - 1.25).abs() < f64::EPSILON);
    assert!((validated.scale_for_width(3840) - 2.0).abs() < f64::EPSILON);
    assert!((validated.scale_for_width(2560) - 1.25).abs() < f64::EPSILON);
    assert_eq!(cfg.outputs.on_external_connected_cmd, None);

    assert_eq!(cfg.idle.blank_when_locked_secs, 10);
    assert_eq!(cfg.idle.lock_secs, 3600);
    assert_eq!(cfg.idle.blank_secs, 3610);
    assert_eq!(cfg.idle.suspend_secs, 3620);
    assert_eq!(cfg.idle.fade_cmd, None);
    assert!(cfg.idle.caffeine_inhibit_logind);

    assert!(cfg.hardware.drm_devices.is_empty());
    assert!(cfg.hardware.explicit_sync);
    assert!(cfg.hardware.hardware_cursors);
    assert!(cfg.hardware.direct_scanout);

    assert!(cfg.xwayland.enabled);
    assert!(cfg.xwayland.satellite);
    assert_eq!(cfg.xwayland.binary, "xwayland-satellite");
    assert!(cfg.launcher.is_none());
    let default_launcher = LauncherConfig::default();
    assert_eq!(default_launcher.file, None);
    assert!(default_launcher.apps.is_empty());
    assert_eq!(default_launcher.command_template, None);
    assert_eq!(default_launcher.default_launch, LaunchMode::Confirm);
    assert_eq!(default_launcher.confirm_timeout_ms, 2000);
    assert!(default_launcher.toggle_to_previous);
    assert!(default_launcher.confirm_notify);
    assert_eq!(default_launcher.confirm_notify_cmd, None);
    assert!(cfg.env.is_empty());
    assert!(cfg.autostart.is_empty());
    assert!(validated.autostart.is_empty());
}

#[test]
fn unknown_fields_rejected_everywhere() {
    let cases = [
        "bogus_top_level = 1\n",
        "[general]\nbogus_general = true\n",
        "[input.touchpad]\nnatural_scrol = true\n",
        "[input.pointer]\nsensitivity = 1.0\n",
        "[input.keyboard]\nlayout = \"us\"\n",
        "[outputs]\nunknown_output_opt = \"x\"\n",
        "[idle]\nextra_timeout = 5\n",
        "[hardware]\nforce_gpu = true\n",
        "[xwayland]\nport = 1\n",
        "[launcher]\nunknown = \"x\"\n",
        "[launcher.apps.\"ctrl+super+alt+x\"]\nbad = 1\n",
        "[launcher.apps.\"ctrl+super+alt+x\"]\napp = \"Foot\"\nbad = 1\n",
        "[launcher.apps]\n\"ctrl+super+alt+x\" = 42\n",
        "[[keybind]]\nkey = \"W-q\"\naction = \"close\"\nextra = true\n",
        "[[keybind]]\nkey = \"W-Left\"\naction = { snap = { edge = \"left\", extra = 1 } }\n",
        "[[keybind]]\nkey = \"W-1\"\naction = { send_to_workspace = { workspace = 1, bogus = true } }\n",
        "[[keybind]]\nkey = \"W-p\"\naction = { launch_app = { candidates = [\"foot\"], extra = 1 } }\n",
        "[[keybind]]\nkey = \"W-l\"\naction = { lock = { skip_fade = true, extra = 1 } }\n",
        "[[window_rule]]\napp_id = \"foot\"\nopacity = 0.9\n",
        "[[autostart]]\nexec = [\"swaync\"]\nextra = true\n",
    ];

    for raw in cases {
        let errs = load_from_str(raw, Path::new("/tmp/virtual/config.toml"))
            .expect_err(&format!("expected schema rejection for:\n{raw}"));
        assert!(
            errs.iter().any(|e| matches!(e, ConfigError::Schema { .. })),
            "expected ConfigError::Schema for:\n{raw}\ngot: {errs:?}"
        );
    }
}

#[test]
fn unknown_field_in_included_file_reports_included_path() {
    let dir = TempDir::new().unwrap();
    let bad = write_file(
        dir.path(),
        "conf.d/bad.toml",
        "[general]\ntypo_field = 42\n",
    );
    let root = write_file(
        dir.path(),
        "config.toml",
        "include = [\"conf.d/bad.toml\"]\n",
    );

    let errs = load_and_validate(&root).unwrap_err();
    let canonical_bad = fs::canonicalize(&bad).unwrap();
    assert!(errs.iter().any(|err| match err {
        ConfigError::Schema { path, .. } => path == &canonical_bad,
        _ => false,
    }));
}

#[test]
fn recursive_include_glob_deep_merge_and_ordering() {
    let dir = TempDir::new().unwrap();
    write_file(
        dir.path(),
        "conf.d/01-base.toml",
        r#"
[general]
gap = 4
cursor_theme = "Breeze"

[[keybind]]
key = "W-1"
action = { go_to_workspace = 1 }

[[window_rule]]
app_id = "^foot$"
workspace = 1
"#,
    );
    write_file(
        dir.path(),
        "conf.d/02-override.toml",
        r#"
[general]
gap = 8

[[keybind]]
key = "W-2"
action = { go_to_workspace = 2 }
"#,
    );
    let root = write_file(
        dir.path(),
        "config.toml",
        r#"
include = ["conf.d/*.toml", "missing_glob/*.toml"]

[general]
workspaces = 6

[[keybind]]
key = "W-3"
action = { go_to_workspace = 3 }

[[window_rule]]
title = "^PIP$"
always_on_top = true
"#,
    );

    let validated = load_and_validate(&root).unwrap();
    // Later include overrides earlier include for `gap`; `01-base` cursor_theme survives;
    // main config overrides `workspaces`.
    assert_eq!(validated.config.general.gap, 8);
    assert_eq!(validated.config.general.cursor_theme, "Breeze");
    assert_eq!(validated.config.general.workspaces, 6);

    // Array tables append in include order then root.
    assert_eq!(validated.keybinds.len(), 3);
    assert_eq!(validated.keybinds[0].action, ActionConfig::GoToWorkspace(1));
    assert_eq!(validated.keybinds[1].action, ActionConfig::GoToWorkspace(2));
    assert_eq!(validated.keybinds[2].action, ActionConfig::GoToWorkspace(3));

    assert_eq!(validated.window_rules.len(), 2);
    assert_eq!(validated.loaded_files.len(), 3);
}

#[test]
fn missing_literal_include_fails() {
    let dir = TempDir::new().unwrap();
    let root = write_file(
        dir.path(),
        "config.toml",
        "include = [\"does-not-exist.toml\"]\n",
    );
    let errs = load_and_validate(&root).unwrap_err();
    assert!(errs
        .iter()
        .any(|e| matches!(e, ConfigError::IncludeNotFound { .. })));
}

#[test]
fn include_cycle_detection_direct_indirect_and_diamond() {
    // Direct self-cycle: a -> a
    let dir1 = TempDir::new().unwrap();
    let a1 = write_file(dir1.path(), "a.toml", "include = [\"a.toml\"]\n");
    let errs1 = load_and_validate(&a1).unwrap_err();
    assert!(errs1
        .iter()
        .any(|e| matches!(e, ConfigError::IncludeCycle { chain } if chain.len() == 2)));

    // 3-hop cycle: a -> b -> c -> a
    let dir2 = TempDir::new().unwrap();
    let a2 = write_file(dir2.path(), "a.toml", "include = [\"b.toml\"]\n");
    write_file(dir2.path(), "b.toml", "include = [\"c.toml\"]\n");
    write_file(dir2.path(), "c.toml", "include = [\"a.toml\"]\n");
    let errs2 = load_and_validate(&a2).unwrap_err();
    let formatted = format_errors(&errs2);
    assert!(errs2
        .iter()
        .any(|e| matches!(e, ConfigError::IncludeCycle { chain } if chain.len() == 4)));
    assert!(formatted.contains("include cycle detected"));

    // Diamond include (valid DAG): main -> [a, b], a -> common, b -> common
    let dir3 = TempDir::new().unwrap();
    write_file(
        dir3.path(),
        "common.toml",
        "[[keybind]]\nkey = \"W-q\"\naction = \"close\"\n",
    );
    write_file(dir3.path(), "a.toml", "include = [\"common.toml\"]\n");
    write_file(dir3.path(), "b.toml", "include = [\"common.toml\"]\n");
    let main3 = write_file(
        dir3.path(),
        "main.toml",
        "include = [\"a.toml\", \"b.toml\"]\n",
    );
    let validated = load_and_validate(&main3).unwrap();
    assert_eq!(validated.keybinds.len(), 1);
}

#[cfg(unix)]
#[test]
fn symlink_include_cycle_is_detected() {
    let dir = TempDir::new().unwrap();
    let a = write_file(dir.path(), "a.toml", "include = [\"b_link.toml\"]\n");
    let b = write_file(dir.path(), "b.toml", "include = [\"a_link.toml\"]\n");
    std::os::unix::fs::symlink(&b, dir.path().join("b_link.toml")).unwrap();
    std::os::unix::fs::symlink(&a, dir.path().join("a_link.toml")).unwrap();

    let errs = load_and_validate(&a).unwrap_err();
    assert!(errs
        .iter()
        .any(|e| matches!(e, ConfigError::IncludeCycle { .. })));
}

#[test]
fn keybind_parser_styles_equivalence_and_validation() {
    let combo1 = KeyCombo::parse("W-C-S-p").unwrap();
    assert_eq!(
        combo1.modifiers,
        Modifiers::SUPER | Modifiers::CTRL | Modifiers::SHIFT
    );
    assert_eq!(combo1.keysym, "p");

    let combo2 = KeyCombo::parse("ctrl+super+alt+a").unwrap();
    assert_eq!(
        combo2.modifiers,
        Modifiers::CTRL | Modifiers::SUPER | Modifiers::ALT
    );
    assert_eq!(combo2.keysym, "a");

    // Canonical equivalence between dash and plus notation.
    assert_eq!(
        KeyCombo::parse("W-Left").unwrap(),
        KeyCombo::parse("super+left").unwrap()
    );
    assert_eq!(
        KeyCombo::parse("C-W-A-comma").unwrap(),
        KeyCombo::parse("ctrl+win+mod1+comma").unwrap()
    );

    // Special keysyms.
    for valid in [
        "Return",
        "W-Tab",
        "XF86Tools",
        "XF86AudioRaiseVolume",
        "F19",
        "Print",
        "C-W-A-period",
        "C-W-A-semicolon",
        "C-W-A-apostrophe",
        "ctrl+super+alt+slash",
        "KP_Enter",
        "U00E9",
    ] {
        assert!(KeyCombo::parse(valid).is_ok(), "expected valid: {valid}");
    }

    // Invalid key combos.
    for invalid in [
        "",
        "   ",
        "W-",
        "+a",
        "W--a",
        "ctrl++a",
        "W+C-a",
        "C-C-a",
        "W-M-a",
        "Hyper-a",
        "W-F0",
        "W-F36",
        "W-NotARealKey",
        "W-a b",
    ] {
        assert!(
            KeyCombo::parse(invalid).is_err(),
            "expected invalid: {invalid}"
        );
    }
}

#[test]
fn press_and_release_bindings_on_same_key_coexist() {
    let raw = r#"
[[keybind]]
key = "F19"
on = "press"
action = { exec = ["dictate", "start"] }

[[keybind]]
key = "F19"
on = "release"
action = { exec = ["dictate", "stop"] }

[[keybind]]
key = "W-Return"
action = { exec = ["foot"] }
"#;

    let validated = load_from_str(raw, Path::new("/tmp/virtual/config.toml")).unwrap();
    assert_eq!(validated.keybinds.len(), 3);

    let f19 = KeyCombo::parse("F19").unwrap();
    let (press, release) = validated.keybinds_for_combo(&f19);

    assert_eq!(
        press.unwrap().action,
        ActionConfig::Exec(vec!["dictate".to_string(), "start".to_string()])
    );
    assert_eq!(
        release.unwrap().action,
        ActionConfig::Exec(vec!["dictate".to_string(), "stop".to_string()])
    );

    // Default `on` omits to `Press`.
    let w_ret = KeyCombo::parse("W-Return").unwrap();
    assert_eq!(
        validated
            .lookup_keybind(&w_ret, TriggerPhase::Press)
            .unwrap()
            .action,
        ActionConfig::Exec(vec!["foot".to_string()])
    );
    assert!(validated
        .lookup_keybind(&w_ret, TriggerPhase::Release)
        .is_none());
}

#[test]
fn launcher_toml_candidate_chains_and_modes() {
    let content = r#"
launch = "confirm"

"b" = "Brave || Google Chrome || Chromium"
"t" = { app = "Foot || Alacritty", launch = "always" }
"n" = { app = "Obsidian" }
"#;
    let table = parse_launcher_toml(content, Path::new("launch-app.toml")).unwrap();
    assert_eq!(table.default_launch, LaunchMode::Confirm);
    assert_eq!(table.entries.len(), 3);

    let b = &table.entries["b"];
    assert_eq!(b.candidates, vec!["Brave", "Google Chrome", "Chromium"]);
    assert_eq!(b.launch, LaunchMode::Confirm);

    let t = &table.entries["t"];
    assert_eq!(t.candidates, vec!["Foot", "Alacritty"]);
    assert_eq!(t.launch, LaunchMode::Always);

    let n = &table.entries["n"];
    assert_eq!(n.candidates, vec!["Obsidian"]);
    assert_eq!(n.launch, LaunchMode::Confirm);

    assert!(parse_candidate_chain("").is_err());
    assert!(parse_candidate_chain("A || ").is_err());
    assert!(parse_candidate_chain(" || B").is_err());

    let bad_mode = "launch = \"sometimes\"\n\"a\" = \"Foot\"\n";
    assert!(parse_launcher_toml(bad_mode, Path::new("launch-app.toml")).is_err());

    let bad_table_field = "\"a\" = { app = \"Foot\", extra = 1 }\n";
    assert!(parse_launcher_toml(bad_table_field, Path::new("launch-app.toml")).is_err());

    let shared_with_ui_sections = r#"
launch = "confirm"
"ctrl+super+alt+t" = "Foot"

[keyboard]
layout = "us"
repeat_rate = 35

[tray]
enabled = true
show_clock = false
"#;
    let parsed_shared =
        parse_launcher_toml(shared_with_ui_sections, Path::new("launch-app.toml")).unwrap();
    assert_eq!(parsed_shared.entries.len(), 1);
    assert_eq!(
        parsed_shared.entries["ctrl+super+alt+t"].candidates,
        vec!["Foot"]
    );

    let bad_chord_table = "\"ctrl+super+alt+x\" = { wrong = true }\n";
    assert!(parse_launcher_toml(bad_chord_table, Path::new("launch-app.toml")).is_err());
}

#[test]
fn launcher_file_via_launcher_and_outputs_sections() {
    let dir = TempDir::new().unwrap();
    let launch_path = write_file(
        dir.path(),
        "launch-app.toml",
        "launch = \"never\"\n\"e\" = \"Zed || Neovim\"\n",
    );
    let other_path = write_file(
        dir.path(),
        "other-launch.toml",
        "launch = \"always\"\n\"f\" = \"Foot\"\n",
    );

    // 1. `[launcher].file`
    let cfg1 = write_file(
        dir.path(),
        "cfg1.toml",
        "[launcher]\nfile = \"launch-app.toml\"\n",
    );
    let v1 = load_and_validate(&cfg1).unwrap();
    assert_eq!(
        v1.launcher_table.as_ref().unwrap().entries["e"].candidates,
        vec!["Zed", "Neovim"]
    );
    assert!(v1
        .watched_files()
        .contains(&fs::canonicalize(&launch_path).unwrap()));

    // 2. `[outputs].launcher_file`
    let cfg2 = write_file(
        dir.path(),
        "cfg2.toml",
        "[outputs]\nlauncher_file = \"launch-app.toml\"\n",
    );
    let v2 = load_and_validate(&cfg2).unwrap();
    assert_eq!(
        v2.launcher_table.as_ref().unwrap().default_launch,
        LaunchMode::Never
    );

    // 3. Conflict between `[launcher].file` and `[outputs].launcher_file` fails cleanly
    let cfg3 = write_file(
        dir.path(),
        "cfg3.toml",
        "[launcher]\nfile = \"launch-app.toml\"\n[outputs]\nlauncher_file = \"other-launch.toml\"\n",
    );
    let errs = load_and_validate(&cfg3).unwrap_err();
    assert!(errs.iter().any(|e| matches!(
        e,
        ConfigError::InvalidValue {
            field: "outputs.launcher_file",
            ..
        }
    )));

    // Keep `other_path` used directly via `load_launcher_toml`
    let direct = load_launcher_toml(&other_path).unwrap();
    assert_eq!(direct.default_launch, LaunchMode::Always);
}

#[test]
fn launcher_table_chords_index_into_keybinds_with_explicit_override() {
    let dir = TempDir::new().unwrap();
    write_file(
        dir.path(),
        "launch-app.toml",
        r#"
launch = "confirm"
"ctrl+super+alt+a" = "Anki"
"ctrl+super+alt+b" = { app = "Brave || Brave Browser", launch = "always" }
"#,
    );
    let root = write_file(
        dir.path(),
        "config.toml",
        r#"
[launcher]
file = "launch-app.toml"
command_template = "~/.config/kanso/launch-app.sh {flag} {chain}"

[[keybind]]
key = "C-W-A-b"
action = "close"
"#,
    );

    let validated = load_and_validate(&root).unwrap();

    let combo_a = KeyCombo::parse("C-W-A-a").unwrap();
    assert_eq!(
        validated
            .lookup_keybind(&combo_a, TriggerPhase::Press)
            .unwrap()
            .action,
        ActionConfig::LaunchApp {
            candidates: vec!["Anki".to_string()],
            launch_mode: LaunchMode::Confirm,
        }
    );

    // Explicit `[[keybind]]` overrides the launcher entry for the same chord on Press.
    let combo_b = KeyCombo::parse("C-W-A-b").unwrap();
    assert_eq!(
        validated
            .lookup_keybind(&combo_b, TriggerPhase::Press)
            .unwrap()
            .action,
        ActionConfig::Close
    );

    // Invalid chord inside `launch-app.toml` surfaces as `InvalidLauncherEntry`.
    write_file(
        dir.path(),
        "bad-launch.toml",
        "\"Invalid+NotARealKey\" = \"Foo\"\n",
    );
    let bad_root = write_file(
        dir.path(),
        "bad-config.toml",
        "[launcher]\nfile = \"bad-launch.toml\"\n",
    );
    let errs = load_and_validate(&bad_root).unwrap_err();
    assert!(errs
        .iter()
        .any(|e| matches!(e, ConfigError::InvalidLauncherEntry { .. })));
}

#[test]
fn window_rule_regex_validation_and_matching() {
    let bad_regex = r#"
[[window_rule]]
title = "[unclosed"
always_on_top = true
"#;
    let errs = load_from_str(bad_regex, Path::new("/tmp/virtual/config.toml")).unwrap_err();
    assert!(errs
        .iter()
        .any(|e| matches!(e, ConfigError::InvalidRegex { field: "title", .. })));

    let empty_rule = "[[window_rule]]\nalways_on_top = true\n";
    let errs2 = load_from_str(empty_rule, Path::new("/tmp/virtual/config.toml")).unwrap_err();
    assert!(errs2.iter().any(|e| matches!(
        e,
        ConfigError::InvalidValue {
            field: "window_rule",
            ..
        }
    )));

    let valid = r#"
[[window_rule]]
app_id = "^firefox$"
title = "Picture-in-Picture"
always_on_top = true
inhibit_idle = true
"#;
    let cfg = load_from_str(valid, Path::new("/tmp/virtual/config.toml")).unwrap();
    assert_eq!(
        cfg.matching_window_rules(Some("firefox"), Some("Picture-in-Picture"))
            .len(),
        1
    );
    assert!(cfg
        .matching_window_rules(Some("firefox"), Some("Home"))
        .is_empty());
    assert!(cfg
        .matching_window_rules(Some("chromium"), Some("Picture-in-Picture"))
        .is_empty());
}

#[test]
fn expand_tilde_handles_home_prefix() {
    let home = Path::new("/tmp/mock-home");
    assert_eq!(expand_tilde_with_home("~", Some(home)), home);
    assert_eq!(
        expand_tilde_with_home("~/.config/kanso/extra.toml", Some(home)),
        PathBuf::from("/tmp/mock-home/.config/kanso/extra.toml")
    );
    assert_eq!(
        expand_tilde_with_home("relative/file.toml", Some(home)),
        PathBuf::from("relative/file.toml")
    );
}

#[test]
fn example_config_toml_is_strictly_valid() {
    let example_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/config.toml");
    let validated = load_and_validate(&example_path).unwrap_or_else(|errs| {
        panic!(
            "examples/config.toml failed validation:\n{}",
            format_errors(&errs)
        )
    });

    assert_eq!(validated.config.general.decoration, DecorationMode::Client);
    assert_eq!(validated.config.general.gap, 0);
    assert_eq!(validated.config.general.workspaces, 4);
    assert!(!validated.config.general.animations);
    assert!(validated.config.xwayland.satellite);
    assert_eq!(
        validated
            .config
            .env
            .get("XCURSOR_THEME")
            .map(String::as_str),
        Some("Adwaita")
    );
    assert_eq!(
        validated.config.env.get("XCURSOR_SIZE").map(String::as_str),
        Some("24")
    );
    assert!(validated.autostart.is_empty());

    // Check F19 has both press and release bindings.
    let f19 = KeyCombo::parse("F19").unwrap();
    let (press, release) = validated.keybinds_for_combo(&f19);
    assert!(press.is_some());
    assert!(release.is_some());

    // Check MRU ping-pong and Cap+, . ; ' snapping.
    let w_tab = KeyCombo::parse("W-Tab").unwrap();
    assert_eq!(
        validated
            .lookup_keybind(&w_tab, TriggerPhase::Press)
            .unwrap()
            .action,
        ActionConfig::MruPingPong
    );
    let cap_comma = KeyCombo::parse("C-W-A-comma").unwrap();
    assert_eq!(
        validated
            .lookup_keybind(&cap_comma, TriggerPhase::Press)
            .unwrap()
            .action,
        ActionConfig::Snap {
            edge: EdgeConfig::Left
        }
    );

    // Check built-in `[launcher]` defaults & inline `[launcher.apps]`.
    let launcher = validated.config.launcher.as_ref().unwrap();
    assert_eq!(launcher.default_launch, LaunchMode::Confirm);
    assert_eq!(launcher.confirm_timeout_ms, 2000);
    assert!(launcher.toggle_to_previous);
    assert!(launcher.confirm_notify);
    assert_eq!(launcher.command_template, None);
    assert_eq!(
        validated
            .lookup_keybind(
                &KeyCombo::parse("ctrl+super+alt+t").unwrap(),
                TriggerPhase::Press
            )
            .unwrap()
            .action,
        ActionConfig::LaunchApp {
            candidates: vec!["kitty".to_string(), "Terminal".to_string()],
            launch_mode: LaunchMode::Confirm,
        }
    );
    assert_eq!(
        validated
            .lookup_keybind(
                &KeyCombo::parse("ctrl+super+alt+n").unwrap(),
                TriggerPhase::Press
            )
            .unwrap()
            .action,
        ActionConfig::LaunchApp {
            candidates: vec!["Alacritty".to_string()],
            launch_mode: LaunchMode::Always,
        }
    );
}

#[test]
fn env_parsing_and_include_override_order() {
    let dir = TempDir::new().unwrap();
    write_file(
        dir.path(),
        "conf.d/01-base.toml",
        r#"
[env]
XCURSOR_THEME = "Breeze"
XCURSOR_SIZE = "24"
EMPTY_ALLOWED = ""
include = "literal_env_value"
"#,
    );
    write_file(
        dir.path(),
        "conf.d/02-override.toml",
        r#"
[env]
XCURSOR_SIZE = "32"
QT_QPA_PLATFORM = "wayland"
"#,
    );
    let root = write_file(
        dir.path(),
        "config.toml",
        r#"
include = ["conf.d/*.toml"]

[env]
XCURSOR_THEME = "Adwaita"
MOZ_ENABLE_WAYLAND = "1"
"#,
    );

    let validated = load_and_validate(&root).unwrap();
    assert_eq!(validated.config.env.len(), 6);
    assert_eq!(validated.config.env["XCURSOR_THEME"], "Adwaita");
    assert_eq!(validated.config.env["XCURSOR_SIZE"], "32");
    assert_eq!(validated.config.env["EMPTY_ALLOWED"], "");
    assert_eq!(validated.config.env["include"], "literal_env_value");
    assert_eq!(validated.config.env["QT_QPA_PLATFORM"], "wayland");
    assert_eq!(validated.config.env["MOZ_ENABLE_WAYLAND"], "1");
}

#[test]
fn env_rejects_invalid_keys_and_nul_values() {
    let invalid_cases = [
        "[env]\n\"\" = \"val\"\n",
        "[env]\n\"   \" = \"val\"\n",
        "[env]\n\"FOO=BAR\" = \"val\"\n",
        "[env]\n\"FOO\\u0000BAR\" = \"val\"\n",
        "[env]\nFOO = \"bad\\u0000val\"\n",
    ];

    for raw in invalid_cases {
        let errs = load_from_str(raw, Path::new("/tmp/virtual/config.toml"))
            .expect_err(&format!("expected env validation error for:\n{raw}"));
        assert!(
            errs.iter()
                .any(|e| matches!(e, ConfigError::InvalidValue { field: "env", .. })),
            "expected InvalidValue on `env` for:\n{raw}\ngot: {errs:?}"
        );
    }

    // Invalid `[env]` key in an included file reports the included file's path.
    let dir = TempDir::new().unwrap();
    let bad_inc = write_file(
        dir.path(),
        "conf.d/bad-env.toml",
        "[env]\n\"BAD=KEY\" = \"1\"\n",
    );
    let root = write_file(
        dir.path(),
        "config.toml",
        "include = [\"conf.d/bad-env.toml\"]\n",
    );
    let errs = load_and_validate(&root).unwrap_err();
    let canonical_bad = fs::canonicalize(&bad_inc).unwrap();
    assert!(errs.iter().any(|e| matches!(
        e,
        ConfigError::InvalidValue {
            path,
            field: "env",
            ..
        } if path == &canonical_bad
    )));
}

#[test]
fn autostart_exec_exec_shell_and_include_ordering() {
    let dir = TempDir::new().unwrap();
    write_file(
        dir.path(),
        "conf.d/01-base.toml",
        r##"
[[autostart]]
exec = ["swaybg", "-m", "fill", "-c", "#1e1e2e"]
"##,
    );
    write_file(
        dir.path(),
        "conf.d/02-extra.toml",
        r#"
[[autostart]]
exec_shell = "wl-paste --watch cliphist store"
"#,
    );
    let root = write_file(
        dir.path(),
        "config.toml",
        r#"
include = ["conf.d/*.toml"]

[[autostart]]
exec = ["swaync"]
"#,
    );

    let validated = load_and_validate(&root).unwrap();
    assert_eq!(
        validated.config.autostart,
        vec![
            AutostartConfig {
                exec: vec![
                    "swaybg".to_string(),
                    "-m".to_string(),
                    "fill".to_string(),
                    "-c".to_string(),
                    "#1e1e2e".to_string(),
                ],
                exec_shell: None,
            },
            AutostartConfig {
                exec: Vec::new(),
                exec_shell: Some("wl-paste --watch cliphist store".to_string()),
            },
            AutostartConfig {
                exec: vec!["swaync".to_string()],
                exec_shell: None,
            },
        ]
    );
    assert_eq!(
        validated.autostart,
        vec![
            AutostartCommand::Exec(vec![
                "swaybg".to_string(),
                "-m".to_string(),
                "fill".to_string(),
                "-c".to_string(),
                "#1e1e2e".to_string(),
            ]),
            AutostartCommand::ExecShell("wl-paste --watch cliphist store".to_string()),
            AutostartCommand::Exec(vec!["swaync".to_string()]),
        ]
    );
}

#[test]
fn autostart_rejects_invalid_combinations() {
    let cases = [
        (
            "[[autostart]]\nexec = [\"swaync\"]\nexec_shell = \"swaync\"\n",
            "autostart",
        ),
        (
            "[[autostart]]\nexec = []\nexec_shell = \"swaync\"\n",
            "autostart",
        ),
        (
            "[[autostart]]\nexec = [\"swaync\"]\nexec_shell = \"\"\n",
            "autostart",
        ),
        ("[[autostart]]\n", "autostart"),
        ("[[autostart]]\nexec = []\n", "autostart.exec"),
        ("[[autostart]]\nexec = [\"\"]\n", "autostart.exec"),
        (
            "[[autostart]]\nexec = [\"   \", \"--arg\"]\n",
            "autostart.exec",
        ),
        ("[[autostart]]\nexec_shell = \"\"\n", "autostart.exec_shell"),
        (
            "[[autostart]]\nexec_shell = \"   \"\n",
            "autostart.exec_shell",
        ),
    ];

    for (raw, expected_field) in cases {
        let errs = load_from_str(raw, Path::new("/tmp/virtual/config.toml"))
            .expect_err(&format!("expected autostart validation error for:\n{raw}"));
        assert!(
            errs.iter().any(|e| matches!(
                e,
                ConfigError::InvalidValue { field, .. } if *field == expected_field
            )),
            "expected InvalidValue `{expected_field}` for:\n{raw}\ngot: {errs:?}"
        );
    }

    // Invalid `[[autostart]]` in an included file reports the included file's path.
    let dir = TempDir::new().unwrap();
    let bad_inc = write_file(dir.path(), "conf.d/bad-autostart.toml", "[[autostart]]\n");
    let root = write_file(
        dir.path(),
        "config.toml",
        "include = [\"conf.d/bad-autostart.toml\"]\n",
    );
    let errs = load_and_validate(&root).unwrap_err();
    let canonical_bad = fs::canonicalize(&bad_inc).unwrap();
    assert!(errs.iter().any(|e| matches!(
        e,
        ConfigError::InvalidValue {
            path,
            field: "autostart",
            ..
        } if path == &canonical_bad
    )));
}

#[test]
fn new_idle_outputs_fields_and_action_shorthands_parse_and_validate() {
    let raw = r#"
[outputs]
on_external_connected_cmd = "~/.local/bin/on-ext"

[idle]
fade_cmd = "brightnessctl -s set 10%"
caffeine_inhibit_logind = false

[[keybind]]
key = "W-l"
action = "lock"

[[keybind]]
key = "W-S-l"
action = { lock = { skip_fade = true } }

[[keybind]]
key = "W-A-l"
action = { lock = {} }

[[keybind]]
key = "W-S-u"
action = "unminimize_last"

[[keybind]]
key = "W-Page_Down"
action = "next_workspace"

[[keybind]]
key = "W-Page_Up"
action = "previous_workspace"
"#;

    let validated = load_from_str(raw, Path::new("/tmp/virtual/config.toml")).unwrap();
    assert_eq!(
        validated
            .config
            .outputs
            .on_external_connected_cmd
            .as_deref(),
        Some("~/.local/bin/on-ext")
    );
    assert_eq!(
        validated.config.idle.fade_cmd.as_deref(),
        Some("brightnessctl -s set 10%")
    );
    assert!(!validated.config.idle.caffeine_inhibit_logind);

    assert_eq!(
        validated
            .lookup_keybind(&KeyCombo::parse("W-l").unwrap(), TriggerPhase::Press)
            .unwrap()
            .action,
        ActionConfig::Lock { skip_fade: false }
    );
    assert_eq!(
        validated
            .lookup_keybind(&KeyCombo::parse("W-S-l").unwrap(), TriggerPhase::Press)
            .unwrap()
            .action,
        ActionConfig::Lock { skip_fade: true }
    );
    assert_eq!(
        validated
            .lookup_keybind(&KeyCombo::parse("W-A-l").unwrap(), TriggerPhase::Press)
            .unwrap()
            .action,
        ActionConfig::Lock { skip_fade: false }
    );
    assert_eq!(
        validated
            .lookup_keybind(&KeyCombo::parse("W-S-u").unwrap(), TriggerPhase::Press)
            .unwrap()
            .action,
        ActionConfig::UnminimizeLast
    );
    assert_eq!(
        validated
            .lookup_keybind(
                &KeyCombo::parse("W-Page_Down").unwrap(),
                TriggerPhase::Press
            )
            .unwrap()
            .action,
        ActionConfig::NextWorkspace
    );
    assert_eq!(
        validated
            .lookup_keybind(&KeyCombo::parse("W-Page_Up").unwrap(), TriggerPhase::Press)
            .unwrap()
            .action,
        ActionConfig::PreviousWorkspace
    );

    // Blank commands are rejected cleanly.
    for (bad_cfg, expected_field) in [
        (
            "[outputs]\non_external_connected_cmd = \"   \"\n",
            "outputs.on_external_connected_cmd",
        ),
        ("[idle]\nfade_cmd = \"\"\n", "idle.fade_cmd"),
    ] {
        let errs = load_from_str(bad_cfg, Path::new("/tmp/virtual/config.toml")).unwrap_err();
        assert!(
            errs.iter().any(|e| matches!(
                e,
                ConfigError::InvalidValue { field, .. } if *field == expected_field
            )),
            "expected InvalidValue `{expected_field}`, got: {errs:?}"
        );
    }
}

#[test]
fn inline_launcher_apps_and_defaults_parse_merge_and_override() {
    let raw = r#"
[launcher]
default_launch = "always"
confirm_timeout_ms = 1500
toggle_to_previous = false
confirm_notify = false
confirm_notify_cmd = "notify-send {app}"

[launcher.apps]
"C-W-A-t" = "kitty || Terminal"
"C-W-A-b" = { app = "Firefox" }
"C-W-A-n" = { app = "Alacritty", launch = "never" }

[[keybind]]
key = "C-W-A-n"
action = "close"
"#;

    let validated = load_from_str(raw, Path::new("/tmp/virtual/config.toml")).unwrap();
    let launcher = validated.config.launcher.as_ref().unwrap();
    assert_eq!(launcher.command_template, None);
    assert_eq!(launcher.default_launch, LaunchMode::Always);
    assert_eq!(launcher.confirm_timeout_ms, 1500);
    assert!(!launcher.toggle_to_previous);
    assert!(!launcher.confirm_notify);
    assert_eq!(
        launcher.confirm_notify_cmd.as_deref(),
        Some("notify-send {app}")
    );
    assert_eq!(
        launcher.apps.get("C-W-A-t"),
        Some(&LauncherAppSpec::Chain("kitty || Terminal".to_string()))
    );
    assert_eq!(
        launcher.apps.get("C-W-A-b"),
        Some(&LauncherAppSpec::Detailed(LauncherAppDetails {
            app: "Firefox".to_string(),
            launch: None,
        }))
    );
    assert_eq!(
        launcher.apps.get("C-W-A-n"),
        Some(&LauncherAppSpec::Detailed(LauncherAppDetails {
            app: "Alacritty".to_string(),
            launch: Some(LaunchMode::Never),
        }))
    );

    let table = validated.launcher_table.as_ref().unwrap();
    assert_eq!(table.default_launch, LaunchMode::Always);
    assert_eq!(table.entries.len(), 3);
    assert_eq!(
        validated
            .lookup_keybind(&KeyCombo::parse("C-W-A-t").unwrap(), TriggerPhase::Press)
            .unwrap()
            .action,
        ActionConfig::LaunchApp {
            candidates: vec!["kitty".to_string(), "Terminal".to_string()],
            launch_mode: LaunchMode::Always,
        }
    );
    assert_eq!(
        validated
            .lookup_keybind(&KeyCombo::parse("C-W-A-b").unwrap(), TriggerPhase::Press)
            .unwrap()
            .action,
        ActionConfig::LaunchApp {
            candidates: vec!["Firefox".to_string()],
            launch_mode: LaunchMode::Always,
        }
    );
    // Explicit `[[keybind]]` overrides inline `[launcher.apps]` on Press.
    assert_eq!(
        validated
            .lookup_keybind(&KeyCombo::parse("C-W-A-n").unwrap(), TriggerPhase::Press)
            .unwrap()
            .action,
        ActionConfig::Close
    );
}

#[test]
fn inline_launcher_apps_merge_with_external_file_and_includes() {
    let dir = TempDir::new().unwrap();
    let launch_file = write_file(
        dir.path(),
        "launch-app.toml",
        r#"
launch = "confirm"
"ctrl+super+alt+a" = "Anki"
"ctrl+super+alt+b" = "OldBrowser"
"C-W-A-c" = "OldEditor"
"#,
    );
    let inc_file = write_file(
        dir.path(),
        "conf.d/launcher.toml",
        r#"
[launcher]
default_launch = "always"

[launcher.apps]
"ctrl+super+alt+b" = "Firefox"
"ctrl+super+alt+d" = "Dolphin"
"#,
    );
    let root = write_file(
        dir.path(),
        "config.toml",
        r#"
include = ["conf.d/*.toml"]

[launcher]
file = "launch-app.toml"

[launcher.apps]
"ctrl+super+alt+c" = { app = "Zed", launch = "never" }
"ctrl+super+alt+d" = "Nautilus"
"#,
    );

    let validated = load_and_validate(&root).unwrap();
    let table = validated.launcher_table.as_ref().unwrap();
    // External `launch-app.toml` entry not overridden survives.
    assert_eq!(
        validated
            .lookup_keybind(
                &KeyCombo::parse("ctrl+super+alt+a").unwrap(),
                TriggerPhase::Press
            )
            .unwrap()
            .action,
        ActionConfig::LaunchApp {
            candidates: vec!["Anki".to_string()],
            launch_mode: LaunchMode::Confirm,
        }
    );
    // Included `[launcher.apps]` overrides external file and inherits `default_launch = "always"`.
    assert_eq!(
        validated
            .lookup_keybind(
                &KeyCombo::parse("ctrl+super+alt+b").unwrap(),
                TriggerPhase::Press
            )
            .unwrap()
            .action,
        ActionConfig::LaunchApp {
            candidates: vec!["Firefox".to_string()],
            launch_mode: LaunchMode::Always,
        }
    );
    // Inline `"ctrl+super+alt+c"` overrides `"C-W-A-c"` in external file cleanly.
    assert!(!table.entries.contains_key("C-W-A-c"));
    assert_eq!(
        validated
            .lookup_keybind(&KeyCombo::parse("C-W-A-c").unwrap(), TriggerPhase::Press)
            .unwrap()
            .action,
        ActionConfig::LaunchApp {
            candidates: vec!["Zed".to_string()],
            launch_mode: LaunchMode::Never,
        }
    );
    // Main config `[launcher.apps]` overrides included `[launcher.apps]` for the same chord.
    assert_eq!(
        validated
            .lookup_keybind(
                &KeyCombo::parse("ctrl+super+alt+d").unwrap(),
                TriggerPhase::Press
            )
            .unwrap()
            .action,
        ActionConfig::LaunchApp {
            candidates: vec!["Nautilus".to_string()],
            launch_mode: LaunchMode::Always,
        }
    );

    let watched = validated.watched_files();
    assert!(watched.contains(&fs::canonicalize(&launch_file).unwrap()));
    assert!(watched.contains(&fs::canonicalize(&inc_file).unwrap()));
    assert!(watched.contains(&fs::canonicalize(&root).unwrap()));
}

#[test]
fn launcher_validation_rejects_bad_timeout_blank_cmds_and_invalid_entries() {
    let scalar_cases = [
        (
            "[launcher]\nconfirm_timeout_ms = 0\n",
            "launcher.confirm_timeout_ms",
        ),
        (
            "[launcher]\ncommand_template = \"   \"\n",
            "launcher.command_template",
        ),
        (
            "[launcher]\nconfirm_notify_cmd = \"\"\n",
            "launcher.confirm_notify_cmd",
        ),
    ];
    for (raw, expected_field) in scalar_cases {
        let errs = load_from_str(raw, Path::new("/tmp/virtual/config.toml")).unwrap_err();
        assert!(
            errs.iter().any(|e| matches!(
                e,
                ConfigError::InvalidValue { field, .. } if *field == expected_field
            )),
            "expected InvalidValue `{expected_field}` for:\n{raw}\ngot: {errs:?}"
        );
    }

    let entry_cases = [
        "[launcher.apps]\n\"\" = \"Foot\"\n",
        "[launcher.apps]\n\"   \" = \"Foot\"\n",
        "[launcher.apps]\n\"W-a\" = \"Foot || \"\n",
        "[launcher.apps]\n\"W-a\" = { app = \"\" }\n",
        "[launcher.apps]\n\"Invalid+NotARealKey\" = \"Foot\"\n",
    ];
    for raw in entry_cases {
        let errs = load_from_str(raw, Path::new("/tmp/virtual/config.toml")).unwrap_err();
        assert!(
            errs.iter()
                .any(|e| matches!(e, ConfigError::InvalidLauncherEntry { .. })),
            "expected InvalidLauncherEntry for:\n{raw}\ngot: {errs:?}"
        );
    }

    // Invalid inline chord alongside valid external `launcher.file` reports root config path.
    let dir = TempDir::new().unwrap();
    write_file(dir.path(), "launch-app.toml", "\"W-f\" = \"Foot\"\n");
    let root = write_file(
        dir.path(),
        "config.toml",
        "[launcher]\nfile = \"launch-app.toml\"\n[launcher.apps]\n\"Invalid+Key\" = \"Kitty\"\n",
    );
    let canonical_root = fs::canonicalize(&root).unwrap();
    let errs = load_and_validate(&root).unwrap_err();
    assert!(errs.iter().any(|e| matches!(
        e,
        ConfigError::InvalidLauncherEntry { path, chord, .. }
            if path == &canonical_root && chord == "Invalid+Key"
    )));
}

#[test]
fn compact_keybinds_table_exec_shorthand_includes_and_precedence() {
    let dir = TempDir::new().unwrap();
    let inc_file = write_file(
        dir.path(),
        "conf.d/base.toml",
        r#"
[keybinds]
"W-Return" = ["foot"]
"W-Left" = { snap = { edge = "left" } }
"super+right" = "close"
"W-S-1" = { send_to_workspace = { workspace = 1, follow = true } }
"W-l" = "lock"
"#,
    );
    let root = write_file(
        dir.path(),
        "config.toml",
        r#"
include = ["conf.d/*.toml"]

[launcher.apps]
"C-W-A-t" = "kitty"

[keybinds]
"W-Return" = ["kitty", "--single-instance"]
"W-Left" = { exec = ["rofi", "-show", "drun"] }
"W-Right" = { snap = { edge = "right" } }
"W-c" = "toggle_caffeine"
"W-S-l" = { lock = { skip_fade = true } }
"W-1" = { go_to_workspace = 1 }
"C-W-A-t" = "close"
"W-q" = ["alacritty"]

[[keybind]]
key = "W-q"
action = "close"

[[keybind]]
key = "W-Return"
on = "release"
action = "mru_ping_pong"
"#,
    );

    let validated = load_and_validate(&root).unwrap();
    assert!(validated
        .watched_files()
        .contains(&fs::canonicalize(&inc_file).unwrap()));

    // Exec array shorthand in `[keybinds]` overrides include.
    assert_eq!(
        validated
            .lookup_keybind(&KeyCombo::parse("W-Return").unwrap(), TriggerPhase::Press)
            .unwrap()
            .action,
        ActionConfig::Exec(vec!["kitty".to_string(), "--single-instance".to_string()])
    );
    // `[[keybind]]` with `on = "release"` coexists cleanly with `[keybinds]` press entry.
    assert_eq!(
        validated
            .lookup_keybind(&KeyCombo::parse("W-Return").unwrap(), TriggerPhase::Release)
            .unwrap()
            .action,
        ActionConfig::MruPingPong
    );
    // Table action in include overridden wholesale by another table action in root (no stale `snap` key).
    assert_eq!(
        validated
            .lookup_keybind(&KeyCombo::parse("W-Left").unwrap(), TriggerPhase::Press)
            .unwrap()
            .action,
        ActionConfig::Exec(vec![
            "rofi".to_string(),
            "-show".to_string(),
            "drun".to_string(),
        ])
    );
    // Alternate key spelling in root (`W-Right`) overrides included `"super+right"`.
    assert_eq!(
        validated
            .lookup_keybind(&KeyCombo::parse("W-Right").unwrap(), TriggerPhase::Press)
            .unwrap()
            .action,
        ActionConfig::Snap {
            edge: EdgeConfig::Right,
        }
    );
    assert_eq!(
        validated
            .lookup_keybind(&KeyCombo::parse("W-c").unwrap(), TriggerPhase::Press)
            .unwrap()
            .action,
        ActionConfig::ToggleCaffeine
    );
    assert_eq!(
        validated
            .lookup_keybind(&KeyCombo::parse("W-l").unwrap(), TriggerPhase::Press)
            .unwrap()
            .action,
        ActionConfig::Lock { skip_fade: false }
    );
    assert_eq!(
        validated
            .lookup_keybind(&KeyCombo::parse("W-S-l").unwrap(), TriggerPhase::Press)
            .unwrap()
            .action,
        ActionConfig::Lock { skip_fade: true }
    );
    assert_eq!(
        validated
            .lookup_keybind(&KeyCombo::parse("W-1").unwrap(), TriggerPhase::Press)
            .unwrap()
            .action,
        ActionConfig::GoToWorkspace(1)
    );
    assert_eq!(
        validated
            .lookup_keybind(&KeyCombo::parse("W-S-1").unwrap(), TriggerPhase::Press)
            .unwrap()
            .action,
        ActionConfig::SendToWorkspace {
            workspace: 1,
            follow: true,
        }
    );
    // `[keybinds]` overrides `[launcher.apps]`.
    assert_eq!(
        validated
            .lookup_keybind(&KeyCombo::parse("C-W-A-t").unwrap(), TriggerPhase::Press)
            .unwrap()
            .action,
        ActionConfig::Close
    );
    // `[[keybind]]` overrides `[keybinds]` on the same Press phase.
    assert_eq!(
        validated
            .lookup_keybind(&KeyCombo::parse("W-q").unwrap(), TriggerPhase::Press)
            .unwrap()
            .action,
        ActionConfig::Close
    );
}

#[test]
fn compact_keybinds_validation_errors_and_source_attribution() {
    let dir = TempDir::new().unwrap();
    let bad_empty_exec = write_file(
        dir.path(),
        "conf.d/bad_exec.toml",
        "[keybinds]\n\"W-x\" = []\n",
    );
    let bad_combo = write_file(
        dir.path(),
        "conf.d/bad_key.toml",
        "[keybinds]\n\"BogusKey\" = \"close\"\n",
    );
    let bad_ws = write_file(
        dir.path(),
        "conf.d/bad_ws.toml",
        "[keybinds]\n\"W-9\" = { go_to_workspace = 9 }\n",
    );
    let root = write_file(dir.path(), "config.toml", "include = [\"conf.d/*.toml\"]\n");

    let errs = load_and_validate(&root).unwrap_err();
    assert!(errs.iter().any(|e| matches!(
        e,
        ConfigError::InvalidAction { path, key, .. }
            if path == &fs::canonicalize(&bad_empty_exec).unwrap() && key == "W-x"
    )));
    assert!(errs.iter().any(|e| matches!(
        e,
        ConfigError::InvalidKeybind { path, key, .. }
            if path == &fs::canonicalize(&bad_combo).unwrap() && key == "BogusKey"
    )));
    assert!(errs.iter().any(|e| matches!(
        e,
        ConfigError::InvalidAction { path, key, .. }
            if path == &fs::canonicalize(&bad_ws).unwrap() && key == "W-9"
    )));

    // Unknown action field in `[keybinds]` is rejected cleanly by deny_unknown_fields.
    let errs_unknown = load_from_str(
        "[keybinds]\n\"W-q\" = { nonexistent_action = true }\n",
        Path::new("/tmp/virtual/config.toml"),
    )
    .unwrap_err();
    assert!(errs_unknown
        .iter()
        .any(|e| matches!(e, ConfigError::Schema { .. })));
}

#[cfg(unix)]
#[test]
fn watched_files_preserves_symlink_aliases_without_inflating_loaded_files() {
    let dir = TempDir::new().unwrap();
    let base = fs::canonicalize(dir.path()).unwrap();
    let store = base.join("store");
    let hm = base.join("hm");
    fs::create_dir_all(store.join("v1")).unwrap();
    fs::create_dir_all(hm.join("conf.d")).unwrap();

    let real_glob_inc = write_file(&store, "v1/01-glob.toml", "[general]\ngap = 6\n");
    let real_direct_inc = write_file(&store, "v1/direct.toml", "[general]\nworkspaces = 5\n");
    let real_launcher = write_file(&store, "v1/launch.toml", "\"W-f\" = \"Foot\"\n");

    let link_glob_inc = hm.join("conf.d/01-glob.toml");
    let link_direct_inc = hm.join("direct.toml");
    let link_launcher = hm.join("launch.toml");
    std::os::unix::fs::symlink(&real_glob_inc, &link_glob_inc).unwrap();
    std::os::unix::fs::symlink(&real_direct_inc, &link_direct_inc).unwrap();
    std::os::unix::fs::symlink(&real_launcher, &link_launcher).unwrap();

    let real_root = write_file(
        &store,
        "v1/config.toml",
        &format!(
            "include = [\"{}\", \"{}\"]\n\n[launcher]\nfile = \"{}\"\n",
            hm.join("conf.d/*.toml").display(),
            link_direct_inc.display(),
            link_launcher.display()
        ),
    );
    let link_root = hm.join("config.toml");
    std::os::unix::fs::symlink(&real_root, &link_root).unwrap();

    let validated = load_and_validate(&link_root).unwrap();

    // `loaded_files` remains strictly 1 canonical entry per loaded TOML config file.
    assert_eq!(validated.loaded_files.len(), 3);
    assert!(validated.loaded_files.contains(&real_glob_inc));
    assert!(validated.loaded_files.contains(&real_direct_inc));
    assert!(validated.loaded_files.contains(&real_root));

    // `watch_aliases` retains all pre-canonical symlink aliases (root, direct & glob includes, launcher).
    assert_eq!(validated.watch_aliases.len(), 4);
    for alias in [&link_root, &link_direct_inc, &link_glob_inc, &link_launcher] {
        assert!(
            validated.watch_aliases.contains(alias),
            "missing watch alias `{}` in {:?}",
            alias.display(),
            validated.watch_aliases
        );
    }

    // `watched_files()` includes the deduplicated union of canonical files, launcher_file, and aliases.
    let watched = validated.watched_files();
    assert_eq!(watched.len(), 8);
    for expected in [
        &real_root,
        &real_direct_inc,
        &real_glob_inc,
        &real_launcher,
        &link_root,
        &link_direct_inc,
        &link_glob_inc,
        &link_launcher,
    ] {
        assert!(
            watched.contains(expected),
            "missing watched path `{}` in {:?}",
            expected.display(),
            watched
        );
    }
}
