//! Conflict-resolution deferral, mismatch questions, resume, stop, and ladder telemetry.

pub(crate) mod conflict_deferral;
pub(crate) mod conflict_ladder_telemetry;
pub(crate) mod conflict_mismatch;
pub(crate) mod conflict_res;
pub(crate) mod conflict_resume;
pub(crate) mod conflict_stop;

pub use conflict_deferral::{
    CONFLICT_DEFERRAL_ARM_DEFERRED, CONFLICT_STATUS_DEFERRAL_ENDED, CONFLICT_STATUS_DEFERRED, ConflictDeferralEnd,
    ConflictDeferralRecord, ConflictDeferralState,
};
pub use conflict_stop::{
    CONFLICT_WORKSPACE_FAILURE, DeadConflictRevisionVerdict, MAX_RUNG1_LEASE_FAILURES,
    REPEATED_DECLARED_BLOCKER_REASON, conflict_workspace_failed,
};
