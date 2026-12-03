#![forbid(unsafe_code)]

//! Pure stacking window manager, output policy, and power state machine for Kanso.

pub mod error;
pub mod geometry;
pub mod output;
pub mod power;
pub mod wm;

pub use error::CoreError;
pub use geometry::{
    compute_snap_rect, compute_snap_rect_scaled, pixel_grid_configure_rect, round_rect_to_physical,
    snap_logical_to_pixel_grid, DecorationMode, Edge, LogicalPoint, LogicalRect, OutputId,
    PhysicalRect, SnapTarget, WindowId, WorkspaceId,
};
pub use output::{
    is_internal_connector_name, ConnectorSnapshot, OutputLayoutDecision, OutputMode,
    OutputPolicyEngine, ScaleRule,
};
pub use power::{PowerAction, PowerEvent, PowerState, PowerStateMachine};
pub use wm::{
    MruScope, StackingManager, WindowRuleSpec, WindowState, DEFAULT_GAP, DEFAULT_WORKSPACE_COUNT,
};

/// Returns the crate version string from `Cargo.toml`.
pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[cfg(test)]
mod tests {
    use serde::de::DeserializeOwned;
    use serde::Serialize;

    use super::*;

    fn assert_serde_traits<T: Serialize + DeserializeOwned>() {}

    #[test]
    fn crate_version_is_non_empty() {
        assert!(!version().is_empty());
    }

    #[test]
    fn public_protocol_and_state_types_implement_serde_traits() {
        assert_serde_traits::<WindowId>();
        assert_serde_traits::<OutputId>();
        assert_serde_traits::<WorkspaceId>();
        assert_serde_traits::<LogicalPoint>();
        assert_serde_traits::<LogicalRect>();
        assert_serde_traits::<PhysicalRect>();
        assert_serde_traits::<Edge>();
        assert_serde_traits::<SnapTarget>();
        assert_serde_traits::<DecorationMode>();
        assert_serde_traits::<WindowState>();
        assert_serde_traits::<WindowRuleSpec>();
        assert_serde_traits::<MruScope>();
        assert_serde_traits::<OutputMode>();
        assert_serde_traits::<ScaleRule>();
        assert_serde_traits::<ConnectorSnapshot>();
        assert_serde_traits::<OutputLayoutDecision>();
        assert_serde_traits::<PowerState>();
        assert_serde_traits::<PowerEvent>();
        assert_serde_traits::<PowerAction>();
    }
}
