//! Portable cross-crate integration tests exercising `kanso-config`, `kanso-core`,
//! and `kanso-ipc` together on both macOS and Linux.

use std::io::{BufReader, Cursor};
use std::path::Path;

use kanso_config::{
    format_errors, load_and_validate, ActionConfig, DecorationMode as ConfigDecorationMode,
    EdgeConfig, KeyCombo, LaunchMode, MruScope as ConfigMruScope, OutputModeConfig,
    ScaleRuleConfig, TriggerPhase, ValidatedConfig, WindowRuleConfig,
};
use kanso_core::{
    is_internal_connector_name, round_rect_to_physical, ConnectorSnapshot, DecorationMode, Edge,
    LogicalRect, MruScope, OutputId, OutputMode, OutputPolicyEngine, PowerAction, PowerEvent,
    PowerState, PowerStateMachine, ScaleRule, SnapTarget, StackingManager, WindowRuleSpec,
    WorkspaceId,
};
use kanso_ipc::{
    decode_line, encode_line, format_response, read_bounded_line, Event, IpcError, OutputInfo,
    Request, Response, WindowInfo, WorkspaceInfo, PROTOCOL_VERSION,
};

fn load_example_config() -> ValidatedConfig {
    let example_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/config.toml");
    load_and_validate(&example_path).unwrap_or_else(|errs| {
        panic!(
            "failed to load `{}`:\n{}",
            example_path.display(),
            format_errors(&errs)
        )
    })
}

fn to_core_output_mode(mode: OutputModeConfig) -> OutputMode {
    match mode {
        OutputModeConfig::Extend => OutputMode::Extend,
        OutputModeConfig::External => OutputMode::ExternalOnly,
        OutputModeConfig::Internal => OutputMode::InternalOnly,
    }
}

fn to_core_scale_rules(rules: &[ScaleRuleConfig]) -> Vec<ScaleRule> {
    rules
        .iter()
        .map(|r| ScaleRule {
            min_width: r.min_width,
            scale: r.scale,
        })
        .collect()
}

fn to_core_decoration(mode: ConfigDecorationMode) -> DecorationMode {
    match mode {
        ConfigDecorationMode::Client => DecorationMode::Client,
        ConfigDecorationMode::Server => DecorationMode::Server,
    }
}

fn to_core_mru_scope(scope: ConfigMruScope) -> MruScope {
    match scope {
        ConfigMruScope::Global => MruScope::Global,
        ConfigMruScope::Workspace => MruScope::ActiveWorkspace,
    }
}

fn to_core_edge(edge: EdgeConfig) -> Edge {
    match edge {
        EdgeConfig::Left => Edge::Left,
        EdgeConfig::Right => Edge::Right,
        EdgeConfig::Up => Edge::Up,
        EdgeConfig::Down => Edge::Down,
    }
}

fn to_core_window_rules(rules: &[WindowRuleConfig]) -> Vec<WindowRuleSpec> {
    rules
        .iter()
        .map(|r| WindowRuleSpec {
            app_id_regex: r.app_id.clone(),
            title_regex: r.title.clone(),
            workspace: r.workspace.and_then(WorkspaceId::new),
            always_on_top: r.always_on_top,
            decoration: r.decoration.map(to_core_decoration),
            inhibit_idle: r.inhibit_idle,
            initial_rect: None,
        })
        .collect()
}

fn connector(name: &str, width: u32, height: u32, refresh_mhz: u32) -> ConnectorSnapshot {
    ConnectorSnapshot {
        name: name.to_owned(),
        is_internal: is_internal_connector_name(name),
        preferred_width: width,
        preferred_height: height,
        preferred_refresh_mhz: refresh_mhz,
    }
}

#[test]
fn example_config_output_policy_multi_monitor_and_lid_scenarios() {
    let validated = load_example_config();
    let cfg = &validated.config;

    assert_eq!(cfg.outputs.mode, OutputModeConfig::Extend);
    assert!(cfg.outputs.lid_closed_external_only);

    let core_mode = to_core_output_mode(cfg.outputs.mode);
    let core_rules = to_core_scale_rules(&cfg.outputs.scale_rules);

    assert!(is_internal_connector_name("eDP-1"));
    assert!(!is_internal_connector_name("DP-1"));
    assert!(!is_internal_connector_name("HDMI-A-1"));

    for width in [1920, 2560, 3840] {
        assert_eq!(
            validated.scale_for_width(width),
            OutputPolicyEngine::resolve_scale(width, &core_rules)
        );
    }

    // Scenario A: 1080p laptop panel (scale 1.25) + 4K external monitor (scale 2.0), lid open.
    let edp_1080p = connector("eDP-1", 1920, 1080, 60_000);
    let ext_4k = connector("DP-1", 3840, 2160, 60_000);
    let layout_a = OutputPolicyEngine::compute_layout(
        core_mode,
        false,
        &[edp_1080p.clone(), ext_4k.clone()],
        &core_rules,
    );
    assert_eq!(layout_a.len(), 2);
    assert!(layout_a[0].enabled);
    assert_eq!(layout_a[0].scale, 1.25);
    assert_eq!(layout_a[0].logical_x, 0);
    assert_eq!(layout_a[0].logical_y, 0);
    assert_eq!(layout_a[0].logical_width, 1536);
    assert_eq!(layout_a[0].logical_height, 864);

    assert!(layout_a[1].enabled);
    assert_eq!(layout_a[1].scale, 2.0);
    assert_eq!(layout_a[1].logical_x, 1536);
    assert_eq!(layout_a[1].logical_y, 0);
    assert_eq!(layout_a[1].logical_width, 1920);
    assert_eq!(layout_a[1].logical_height, 1080);

    // Scenario B: 1440p laptop panel (scale 1.25) + 4K external monitor (scale 2.0), lid open.
    let edp_1440p = connector("eDP-1", 2560, 1440, 120_000);
    let layout_b = OutputPolicyEngine::compute_layout(
        core_mode,
        false,
        &[edp_1440p, ext_4k.clone()],
        &core_rules,
    );
    assert!(layout_b[0].enabled);
    assert_eq!(layout_b[0].scale, 1.25);
    assert_eq!(layout_b[0].logical_x, 0);
    assert_eq!(layout_b[0].logical_width, 2048);
    assert_eq!(layout_b[0].logical_height, 1152);
    assert!(layout_b[1].enabled);
    assert_eq!(layout_b[1].scale, 2.0);
    assert_eq!(layout_b[1].logical_x, 2048);
    assert_eq!(layout_b[1].logical_width, 1920);
    assert_eq!(layout_b[1].logical_height, 1080);

    // Scenario C: Lid closed with external monitor attached disables internal panel.
    let layout_lid_closed = OutputPolicyEngine::compute_layout(
        core_mode,
        cfg.outputs.lid_closed_external_only,
        &[edp_1080p.clone(), ext_4k.clone()],
        &core_rules,
    );
    assert!(!layout_lid_closed[0].enabled);
    assert!(layout_lid_closed[1].enabled);
    assert_eq!(layout_lid_closed[1].logical_x, 0);
    assert_eq!(layout_lid_closed[1].scale, 2.0);

    // Scenario D: Lone-head safety when external display is unplugged (even with lid closed + ExternalOnly).
    let lone_internal = OutputPolicyEngine::compute_layout(
        OutputMode::ExternalOnly,
        true,
        std::slice::from_ref(&edp_1080p),
        &core_rules,
    );
    assert_eq!(lone_internal.len(), 1);
    assert!(lone_internal[0].enabled);
    assert_eq!(lone_internal[0].logical_x, 0);
    assert_eq!(lone_internal[0].scale, 1.25);

    // Lone external display remains enabled even under InternalOnly mode.
    let lone_external = OutputPolicyEngine::compute_layout(
        OutputMode::InternalOnly,
        false,
        std::slice::from_ref(&ext_4k),
        &core_rules,
    );
    assert_eq!(lone_external.len(), 1);
    assert!(lone_external[0].enabled);
    assert_eq!(lone_external[0].logical_x, 0);
    assert_eq!(lone_external[0].scale, 2.0);

    // Scenario E: Explicit InternalOnly and ExternalOnly with both outputs attached.
    let internal_only = OutputPolicyEngine::compute_layout(
        OutputMode::InternalOnly,
        false,
        &[edp_1080p.clone(), ext_4k.clone()],
        &core_rules,
    );
    assert!(internal_only[0].enabled);
    assert!(!internal_only[1].enabled);

    let external_only = OutputPolicyEngine::compute_layout(
        OutputMode::ExternalOnly,
        false,
        &[edp_1080p, ext_4k],
        &core_rules,
    );
    assert!(!external_only[0].enabled);
    assert!(external_only[1].enabled);
    assert_eq!(external_only[1].logical_x, 0);
}

#[test]
fn example_config_stacking_manager_rules_snapping_maximize_and_mru() {
    let validated = load_example_config();
    let cfg = &validated.config;

    // Verify example keybind parsing & independent press/release indexing.
    let w_tab = KeyCombo::parse("W-Tab").unwrap();
    assert_eq!(
        validated
            .lookup_keybind(&w_tab, TriggerPhase::Press)
            .unwrap()
            .action,
        ActionConfig::MruPingPong
    );
    let snap_bindings = [
        ("C-W-A-comma", Edge::Left),
        ("C-W-A-period", Edge::Right),
        ("C-W-A-semicolon", Edge::Up),
        ("C-W-A-apostrophe", Edge::Down),
    ];
    for (combo_str, expected_edge) in snap_bindings {
        let combo = KeyCombo::parse(combo_str).unwrap();
        let kb = validated
            .lookup_keybind(&combo, TriggerPhase::Press)
            .unwrap();
        match &kb.action {
            ActionConfig::Snap { edge } => assert_eq!(to_core_edge(*edge), expected_edge),
            other => panic!("expected Snap action for {combo_str}, got {other:?}"),
        }
    }
    let f19 = KeyCombo::parse("F19").unwrap();
    let (f19_press, f19_release) = validated.keybinds_for_combo(&f19);
    assert_eq!(
        f19_press.unwrap().action,
        ActionConfig::Exec(vec!["dictate-ctl".to_owned(), "start".to_owned()])
    );
    assert_eq!(
        f19_release.unwrap().action,
        ActionConfig::Exec(vec!["dictate-ctl".to_owned(), "stop".to_owned()])
    );
    for (combo_str, expected_action) in [
        ("W-l", ActionConfig::Lock { skip_fade: false }),
        ("W-S-l", ActionConfig::Lock { skip_fade: true }),
        ("W-S-u", ActionConfig::UnminimizeLast),
        ("W-Page_Down", ActionConfig::NextWorkspace),
        ("W-Page_Up", ActionConfig::PreviousWorkspace),
        (
            "ctrl+super+alt+t",
            ActionConfig::LaunchApp {
                candidates: vec!["kitty".to_owned(), "Terminal".to_owned()],
                launch_mode: LaunchMode::Confirm,
            },
        ),
        (
            "ctrl+super+alt+b",
            ActionConfig::LaunchApp {
                candidates: vec!["Firefox".to_owned()],
                launch_mode: LaunchMode::Confirm,
            },
        ),
        (
            "ctrl+super+alt+n",
            ActionConfig::LaunchApp {
                candidates: vec!["Alacritty".to_owned()],
                launch_mode: LaunchMode::Always,
            },
        ),
    ] {
        let combo = KeyCombo::parse(combo_str).unwrap();
        assert_eq!(
            validated
                .lookup_keybind(&combo, TriggerPhase::Press)
                .unwrap()
                .action,
            expected_action
        );
    }

    let launcher = cfg.launcher.as_ref().unwrap();
    assert_eq!(launcher.default_launch, LaunchMode::Confirm);
    assert_eq!(launcher.confirm_timeout_ms, 2000);
    assert!(launcher.toggle_to_previous);
    assert!(launcher.confirm_notify);
    assert_eq!(launcher.command_template, None);

    // Initialize StackingManager from validated config.
    let mut wm = StackingManager::new(cfg.general.workspaces, cfg.general.gap);
    wm.set_default_decoration(to_core_decoration(cfg.general.decoration));
    wm.set_mru_scope(to_core_mru_scope(cfg.general.mru_scope));
    wm.set_rules(to_core_window_rules(&cfg.window_rule))
        .unwrap();

    assert_eq!(wm.workspace_count(), 4);
    assert_eq!(wm.gap(), 0);
    assert_eq!(wm.mru_scope(), MruScope::Global);

    let out_edp = OutputId::new("eDP-1");
    let out_dp = OutputId::new("DP-1");
    let wa_edp = LogicalRect::new(0.0, 0.0, 1536.0, 864.0);
    let wa_dp = LogicalRect::new(1536.0, 0.0, 1920.0, 1080.0);

    // Placement & window_rule matching.
    let foot = wm.add_window(
        "foot",
        "shell",
        LogicalRect::new(-50.0, 20.0, 800.0, 600.0),
        out_edp.clone(),
        wa_edp,
    );
    let foot_st = wm.window(foot).unwrap();
    assert_eq!(foot_st.workspace, WorkspaceId(1));
    assert_eq!(foot_st.decoration, DecorationMode::Client);
    assert_eq!(foot_st.rect, LogicalRect::new(0.0, 20.0, 800.0, 600.0));
    assert_eq!(wm.focused_window(), Some(foot));

    let firefox = wm.add_window(
        "firefox",
        "Browser",
        LogicalRect::new(1600.0, 40.0, 1200.0, 800.0),
        out_dp.clone(),
        wa_dp,
    );
    assert_eq!(wm.window(firefox).unwrap().workspace, WorkspaceId(2));
    // Mapping onto workspace 2 leaves active workspace at 1 and focus on `foot`.
    assert_eq!(wm.active_workspace(), WorkspaceId(1));
    assert_eq!(wm.focused_window(), Some(foot));

    let steam = wm.add_window(
        "steam",
        "Steam",
        LogicalRect::new(1600.0, 40.0, 1000.0, 700.0),
        out_dp.clone(),
        wa_dp,
    );
    let steam_st = wm.window(steam).unwrap();
    assert_eq!(steam_st.workspace, WorkspaceId(4));
    assert_eq!(steam_st.decoration, DecorationMode::Server);

    let pip = wm.add_window(
        "mpv",
        "Picture-in-Picture",
        LogicalRect::new(1100.0, 600.0, 400.0, 225.0),
        out_edp.clone(),
        wa_edp,
    );
    let pip_st = wm.window(pip).unwrap();
    assert_eq!(pip_st.workspace, WorkspaceId(1));
    assert!(pip_st.always_on_top);
    assert!(pip_st.inhibit_idle);
    assert!(wm.any_idle_inhibited());

    // Normal window `term2` focused after `pip` still renders beneath `always_on_top` PiP.
    let term2 = wm.add_window(
        "foot",
        "logs",
        LogicalRect::new(100.0, 100.0, 700.0, 500.0),
        out_edp.clone(),
        wa_edp,
    );
    assert_eq!(wm.render_order(), vec![foot, term2, pip]);

    // Scaled snapping: left + right halves on 1.25 scale and up + down halves on 2.0 scale.
    let left_snap = wm
        .snap_to_target_scaled(foot, SnapTarget::Half(Edge::Left), wa_edp, 1.25)
        .unwrap();
    let right_snap = wm
        .snap_to_target_scaled(term2, SnapTarget::Half(Edge::Right), wa_edp, 1.25)
        .unwrap();
    let left_phys = round_rect_to_physical(left_snap, 1.25);
    let right_phys = round_rect_to_physical(right_snap, 1.25);
    assert_eq!(left_phys.x, 0);
    assert_eq!(left_phys.right(), right_phys.x);
    assert_eq!(left_phys.width + right_phys.width, 1920);

    let up_snap = wm
        .snap_to_target_scaled(firefox, SnapTarget::Half(Edge::Up), wa_dp, 2.0)
        .unwrap();
    let down_snap = wm
        .snap_to_target_scaled(steam, SnapTarget::Half(Edge::Down), wa_dp, 2.0)
        .unwrap();
    let up_phys = round_rect_to_physical(up_snap, 2.0);
    let down_phys = round_rect_to_physical(down_snap, 2.0);
    assert_eq!(up_phys.bottom(), down_phys.y);
    assert_eq!(up_phys.height + down_phys.height, 2160);

    // Cross-monitor maximize & restore.
    let orig_dp = LogicalRect::new(1700.0, 80.0, 1600.0, 900.0);
    let editor = wm.add_window("zed", "lib.rs", orig_dp, out_dp.clone(), wa_dp);
    assert!(wm.toggle_maximize(editor, wa_dp, out_dp.clone()).unwrap());
    assert_eq!(wm.window(editor).unwrap().rect, wa_dp);
    assert!(!wm.toggle_maximize(editor, wa_dp, out_dp.clone()).unwrap());
    assert_eq!(wm.window(editor).unwrap().rect, orig_dp);

    // Maximize on 4K `DP-1`, restore on smaller `eDP-1` -> clamps cleanly to `wa_edp`.
    assert!(wm.toggle_maximize(editor, wa_dp, out_dp.clone()).unwrap());
    assert!(!wm.toggle_maximize(editor, wa_edp, out_edp.clone()).unwrap());
    let restored_edp = wm.window(editor).unwrap();
    assert_eq!(restored_edp.output, out_edp);
    assert_eq!(restored_edp.rect, wa_edp);

    // Smaller floating geometry maximized on `eDP-1` and restored onto `DP-1` centers with original size.
    let small_rect = LogicalRect::new(40.0, 40.0, 600.0, 400.0);
    wm.resize_window(editor, small_rect).unwrap();
    assert!(wm.toggle_maximize(editor, wa_edp, out_edp).unwrap());
    assert!(!wm.toggle_maximize(editor, wa_dp, out_dp.clone()).unwrap());
    assert_eq!(
        wm.window(editor).unwrap().rect,
        LogicalRect::new(1536.0 + 660.0, 340.0, 600.0, 400.0)
    );

    // True MRU ping-pong on active workspace with >= 3 windows strictly alternates top 2.
    wm.focus_window(foot).unwrap();
    wm.focus_window(term2).unwrap();
    assert_eq!(
        wm.mru_ping_pong_in_scope(MruScope::ActiveWorkspace),
        Some(foot)
    );
    assert_eq!(
        wm.mru_ping_pong_in_scope(MruScope::ActiveWorkspace),
        Some(term2)
    );
    assert_eq!(
        wm.mru_ping_pong_in_scope(MruScope::ActiveWorkspace),
        Some(foot)
    );

    // Global MRU ping-pong from `examples/config.toml` toggles across workspaces cleanly.
    wm.focus_window(firefox).unwrap();
    assert_eq!(wm.active_workspace(), WorkspaceId(2));
    wm.focus_window(foot).unwrap();
    assert_eq!(wm.active_workspace(), WorkspaceId(1));

    assert_eq!(wm.mru_ping_pong(), Some(firefox));
    assert_eq!(wm.active_workspace(), WorkspaceId(2));
    assert_eq!(wm.mru_ping_pong(), Some(foot));
    assert_eq!(wm.active_workspace(), WorkspaceId(1));
}

#[test]
fn example_config_power_state_machine_10_3600_3610_3620_policy() {
    let validated = load_example_config();
    let idle = &validated.config.idle;

    assert_eq!(idle.blank_when_locked_secs, 10);
    assert_eq!(idle.lock_secs, 3600);
    assert_eq!(idle.blank_secs, 3610);
    assert_eq!(idle.suspend_secs, 3620);
    assert_eq!(idle.lock_cmd.as_deref(), Some("hyprlock"));
    assert_eq!(idle.fade_cmd, None);
    assert_eq!(idle.suspend_cmd.as_deref(), Some("systemctl suspend"));
    assert!(idle.caffeine_inhibit_logind);
    assert_eq!(validated.config.outputs.on_external_connected_cmd, None);
    assert!(idle.blank_when_locked_secs < idle.lock_secs);
    assert!(idle.lock_secs < idle.blank_secs);
    assert!(idle.blank_secs < idle.suspend_secs);

    let mut pm = PowerStateMachine::new();
    assert_eq!(pm.state(), PowerState::Active);
    assert!(pm.is_dpms_on());
    assert!(!pm.is_locked());

    // 3600s idle lock timeout starts locker without skipping fade.
    assert_eq!(
        pm.handle(PowerEvent::IdleLockTimeout),
        vec![PowerAction::StartLock { skip_fade: false }]
    );
    assert_eq!(pm.state(), PowerState::Active);

    // Lock surface maps -> Locked.
    assert!(pm.handle(PowerEvent::SessionLocked).is_empty());
    assert_eq!(pm.state(), PowerState::Locked);
    assert!(pm.is_locked());
    assert!(pm.is_dpms_on());

    // 10s locked blank timeout turns DPMS off -> LockedAndBlanked.
    assert_eq!(
        pm.handle(PowerEvent::IdleLockedBlankTimeout),
        vec![PowerAction::SetDpms(false)]
    );
    assert_eq!(pm.state(), PowerState::LockedAndBlanked);
    assert!(!pm.is_dpms_on());

    // Sticky blank on connector hotplug while locked & blanked.
    assert_eq!(
        pm.handle(PowerEvent::OutputHotplug),
        vec![PowerAction::SetDpms(false)]
    );
    assert_eq!(pm.state(), PowerState::LockedAndBlanked);

    // 3620s idle suspend timeout requests Suspend.
    assert_eq!(
        pm.handle(PowerEvent::IdleSuspendTimeout),
        vec![PowerAction::Suspend]
    );

    // Spurious resume keeps displays dark; genuine resume wakes DPMS while staying locked.
    assert_eq!(
        pm.handle(PowerEvent::Resume {
            spurious_wake: true
        }),
        vec![PowerAction::SetDpms(false)]
    );
    assert_eq!(pm.state(), PowerState::LockedAndBlanked);

    assert_eq!(
        pm.handle(PowerEvent::Resume {
            spurious_wake: false
        }),
        vec![PowerAction::SetDpms(true)]
    );
    assert_eq!(pm.state(), PowerState::Locked);

    assert!(pm.handle(PowerEvent::SessionUnlocked).is_empty());
    assert_eq!(pm.state(), PowerState::Active);

    // External inhibitor + caffeine inhibit all idle timers until both clear.
    assert_eq!(
        pm.set_external_idle_inhibited(true),
        vec![PowerAction::NotifyIdleInhibited(true)]
    );
    assert_eq!(
        pm.handle(PowerEvent::ToggleCaffeine),
        vec![PowerAction::NotifyIdleInhibited(true)]
    );
    assert!(pm.is_idle_inhibited());
    assert!(pm.handle(PowerEvent::IdleLockTimeout).is_empty());
    assert!(pm.handle(PowerEvent::IdleBlankTimeout).is_empty());
    assert!(pm.handle(PowerEvent::IdleSuspendTimeout).is_empty());

    assert!(pm.set_external_idle_inhibited(false).is_empty());
    assert!(pm.is_idle_inhibited());
    assert_eq!(
        pm.handle(PowerEvent::ToggleCaffeine),
        vec![PowerAction::NotifyIdleInhibited(false)]
    );
    assert!(!pm.is_idle_inhibited());

    // 3610s blank while unlocked -> Blanked; subsequent lock skips fade; UserActivity restores Active.
    assert_eq!(
        pm.handle(PowerEvent::IdleBlankTimeout),
        vec![PowerAction::SetDpms(false)]
    );
    assert_eq!(pm.state(), PowerState::Blanked);
    assert_eq!(
        pm.handle(PowerEvent::IdleLockTimeout),
        vec![PowerAction::StartLock { skip_fade: true }]
    );
    assert_eq!(
        pm.handle(PowerEvent::UserActivity),
        vec![PowerAction::SetDpms(true)]
    );
    assert_eq!(pm.state(), PowerState::Active);
}

#[test]
fn ipc_wire_compatibility_with_core_state_snapshots_and_strict_decoding() {
    let validated = load_example_config();
    let cfg = &validated.config;
    let rules = to_core_scale_rules(&cfg.outputs.scale_rules);
    let connectors = vec![
        connector("eDP-1", 1920, 1080, 60_000),
        connector("DP-1", 3840, 2160, 60_000),
    ];
    let decisions = OutputPolicyEngine::compute_layout(
        to_core_output_mode(cfg.outputs.mode),
        false,
        &connectors,
        &rules,
    );

    let outputs: Vec<OutputInfo> = connectors
        .iter()
        .zip(decisions.iter())
        .enumerate()
        .map(|(idx, (conn, dec))| OutputInfo {
            name: dec.name.clone(),
            width: conn.preferred_width,
            height: conn.preferred_height,
            refresh_mhz: conn.preferred_refresh_mhz,
            scale: dec.scale,
            x: dec.logical_x,
            y: dec.logical_y,
            enabled: dec.enabled,
            dpms_on: true,
            is_internal: conn.is_internal,
            focused: idx == 0,
        })
        .collect();

    let mut wm = StackingManager::new(cfg.general.workspaces, cfg.general.gap);
    wm.set_rules(to_core_window_rules(&cfg.window_rule))
        .unwrap();
    let id = wm.add_window(
        "foot",
        "shell",
        LogicalRect::new(10.0, 20.0, 800.0, 600.0),
        OutputId::new("eDP-1"),
        LogicalRect::new(0.0, 0.0, 1536.0, 864.0),
    );
    let win = wm.window(id).unwrap();
    let window_info = WindowInfo {
        id: win.id.0,
        app_id: win.app_id.clone(),
        title: win.title.clone(),
        workspace: win.workspace.get(),
        output: Some(win.output.to_string()),
        x: win.rect.x.round() as i32,
        y: win.rect.y.round() as i32,
        width: win.rect.width.round() as u32,
        height: win.rect.height.round() as u32,
        focused: wm.focused_window() == Some(win.id),
        maximized: win.maximized,
        fullscreen: win.fullscreen,
        minimized: win.minimized,
        always_on_top: win.always_on_top,
        is_xwayland: false,
    };
    let workspaces: Vec<WorkspaceInfo> = (1..=wm.workspace_count())
        .map(|ws_id| WorkspaceInfo {
            id: ws_id,
            name: ws_id.to_string(),
            focused: ws_id == wm.active_workspace().get(),
            window_count: wm.windows().filter(|w| w.workspace.get() == ws_id).count(),
            output: Some("eDP-1".to_owned()),
        })
        .collect();

    // Round-trip Request variants + strict unknown-field checks.
    let requests = [
        Request::GetVersion,
        Request::GetStatus,
        Request::GetOutputs,
        Request::GetWindows,
        Request::GetWorkspaces,
        Request::GetFocusedWindow,
        Request::FocusWindow { id: window_info.id },
        Request::CloseWindow {
            id: Some(window_info.id),
        },
        Request::SnapWindow {
            edge: "left".to_owned(),
        },
        Request::ToggleMaximize,
        Request::ToggleFullscreen,
        Request::UnminimizeLast,
        Request::MruPingPong,
        Request::NextWindow,
        Request::PreviousWindow,
        Request::GoToWorkspace { workspace: 2 },
        Request::SendToWorkspace {
            workspace: 3,
            follow: true,
        },
        Request::SetOutputMode {
            mode: "extend".to_owned(),
        },
        Request::SetDpms { enabled: true },
        Request::SetCaffeine {
            enabled: Some(true),
        },
        Request::Lock { skip_fade: false },
        Request::Lock { skip_fade: true },
        Request::LaunchApp {
            candidates: vec!["kitty".to_owned(), "Terminal".to_owned()],
            launch_mode: None,
        },
        Request::LaunchApp {
            candidates: vec!["Firefox".to_owned()],
            launch_mode: Some("always".to_owned()),
        },
        Request::ReloadConfig,
        Request::Quit,
        Request::Subscribe,
    ];
    for req in requests {
        let line = encode_line(&req).unwrap();
        assert!(line.contains("\"cmd\":"));
        assert_eq!(decode_line::<Request>(&line).unwrap(), req);
    }

    assert!(decode_line::<Request>(r#"{"cmd":"quit","extra":1}"#).is_err());
    assert!(decode_line::<Request>(r#"{"cmd":"get_status","extra":1}"#).is_err());
    assert!(decode_line::<Request>(r#"{"cmd":"unminimize_last","extra":1}"#).is_err());
    assert!(decode_line::<Request>(r#"{"cmd":"next_window","extra":1}"#).is_err());
    assert!(decode_line::<Request>(r#"{"cmd":"previous_window","extra":1}"#).is_err());
    assert!(decode_line::<Request>(r#"{"cmd":"focus_window","id":1,"extra":1}"#).is_err());
    assert!(decode_line::<Request>(r#"{"cmd":"lock","skip_fade":true,"extra":1}"#).is_err());
    assert!(
        decode_line::<Request>(r#"{"cmd":"launch_app","candidates":["foot"],"extra":1}"#).is_err()
    );

    // Round-trip Response variants + formatter output.
    let responses = [
        Response::Ok,
        Response::Version {
            protocol_version: PROTOCOL_VERSION,
            kanso_version: "0.1.0".to_owned(),
        },
        Response::Status {
            locked: false,
            dpms_on: true,
            caffeine: false,
            output_mode: "extend".to_owned(),
        },
        Response::Outputs {
            outputs: outputs.clone(),
        },
        Response::Windows {
            windows: vec![window_info.clone()],
        },
        Response::Workspaces { workspaces },
        Response::FocusedWindow {
            window: Some(window_info.clone()),
        },
        Response::Error {
            message: "invalid config".to_owned(),
        },
    ];
    assert_eq!(PROTOCOL_VERSION, 1);
    for resp in responses {
        let line = encode_line(&resp).unwrap();
        assert!(line.contains("\"type\":"));
        assert_eq!(decode_line::<Response>(&line).unwrap(), resp);

        let pretty_json = format_response(&resp, true).unwrap();
        assert_eq!(decode_line::<Response>(&pretty_json).unwrap(), resp);
        assert!(!format_response(&resp, false).unwrap().is_empty());
    }

    // Round-trip Event variants + bounded NDJSON reader limit check.
    let events = [
        Event::WindowFocusChanged {
            id: Some(window_info.id),
            app_id: Some(window_info.app_id.clone()),
            title: Some(window_info.title.clone()),
        },
        Event::WindowOpened {
            window: window_info.clone(),
        },
        Event::WindowClosed { id: window_info.id },
        Event::WorkspaceChanged {
            workspace: 2,
            previous: Some(1),
            output: Some("eDP-1".to_owned()),
        },
        Event::OutputChanged { outputs },
        Event::OutputHotplugged {
            name: "DP-1".to_owned(),
            is_internal: false,
            connected: true,
        },
        Event::LockStateChanged { locked: true },
        Event::ConfigReloaded {
            ok: true,
            error: None,
        },
        Event::CaffeineChanged { enabled: true },
        Event::LaunchConfirmPending {
            app: "kitty".to_owned(),
            timeout_ms: 2000,
        },
    ];
    let mut stream_bytes = String::new();
    for ev in &events {
        let line = encode_line(ev).unwrap();
        assert!(line.contains("\"event\":"));
        stream_bytes.push_str(&line);
    }

    let mut reader = BufReader::new(Cursor::new(stream_bytes.as_bytes()));
    for expected in &events {
        let line = read_bounded_line(&mut reader, 1024 * 1024)
            .unwrap()
            .unwrap();
        assert_eq!(&decode_line::<Event>(&line).unwrap(), expected);
    }
    assert_eq!(read_bounded_line(&mut reader, 1024 * 1024).unwrap(), None);

    let mut tiny = BufReader::new(Cursor::new(b"{\"cmd\":\"get_version\"}\n"));
    let err = read_bounded_line(&mut tiny, 8).unwrap_err();
    assert!(matches!(err, IpcError::MessageTooLarge { limit: 8 }));
}
