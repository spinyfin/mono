//! Merge blocking, intent, evidence, popover, and conflict-handoff persistence.

pub mod board_merge_facts;
pub mod broken_main_test_exception;
pub(crate) mod merge_blocking;
pub mod merge_conflict_handoff;
pub(crate) mod merge_conflict_merging;
pub(crate) mod merge_end_withdrawal;
pub mod merge_evidence;
pub(crate) mod merge_freshness;
pub(crate) mod merge_head_bounce;
pub(crate) mod merge_intent;
pub(crate) mod merge_intent_audit;
pub(crate) mod merge_intent_board;
pub(crate) mod merge_intent_continuation;
pub mod merge_intent_decision;
pub(crate) mod merge_intent_repair_evidence;
pub(crate) mod merge_intent_review_runs;
pub(crate) mod merge_popover;
pub(crate) mod merge_preparation;
pub use merge_preparation::{MergePreparation, MergePreparationFailure};
pub mod merge_request_ended;
pub(crate) mod merge_retry;
pub(crate) mod review_hold_withdrawal;

pub use board_merge_facts::BoardMergeFacts;
pub use broken_main_test_exception::{
    BrokenMainApprovalOutcome, BrokenMainEvidence, BrokenMainEvidenceSource, BrokenMainTestException,
    CandidateCiRemediation, CandidateMainRedWait, RecordBrokenMainException,
};
pub use merge_conflict_merging::human_reason as human_conflict_stop_reason;
pub use merge_evidence::{MergeEvidence, MergeObservation};
pub use merge_freshness::{
    MERGE_FRESHNESS_UPDATED_PREFIX, MERGE_FRESHNESS_UPDATING_PREFIX, MergeFreshnessFinish, MergeFreshnessResult,
    MergeFreshnessStart, MergeFreshnessUpdate,
};
pub use merge_intent::{
    MERGE_INTENT_CLAIMED_REASON, MERGE_INTENT_ORIGIN_AUTOMATIC, MERGE_INTENT_ORIGIN_HUMAN, MERGE_INTENT_ORIGIN_UNKNOWN,
    MERGE_QUEUE_ENGINE_FIXABLE_REASONS, MergeIntentCiFixDecline, MergeIntentEnd, MergeIntentRearm,
    MergeIntentRemediation, MergeIntentReviewClearance, MergeQueueDeparture, merge_queue_reason_keeps_request,
};
pub use merge_intent_continuation::{
    ActiveMergeRemediationReviewScope, MergeIntentDeltaFindingsWait, MergeIntentDeltaReviewStatus,
    MergeIntentReviewFixContext,
};
pub use merge_intent_repair_evidence::MergeIntentRepairEvidenceGap;
pub use merge_intent_review_runs::{MergeIntentReviewRun, MergeIntentReviewRunKey};

#[cfg(test)]
mod merge_intent_board_tests;
