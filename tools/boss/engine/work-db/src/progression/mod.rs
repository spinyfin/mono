//! Stuck-item progression candidate views, calibration, ladder, network verification, and verbs.

pub(crate) mod progression_brief_reads;
pub(crate) mod progression_calibration;
pub(crate) mod progression_calibration_data;
pub(crate) mod progression_candidates;
pub(crate) mod progression_done;
pub(crate) mod progression_events;
pub(crate) mod progression_ladder;
pub(crate) mod progression_network;
pub(crate) mod progression_scope;
pub(crate) mod progression_verbs;

pub use progression_brief_reads::{ExecutionDiagnosis, ProductPrCiSnapshot, ProgressionCreateBudget, StatusAuditRow};
pub use progression_candidates::{
    ProgressionCandidate, ProgressionClauses, ProgressionLaunchBackoff, ProgressionMint, drop_views, migrate_views,
};
pub use progression_ladder::{
    ARCHIVE_IT, KEEP_TRYING, LADDER_ATTEMPT_CAP, LadderQuestion, LadderReason, LadderRun, LadderState,
    NO_ACTION_STREAK_CAP, PARK_IT, QUESTION_TEXT, compute_stuck_fingerprint,
};
pub use progression_network::{
    CREATED_VIA_NETWORK_RETRY, NetworkCandidate, NetworkFailureEvidence, NetworkItemRecord, NetworkObservation,
    NetworkRetryOutcome, NetworkSignal, NetworkSignalKind, NetworkVerdict, StoredNetworkProbe,
};
pub use progression_verbs::ProgressionVerbRefusal;
