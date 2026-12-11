//! Execution-grain experiment measurements, separate from the PR-family cohort.

use serde::{Deserialize, Serialize};

use super::{DurationMetric, DurationStatistic, ExecutionDurationGroup, ExecutionDurationReport};

/// Persisted event counts. Zero is meaningful only with instrumentation coverage.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[serde(default)]
pub struct ExecutionGuardrailCounts {
    #[builder(default)]
    pub cleanup_failures: u64,
    #[builder(default)]
    pub executions_reaped: u64,
    #[builder(default)]
    pub executions_wait_expired: u64,
    #[builder(default)]
    pub stale_reaps: u64,
    #[builder(default)]
    pub waits_declared: u64,
    #[builder(default)]
    pub waits_expired: u64,
}

/// Event denominators include started, ongoing executions. Rates use only
/// executions started at/after the instrumentation boundary, not historical zeros.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, bon::Builder)]
#[serde(default)]
pub struct ExecutionGuardrailStats {
    #[builder(default)]
    pub covered: ExecutionGuardrailCounts,
    #[builder(default)]
    pub instrumented_executions: u64,
    /// All persisted observations, including partially instrumented old executions.
    #[builder(default)]
    pub observed: ExecutionGuardrailCounts,
    #[builder(default)]
    pub ongoing_instrumented_executions: u64,
    #[builder(default)]
    pub uninstrumented_executions: u64,
    /// Covered reaped executions / instrumented started executions.
    pub stale_reap_rate: Option<f64>,
    /// Covered executions with an expiry / instrumented started executions.
    pub wait_expired_execution_rate: Option<f64>,
    /// Covered expiry events / covered declared waits (including active waits).
    pub wait_expiry_rate: Option<f64>,
}

/// A cell keeps execution distribution weights and distinct measured-family
/// counts separate: repeated executions cannot satisfy the comparison gate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExperimentExecutionGroup {
    pub duration: ExecutionDurationGroup,
    pub guardrails: ExecutionGuardrailStats,
    pub measured_families: Vec<MeasuredDurationFamilies>,
}

/// Treatment-minus-control comparison within one actual driver, stage and kind.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct ExperimentDurationDelta {
    pub driver: String,
    pub execution_kind: String,
    pub metric: DurationMetric,
    pub pipeline_stage: String,
    pub control_measured_families: u64,
    pub treatment_measured_families: u64,
    pub mean_ms: Option<f64>,
    pub median_ms: Option<f64>,
    /// Relative median change; absent for a zero control median.
    pub median_relative_change: Option<f64>,
    pub not_comparable_reason: Option<String>,
    pub p90_ms: Option<f64>,
}

/// One reason the execution cohort excluded families or executions. Family
/// counts are distinct chain roots; execution counts are the selected-window
/// execution rows that did not enter any duration or guardrail denominator.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[serde(default)]
pub struct ExperimentCohortExclusion {
    pub reason: String,
    #[builder(default)]
    pub families: u64,
    #[builder(default)]
    pub executions: u64,
}

/// Versioned measurement contract; changing cohort, coverage gates, or duration
/// basis requires a new version. Older engines omit this whole section.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct ExperimentExecutionOutcomes {
    pub basis: String,
    pub version: u32,
    pub comparisons: Vec<ExperimentDurationDelta>,
    pub groups: Vec<ExperimentExecutionGroup>,
    pub max_unmeasured_share: f64,
    pub min_measured_families: u64,
    pub report: ExecutionDurationReport,
    pub guardrails_since_epoch_s: Option<i64>,
    /// Explicit family/execution exclusions applied before sample construction.
    #[serde(default)]
    #[builder(default)]
    pub exclusions: Vec<ExperimentCohortExclusion>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeasuredDurationFamilies {
    pub families: u64,
    pub metric: DurationMetric,
}

impl ExperimentExecutionGroup {
    /// Metric inventory comes from the report itself, including optional
    /// metrics introduced by newer timing instrumentation.
    pub fn statistics(&self) -> impl Iterator<Item = &DurationStatistic> {
        duration_statistics(&self.duration)
    }
}

pub fn duration_statistics(group: &ExecutionDurationGroup) -> impl Iterator<Item = &DurationStatistic> {
    [&group.wall, &group.complete_active]
        .into_iter()
        .chain(group.wall_excl_sleep.iter())
        .chain(group.wall_excl_sleep_and_engine_down.iter())
        .chain(group.sleep_clean_active.iter())
}
