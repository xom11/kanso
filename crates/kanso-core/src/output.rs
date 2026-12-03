use serde::{Deserialize, Serialize};

/// Multi-monitor output layout policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputMode {
    /// Enable all connected internal and external outputs side by side.
    #[default]
    Extend,
    /// Prefer external outputs only (disables internal panel when external exists).
    ExternalOnly,
    /// Prefer internal laptop panel only (disables external heads when internal exists).
    InternalOnly,
}

/// Threshold rule assigning an output scale factor based on preferred physical width.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ScaleRule {
    /// Minimum physical width (in pixels) required for this rule to match.
    pub min_width: u32,
    /// Scale factor applied when this rule wins.
    pub scale: f64,
}

/// Immutable snapshot of a connected DRM/KMS output produced during connector probe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectorSnapshot {
    /// Connector name (e.g., `"eDP-1"`, `"DP-3"`, `"HDMI-A-1"`).
    pub name: String,
    /// Whether this connector is an integrated/internal panel (`eDP-*`, `LVDS-*`, `DSI-*`).
    pub is_internal: bool,
    /// Preferred mode width in physical pixels.
    pub preferred_width: u32,
    /// Preferred mode height in physical pixels.
    pub preferred_height: u32,
    /// Preferred mode refresh rate in millihertz (e.g., `60_000` for 60 Hz).
    pub preferred_refresh_mhz: u32,
}

/// Atomic layout and scale decision computed for a connector before advertising `wl_output`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OutputLayoutDecision {
    /// Connector name matching the input [`ConnectorSnapshot`].
    pub name: String,
    /// Whether the output should be active (mode set) vs disabled.
    pub enabled: bool,
    /// Output scale factor computed immediately from `preferred_width`.
    pub scale: f64,
    /// Left X coordinate in global compositor logical space (`0` when disabled).
    pub logical_x: i32,
    /// Top Y coordinate in global compositor logical space (`0` when disabled).
    pub logical_y: i32,
    /// Rounded logical width (`(preferred_width as f64 / scale).round()`).
    pub logical_width: u32,
    /// Rounded logical height (`(preferred_height as f64 / scale).round()`).
    pub logical_height: u32,
}

/// Returns `true` when `name` matches common internal panel connector prefixes
/// (`eDP-`, `LVDS-`, `DSI-`, case-insensitive).
pub fn is_internal_connector_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("edp-") || lower.starts_with("lvds-") || lower.starts_with("dsi-")
}

/// Stateless policy engine computing enablement, atomic DPI scaling, and
/// left-to-right logical coordinates for connected outputs.
#[derive(Debug, Clone, Copy, Default)]
pub struct OutputPolicyEngine;

impl OutputPolicyEngine {
    /// Returns Kanso's default scale rules: `width >= 3840 => 2.0`, `else => 1.25`.
    pub fn default_scale_rules() -> Vec<ScaleRule> {
        vec![
            ScaleRule {
                min_width: 3840,
                scale: 2.0,
            },
            ScaleRule {
                min_width: 0,
                scale: 1.25,
            },
        ]
    }

    /// Resolves the output scale for `preferred_width` using `rules`.
    ///
    /// Picks the valid (`scale.is_finite() && scale > 0.0`) rule with the highest
    /// `min_width <= preferred_width` (breaking ties in favor of later rules), and falls
    /// back to Kanso's default threshold (`>= 3840 => 2.0`, else `1.25`) if no rule matches.
    pub fn resolve_scale(preferred_width: u32, rules: &[ScaleRule]) -> f64 {
        let mut best: Option<ScaleRule> = None;
        for &rule in rules {
            if rule.min_width <= preferred_width && rule.scale.is_finite() && rule.scale > 0.0 {
                let replace = match best {
                    None => true,
                    Some(prev) => rule.min_width >= prev.min_width,
                };
                if replace {
                    best = Some(rule);
                }
            }
        }
        match best {
            Some(rule) => rule.scale,
            None => {
                if preferred_width >= 3840 {
                    2.0
                } else {
                    1.25
                }
            }
        }
    }

    /// Computes enablement, scale, and left-to-right logical positions for `connectors`.
    ///
    /// Invariants:
    /// - **Lone-head invariant:** if only internal or only external connectors are present,
    ///   every connector stays enabled regardless of `mode` or `lid_closed`.
    /// - **Lid-switch rule:** if `lid_closed` is `true` and at least one external connector is
    ///   present, the effective mode becomes [`OutputMode::ExternalOnly`].
    /// - **Atomic scale:** scale is resolved immediately from `preferred_width`, and enabled
    ///   outputs are positioned left-to-right using `(preferred_width / scale).round()`.
    pub fn compute_layout(
        mode: OutputMode,
        lid_closed: bool,
        connectors: &[ConnectorSnapshot],
        rules: &[ScaleRule],
    ) -> Vec<OutputLayoutDecision> {
        if connectors.is_empty() {
            return Vec::new();
        }

        let has_internal = connectors.iter().any(|c| c.is_internal);
        let has_external = connectors.iter().any(|c| !c.is_internal);
        let only_one_class = !has_internal || !has_external;

        let effective_mode = if lid_closed && has_external {
            OutputMode::ExternalOnly
        } else {
            mode
        };

        let mut cursor_x: i32 = 0;
        let mut decisions = Vec::with_capacity(connectors.len());

        for c in connectors {
            let enabled = if only_one_class {
                true
            } else {
                match effective_mode {
                    OutputMode::Extend => true,
                    OutputMode::ExternalOnly => !c.is_internal,
                    OutputMode::InternalOnly => c.is_internal,
                }
            };

            let scale = Self::resolve_scale(c.preferred_width, rules);
            let logical_width = ((c.preferred_width as f64) / scale).round().max(0.0) as u32;
            let logical_height = ((c.preferred_height as f64) / scale).round().max(0.0) as u32;

            let (logical_x, logical_y) = if enabled {
                let x = cursor_x;
                let step = i32::try_from(logical_width).unwrap_or(i32::MAX);
                cursor_x = cursor_x.saturating_add(step);
                (x, 0)
            } else {
                (0, 0)
            };

            decisions.push(OutputLayoutDecision {
                name: c.name.clone(),
                enabled,
                scale,
                logical_x,
                logical_y,
                logical_width,
                logical_height,
            });
        }

        decisions
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn internal_panel() -> ConnectorSnapshot {
        ConnectorSnapshot {
            name: "eDP-1".to_owned(),
            is_internal: true,
            preferred_width: 2880,
            preferred_height: 1800,
            preferred_refresh_mhz: 120_000,
        }
    }

    fn external_4k() -> ConnectorSnapshot {
        ConnectorSnapshot {
            name: "DP-1".to_owned(),
            is_internal: false,
            preferred_width: 3840,
            preferred_height: 2160,
            preferred_refresh_mhz: 60_000,
        }
    }

    fn external_1080p() -> ConnectorSnapshot {
        ConnectorSnapshot {
            name: "HDMI-A-1".to_owned(),
            is_internal: false,
            preferred_width: 1920,
            preferred_height: 1080,
            preferred_refresh_mhz: 60_000,
        }
    }

    #[test]
    fn default_scale_rules_assign_2_0_for_4k_and_1_25_below_4k() {
        let rules = OutputPolicyEngine::default_scale_rules();
        assert_eq!(OutputPolicyEngine::resolve_scale(3840, &rules), 2.0);
        assert_eq!(OutputPolicyEngine::resolve_scale(5120, &rules), 2.0);
        assert_eq!(OutputPolicyEngine::resolve_scale(2880, &rules), 1.25);
        assert_eq!(OutputPolicyEngine::resolve_scale(1920, &rules), 1.25);
    }

    #[test]
    fn custom_rules_resolve_highest_matching_threshold_and_ignore_invalid_scales() {
        let rules = vec![
            ScaleRule {
                min_width: 0,
                scale: 1.0,
            },
            ScaleRule {
                min_width: 2560,
                scale: 1.5,
            },
            ScaleRule {
                min_width: 3840,
                scale: -2.0, // invalid, must be skipped
            },
            ScaleRule {
                min_width: 3840,
                scale: 2.0,
            },
        ];
        assert_eq!(OutputPolicyEngine::resolve_scale(1920, &rules), 1.0);
        assert_eq!(OutputPolicyEngine::resolve_scale(2560, &rules), 1.5);
        assert_eq!(OutputPolicyEngine::resolve_scale(3840, &rules), 2.0);

        // Empty rule slice still respects Kanso's default fallback.
        assert_eq!(OutputPolicyEngine::resolve_scale(3840, &[]), 2.0);
        assert_eq!(OutputPolicyEngine::resolve_scale(2560, &[]), 1.25);
    }

    #[test]
    fn extend_layout_positions_outputs_left_to_right_with_rounded_logical_widths() {
        let rules = OutputPolicyEngine::default_scale_rules();
        let connectors = vec![internal_panel(), external_4k(), external_1080p()];
        let layout =
            OutputPolicyEngine::compute_layout(OutputMode::Extend, false, &connectors, &rules);

        assert_eq!(layout.len(), 3);
        // eDP-1: 2880 / 1.25 = 2304, 1800 / 1.25 = 1440
        assert!(layout[0].enabled);
        assert_eq!(layout[0].scale, 1.25);
        assert_eq!(layout[0].logical_x, 0);
        assert_eq!(layout[0].logical_y, 0);
        assert_eq!(layout[0].logical_width, 2304);
        assert_eq!(layout[0].logical_height, 1440);

        // DP-1: 3840 / 2.0 = 1920, 2160 / 2.0 = 1080, starts at x = 2304
        assert!(layout[1].enabled);
        assert_eq!(layout[1].scale, 2.0);
        assert_eq!(layout[1].logical_x, 2304);
        assert_eq!(layout[1].logical_width, 1920);
        assert_eq!(layout[1].logical_height, 1080);

        // HDMI-A-1: 1920 / 1.25 = 1536, 1080 / 1.25 = 864, starts at x = 2304 + 1920 = 4224
        assert!(layout[2].enabled);
        assert_eq!(layout[2].scale, 1.25);
        assert_eq!(layout[2].logical_x, 4224);
        assert_eq!(layout[2].logical_width, 1536);
        assert_eq!(layout[2].logical_height, 864);
    }

    #[test]
    fn lid_closed_with_external_forces_external_only_and_disables_internal() {
        let rules = OutputPolicyEngine::default_scale_rules();
        let connectors = vec![internal_panel(), external_4k()];
        let layout =
            OutputPolicyEngine::compute_layout(OutputMode::Extend, true, &connectors, &rules);

        assert!(!layout[0].enabled);
        assert_eq!(layout[0].logical_x, 0);
        assert!(layout[1].enabled);
        assert_eq!(layout[1].logical_x, 0);
        assert_eq!(layout[1].scale, 2.0);
    }

    #[test]
    fn lone_head_invariant_never_disables_sole_internal_or_sole_external() {
        let rules = OutputPolicyEngine::default_scale_rules();

        // Only internal panel connected: even ExternalOnly + lid_closed must keep it enabled!
        let only_internal = vec![internal_panel()];
        let layout_int = OutputPolicyEngine::compute_layout(
            OutputMode::ExternalOnly,
            true,
            &only_internal,
            &rules,
        );
        assert_eq!(layout_int.len(), 1);
        assert!(layout_int[0].enabled);

        // Only external monitor(s) connected: even InternalOnly must keep them enabled!
        let only_external = vec![external_4k(), external_1080p()];
        let layout_ext = OutputPolicyEngine::compute_layout(
            OutputMode::InternalOnly,
            false,
            &only_external,
            &rules,
        );
        assert!(layout_ext.iter().all(|d| d.enabled));
        assert_eq!(layout_ext[0].logical_x, 0);
        assert_eq!(layout_ext[1].logical_x, 1920);
    }

    #[test]
    fn internal_only_disables_external_when_internal_is_present() {
        let rules = OutputPolicyEngine::default_scale_rules();
        let connectors = vec![internal_panel(), external_4k()];
        let layout = OutputPolicyEngine::compute_layout(
            OutputMode::InternalOnly,
            false,
            &connectors,
            &rules,
        );
        assert!(layout[0].enabled);
        assert!(!layout[1].enabled);
    }

    #[test]
    fn connector_name_classifier_and_empty_input_behave_cleanly() {
        assert!(is_internal_connector_name("eDP-1"));
        assert!(is_internal_connector_name("LVDS-1"));
        assert!(is_internal_connector_name("dsi-2"));
        assert!(!is_internal_connector_name("DP-1"));
        assert!(!is_internal_connector_name("HDMI-A-1"));

        let rules = OutputPolicyEngine::default_scale_rules();
        assert!(
            OutputPolicyEngine::compute_layout(OutputMode::Extend, false, &[], &rules).is_empty()
        );
    }
}
