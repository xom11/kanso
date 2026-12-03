use thiserror::Error;

use crate::geometry::{WindowId, WorkspaceId};

/// Errors returned by `cairn-core` state transitions and rule validation.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum CoreError {
    /// Referenced window does not exist in the stacking manager.
    #[error("window {0:?} not found")]
    WindowNotFound(WindowId),

    /// Referenced workspace ID is outside `1..=max`.
    #[error("workspace {id:?} out of range (valid: 1..={max})")]
    InvalidWorkspace {
        /// The invalid workspace ID supplied by the caller.
        id: WorkspaceId,
        /// The maximum valid workspace number configured on the manager.
        max: u8,
    },

    /// Window rule contains a syntactically invalid regular expression.
    #[error("invalid window rule regex `{pattern}`: {message}")]
    InvalidRuleRegex {
        /// The pattern string that failed to compile.
        pattern: String,
        /// Compilation diagnostic from the regex engine.
        message: String,
    },
}
