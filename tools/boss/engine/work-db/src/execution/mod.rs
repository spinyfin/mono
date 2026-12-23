//! Execution lifecycle, launch configuration, recovery, retention, and guardrails.

pub(crate) mod execution_bookmarks;
pub(crate) mod execution_experiments;
pub(crate) mod execution_guardrails;
pub(crate) mod execution_launch_config;
pub(crate) mod execution_query;
pub(crate) mod execution_recovery_rearm;
pub(crate) mod execution_retention;
pub(crate) mod execution_wait_history;
pub(crate) mod execution_wait_resume;
pub(crate) mod executions_runs;
pub(crate) mod experiment_assignments;

pub use execution_bookmarks::RecoverySource;
pub use execution_experiments::LaunchPromptView;
pub use execution_guardrails::{
    DeclareDurableWaitInput, DurableWaitRow, DurableWaitState, EXECUTION_GUARDRAILS_SINCE_METADATA_KEY,
    ExecutionGuardrailEvent, ExecutionGuardrailEventKind, ExecutionGuardrailSummary, GuardrailWaitReconcileOutcome,
    RecordedDurableWait, StaleReapCleanupFailureInput, StaleReapCleanupStage, StaleReapGuardrailInput, StaleReapPath,
    WaitExpiryTransition, WaitSettleOutcome, stale_reap_cleanup_failed_event_key, stale_reap_event_key,
    wait_expired_event_key,
};
pub use execution_launch_config::{ExecutionLaunchRecord, StoredExperimentArms};
pub use execution_retention::{
    DEFAULT_RETENTION_KEEP_PER_WORK_ITEM, DEFAULT_RETENTION_MAX_AGE_SECS, ExecutionPruneOutcome,
    ExecutionRetentionPolicy,
};
pub use execution_wait_resume::WaitResumeRecord;
pub use executions_runs::{CancelExecutionOpts, ProviderLimitRequeue};

#[cfg(test)]
mod execution_guardrails_tests;
#[cfg(test)]
mod execution_wait_resume_tests;
