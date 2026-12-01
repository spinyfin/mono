//! Read-only token-cost reporting types — backs the `boss cost` CLI
//! surface (`boss cost task`, `boss cost window`, `boss cost top`).
//!
//! These aggregate `work_runs`' recorded per-run token columns
//! (`input_tokens`, `output_tokens`, `cache_creation_tokens`,
//! `cache_read_tokens`, `agent_active_ms`). Token counts are the
//! measured, exact figures the system recorded; any USD figure
//! derived from them is an *estimate* against a human-maintained
//! pricing table (`boss-engine`'s `cost_pricing` module) and is
//! always optional and clearly separated from the token totals.
//!
//! ## NULL vs. zero
//!
//! Per-run token capture did not exist before 2026-07-27T09:23:00Z
//! (2026-07-27 04:23 America/Chicago). Runs before that instant have
//! NULL token columns — the cost is unknown, not zero. A run that
//! failed before ever reaching a model legitimately has zero tokens
//! recorded. [`CostMeasurement`] keeps these distinct:
//! `runs_unmeasured` counts rows with no recorded token category
//! (excluded from every token sum); `runs_zero` counts rows with a
//! real, recorded zero. Token sums are never computed by coalescing
//! NULL to zero.

use serde::{Deserialize, Serialize};

fn is_zero_u32(value: &u32) -> bool {
    *value == 0
}

fn is_unknown_input_convention(value: &crate::InputConvention) -> bool {
    *value == crate::InputConvention::Unknown
}

/// Aggregate token/cost figures for a set of `work_runs` rows. Shared
/// shape used at every granularity — a single bucket, a task's
/// overall total, a report's grand total.
///
/// `runs_total == runs_measured + runs_unmeasured`. `runs_zero` is a
/// subset of `runs_measured` (a measured run whose recorded tokens
/// happen to be exactly zero, e.g. a run that failed before calling
/// a model). A run is measured when any token category is present.
/// Unmeasured runs are excluded from category sums and do not make a
/// measured category unknown. A category is NULL when no run was
/// measured, or when any measured run lacks that category.
/// `total_tokens` sums available categories on measured runs; when
/// `tokens_partial` is true it is a lower bound, not a complete total.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, bon::Builder)]
#[builder(on(String, into))]
pub struct CostMeasurement {
    /// Reasons recorded on runs without complete provider usage.
    #[serde(default)]
    #[builder(default)]
    pub usage_unavailable: Vec<String>,
    /// Totals are a lower bound when a measured run lacks a category.
    /// Unmeasured runs are counted in `runs_unmeasured` and
    /// `usage_unavailable` instead; they do not set this flag.
    #[serde(default)]
    #[builder(default)]
    pub tokens_partial: bool,
    /// `true` when at least one measured run folded into this total used a
    /// gross-input driver (Codex). A client should label the figure `gross`;
    /// mixed gross and net totals are not comparable.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[builder(default)]
    pub contains_gross: bool,
    pub agent_active_ms: i64,
    pub cache_creation_tokens: Option<i64>,
    pub cache_read_tokens: Option<i64>,
    /// `true` when at least one run folded into this measurement used
    /// a model with unverified rates or incomplete categories, meaning `estimated_usd`
    /// (when present) understates the true total. `false` when either
    /// every priced-eligible run had a known price, or no USD
    /// estimate was requested at all.
    pub estimated_usd_partial: bool,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    /// Runs with at least one recorded token category — includes
    /// `runs_zero`, whose recorded tokens are all exactly zero.
    pub runs_measured: u32,
    pub runs_total: u32,
    /// Runs with no recorded token category — cost unknown, excluded
    /// from every sum in this measurement. Never conflated with a
    /// recorded-zero run.
    pub runs_unmeasured: u32,
    /// Runs whose tokens were recorded and are all exactly zero (a
    /// real, measured zero — e.g. a run that failed pre-model-call).
    pub runs_zero: u32,
    pub total_tokens: i64,
    /// USD estimate against the pricing table in `boss-engine`'s
    /// `cost_pricing` module. `None` unless the caller explicitly
    /// asked for one (`boss cost ... --usd`). Always labelled as an
    /// estimate in CLI output — never treated as billing truth.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_usd: Option<f64>,
    /// Number of priced runs folded into this measurement whose non-zero
    /// cache-write tokens used the single 5-minute `cache_write` fallback
    /// rate (either because no 5m/1h split was recorded or because the model
    /// entry has no separate 1h rate). `0` when no USD estimate was requested
    /// or every non-zero cache write was priced at its own lifetime rate.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    #[builder(default)]
    pub unsplit_cache_write_runs: u32,
}

/// One labelled slice of a [`WindowCostReport`] breakdown (by
/// execution kind, model, reasoning mode, or effort level).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CostBucket {
    /// Grouping key for this slice, e.g. `"chore_implementation"` (kind),
    /// a model slug, `"standard"` (reasoning), `"medium"` (effort level),
    /// or `"(none)"` when the underlying column was NULL. Reasoning and
    /// effort labels reflect the work item's current setting because their
    /// historical per-run values are not recorded.
    pub label: String,
    pub measurement: CostMeasurement,
}

/// Per-execution slice of a [`TaskCostReport`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ExecutionCostRow {
    pub execution_id: String,
    pub kind: String,
    /// Distinct models observed across this execution's runs, sorted.
    /// Usually one entry; more than one means a retry ran under a
    /// different model.
    pub models: Vec<String>,
    pub status: String,
    pub measurement: CostMeasurement,
}

/// Output shape for `boss cost task <id>` — cost for one work item,
/// aggregated across every execution and run it has ever had, including
/// the review guides generated for its PR (their `ExecutionCostRow::kind`
/// is `pr_review_guide`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, bon::Builder)]
#[builder(on(String, into))]
pub struct TaskCostReport {
    pub work_item_id: String,
    pub short_id: Option<i64>,
    pub by_execution: Vec<ExecutionCostRow>,
    pub generated_at_epoch_s: i64,
    pub name: String,
    pub overall: CostMeasurement,
    /// Distinct models observed on this task's runs that had no entry
    /// in the pricing table, present only when a USD estimate was
    /// requested. Empty otherwise.
    pub pricing_gaps: Vec<String>,
    /// Revision tasks whose executions are folded into `overall` and
    /// `by_execution`. Always `0` unless the request asked for revisions to be
    /// included.
    #[serde(default)]
    #[builder(default)]
    pub revisions_included: u32,
    /// Inclusive `created_at` of the oldest run in this report. A client uses
    /// this with [`Self::last_run_created_at_epoch_s`] to open Token Usage on a
    /// range that contains the item, instead of unfiltered all-history (which
    /// keeps only the newest 5,000 runs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_run_created_at_epoch_s: Option<i64>,
    /// Inclusive `created_at` of the newest run in this report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_created_at_epoch_s: Option<i64>,
}

/// Output shape for `boss cost window` — cost recorded in
/// `[since_epoch_s, until_epoch_s)`, broken down by the dimensions
/// that proved decision-relevant in practice: execution kind, model,
/// reasoning mode, and effort level.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, bon::Builder)]
#[builder(on(String, into))]
pub struct WindowCostReport {
    #[serde(default)]
    #[builder(default)]
    pub by_driver: Vec<CostBucket>,
    pub by_effort_level: Vec<CostBucket>,
    pub by_kind: Vec<CostBucket>,
    pub by_model: Vec<CostBucket>,
    pub by_reasoning: Vec<CostBucket>,
    /// Fixed boundary: 2026-07-27T09:23:00Z, before which no run has
    /// token data. Echoed back so a client doesn't have to hardcode it.
    pub capture_start_epoch_s: i64,
    pub generated_at_epoch_s: i64,
    pub overall: CostMeasurement,
    pub pricing_gaps: Vec<String>,
    pub since_epoch_s: i64,
    /// `true` when `since_epoch_s < capture_start_epoch_s` — part of
    /// the requested window predates token capture entirely, so
    /// `overall` (and every bucket) is a floor, not a complete total.
    pub spans_capture_boundary: bool,
    pub until_epoch_s: i64,
}

/// One row of `boss cost top` — a single run, identified well enough
/// to know what it was. `work_item_id`, `short_id` and `name` describe the
/// task the run's spend belongs to; for a review guide that is the task that
/// owns the PR. A run whose execution has no task (answer agent, automation
/// triage) carries what its execution is bound to as `work_item_id`, no
/// `short_id`, and the name `(no task)`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, bon::Builder)]
#[builder(on(String, into))]
pub struct CostTopRow {
    #[serde(default)]
    #[builder(default)]
    pub tokens_partial: bool,
    pub execution_id: String,
    pub run_id: String,
    pub work_item_id: String,
    pub short_id: Option<i64>,
    pub cache_creation_tokens: Option<i64>,
    pub cache_read_tokens: Option<i64>,
    pub input_tokens: Option<i64>,
    pub kind: String,
    pub name: String,
    pub output_tokens: Option<i64>,
    pub status: String,
    pub total_tokens: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_level: Option<String>,
    /// Driver slug the run's execution launched under (or resolved to when the
    /// launch tuple was empty); `None` when it was never recorded and could not
    /// be resolved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver: Option<String>,
    /// Per-run caveats from the same classifier the usage rows report uses
    /// (`gross_input`, `subagents_excluded`, `synthetic_model`,
    /// `driver_not_recorded`, plus `tokens_partial` / `unsplit_cache_write`
    /// when they apply). Empty when none apply.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub caveats: Vec<crate::UsageCaveat>,
    /// How this run's driver reports `input`. `unknown` when the driver was
    /// not recorded and could not be resolved.
    #[serde(default, skip_serializing_if = "is_unknown_input_convention")]
    #[builder(default)]
    pub input_convention: crate::InputConvention,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_usd: Option<f64>,
    /// `true` when `estimated_usd` priced non-zero cache-write tokens at the
    /// single 5-minute `cache_write` fallback rate rather than distinct 5m/1h
    /// rates.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[builder(default)]
    pub unsplit_cache_write: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_epoch_s: Option<i64>,
}

/// A coordinator session in a `boss cost top` window whose usage could not be
/// read. It is never ranked and never scored as zero: it is listed so the
/// missing coordinator is visible as unknown.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, bon::Builder)]
#[builder(on(String, into))]
pub struct CostUnmeasuredCoordinatorRow {
    pub execution_id: String,
    /// Display name of the coordinator session.
    pub label: String,
    pub status: String,
    /// Why the usage is unknown, verbatim from capture.
    pub reason: Option<String>,
}

/// How many unmeasured runs of one execution kind a `boss cost top` window
/// excluded from its ranking.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UnmeasuredKindCount {
    pub kind: String,
    pub count: u32,
}
/// Output shape for `boss cost top` — the highest-token-cost runs
/// recorded in `[since_epoch_s, until_epoch_s)`, ranked descending by
/// `total_tokens`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, bon::Builder)]
#[builder(on(String, into))]
pub struct TopCostReport {
    pub rows: Vec<CostTopRow>,
    /// Runs in the window with NULL token columns — they cannot be
    /// ranked by cost, so they are excluded from `rows` entirely
    /// rather than sorted as if they cost zero. Counted here so the
    /// omission is visible instead of silent.
    pub excluded_unmeasured_count: u32,
    /// Coordinator sessions in the window whose usage is unknown (also
    /// counted in `excluded_unmeasured_count`), so an unreadable coordinator
    /// is shown as unknown rather than silently missing.
    #[serde(default)]
    #[builder(default)]
    pub unmeasured_coordinator: Vec<CostUnmeasuredCoordinatorRow>,
    /// `excluded_unmeasured_count` broken down by execution kind, so an
    /// unmeasured run (a review guide, say) is still identifiable by kind.
    /// Sorted by kind; counts sum to `excluded_unmeasured_count`.
    #[serde(default)]
    #[builder(default)]
    pub excluded_unmeasured_by_kind: Vec<UnmeasuredKindCount>,
    pub generated_at_epoch_s: i64,
    pub limit: u32,
    pub pricing_gaps: Vec<String>,
    pub since_epoch_s: i64,
    /// `true` when more measured runs matched the window than `limit`
    /// allowed — `rows` is the top slice, not the full set.
    pub truncated: bool,
    pub until_epoch_s: i64,
}

/// Eligible Codex outcomes grouped by the original PR-family assignment.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct SolArmReport {
    #[serde(default)]
    pub outcomes: Option<FamilyOutcomeMetrics>,
    #[serde(default)]
    #[builder(default)]
    pub by_driver: Vec<DriverOutcomes>,
    #[serde(default)]
    #[builder(default)]
    pub calls: super::CallStats,
    pub arm: String,
    pub ci_observed_prs: u64,
    pub first_attempt_ci_passes: u64,
    pub merged_prs: u64,
    /// Share of PR families that merged (`merged_prs / prs`); `None` when
    /// `prs == 0`.
    #[serde(default)]
    pub merge_rate: Option<f64>,
    pub prs: u64,
    pub review_findings: u64,
    pub revisions_before_merge: u64,
    pub merged_pr_cost: super::CostMeasurement,
    pub first_attempt_ci_pass_rate: Option<f64>,
    pub findings_per_pr: Option<f64>,
    pub revisions_per_merged_pr: Option<f64>,
    /// Mean tokens over merged families whose every run was measured; NULL
    /// when no merged family is fully measured.
    pub tokens_per_merged_pr: Option<f64>,
    /// Merged families left out of `tokens_per_merged_pr` because at least one
    /// of their runs has no token measurement.
    #[serde(default)]
    #[builder(default)]
    pub merged_prs_tokens_unmeasured: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SolComparisonReport {
    pub arms: Vec<SolArmReport>,
    pub notes: Vec<String>,
    /// Why excluded-family counts (`stopped`, `not_enrolled`, `not_recorded`,
    /// `mixed`) do not apply to the Sol comparison ledger.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub excluded_not_applicable_reason: Option<String>,
}

/// One registered experiment and where it stands, a line of the experiment
/// listing `boss cost experiment` prints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct ExperimentListEntry {
    pub key: String,
    /// `off`, `waiting`, `held`, `split` or `all`.
    ///
    /// `waiting` means the experiment is switched on but a flag it requires is
    /// not, so it resolves to off ([`Self::waiting_on`] names them). `held`
    /// means another experiment in the same lane runs instead
    /// ([`Self::held_by`] names it).
    pub state: String,
    /// The lane the experiment holds while it runs, if it has one.
    pub lane: Option<String>,
    /// Whether the experiment has a half-and-half split flag at all.
    pub splits: bool,
    /// Flags that must be on for the experiment to run.
    #[serde(default)]
    #[builder(default)]
    pub requires: Vec<String>,
    /// For `waiting`: the required flags that are off.
    #[serde(default)]
    #[builder(default)]
    pub waiting_on: Vec<String>,
    /// For `held`: the experiment that holds the lane.
    pub held_by: Option<String>,
}

/// Outcome figures for one set of PR families: one arm, or one driver within
/// an arm. Every ratio and median is `None` when its denominator or sample is
/// empty, never zero.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct FamilyOutcomeMetrics {
    /// PR families in the set (an open PR counts).
    pub families: u64,
    /// Families whose PR has merged.
    pub merged_families: u64,
    /// Share of families whose PR has merged (`merged_families / families`);
    /// `None` when `families == 0`.
    #[serde(default)]
    pub merge_rate: Option<f64>,
    /// Families whose first published head reached a terminal CI result.
    pub ci_observed_families: u64,
    /// Of those, the families whose first result was a pass.
    pub first_attempt_ci_passes: u64,
    /// Launched CI-fix loops (CI-fix revisions and `ci_remediation`
    /// executions) up to merge (or to now for an open PR), over every family.
    #[serde(default)]
    #[builder(default)]
    pub ci_fix_loops: u64,
    /// Revision work items launched before the merge, over merged families.
    pub revisions_before_merge: u64,
    /// Revision work items launched up to the merge (or to now for an open
    /// PR), over every family. Distinct from [`Self::revisions_before_merge`].
    #[serde(default)]
    #[builder(default)]
    pub revisions: u64,
    /// Pre-merge review batches started, over every family.
    pub review_batches: u64,
    /// Findings of the accepted automated review verdicts before the merge
    /// (all verdicts for an open PR), over every family.
    pub review_findings: u64,
    /// Follow-up tasks minted by post-merge reviews, over merged families.
    pub post_merge_followups: u64,
    /// Every recorded run of the merged families up to their merge.
    pub merged_cost: super::CostMeasurement,
    pub first_attempt_ci_pass_rate: Option<f64>,
    /// Mean CI-fix loops per family over every family; `None` when
    /// `families == 0`.
    #[serde(default)]
    pub ci_fix_loops_per_family: Option<f64>,
    /// Median CI-fix loops per family over every family; `None` when
    /// `families == 0`.
    #[serde(default)]
    pub median_ci_fix_loops_per_family: Option<f64>,
    /// Median seconds from a family's first launch (`opened_at`) to its merge
    /// (`merged_at`), over merged families with a valid non-negative duration.
    #[serde(default)]
    pub median_time_to_merge_secs: Option<f64>,
    /// Mean revisions per family over every family (open and merged); distinct
    /// from [`Self::revisions_per_merged_pr`].
    #[serde(default)]
    pub revisions_per_family: Option<f64>,
    pub revisions_per_merged_pr: Option<f64>,
    pub review_batches_per_pr: Option<f64>,
    pub review_findings_per_pr: Option<f64>,
    pub post_merge_followups_per_merged_pr: Option<f64>,
    /// Mean tokens over merged families whose every run was measured; `None`
    /// when no merged family is fully measured.
    pub tokens_per_merged_family: Option<f64>,
    /// Merged families left out of `tokens_per_merged_family` because at least
    /// one of their runs has no token measurement.
    #[serde(default)]
    #[builder(default)]
    pub merged_families_tokens_unmeasured: u64,
}

/// Treatment-minus-control deltas for each metric on [`FamilyOutcomeMetrics`].
///
/// Emitted on [`ExperimentOutcomes::deltas`] only when
/// [`ExperimentOutcomes::comparable`] is `true`. Each individual delta is
/// `None` when either arm's underlying figure is `None`. Note that the
/// comparability gate checks total families per arm, not the sample sizes of
/// merged-only metrics (`tokens_per_merged_family`, `revisions_per_merged_pr`,
/// `post_merge_followups_per_merged_pr`, `median_time_to_merge_secs`), so those
/// deltas may reflect fewer than `min_comparable_families` merged families.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct ExperimentOutcomeDeltas {
    #[serde(default)]
    pub merge_rate: Option<f64>,
    #[serde(default)]
    pub first_attempt_ci_pass_rate: Option<f64>,
    #[serde(default)]
    pub ci_fix_loops_per_family: Option<f64>,
    #[serde(default)]
    pub median_ci_fix_loops_per_family: Option<f64>,
    #[serde(default)]
    pub median_time_to_merge_secs: Option<f64>,
    #[serde(default)]
    pub revisions_per_family: Option<f64>,
    #[serde(default)]
    pub revisions_per_merged_pr: Option<f64>,
    #[serde(default)]
    pub review_batches_per_pr: Option<f64>,
    #[serde(default)]
    pub review_findings_per_pr: Option<f64>,
    #[serde(default)]
    pub post_merge_followups_per_merged_pr: Option<f64>,
    #[serde(default)]
    pub tokens_per_merged_family: Option<f64>,
}

/// Whether a smaller or larger value is an improvement for one PR-family
/// outcome metric. Declared next to each [`OutcomeMetric`] variant so a new
/// delta field cannot ship without a direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutcomeMetricBetterWhen {
    Lower,
    Higher,
}

/// Evaluation of a treatment-minus-control delta against [`OutcomeMetricBetterWhen`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutcomeDeltaTone {
    Better,
    Worse,
    Neutral,
}

/// One field on [`ExperimentOutcomeDeltas`]. The exhaustive `better_when`
/// match is the shared direction map used by `boss cost experiment` and the
/// macOS comparison table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutcomeMetric {
    MergeRate,
    FirstAttemptCiPassRate,
    CiFixLoopsPerFamily,
    MedianCiFixLoopsPerFamily,
    MedianTimeToMergeSecs,
    RevisionsPerFamily,
    RevisionsPerMergedPr,
    ReviewBatchesPerPr,
    ReviewFindingsPerPr,
    PostMergeFollowupsPerMergedPr,
    TokensPerMergedFamily,
}

impl OutcomeMetric {
    pub const ALL: [OutcomeMetric; 11] = [
        Self::MergeRate,
        Self::FirstAttemptCiPassRate,
        Self::CiFixLoopsPerFamily,
        Self::MedianCiFixLoopsPerFamily,
        Self::MedianTimeToMergeSecs,
        Self::RevisionsPerFamily,
        Self::RevisionsPerMergedPr,
        Self::ReviewBatchesPerPr,
        Self::ReviewFindingsPerPr,
        Self::PostMergeFollowupsPerMergedPr,
        Self::TokensPerMergedFamily,
    ];

    pub fn wire_key(self) -> &'static str {
        match self {
            Self::MergeRate => "merge_rate",
            Self::FirstAttemptCiPassRate => "first_attempt_ci_pass_rate",
            Self::CiFixLoopsPerFamily => "ci_fix_loops_per_family",
            Self::MedianCiFixLoopsPerFamily => "median_ci_fix_loops_per_family",
            Self::MedianTimeToMergeSecs => "median_time_to_merge_secs",
            Self::RevisionsPerFamily => "revisions_per_family",
            Self::RevisionsPerMergedPr => "revisions_per_merged_pr",
            Self::ReviewBatchesPerPr => "review_batches_per_pr",
            Self::ReviewFindingsPerPr => "review_findings_per_pr",
            Self::PostMergeFollowupsPerMergedPr => "post_merge_followups_per_merged_pr",
            Self::TokensPerMergedFamily => "tokens_per_merged_family",
        }
    }

    pub fn better_when(self) -> OutcomeMetricBetterWhen {
        match self {
            Self::MergeRate | Self::FirstAttemptCiPassRate => OutcomeMetricBetterWhen::Higher,
            Self::CiFixLoopsPerFamily
            | Self::MedianCiFixLoopsPerFamily
            | Self::MedianTimeToMergeSecs
            | Self::RevisionsPerFamily
            | Self::RevisionsPerMergedPr
            | Self::ReviewBatchesPerPr
            | Self::ReviewFindingsPerPr
            | Self::PostMergeFollowupsPerMergedPr
            | Self::TokensPerMergedFamily => OutcomeMetricBetterWhen::Lower,
        }
    }

    pub fn delta(self, deltas: &ExperimentOutcomeDeltas) -> Option<f64> {
        match self {
            Self::MergeRate => deltas.merge_rate,
            Self::FirstAttemptCiPassRate => deltas.first_attempt_ci_pass_rate,
            Self::CiFixLoopsPerFamily => deltas.ci_fix_loops_per_family,
            Self::MedianCiFixLoopsPerFamily => deltas.median_ci_fix_loops_per_family,
            Self::MedianTimeToMergeSecs => deltas.median_time_to_merge_secs,
            Self::RevisionsPerFamily => deltas.revisions_per_family,
            Self::RevisionsPerMergedPr => deltas.revisions_per_merged_pr,
            Self::ReviewBatchesPerPr => deltas.review_batches_per_pr,
            Self::ReviewFindingsPerPr => deltas.review_findings_per_pr,
            Self::PostMergeFollowupsPerMergedPr => deltas.post_merge_followups_per_merged_pr,
            Self::TokensPerMergedFamily => deltas.tokens_per_merged_family,
        }
    }

    /// Classify a signed treatment-minus-control delta. Zero is neutral.
    pub fn tone(self, delta: f64) -> OutcomeDeltaTone {
        if !delta.is_finite() || delta == 0.0 {
            return OutcomeDeltaTone::Neutral;
        }
        let improved = match self.better_when() {
            OutcomeMetricBetterWhen::Lower => delta < 0.0,
            OutcomeMetricBetterWhen::Higher => delta > 0.0,
        };
        if improved {
            OutcomeDeltaTone::Better
        } else {
            OutcomeDeltaTone::Worse
        }
    }
}

/// [`FamilyOutcomeMetrics`] for the families whose first launched execution
/// ran on one driver.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DriverOutcomes {
    /// The driver slug, or `unknown` when the launch recorded none.
    pub driver: String,
    pub outcomes: FamilyOutcomeMetrics,
}

/// One arm of an experiment, overall and by the driver of each family's first
/// launched execution.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArmOutcomes {
    /// `treatment` or `control`; `all` when no experiment is selected.
    pub arm: String,
    pub outcomes: FamilyOutcomeMetrics,
    /// Sorted by driver slug.
    pub by_driver: Vec<DriverOutcomes>,
}

/// PR-family outcomes for one experiment, or for every family when none is
/// selected.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct ExperimentOutcomes {
    /// The experiment read, or `None` for the all-families figure.
    pub experiment: Option<String>,
    /// Inclusive lower bound on family first launch (`opened_at`), in Unix
    /// epoch seconds, when a window was requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_epoch_s: Option<i64>,
    /// Exclusive upper bound on family first launch (`opened_at`), in Unix
    /// epoch seconds, when a window was requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until_epoch_s: Option<i64>,
    /// `treatment` then `control` for an experiment (both present even when
    /// empty); a single `all` arm when none is selected.
    #[builder(default)]
    pub arms: Vec<ArmOutcomes>,
    /// Families that recorded the experiment but not one arm throughout: another
    /// execution recorded the other arm, or recorded nothing for it. Left out of
    /// `arms`.
    #[builder(default)]
    pub mixed_families: u64,
    /// Families in which any execution recorded `stopped`. Left out of `arms`.
    #[builder(default)]
    pub stopped_families: u64,
    /// Families whose launched executions all recorded a valid arm set without
    /// this experiment. Left out of `arms`.
    #[serde(default)]
    #[builder(default)]
    pub not_enrolled_families: u64,
    /// Families in which no execution recorded this experiment and at least one
    /// launched execution had a missing or unreadable arm set (or no launched
    /// execution existed before merge). Left out of `arms`.
    #[serde(default)]
    #[builder(default)]
    pub not_recorded_families: u64,
    /// Whether both `treatment` and `control` meet
    /// [`Self::min_comparable_families`]. Always `false` when no experiment is
    /// selected.
    #[serde(default)]
    #[builder(default)]
    pub comparable: bool,
    /// Minimum PR families required in each arm before the experiment is
    /// considered comparable and [`Self::deltas`] is emitted.
    #[serde(default)]
    #[builder(default)]
    pub min_comparable_families: u64,
    /// Human-readable reason why [`Self::comparable`] is `false` when an
    /// experiment is selected (for example `"treatment has 2 families; need 15"`).
    /// `None` when comparable or when no experiment is selected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_comparable_reason: Option<String>,
    /// Treatment-minus-control deltas for each metric. Present only when
    /// [`Self::comparable`] is `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deltas: Option<ExperimentOutcomeDeltas>,
    #[builder(default)]
    pub notes: Vec<String>,
}

/// Reply to `boss cost experiment [<key>]`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExperimentOutcomesReport {
    /// Whether `token_experiments` is on. Off resolves every experiment to
    /// off, whatever the listing says about its own flag.
    pub master_switch_on: bool,
    /// Every registered experiment, in registration order.
    pub experiments: Vec<ExperimentListEntry>,
    /// The outcomes read: the named experiment's, or every family's.
    pub outcomes: ExperimentOutcomes,
}

#[cfg(test)]
mod experiment_outcomes_wire_tests {
    use super::*;
    use crate::FrontendRequest;

    #[test]
    fn get_experiment_outcomes_defaults_optional_window_to_all_time() {
        let req: FrontendRequest = serde_json::from_str(r#"{"type":"get_experiment_outcomes"}"#).unwrap();
        assert!(
            matches!(
                req,
                FrontendRequest::GetExperimentOutcomes {
                    experiment: None,
                    since_epoch_s: None,
                    until_epoch_s: None,
                }
            ),
            "unexpected request: {req:?}"
        );

        let windowed: FrontendRequest = serde_json::from_str(
            r#"{"type":"get_experiment_outcomes","experiment":"batched_search","since_epoch_s":100,"until_epoch_s":200}"#,
        )
        .unwrap();
        match windowed {
            FrontendRequest::GetExperimentOutcomes {
                experiment,
                since_epoch_s,
                until_epoch_s,
            } => {
                assert_eq!(experiment.as_deref(), Some("batched_search"));
                assert_eq!(since_epoch_s, Some(100));
                assert_eq!(until_epoch_s, Some(200));
            }
            other => panic!("unexpected request: {other:?}"),
        }
    }

    #[test]
    fn experiment_outcomes_omits_deltas_when_not_comparable_and_round_trips_when_present() {
        let not_comparable = ExperimentOutcomes::builder()
            .experiment("alpha")
            .mixed_families(1)
            .stopped_families(2)
            .not_enrolled_families(3)
            .not_recorded_families(4)
            .comparable(false)
            .min_comparable_families(15)
            .not_comparable_reason("treatment has 2 families; need 15")
            .build();
        let json = serde_json::to_value(&not_comparable).unwrap();
        assert!(json.get("deltas").is_none());
        assert!(json.get("since_epoch_s").is_none());
        assert!(json.get("until_epoch_s").is_none());
        assert_eq!(json["not_comparable_reason"], "treatment has 2 families; need 15");
        assert_eq!(
            serde_json::from_value::<ExperimentOutcomes>(json).unwrap(),
            not_comparable
        );

        let comparable = ExperimentOutcomes::builder()
            .experiment("alpha")
            .since_epoch_s(100)
            .until_epoch_s(500)
            .comparable(true)
            .min_comparable_families(15)
            .deltas(
                ExperimentOutcomeDeltas::builder()
                    .merge_rate(0.1)
                    .first_attempt_ci_pass_rate(-0.05)
                    .ci_fix_loops_per_family(-0.5)
                    .median_ci_fix_loops_per_family(-1.0)
                    .median_time_to_merge_secs(-120.0)
                    .revisions_per_family(-0.2)
                    .revisions_per_merged_pr(-0.4)
                    .review_batches_per_pr(0.0)
                    .review_findings_per_pr(-1.0)
                    .post_merge_followups_per_merged_pr(-0.1)
                    .tokens_per_merged_family(-5000.0)
                    .build(),
            )
            .build();
        let json = serde_json::to_value(&comparable).unwrap();
        assert!(json.get("not_comparable_reason").is_none());
        assert_eq!(json["since_epoch_s"], 100);
        assert_eq!(json["until_epoch_s"], 500);
        assert_eq!(json["deltas"]["merge_rate"], 0.1);
        assert_eq!(serde_json::from_value::<ExperimentOutcomes>(json).unwrap(), comparable);
    }

    #[test]
    fn every_experiment_outcome_delta_field_declares_a_direction() {
        let deltas = ExperimentOutcomeDeltas::builder().build();
        let json = serde_json::to_value(&deltas).unwrap();
        let keys: std::collections::BTreeSet<_> = json.as_object().expect("deltas object").keys().cloned().collect();
        let catalog: std::collections::BTreeSet<_> = OutcomeMetric::ALL
            .iter()
            .map(|metric| metric.wire_key().to_string())
            .collect();
        assert_eq!(
            keys, catalog,
            "a new delta field must get an OutcomeMetric variant and better_when"
        );
    }

    #[test]
    fn outcome_metric_direction_matches_table_contract() {
        assert_eq!(OutcomeMetric::MergeRate.better_when(), OutcomeMetricBetterWhen::Higher);
        assert_eq!(
            OutcomeMetric::FirstAttemptCiPassRate.better_when(),
            OutcomeMetricBetterWhen::Higher
        );
        for metric in [
            OutcomeMetric::TokensPerMergedFamily,
            OutcomeMetric::RevisionsPerFamily,
            OutcomeMetric::RevisionsPerMergedPr,
            OutcomeMetric::ReviewFindingsPerPr,
            OutcomeMetric::ReviewBatchesPerPr,
            OutcomeMetric::CiFixLoopsPerFamily,
            OutcomeMetric::MedianCiFixLoopsPerFamily,
            OutcomeMetric::MedianTimeToMergeSecs,
            OutcomeMetric::PostMergeFollowupsPerMergedPr,
        ] {
            assert_eq!(metric.better_when(), OutcomeMetricBetterWhen::Lower, "{metric:?}");
        }
        assert_eq!(OutcomeMetric::MergeRate.tone(0.075), OutcomeDeltaTone::Better);
        assert_eq!(OutcomeMetric::MergeRate.tone(-0.05), OutcomeDeltaTone::Worse);
        assert_eq!(
            OutcomeMetric::TokensPerMergedFamily.tone(-120_000.0),
            OutcomeDeltaTone::Better
        );
        assert_eq!(
            OutcomeMetric::TokensPerMergedFamily.tone(1_500.0),
            OutcomeDeltaTone::Worse
        );
        assert_eq!(OutcomeMetric::ReviewBatchesPerPr.tone(0.0), OutcomeDeltaTone::Neutral);
        assert_eq!(
            OutcomeMetric::FirstAttemptCiPassRate.tone(-0.05),
            OutcomeDeltaTone::Worse
        );
    }
}

#[cfg(test)]
mod work_item_cost_wire_tests {
    use super::*;
    use crate::FrontendRequest;

    #[test]
    fn work_item_cost_request_defaults_to_the_items_own_executions() {
        let req: FrontendRequest =
            serde_json::from_str(r#"{"type":"get_work_item_cost_report","work_item_id":"task_1"}"#).unwrap();
        assert!(
            matches!(
                req,
                FrontendRequest::GetWorkItemCostReport {
                    estimate_usd: false,
                    include_revisions: false,
                    ..
                }
            ),
            "unexpected request: {req:?}"
        );

        let rolled_up: FrontendRequest = serde_json::from_str(
            r#"{"type":"get_work_item_cost_report","work_item_id":"task_1","estimate_usd":true,"include_revisions":true}"#,
        )
        .unwrap();
        assert!(
            matches!(
                rolled_up,
                FrontendRequest::GetWorkItemCostReport {
                    estimate_usd: true,
                    include_revisions: true,
                    ..
                }
            ),
            "unexpected request: {rolled_up:?}"
        );
    }

    #[test]
    fn task_report_from_an_older_engine_has_no_revisions_and_a_top_row_may_lack_a_driver() {
        let measurement = serde_json::to_value(
            CostMeasurement::builder()
                .agent_active_ms(0)
                .estimated_usd_partial(false)
                .runs_measured(0)
                .runs_total(0)
                .runs_unmeasured(0)
                .runs_zero(0)
                .total_tokens(0)
                .build(),
        )
        .unwrap();
        let report: TaskCostReport = serde_json::from_value(serde_json::json!({
            "work_item_id": "task_1",
            "short_id": null,
            "by_execution": [],
            "generated_at_epoch_s": 1,
            "name": "n",
            "overall": measurement,
            "pricing_gaps": [],
        }))
        .unwrap();
        assert_eq!(report.revisions_included, 0);
        assert!(!report.overall.contains_gross);
        assert!(report.first_run_created_at_epoch_s.is_none());
        assert!(report.last_run_created_at_epoch_s.is_none());

        let row = CostTopRow::builder()
            .execution_id("e")
            .run_id("r")
            .work_item_id("w")
            .kind("k")
            .name("n")
            .status("completed")
            .total_tokens(1)
            .build();
        let json = serde_json::to_value(&row).unwrap();
        assert!(
            json.get("driver").is_none(),
            "an unrecorded driver is omitted, not null"
        );
        assert!(
            json.get("caveats").is_none(),
            "no caveats are omitted, not an empty list"
        );
        assert!(
            json.get("input_convention").is_none(),
            "unknown convention is omitted, not serialized"
        );
        let with_driver = CostTopRow::builder()
            .execution_id("e")
            .run_id("r")
            .work_item_id("w")
            .kind("k")
            .name("n")
            .status("completed")
            .total_tokens(1)
            .driver("codex")
            .input_convention(crate::InputConvention::Gross)
            .caveats(vec![crate::UsageCaveat {
                code: "gross_input".into(),
                detail: None,
            }])
            .build();
        let with_driver_json = serde_json::to_value(&with_driver).unwrap();
        assert_eq!(with_driver_json["driver"], "codex");
        assert_eq!(with_driver_json["input_convention"], "gross");
        assert_eq!(with_driver_json["caveats"][0]["code"], "gross_input");
    }
}
