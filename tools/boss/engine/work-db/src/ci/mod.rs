//! CI failure identity, classifications, remediation, repair outcomes, merge rebase, and main-red wait.

pub(crate) mod ci_coordinator_judgement;
pub(crate) mod ci_failure_classifications;
pub(crate) mod ci_failure_identity;
pub(crate) mod ci_main_red_wait;
pub(crate) mod ci_merge_rebase;
pub(crate) mod ci_queue_requeues;
pub(crate) mod ci_remediation_insert;
pub(crate) mod ci_repair_outcomes;
pub(crate) mod ci_repair_status;
pub(crate) mod ci_superseded_budget;

pub use ci_coordinator_judgement::{CiCoordinatorExtraAttempt, CiJudgementLookup, ResolvedAmbiguousClassification};
pub use ci_failure_classifications::{CiFailureClassificationInsertInput, CiFailureClassificationPatch};
pub use ci_failure_identity::failed_flaky_changed_tests;
pub use ci_main_red_wait::{CiMainRedWait, ResolvedMainRedWake};
pub use ci_merge_rebase::CiMergeRebase;
pub use ci_queue_requeues::{MergeQueueRequeue, MergeQueueRequeueClaim, MergeQueueRequeueInsertInput};
pub use ci_repair_outcomes::{
    CiHeadFirstObservation, CiRepairBandaid, CiRepairCiResult, CiRepairExclusion, CiRepairOutcome,
    CiRepairOutcomeTotals, CiRepairPush, TaskHeadSnapshot,
};

#[cfg(test)]
mod ci_repair_status_tests;
