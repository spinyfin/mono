//! Execution dispatch: admission, claiming, classification, focus, preparation, and review recovery.

pub(crate) mod dispatch_admission;
pub(crate) mod dispatch_claim;
pub(crate) mod dispatch_class;
pub(crate) mod dispatch_focus;
pub(crate) mod dispatch_helpers;
pub(crate) mod dispatch_review_recovery;
mod execution;

pub use dispatch_admission::{DEFAULT_DISPATCH_CONCURRENCY_LIMIT, METADATA_KEY_DISPATCH_CONCURRENCY_LIMIT};
pub use dispatch_claim::PrerequisiteDispatchHold;
pub use dispatch_class::DispatchClass;
pub use dispatch_helpers::*;
#[cfg(boss_scale_tests)]
pub(crate) use execution::orphan_active_candidates_sql;
pub use execution::{BoardExecutionPreparation, BoardExecutionRollback, ReviewBatchDispatchFailure};
pub(crate) use execution::{
    execution_force_launched_in, mark_execution_force_launched_in, orphan_active_sql_candidates, parent_review_command,
    requeue_ci_remediation_in_place, review_handling_holds, review_recovery_holds_sql,
};

#[cfg(test)]
mod dispatch_review_recovery_tests;
