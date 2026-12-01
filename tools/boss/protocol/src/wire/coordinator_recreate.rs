//! Why a [`crate::FrontendRequest::RecreateCoordinator`] was confirmed.
//!
//! Re-exported from `wire`.

use serde::{Deserialize, Serialize};

/// Why a [`crate::FrontendRequest::RecreateCoordinator`] was confirmed. Both paths
/// call the same engine-owned recreate, but the reason is recorded to the
/// audit log so an explicit reset is distinguishable there from an
/// automatic model-mismatch replacement — and, separately, from a crash or
/// unexpected session loss, which is never audited under this event at all.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum CoordinatorRecreateReason {
    /// The coordinator's running model no longer matches the engine's
    /// configured model; replacing it was confirmed. Also the
    /// default: it was the only caller before `reason` existed, so an
    /// older app talking to a newer engine (a `recreate_coordinator` line
    /// with no `reason` field) can only have meant this.
    #[default]
    ModelMismatch,
    /// An explicit reset request to pick up
    /// a newer `claude` binary, clear accumulated context, or apply an
    /// environment change. Never triggered automatically.
    OperatorReset,
    /// An automatic engine-initiated upgrade triggered while the coordinator
    /// chat session was idle.
    AutoUpgrade,
    /// Automatic rotation triggered by the `coordinator_size_rotation`
    /// experiment once observed main-session context passes the rotation
    /// threshold. Runs through the existing handoff flow.
    ContextSizeRotation,
}
