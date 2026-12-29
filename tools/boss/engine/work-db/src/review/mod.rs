//! Review-column grouping, batch lifecycle, verdicts, and scope-gate persistence.

pub(crate) mod light_review_fallback;
pub(crate) mod merge_request_review_policy;
pub(crate) mod merge_review_admission_policy;
pub(crate) mod non_blocking_finding_routing;
pub(crate) mod review_badge;
pub(crate) mod review_batch_member_lookup;
pub(crate) mod review_batch_quota;
pub(crate) mod review_batch_reap;
pub(crate) mod review_batch_solo;
pub(crate) mod review_batch_supersession;
pub(crate) mod review_batches;
pub(crate) mod review_driver_completion;
pub(crate) mod review_driver_recovery;
pub(crate) mod review_drivers;
pub(crate) mod review_findings_followup;
pub(crate) mod review_outcomes;
pub(crate) mod review_quota_policy;
pub(crate) mod review_recovery_eligibility;
pub(crate) mod review_retry;
pub(crate) mod review_scope_gate;
pub(crate) mod review_scope_report;
pub(crate) mod review_section;
pub(crate) mod review_section_reason;
pub(crate) mod review_skip_policy;
pub(crate) mod review_verdict_apply;
pub(crate) mod review_verdicts;
pub(crate) mod review_waiting;
#[cfg(test)]
mod review_waiting_tests;
pub(crate) mod review_yield_db;
pub(crate) mod single_review_pass;

pub use non_blocking_finding_routing::{
    NonBlockingReviewFindingsView, NonBlockingRoutingRejection, RouteNonBlockingFindingsInput,
    RouteNonBlockingFindingsOutcome,
};
pub use review_batch_quota::ReviewBatchQuotaReconcileOutcome;
pub use review_batch_solo::SOLO_PRE_MERGE_BATCH_RESERVATION_UNITS;
pub use review_batch_supersession::ReviewHeadCheck;
pub use review_batches::{
    MAX_AUTOMATIC_PRE_MERGE_BATCH_GENERATIONS, PR_REVIEW_ADMISSION_DEFERRED_ATTENTION_KIND,
    PR_REVIEW_BATCH_STALE_ATTENTION_KIND, PR_REVIEW_REPORTED_MEMBER_LIVE_ATTENTION_KIND,
    PRE_MERGE_BATCH_RESERVATION_UNITS, REVIEW_BATCH_REPORTED_MEMBER_GRACE_SECS, REVIEW_BATCH_STALE_SECS,
    RetryDeadReviewBatchMember, ReviewBatchCreateInput, ReviewBatchDispatch, ReviewBatchMemberCreateInput,
    ReviewBatchQuorumOutcome, ReviewHoldSettlement,
};
pub use review_drivers::eligible_review_drivers;
pub use review_findings_followup::ReviewFindingsFollowupInsert;
pub use review_findings_followup::*;
pub use review_outcomes::ReviewRemediationIncomplete;
pub use review_scope_gate::{
    CHOICE_FOLLOW_UP, CHOICE_IN_SCOPE, CHOICE_OUT_OF_SCOPE, CREATED_VIA_ACCEPTED_PREFIX, CREATED_VIA_FOLLOWUP_PREFIX,
    CREATED_VIA_PREFIX, ReviewScopeAnswerCounts, ReviewScopeProductStats, ReviewScopeStatsBucket,
    ReviewScopeStatsFilter, ReviewScopeStatsReport, ReviewScopeTriggerCounts,
};
pub use review_section::*;
pub use review_skip_policy::ReviewSkipReason;
pub use review_verdict_apply::ReviewVerdictApplyStats;
pub use review_verdict_apply::*;
pub use review_verdicts::{
    REVIEW_GATE_OUTCOME_COMPLETED_CLEAN, REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS,
    REVIEW_GATE_OUTCOME_DROPPED_DUPLICATE_HEAD, REVIEW_GATE_OUTCOME_GAVE_UP,
    REVIEW_GATE_OUTCOME_REVISION_CREATION_FAILED, REVIEW_GATE_OUTCOME_SKIPPED_CYCLE_CAP,
    REVIEW_GATE_OUTCOME_SKIPPED_NOOP, REVIEW_GATE_OUTCOME_SKIPPED_NOOP_CLEAN, REVIEW_GATE_OUTCOME_STALE_HEAD,
    ReviewVerdict, ReviewVerdictInput, RevisionReviewVerdictRecord, is_informative_gate_outcome,
};
