//! Run-grain token usage rows and bucketed usage series — the wire shapes
//! behind `boss cost rows`, `boss cost series`, and the Token Usage window.
//!
//! [`crate::FrontendRequest::GetTokenUsageRows`] returns the task → execution →
//! run tree for a time window with every figure already computed by the engine:
//! direct and inclusive totals, per-group sums, coverage and caveats, plus an
//! optional execution-duration section (raw wall and complete-active) selected
//! by first execution start rather than run creation.
//! [`crate::FrontendRequest::GetTokenUsageSeries`] returns bucketed totals and
//! normalizer ratios (tokens per run, per completed execution, per active hour,
//! per completed task, per distinct PR) with honest range coverage. A client
//! lays out what it is sent and never adds, divides or compares two token
//! counts itself, so the honesty rules below exist in exactly one place.
//!
//! ## Honesty rules every figure obeys
//!
//! * **NULL is never zero.** A token class the provider did not report is
//!   `None`, per class. A run with no class at all is `unmeasured`
//!   ([`RunCoverage`]); a run missing some classes is `partial`; only a
//!   recorded zero is `zero`. Sums are made with [`CostMeasurement`], whose
//!   own contract (`types/cost_report.rs`) is reused unchanged.
//! * **Direct versus inclusive.** [`TaskUsageNode::direct`] is the task's own
//!   runs. [`TaskUsageNode::inclusive`] exists only on a chain root and adds
//!   the `direct` of every revision in the chain. Every list total
//!   ([`TokenUsageRowsReport::overall`], [`UsageGroup::measurement`]) sums
//!   direct only, so nothing is counted twice.
//! * **Caveats are data.** [`UsageCaveat::code`] is an open string so an
//!   engine ahead of its client still says something true.
//! * **A ratio needs a denominator.** [`CallStats`] ratios are `None`, never
//!   zero, when no run contributes to them, and each carries the count of runs
//!   it was computed over so a figure over two of forty runs reads as such.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use super::cost_report::{ProviderCreditTotals, RunProviderCredits};

fn is_zero_u32(value: &u32) -> bool {
    *value == 0
}

use super::{CostBucket, CostMeasurement, UsageListing, UsagePage, UsagePageRequest, UsageRowDigest, default_true};

/// Value persisted in `work_runs.model` when a run observed more than one
/// distinct model. `NULL` means no model was observed (the launch model is
/// then used at read time), so the two cases carry different caveats and a
/// mixed run is never priced at a single model's rate.
pub const MIXED_MODEL_SENTINEL: &str = "<mixed>";

/// Default `work_runs.usage_unavailable` text set before any provider token
/// usage is observed. Shared across `work-db` (column default and snapshot
/// fallback) and `usage-report` (suppressing the token-absence sentinel on
/// credit-billed runs while preserving genuine capture failures).
pub const DEFAULT_NO_TOKEN_USAGE_REASON: &str = "No provider token usage observed";

/// Machine execution-kind value for Boss coordinator session usage rows,
/// series cells, and `boss cost` reports. Coordinator sessions are not
/// `work_executions` rows, so this lives here rather than on `ExecutionKind`.
pub const COORDINATOR_USAGE_KIND: &str = "coordinator";

/// Machine execution-kind value for the unattended background coordinator
/// (`boss-bg-coordinator`). Distinct from [`COORDINATOR_USAGE_KIND`] so its
/// hourly slices, peak context, and resolved-question count stay on their
/// own row. Also `SpendClass::Overhead`.
pub const BG_COORDINATOR_USAGE_KIND: &str = "bg_coordinator";

/// Prefix of the synthetic `execution_id` projected from a coordinator session.
pub const COORDINATOR_EXECUTION_ID_PREFIX: &str = "coord_sess_";

/// Prefix of the synthetic `execution_id` projected from a background
/// coordinator session.
pub const BG_COORDINATOR_EXECUTION_ID_PREFIX: &str = "bg_coord_sess_";

/// Prefix of the placeholder `session_id` recorded for a live coordinator
/// launch whose transcript could not be located or read yet.
pub const COORDINATOR_UNREADABLE_SPAWN_PREFIX: &str = "spawn:";

/// Whether `kind` is an interactive or background coordinator usage row.
pub fn is_coordinator_usage_kind(kind: &str) -> bool {
    kind == COORDINATOR_USAGE_KIND || kind == BG_COORDINATOR_USAGE_KIND
}

/// Display label for a coordinator usage kind. Unknown values fall back to
/// "Coordinator" so an older client still names a row.
pub fn coordinator_usage_kind_label(kind: &str) -> &'static str {
    if kind == BG_COORDINATOR_USAGE_KIND {
        "Background Coordinator"
    } else {
        "Coordinator"
    }
}

fn short_coordinator_session_id(id: &str) -> String {
    let id = id.strip_prefix(BG_COORDINATOR_EXECUTION_ID_PREFIX).unwrap_or(id);
    let id = id.strip_prefix(COORDINATOR_EXECUTION_ID_PREFIX).unwrap_or(id);
    let id = id.strip_prefix(COORDINATOR_UNREADABLE_SPAWN_PREFIX).unwrap_or(id);
    if id.len() > 24 {
        id.chars().take(8).collect()
    } else {
        id.to_owned()
    }
}

/// The one human-readable name for a coordinator session, derived from its
/// session id, synthetic execution id, or placeholder id. The engine sends
/// this as the label so the CLI and app never re-derive it.
pub fn coordinator_session_label(id: &str) -> String {
    format!("Coordinator session {}", short_coordinator_session_id(id))
}

/// Human-readable name for a background coordinator session.
pub fn bg_coordinator_session_label(id: &str) -> String {
    format!("Background coordinator session {}", short_coordinator_session_id(id))
}

/// Session label for `kind`, using the background wording when `kind` is
/// [`BG_COORDINATOR_USAGE_KIND`].
pub fn coordinator_session_label_for(kind: &str, id: &str) -> String {
    if kind == BG_COORDINATOR_USAGE_KIND {
        bg_coordinator_session_label(id)
    } else {
        coordinator_session_label(id)
    }
}

/// A way to slice usage: filter by it, group by it, or list its observed values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageDimension {
    Product,
    Project,
    TaskKind,
    ExecutionKind,
    SpendClass,
    Driver,
    /// The CLI harness that ran the execution, derived from the driver slug.
    /// `agy` and `agy-3p` share the `agy` harness; `bedrock` and `openrouter`
    /// share `opencode`.
    Harness,
    /// The run's observed model, falling back to the execution's launched model.
    Model,
    /// The vendor of the run's observed model, derived from the model id:
    /// `anthropic`, `openai`, `google`, `xai`, ….
    ModelVendor,
    /// The execution's launched effort, falling back to the task's current setting.
    Effort,
    /// The execution's resolved driver-level reasoning effort at launch. `none`
    /// is an explicit no-knob state; unknown is the `(none)` sentinel.
    EffortValue,
    /// Where the execution's driver-level reasoning effort came from.
    EffortSource,
    /// The task's *current* reasoning setting; the launch tuple does not record it.
    Reasoning,
    TaskStatus,
    ExecutionStatus,
    EndReason,
    Coverage,
    Host,
    ExperimentArm,
    PipelineStage,
    PrOutcome,
    ReviewRound,
    ReviewBatchOutcome,
    /// Whether the work item was soft-deleted: `true` or `false`. Soft-deleted
    /// items keep their pre-delete status, so this is the only way to separate
    /// discarded work from work that is still on the board.
    Deleted,
    /// How the work item was minted, from its `created_via` stamp with the
    /// trailing back-pointer id removed (see [`crate::created_via_origin`]):
    /// `cli`, `ci-fix`, `merge-conflict`, `pr_review`, `progression`, ….
    CreatedVia,
}

impl UsageDimension {
    pub const ALL: [UsageDimension; 25] = [
        Self::Product,
        Self::Project,
        Self::TaskKind,
        Self::ExecutionKind,
        Self::SpendClass,
        Self::Driver,
        Self::Harness,
        Self::Model,
        Self::ModelVendor,
        Self::Effort,
        Self::EffortValue,
        Self::EffortSource,
        Self::Reasoning,
        Self::TaskStatus,
        Self::ExecutionStatus,
        Self::EndReason,
        Self::Coverage,
        Self::Host,
        Self::ExperimentArm,
        Self::PipelineStage,
        Self::PrOutcome,
        Self::ReviewRound,
        Self::ReviewBatchOutcome,
        Self::Deleted,
        Self::CreatedVia,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Product => "product",
            Self::Project => "project",
            Self::TaskKind => "task_kind",
            Self::ExecutionKind => "execution_kind",
            Self::SpendClass => "spend_class",
            Self::Driver => "driver",
            Self::Harness => "harness",
            Self::Model => "model",
            Self::ModelVendor => "model_vendor",
            Self::Effort => "effort",
            Self::EffortValue => "effort_value",
            Self::EffortSource => "effort_source",
            Self::Reasoning => "reasoning",
            Self::TaskStatus => "task_status",
            Self::ExecutionStatus => "execution_status",
            Self::EndReason => "end_reason",
            Self::Coverage => "coverage",
            Self::Host => "host",
            Self::ExperimentArm => "experiment_arm",
            Self::PipelineStage => "pipeline_stage",
            Self::PrOutcome => "pr_outcome",
            Self::ReviewRound => "review_round",
            Self::ReviewBatchOutcome => "review_batch_outcome",
            Self::Deleted => "deleted",
            Self::CreatedVia => "created_via",
        }
    }
}

impl fmt::Display for UsageDimension {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for UsageDimension {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|dimension| dimension.as_str() == s)
            .ok_or_else(|| {
                let known: Vec<_> = Self::ALL.iter().map(|dimension| dimension.as_str()).collect();
                format!("unknown usage dimension {s:?}; expected one of {}", known.join(", "))
            })
    }
}

/// Keep runs whose value for `dimension` is one of `values`. Filters AND
/// across dimensions and OR within one; a filter with no values restricts
/// nothing, so a client can send a row per dimension without special-casing
/// an empty selection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageFilter {
    pub dimension: UsageDimension,
    pub values: Vec<String>,
}

/// The payload of [`crate::FrontendRequest::GetTokenUsageRows`]: the window
/// (half-open on `work_runs.created_at`), the filters, the grouping (zero, one
/// or two levels, outermost first), whether to nest each revision under its
/// chain root (the default) or list it as a top-level sibling, and whether to
/// add the optional pricing-table USD estimate. Serialised flat beside the
/// request's `type` tag.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct TokenUsageRowsRequest {
    /// IANA zone for calendar-day buckets; omitted by older clients means UTC.
    #[serde(default)]
    pub time_zone: Option<String>,
    /// Experiment key selected by `experiment_arm`; absent means the whole recorded set.
    #[serde(default)]
    pub experiment: Option<String>,
    pub since_epoch_s: i64,
    pub until_epoch_s: i64,
    #[serde(default)]
    #[builder(default)]
    pub filters: Vec<UsageFilter>,
    #[serde(default)]
    #[builder(default)]
    pub group_by: Vec<UsageDimension>,
    #[serde(default = "default_true")]
    #[builder(default = default_true())]
    pub roll_up_revisions: bool,
    #[serde(default)]
    #[builder(default)]
    pub estimate_usd: bool,
    /// Ask for aggregates and one page of rows instead of the whole tree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<UsagePageRequest>,
}

/// Spend classes from the cost-attribution design: what a run's execution
/// kind says the tokens were spent on. Reported beside the total, never blended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpendClass {
    Implementation,
    Design,
    Overhead,
    /// An execution kind this engine build does not classify. Shown as its
    /// own class rather than folded into one of the three.
    Unclassified,
}

impl SpendClass {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Implementation => "implementation",
            Self::Design => "design",
            Self::Overhead => "overhead",
            Self::Unclassified => "unclassified",
        }
    }
}

/// Whether a driver's reported `input` already excludes cache reads (`net`)
/// or contains them (`gross`). Totals that mix conventions are not comparable.
/// The engine normalises Codex's gross input to net before summing, so it
/// reports `net` for every known driver; `gross` remains for compatibility
/// with older engines.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputConvention {
    Net,
    Gross,
    #[default]
    Unknown,
}

/// The per-run measurement state, matching [`CostMeasurement::tokens_partial`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunCoverage {
    /// Every token class was reported and at least one is non-zero.
    Measured,
    /// At least one class was reported and at least one was not (Grok and
    /// Antigravity never report cache creation). Known classes are a floor.
    Partial,
    /// No class was reported: unknown, never zero.
    Unmeasured,
    /// Every class was reported and every one is exactly zero.
    Zero,
}

impl RunCoverage {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Measured => "measured",
            Self::Partial => "partial",
            Self::Unmeasured => "unmeasured",
            Self::Zero => "zero",
        }
    }
}

/// Where an execution's driver came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DriverSource {
    /// Recorded at spawn on `work_executions.driver`.
    LaunchTuple,
    /// The launch tuple was NULL; filled from the same chain
    /// `driver_transcript::resolve_execution_driver_slug` uses (`tasks.driver`
    /// → product default → pool policy → engine default). This is the task's
    /// current routing, not a frozen record of what ran.
    Resolved,
    /// Not recorded and not resolvable. Shown as "not recorded", never
    /// assumed to be Claude.
    Unknown,
}

/// Per-class token counts of one measured run. Each class is independently
/// `None` when the provider did not report it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
pub struct TokenClasses {
    pub input: Option<i64>,
    pub output: Option<i64>,
    pub cache_creation: Option<i64>,
    pub cache_creation_5m: Option<i64>,
    pub cache_creation_1h: Option<i64>,
    pub cache_read: Option<i64>,
}

/// One model's share of a run. One element today (the observed model with
/// the run's classes); per-model rows from the cost-attribution project add
/// more elements without a shape change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelUsage {
    pub model: String,
    pub tokens: Option<TokenClasses>,
}

/// A reason a run's figure should be read with care. `code` is open on
/// purpose: a client labels the codes it knows and shows an unknown code
/// verbatim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageCaveat {
    pub code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Engine-computed call statistics for one set of runs: how many model calls
/// they made, how large their prompts were, and how often they compacted.
///
/// Every figure is taken only over the runs that recorded it, and says how many
/// those were (`runs_with_*`), because a driver whose transcript does not expose
/// a figure leaves it NULL on the run and a NULL is never folded in as zero.
/// A ratio is `None` when no run contributes to it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, bon::Builder)]
pub struct CallStats {
    /// Runs whose round count is recorded; a recorded zero counts.
    #[serde(default)]
    #[builder(default)]
    pub runs_with_rounds: u32,
    /// Rounds (model calls) summed over `runs_with_rounds`.
    #[serde(default)]
    #[builder(default)]
    pub rounds: i64,
    /// `rounds / runs_with_rounds`; `None` when no run recorded rounds.
    pub rounds_per_run: Option<f64>,
    /// The normalised token classes each run reported, summed, over those
    /// rounds, taken over the runs that have both tokens and rounds. Codex's
    /// stored gross `input` has its `cache_read` removed first, so cached reads
    /// are counted once; runs with `InputConvention::Unknown` are excluded from both numerator
    /// and denominator. A floor when any contributing run is `partial`. `None`
    /// when no such run exists or they made no rounds.
    pub tokens_per_round: Option<f64>,
    /// Runs whose first call's prompt size is recorded.
    #[serde(default)]
    #[builder(default)]
    pub runs_with_first_call_context: u32,
    /// Median of the first call's prompt size over `runs_with_first_call_context`.
    pub median_first_call_context: Option<f64>,
    /// Runs whose peak prompt size is recorded.
    #[serde(default)]
    #[builder(default)]
    pub runs_with_peak_context: u32,
    /// Median of the peak prompt size over `runs_with_peak_context`.
    pub median_peak_context: Option<f64>,
    /// The largest peak prompt size among `runs_with_peak_context`.
    pub max_peak_context: Option<i64>,
    /// Runs whose compaction count is recorded; a recorded zero counts, and a
    /// driver that records none contributes no run here.
    #[serde(default)]
    #[builder(default)]
    pub runs_with_compactions_recorded: u32,
    /// Of those, the runs that compacted at least once.
    #[serde(default)]
    #[builder(default)]
    pub runs_compacted: u32,
}

/// Coarse class of a worker tool call, used to track read/search/edit/build/poll/wait
/// activity across runs. Structured provider tool names map directly; shell commands
/// are assigned by an approximate pattern table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolCallClass {
    FileRead,
    Search,
    Edit,
    BuildOrTest,
    Poll,
    Wait,
    CiWatch,
    Other,
}

impl ToolCallClass {
    pub const ALL: [ToolCallClass; 8] = [
        Self::FileRead,
        Self::Search,
        Self::Edit,
        Self::BuildOrTest,
        Self::Poll,
        Self::Wait,
        Self::CiWatch,
        Self::Other,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FileRead => "file_read",
            Self::Search => "search",
            Self::Edit => "edit",
            Self::BuildOrTest => "build_or_test",
            Self::Poll => "poll",
            Self::Wait => "wait",
            Self::CiWatch => "ci_watch",
            Self::Other => "other",
        }
    }
}

impl fmt::Display for ToolCallClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Call count and first-written result size for one [`ToolCallClass`] on a single run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallClassSummary {
    /// Tool calls classified into this class during the run.
    #[serde(default)]
    pub calls: i64,
    /// UTF-8 bytes of this class's tool results when first written into the
    /// transcript (distinct from tokens carried across later rounds).
    #[serde(default)]
    pub result_bytes: i64,
}

/// Per-run tool-call counts by class, first-written result sizes, and poll
/// yield / wall-clock gap sums. Stored as compact JSON in
/// `work_runs.tool_calls_json` (NULL when unavailable, never coalesced to zero).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
pub struct RunToolCalls {
    /// Observed compact-command receipts, independent of assigned experiment arm.
    /// Absent for transcripts captured before receipt collection or unsupported drivers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compact_build: Option<CompactBuildUsage>,
    #[serde(default)]
    #[builder(default)]
    pub build_or_test: ToolCallClassSummary,
    #[serde(default)]
    #[builder(default)]
    pub ci_watch: ToolCallClassSummary,
    #[serde(default)]
    #[builder(default)]
    pub edit: ToolCallClassSummary,
    #[serde(default)]
    #[builder(default)]
    pub file_read: ToolCallClassSummary,
    #[serde(default)]
    #[builder(default)]
    pub other: ToolCallClassSummary,
    #[serde(default)]
    #[builder(default)]
    pub poll: ToolCallClassSummary,
    #[serde(default)]
    #[builder(default)]
    pub search: ToolCallClassSummary,
    /// `true` when at least one shell command in this run was classified via
    /// the approximate shell pattern table.
    #[serde(default)]
    #[builder(default)]
    pub shell_classes_approximate: bool,
    #[serde(default)]
    #[builder(default)]
    pub wait: ToolCallClassSummary,
    /// Sum of requested poll yield durations (`yield_time_ms` / timeout) across
    /// polls in this run that specified one. `None` when no poll reported a
    /// requested yield.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poll_requested_yield_ms: Option<i64>,
    /// Sum of wall-clock durations across polls in this run whose elapsed time
    /// between call and result was observable. `None` when none was observed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poll_wall_gap_ms: Option<i64>,
    /// Sum of observed call-to-result durations for wait calls; absent when unmeasured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_wall_gap_ms: Option<i64>,
    /// Tokens of this run's model rounds by the class of the call that caused
    /// each one. `None` when the driver reports no per-round usage and for runs
    /// recorded before this capture.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub round_tokens: Option<ToolClassTokens>,
}

/// Deduplicated invocation receipts emitted by the explicit compact build command.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactBuildUsage {
    pub invocations: u64,
    pub summaries: u64,
    pub fallbacks: u64,
    pub log_reads: u64,
}

impl RunToolCalls {
    pub fn class(&self, class: ToolCallClass) -> ToolCallClassSummary {
        match class {
            ToolCallClass::FileRead => self.file_read,
            ToolCallClass::Search => self.search,
            ToolCallClass::Edit => self.edit,
            ToolCallClass::BuildOrTest => self.build_or_test,
            ToolCallClass::Poll => self.poll,
            ToolCallClass::Wait => self.wait,
            ToolCallClass::CiWatch => self.ci_watch,
            ToolCallClass::Other => self.other,
        }
    }

    pub fn class_mut(&mut self, class: ToolCallClass) -> &mut ToolCallClassSummary {
        match class {
            ToolCallClass::FileRead => &mut self.file_read,
            ToolCallClass::Search => &mut self.search,
            ToolCallClass::Edit => &mut self.edit,
            ToolCallClass::BuildOrTest => &mut self.build_or_test,
            ToolCallClass::Poll => &mut self.poll,
            ToolCallClass::Wait => &mut self.wait,
            ToolCallClass::CiWatch => &mut self.ci_watch,
            ToolCallClass::Other => &mut self.other,
        }
    }

    pub fn total_calls(&self) -> i64 {
        ToolCallClass::ALL
            .into_iter()
            .fold(0_i64, |sum, class| sum.saturating_add(self.class(class).calls))
    }

    pub fn total_result_bytes(&self) -> i64 {
        ToolCallClass::ALL
            .into_iter()
            .fold(0_i64, |sum, class| sum.saturating_add(self.class(class).result_bytes))
    }

    /// Encode this summary as compact JSON for `work_runs.tool_calls_json`.
    pub fn encode_json(&self) -> String {
        serde_json::to_string(self).expect("RunToolCalls serializes")
    }

    /// Decode a stored `work_runs.tool_calls_json` string; malformed payloads
    /// return `None` rather than inventing zeros.
    pub fn decode_json(json: &str) -> Option<Self> {
        serde_json::from_str(json).ok()
    }
}

/// Tokens of a set of model rounds. `input` is fresh input only (cached reads
/// are in `cache_read`), whatever convention the provider reports. A token class
/// the provider does not report adds nothing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoundTokens {
    #[serde(default)]
    pub rounds: i64,
    #[serde(default)]
    pub input: i64,
    #[serde(default)]
    pub output: i64,
    #[serde(default)]
    pub cache_creation: i64,
    #[serde(default)]
    pub cache_read: i64,
}

impl RoundTokens {
    pub fn total(&self) -> i64 {
        self.input
            .saturating_add(self.output)
            .saturating_add(self.cache_creation)
            .saturating_add(self.cache_read)
    }

    pub fn add(&mut self, other: &Self) {
        self.rounds = self.rounds.saturating_add(other.rounds);
        self.input = self.input.saturating_add(other.input);
        self.output = self.output.saturating_add(other.output);
        self.cache_creation = self.cache_creation.saturating_add(other.cache_creation);
        self.cache_read = self.cache_read.saturating_add(other.cache_read);
    }

    /// Whether every token class of `self` is at most the one in `whole`. The
    /// round count is not compared.
    pub fn tokens_fit_within(&self, whole: &Self) -> bool {
        self.input <= whole.input
            && self.output <= whole.output
            && self.cache_creation <= whole.cache_creation
            && self.cache_read <= whole.cache_read
    }

    /// `self - part`, never below zero in any field.
    pub fn remainder(&self, part: &Self) -> Self {
        Self {
            rounds: self.rounds.saturating_sub(part.rounds).max(0),
            input: self.input.saturating_sub(part.input).max(0),
            output: self.output.saturating_sub(part.output).max(0),
            cache_creation: self.cache_creation.saturating_sub(part.cache_creation).max(0),
            cache_read: self.cache_read.saturating_sub(part.cache_read).max(0),
        }
    }
}

/// One run's attributed rounds, stored inside `work_runs.tool_calls_json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolClassTokens {
    /// Rounds caused by at least one tool call, under that call's class. A round
    /// that followed parallel calls of different classes is charged whole to the
    /// highest-precedence one. A class with no round is absent.
    #[serde(default)]
    pub by_class: BTreeMap<ToolCallClass, RoundTokens>,
    /// Measured rounds no tool call caused: the first round of a session and
    /// rounds answering a prompt or a notice.
    #[serde(default)]
    pub no_tool_call: RoundTokens,
}

impl ToolClassTokens {
    pub fn attributed(&self) -> RoundTokens {
        let mut sum = self.no_tool_call;
        for tokens in self.by_class.values() {
            sum.add(tokens);
        }
        sum
    }
}

/// The `tool_class` breakdown of a run or a set of runs. `by_class`,
/// `no_tool_call` and `unattributed` add up to the recorded tokens of the
/// measured runs it covers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolClassBreakdown {
    /// Tokens of rounds caused by a tool call, by its class.
    #[serde(default)]
    pub by_class: BTreeMap<ToolCallClass, RoundTokens>,
    /// Tokens of measured rounds that no tool call caused.
    #[serde(default)]
    pub no_tool_call: RoundTokens,
    /// Recorded tokens that could not be tied to a round: the whole run when its
    /// driver reports no per-round usage or it predates this capture, otherwise
    /// what the run total holds beyond its attributed rounds.
    #[serde(default)]
    pub unattributed: RoundTokens,
    /// Measured runs with at least one attributed round.
    #[serde(default)]
    pub runs_attributed: u32,
    /// Measured runs whose tokens are all unattributed.
    #[serde(default)]
    pub runs_unattributed: u32,
}

impl ToolClassBreakdown {
    pub fn add(&mut self, other: &Self) {
        for (class, tokens) in &other.by_class {
            self.by_class.entry(*class).or_default().add(tokens);
        }
        self.no_tool_call.add(&other.no_tool_call);
        self.unattributed.add(&other.unattributed);
        self.runs_attributed += other.runs_attributed;
        self.runs_unattributed += other.runs_unattributed;
    }

    pub fn total_tokens(&self) -> i64 {
        self.by_class
            .values()
            .chain([&self.no_tool_call, &self.unattributed])
            .fold(0_i64, |sum, tokens| sum.saturating_add(tokens.total()))
    }
}

/// Engine-computed totals and per-run averages for one [`ToolCallClass`] over
/// the runs that recorded tool calls.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct ToolCallClassAverage {
    #[serde(default)]
    pub calls: i64,
    #[serde(default)]
    pub result_bytes: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calls_per_run: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_bytes_per_run: Option<f64>,
}

/// Engine-computed per-run tool-call averages for one set of runs (overall, a
/// group, a task, or an execution).
///
/// Averages divide only by the runs that recorded the metric (`runs_with_*`),
/// never folding NULL runs in as zero, and return `None` when no run
/// contributes.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, bon::Builder)]
pub struct ToolCallStats {
    #[serde(default)]
    #[builder(default)]
    pub build_or_test: ToolCallClassAverage,
    #[serde(default)]
    #[builder(default)]
    pub ci_watch: ToolCallClassAverage,
    #[serde(default)]
    #[builder(default)]
    pub edit: ToolCallClassAverage,
    #[serde(default)]
    #[builder(default)]
    pub file_read: ToolCallClassAverage,
    #[serde(default)]
    #[builder(default)]
    pub other: ToolCallClassAverage,
    #[serde(default)]
    #[builder(default)]
    pub poll: ToolCallClassAverage,
    /// Sum of `poll_requested_yield_ms` over `runs_with_poll_yield`.
    #[serde(default)]
    #[builder(default)]
    pub poll_requested_yield_ms: i64,
    /// Sum of `poll_wall_gap_ms` over `runs_with_poll_wall_gap`.
    #[serde(default)]
    #[builder(default)]
    pub poll_wall_gap_ms: i64,
    /// Runs that recorded a non-null `poll_requested_yield_ms`.
    #[serde(default)]
    #[builder(default)]
    pub runs_with_poll_yield: u32,
    /// Runs that recorded a non-null `poll_wall_gap_ms`.
    #[serde(default)]
    #[builder(default)]
    pub runs_with_poll_wall_gap: u32,
    /// Runs that recorded a tool-call summary; denominator for class averages.
    #[serde(default)]
    #[builder(default)]
    pub runs_with_tool_calls: u32,
    #[serde(default)]
    #[builder(default)]
    pub search: ToolCallClassAverage,
    /// `true` when any contributing run classified shell commands with the
    /// approximate pattern table.
    #[serde(default)]
    #[builder(default)]
    pub shell_classes_approximate: bool,
    /// Total tool calls across every class over `runs_with_tool_calls`.
    #[serde(default)]
    #[builder(default)]
    pub total_calls: i64,
    /// Total first-written result bytes across every class over `runs_with_tool_calls`.
    #[serde(default)]
    #[builder(default)]
    pub total_result_bytes: i64,
    #[serde(default)]
    #[builder(default)]
    pub wait: ToolCallClassAverage,
    /// `total_calls / runs_with_tool_calls`; `None` when no run recorded tool calls.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calls_per_run: Option<f64>,
    /// `poll_requested_yield_ms / runs_with_poll_yield`; `None` when none recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poll_requested_yield_ms_per_run: Option<f64>,
    /// `poll_wall_gap_ms / runs_with_poll_wall_gap`; `None` when none recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poll_wall_gap_ms_per_run: Option<f64>,
    /// Runs with an observed wait duration, excluding missing measurements.
    #[serde(default)]
    #[builder(default)]
    pub runs_with_wait_wall_gap: u32,
    /// Sum of recorded wait call-to-result durations.
    #[serde(default)]
    #[builder(default)]
    pub wait_wall_gap_ms: i64,
    /// Mean recorded wait duration per contributing run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_wall_gap_ms_per_run: Option<f64>,
    /// `total_result_bytes / runs_with_tool_calls`; `None` when no run recorded tool calls.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_bytes_per_run: Option<f64>,
    /// Recorded tokens by the tool-call class that caused each model round, over
    /// every measured run here, including runs with no tool-call summary (those
    /// are unattributed).
    #[serde(default)]
    #[builder(default)]
    pub tool_class: ToolClassBreakdown,
}

impl ToolCallStats {
    pub fn class(&self, class: ToolCallClass) -> ToolCallClassAverage {
        match class {
            ToolCallClass::FileRead => self.file_read,
            ToolCallClass::Search => self.search,
            ToolCallClass::Edit => self.edit,
            ToolCallClass::BuildOrTest => self.build_or_test,
            ToolCallClass::Poll => self.poll,
            ToolCallClass::Wait => self.wait,
            ToolCallClass::CiWatch => self.ci_watch,
            ToolCallClass::Other => self.other,
        }
    }
}

/// One `work_runs` row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct RunUsageRow {
    #[serde(flatten, default)]
    #[builder(default)]
    pub cost_attribution: crate::CostAttribution,
    pub run_id: String,
    pub coverage: RunCoverage,
    pub created_at_epoch_s: i64,
    pub host_id: String,
    pub input_convention: InputConvention,
    pub status: String,
    #[serde(default)]
    #[builder(default)]
    pub caveats: Vec<UsageCaveat>,
    #[serde(default)]
    #[builder(default)]
    pub models: Vec<ModelUsage>,
    /// `None` when the run is unmeasured.
    pub tokens: Option<TokenClasses>,
    pub agent_active_ms: Option<i64>,
    pub finished_at_epoch_s: Option<i64>,
    /// Tokens the first model call sent as its prompt: fresh input, cache
    /// writes and cache reads. `None` where the driver's transcript does not
    /// expose a single call's prompt size (never zero), and for every run that
    /// predates the capture.
    #[serde(default)]
    pub first_call_context_tokens: Option<i64>,
    /// Tokens the first model call wrote to the prompt cache. `None` where the
    /// driver does not report cache writes.
    #[serde(default)]
    pub first_call_cache_write_tokens: Option<i64>,
    /// The largest prompt any model call sent. `None` unless every call's
    /// prompt size is known.
    #[serde(default)]
    pub peak_context_tokens: Option<i64>,
    /// Context compactions the transcript records. `None` where the driver
    /// records none, which is not a recorded zero.
    #[serde(default)]
    pub compactions: Option<i64>,
    /// Turns an inbound message started (another session or an engine
    /// delivery) rather than the user. Coordinator slices only; `None`
    /// everywhere else, and for slices captured before the count existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inbound_turns: Option<i64>,
    /// `work_runs.model` verbatim, `<synthetic>` included.
    pub model_observed: Option<String>,
    /// Resolved driver-level reasoning effort for this run (`"none"` when the
    /// driver has no effort knob); `None` means unknown.
    #[serde(default)]
    pub effort_value: Option<String>,
    /// Provenance of [`Self::effort_value`].
    #[serde(default)]
    pub effort_source: Option<String>,
    pub rounds: Option<i64>,
    pub started_at_epoch_s: Option<i64>,
    /// The sum of the token classes the provider reported, so a client never
    /// adds classes itself. A floor when `coverage` is `partial`; `None` when
    /// the run is unmeasured.
    pub total_tokens: Option<i64>,
    /// Why the run has no (or incomplete) provider usage, verbatim from
    /// `work_runs.usage_unavailable`. `None` means usage was observed.
    pub usage_unavailable: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_usd: Option<f64>,
    /// Why no USD estimate exists for this run, when one was requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unpriceable_cause: Option<String>,
    /// Per-class tool-call counts, first-written result sizes, and poll
    /// timing sums. `None` where the driver's transcript carries no captured
    /// tool calls or for runs predating the capture.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<RunToolCalls>,
    /// This run's recorded tokens by the tool-call class that caused each model
    /// round. `None` for a run with no recorded tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_class: Option<ToolClassBreakdown>,
    /// Provider credits recorded for this run in a non-token unit (for example
    /// Kiro credits). Main, auxiliary and delegated portions stay separate;
    /// absent on token-billed runs or when no credits were recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_credits: Option<RunProviderCredits>,
    /// Turn-boundary completeness and host-sleep overlap evidence projected for
    /// this run. Absent for runs predating turn-timing capture or drivers
    /// without turn-duration semantics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_timing: Option<RunActiveTiming>,
}

/// One `work_executions` row with its runs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct ExecutionUsageNode {
    pub execution_id: String,
    /// The execution's `work_item_id`. This is not always a task: an answer
    /// agent binds to a comment and automation triage to an automation (both
    /// have no task), and a review guide binds to a source comparison. A
    /// review guide execution is listed under the task that owns the PR it
    /// explains, so this field can differ from the enclosing task's id.
    pub work_item_id: String,
    pub created_at_epoch_s: i64,
    pub driver_source: DriverSource,
    pub kind: String,
    pub measurement: CostMeasurement,
    pub spend_class: SpendClass,
    pub status: String,
    /// The execution's status, under the name of the `execution_status`
    /// dimension (the same value as [`Self::status`]).
    #[serde(default)]
    pub execution_status: Option<String>,
    /// Why the execution ended: the `end_reason` dimension's machine value
    /// (`completed:delivered`, `failed:…`, `abandoned:…`).
    #[serde(default)]
    pub end_reason: Option<String>,
    /// The `pipeline_stage` dimension's value for this execution.
    #[serde(default)]
    pub pipeline_stage: Option<String>,
    /// Whether the owning work item was soft-deleted. `None` when the
    /// execution has no work item (a coordinator session, an answer agent).
    #[serde(default)]
    pub deleted: Option<bool>,
    /// The owning work item's raw `created_via` stamp, including its
    /// back-pointer id. `None` when the execution has no work item.
    #[serde(default)]
    pub created_via: Option<String>,
    /// The owning work item's origin family: the value of the `created_via`
    /// dimension ([`crate::created_via_origin`]).
    #[serde(default)]
    pub created_via_origin: Option<String>,
    /// Call statistics over the same runs as `measurement`.
    #[serde(default)]
    #[builder(default)]
    pub calls: CallStats,
    /// Per-run tool-call class averages over the same runs as `measurement`.
    #[serde(default)]
    #[builder(default)]
    pub tool_calls: ToolCallStats,
    #[serde(default)]
    #[builder(default)]
    pub runs: Vec<RunUsageRow>,
    pub driver: Option<String>,
    pub effort_launched: Option<String>,
    /// Resolved driver-level reasoning effort at launch, or `"none"` for a
    /// driver without an effort knob. `None` means unknown.
    #[serde(default)]
    pub effort_value: Option<String>,
    /// Provenance of [`Self::effort_value`].
    #[serde(default)]
    pub effort_source: Option<String>,
    pub finished_at_epoch_s: Option<i64>,
    pub host_id: Option<String>,
    pub model_launched: Option<String>,
    pub pr_url: Option<String>,
    pub started_at_epoch_s: Option<i64>,
    /// Engine-supplied display name for executions that are not worker
    /// executions (a coordinator session). `None` for ordinary executions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_label: Option<String>,
    /// Canonical recorded arm set from the launch record. `None` means not
    /// recorded; `Some("{}")` means recorded with no experiment running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub experiment_arms: Option<String>,
    /// A coordinator session's context shape per client calendar day, oldest first. Empty
    /// for every other execution.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub coordinator_days: Vec<CoordinatorDayUsage>,
    /// Peak context, compactions and inbound-message turns for this coordinator
    /// session, folded over all of its slices in the window (`None` per figure
    /// when any contributing slice lacks it). `None` for non-coordinator
    /// executions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coordinator_context: Option<CoordinatorContextSummary>,
}

/// The context shape of one coordinator session on one client calendar day, reduced from
/// that day's hourly slices with the same definitions worker runs use: the
/// peak is the largest prompt any call sent and is `None` as soon as one call's
/// prompt size is unknown; compactions and inbound-message turns are sums and
/// are `None` when any slice predates the count. `None` is never zero.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct CoordinatorDayUsage {
    /// First instant of the calendar day in the requested zone, in epoch seconds.
    pub day_start_epoch_s: i64,
    pub peak_context_tokens: Option<i64>,
    pub compactions: Option<i64>,
    pub inbound_turns: Option<i64>,
    /// The coordinator experiment arms in force for the session, in the same
    /// encoding as the `experiment_arm` dimension. `None` when the session has
    /// no launch record, or was first captured before arms were recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub experiment_arms: Option<String>,
}

/// The context shape of a set of coordinator slices: the largest peak, and the
/// total compactions and inbound-message turns. Each figure is `None` when it
/// is not known for every slice that should carry it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoordinatorContextSummary {
    pub peak_context_tokens: Option<i64>,
    pub compactions: Option<i64>,
    pub inbound_turns: Option<i64>,
    /// Distinct coordinator sessions the figures cover.
    #[serde(default)]
    pub sessions: u32,
}

/// One task with its own executions and, on a chain root, its revisions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct TaskUsageNode {
    pub task_id: String,
    pub chain_root_id: String,
    pub direct: CostMeasurement,
    /// Call statistics over the same runs as `direct`.
    #[serde(default)]
    #[builder(default)]
    pub calls: CallStats,
    /// Per-run tool-call class averages over the same runs as `direct`.
    #[serde(default)]
    #[builder(default)]
    pub tool_calls: ToolCallStats,
    pub is_chain_root: bool,
    pub kind: String,
    pub name: String,
    pub product_id: String,
    /// Runs this task has outside the requested window. When non-zero the
    /// figures here are a slice of the task's life, not its total.
    pub runs_outside_window: u32,
    pub status: String,
    #[serde(default)]
    #[builder(default)]
    pub by_spend_class: Vec<CostBucket>,
    #[serde(default)]
    #[builder(default)]
    pub executions: Vec<ExecutionUsageNode>,
    /// Revisions of this chain root, oldest first. Empty on a revision, and
    /// empty everywhere when the request did not roll revisions up (they are
    /// then top-level siblings).
    #[serde(default)]
    #[builder(default)]
    pub revisions: Vec<TaskUsageNode>,
    pub completed_at_epoch_s: Option<i64>,
    /// The task's *current* effort setting, not necessarily the launched one.
    pub effort_current: Option<String>,
    /// Chain roots only: `direct` plus the `direct` of every revision in the
    /// chain. Never summed across a list.
    pub inclusive: Option<CostMeasurement>,
    /// Chain roots only: call statistics over the same runs as `inclusive`.
    #[serde(default)]
    pub inclusive_calls: Option<CallStats>,
    /// Chain roots only: tool-call class averages over the same runs as `inclusive`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inclusive_tool_calls: Option<ToolCallStats>,
    pub pr_url: Option<String>,
    pub project_id: Option<String>,
    /// The task's *current* reasoning setting; historical values are not recorded.
    pub reasoning_current: Option<String>,
    pub short_id: Option<i64>,
    /// Whether the work item was soft-deleted. A deleted item keeps the status
    /// it had when it was deleted, so `status` alone cannot say it was discarded.
    #[serde(default)]
    #[builder(default)]
    pub deleted: bool,
    /// The raw `created_via` stamp (how the work item was minted), including
    /// its back-pointer id.
    #[serde(default)]
    pub created_via: Option<String>,
    /// The work item's origin family: the value of the `created_via` dimension.
    #[serde(default)]
    pub created_via_origin: Option<String>,
    /// Paged replies only: `executions` is omitted and this stands in for it.
    /// Covers this task's own executions, not its revisions'.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<UsageRowDigest>,
}

/// One level of a grouping path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageGroupKey {
    pub dimension: UsageDimension,
    /// The machine value filters match on.
    pub value: String,
    /// The display label (a product name, "not recorded" for an absent driver).
    pub label: String,
}

/// A group of runs. The tree under a group holds only that group's runs, so
/// a task with a Claude and a Codex execution appears under both driver groups.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct UsageGroup {
    /// The path from the outermost grouping level down to this group.
    pub key: Vec<UsageGroupKey>,
    /// Direct sum of the runs in this group.
    pub measurement: CostMeasurement,
    /// Call statistics over the same runs as `measurement`.
    #[serde(default)]
    #[builder(default)]
    pub calls: CallStats,
    /// Per-run tool-call class averages over the same runs as `measurement`.
    #[serde(default)]
    #[builder(default)]
    pub tool_calls: ToolCallStats,
    /// Next grouping level; empty at the leaf level.
    #[serde(default)]
    #[builder(default)]
    pub subgroups: Vec<UsageGroup>,
    /// The task tree for this group's runs; leaf groups only.
    #[serde(default)]
    #[builder(default)]
    pub tasks: Vec<TaskUsageNode>,
    /// Executions with no task; leaf groups only.
    #[serde(default)]
    #[builder(default)]
    pub taskless: Vec<ExecutionUsageNode>,
    /// Direct sum of coordinator runs in this group when present. Always
    /// included in `measurement`; carried so clients can render a top-level
    /// Coordinator row without summing executions themselves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coordinator_measurement: Option<CostMeasurement>,
    /// Peak context, compactions and inbound-message turns over the same
    /// coordinator runs as `coordinator_measurement`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coordinator_context: Option<CoordinatorContextSummary>,
    /// Direct sum of background coordinator runs in this group when present.
    /// Always included in `measurement`; carried so clients can render a
    /// Background Coordinator row without summing executions themselves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bg_coordinator_measurement: Option<CostMeasurement>,
    /// Peak context, compactions and resolved-question counts over the same
    /// background coordinator runs as `bg_coordinator_measurement`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bg_coordinator_context: Option<CoordinatorContextSummary>,
    /// Paged replies only: `tasks` and `taskless` are empty and this says what
    /// they held.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listing: Option<UsageListing>,
}

/// One observed value of a dimension and how many runs carry it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageDimensionValue {
    pub value: String,
    pub label: String,
    pub runs: u32,
}

/// Observed values of one dimension, for building filter chips from data.
/// Counts apply every active filter except this dimension's own, so a chip
/// for a value that is currently filtered out still shows what selecting it
/// would add.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageDimensionValues {
    pub dimension: UsageDimension,
    pub values: Vec<UsageDimensionValue>,
}

/// How many runs carry one caveat code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageCaveatCount {
    pub code: String,
    pub runs: u32,
}

/// A report-level coverage note (`capture_started`, `retention_bounded`,
/// `pricing_gaps`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageNote {
    pub code: String,
    pub detail: String,
}

/// Coverage of the runs in a reply. The four state counts are exclusive and
/// sum to `runs_total`; this differs from `CostMeasurement::runs_measured`,
/// which counts every run with any class present.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct UsageCoverage {
    /// Runs in state [`RunCoverage::Measured`].
    pub runs_complete: u32,
    pub runs_partial: u32,
    pub runs_total: u32,
    pub runs_unmeasured: u32,
    pub runs_zero: u32,
    #[serde(default)]
    #[builder(default)]
    pub by_caveat: Vec<UsageCaveatCount>,
    #[serde(default)]
    #[builder(default)]
    pub notes: Vec<UsageNote>,
    /// Runs a USD estimate was produced for. `None` unless an estimate was requested.
    pub runs_priceable: Option<u32>,
    /// Priced share and measured token classes per driver, over every matching
    /// run. Counted whether or not a USD estimate was requested. Empty on
    /// replies that do not break coverage down.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub by_driver: Vec<super::DriverUsageCoverage>,
    /// Credit-billed runs (for example Kiro) left out of the token coverage
    /// breakdown (`runs_complete`/`runs_partial`/`runs_zero`/`runs_unmeasured`)
    /// rather than being counted as zero tokens.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    #[builder(default)]
    pub runs_excluded_credit_billed: u32,
}

/// Counts of runs and distinct launch families in one recorded arm.
/// A family can appear in multiple arms if its recorded assignments changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageExperimentArm {
    pub arm: String,
    pub runs: u32,
    pub families: u32,
}

/// Experiment observed in the requested window, before filters and the row cap.
/// Keys come from launch records, including experiments no longer registered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageObservedExperiment {
    pub experiment: String,
    pub arms: Vec<UsageExperimentArm>,
}

/// Sample unit for execution-duration statistics. Always one `work_executions`
/// row; never a run, turn, or family.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DurationSampleUnit {
    #[default]
    Execution,
}

impl DurationSampleUnit {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Execution => "execution",
        }
    }
}

/// How executions are chosen for duration statistics relative to `[since, until)`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DurationWindowBasis {
    /// First `work_executions.started_at` in the window. Never-started rows
    /// use `created_at` only for the never-started count, not for elapsed time.
    #[default]
    ExecutionFirstStart,
}

impl DurationWindowBasis {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ExecutionFirstStart => "execution_first_start",
        }
    }
}

/// Which duration quantity a [`DurationStatistic`] describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DurationMetric {
    /// `1000 * (finished_at - started_at)` for a terminal started execution.
    /// Includes host sleep, engine downtime, and every wait after first start.
    RawWall,
    /// Wall duration with measured host suspension removed.
    WallExclSleep,
    /// Diagnostic only: excludes the union of sleep and engine unavailability.
    WallExclSleepAndEngineDown,
    /// Sum of recorded `agent_active_ms` across every recovered run of one
    /// execution. Only complete measurements enter quantiles. Preserves raw
    /// provider totals including any turns overlapping host sleep.
    CompleteActive,
    /// Complete active duration restricted to executions whose every
    /// contributing turn is closed, measured, and explicitly proven free of
    /// host-sleep overlap.
    SleepCleanActive,
    /// Age of a still-running (right-censored) execution at `as_of`.
    CensoredAge,
}

impl DurationMetric {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RawWall => "raw_wall",
            Self::WallExclSleep => "wall_excl_sleep",
            Self::WallExclSleepAndEngineDown => "wall_excl_sleep_and_engine_down",
            Self::CompleteActive => "complete_active",
            Self::SleepCleanActive => "sleep_clean_active",
            Self::CensoredAge => "censored_age",
        }
    }
}

/// Mutually exclusive eligibility counts for one duration metric.
///
/// For `RawWall`, `WallExclSleep`, `WallExclSleepAndEngineDown`, and
/// `CompleteActive`:
/// `measured + missing + partial + unsupported + invalid == eligible`.
/// For `SleepCleanActive`:
/// `measured + excluded + missing + partial + unsupported + invalid == eligible`,
/// where `excluded` counts complete-active executions excluded because at least
/// one contributing turn had confirmed host-sleep overlap.
///
/// `eligible` is the terminal, started population. `censored` (started,
/// non-terminal), `never_started` (terminal, unstarted), and `pending`
/// (non-terminal, unstarted) sit outside that denominator.
///
/// For `CensoredAge`: `eligible` is the still-running (right-censored)
/// started population (`measured + invalid == eligible`), and `censored`
/// equals that same running count.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
pub struct DurationCoverage {
    #[serde(default)]
    #[builder(default)]
    pub censored: u32,
    #[serde(default)]
    #[builder(default)]
    pub eligible: u32,
    /// Complete-active executions excluded from a filtered sample (for example
    /// `sleep_clean_active` excluding executions with confirmed host-sleep
    /// overlap). Always zero on unfiltered metrics.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    #[builder(default)]
    pub excluded: u32,
    #[serde(default)]
    #[builder(default)]
    pub invalid: u32,
    #[serde(default)]
    #[builder(default)]
    pub measured: u32,
    #[serde(default)]
    #[builder(default)]
    pub missing: u32,
    /// Terminal executions with `started_at IS NULL` (ended without ever starting).
    #[serde(default)]
    #[builder(default)]
    pub never_started: u32,
    #[serde(default)]
    #[builder(default)]
    pub partial: u32,
    /// Non-terminal executions with `started_at IS NULL` (queued, ready, claimed,
    /// waiting on dependency, etc.) — distinct from `never_started`.
    #[serde(default)]
    #[builder(default)]
    pub pending: u32,
    #[serde(default)]
    #[builder(default)]
    pub unsupported: u32,
}

/// How many executions carry one duration caveat code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DurationCaveatCount {
    pub code: String,
    pub executions: u32,
}

/// Execution count and raw-wall statistic for one execution outcome
/// (`end_reason` / status) within a duration cohort.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct ExecutionDurationOutcome {
    /// Stable end-reason machine value (e.g. `completed:delivered`,
    /// `failed:pane_death`, `orphaned:stale_worker_auto_reap`, `cancelled:explicit`).
    pub end_reason: String,
    /// Human-readable label for `end_reason`.
    pub end_reason_label: String,
    /// Execution status (`completed`, `failed`, `orphaned`, `cancelled`, `abandoned`, etc.).
    pub status: String,
    /// Total executions in this outcome across eligible, censored, never-started, and pending states.
    pub executions: u32,
    /// Raw-wall statistic and coverage for executions in this outcome.
    pub wall: DurationStatistic,
}

/// Mean, median and p90 over measured samples of one duration metric.
///
/// No samples means null quantiles, never zero. Median averages the middle
/// pair; p90 is nearest-rank `ceil(0.9 * n)`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
pub struct DurationStatistic {
    pub coverage: DurationCoverage,
    pub metric: DurationMetric,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mean_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub median_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p90_ms: Option<f64>,
    /// Lower-bound sum over partial complete-active executions. Never a
    /// complete-sample quantile. Absent when no partial execution exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partial_sum_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sum_ms: Option<i64>,
}

/// One driver × pipeline stage × execution kind × experiment arm cell.
///
/// Driver is the execution's recorded launch tuple. Current-routing inference
/// is not a launch driver and is kept distinct from unknown via `driver_source`
/// and `driver_label`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct ExecutionDurationGroup {
    pub complete_active: DurationStatistic,
    pub driver: String,
    pub driver_source: DriverSource,
    pub execution_kind: String,
    pub experiment_arm: String,
    pub pipeline_stage: String,
    pub wall: DurationStatistic,
    #[serde(rename = "wall_excl_host_sleep", default, skip_serializing_if = "Option::is_none")]
    pub wall_excl_sleep: Option<DurationStatistic>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wall_excl_sleep_and_engine_down: Option<DurationStatistic>,
    /// Complete active duration restricted to explicitly sleep-clean executions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sleep_clean_active: Option<DurationStatistic>,
    /// Orthogonal breakdown of active turn completeness and host-sleep overlap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_timing: Option<ActiveTimingSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver_label: Option<String>,
    /// Execution counts and raw-wall statistics broken down by `end_reason` / status.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub outcomes: Vec<ExecutionDurationOutcome>,
}

/// Execution-duration section of [`TokenUsageRowsReport`].
///
/// Optional on the wire so an older engine omits it and an older client
/// ignores it. Corrected statistics include only adequately covered samples;
/// clients must not treat missing evidence as zero.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct ExecutionDurationReport {
    pub as_of_epoch_s: i64,
    pub complete_active: DurationStatistic,
    pub sample_unit: DurationSampleUnit,
    pub wall: DurationStatistic,
    pub window_basis: DurationWindowBasis,
    #[serde(default)]
    #[builder(default)]
    pub caveats: Vec<DurationCaveatCount>,
    /// Age of still-running (right-censored) started executions at `as_of_epoch_s`.
    /// Its `coverage.eligible` and `coverage.censored` both count that running population.
    pub censored_age: DurationStatistic,
    #[serde(default)]
    #[builder(default)]
    pub groups: Vec<ExecutionDurationGroup>,
    #[serde(default)]
    #[builder(default)]
    pub notes: Vec<UsageNote>,
    /// Execution counts and raw-wall statistics broken down by `end_reason` / status
    /// across the selected cohort.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub outcomes: Vec<ExecutionDurationOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<String>,
    /// Sleep-excluded wall. Absent on older engines.
    /// Use a new wire key: legacy clients reserved `wall_excl_sleep` but their
    /// closed metric enum cannot decode the corrected metric variant.
    #[serde(rename = "wall_excl_host_sleep", default, skip_serializing_if = "Option::is_none")]
    pub wall_excl_sleep: Option<DurationStatistic>,
    /// Diagnostic only: detached workers can progress while the engine is down.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wall_excl_sleep_and_engine_down: Option<DurationStatistic>,
    /// Complete active duration restricted to explicitly sleep-clean executions.
    /// Separately labelled from raw `complete_active`; absent on older engines.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sleep_clean_active: Option<DurationStatistic>,
    /// Orthogonal breakdown of active turn completeness and host-sleep overlap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_timing: Option<ActiveTimingSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_timing_since_epoch_s: Option<i64>,
    /// Per-execution bounds and quality, including samples excluded from quantiles.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub timing: Vec<ExecutionDurationTimingRow>,
    /// Paged replies only: how many rows `timing` had before it was cut to the
    /// ones a client lists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timing_total: Option<u32>,
}

/// Why a correction can or cannot enter completed-duration statistics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimingQuality {
    Measured,
    /// Gaps in clock evidence or bounds wider than the published resolution.
    Partial,
    Missing,
    BeforeCoverage,
    Discontinuity,
    QueryLimit,
    UncertainExit,
}

impl TimingQuality {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Measured => "measured",
            Self::Partial => "partial",
            Self::Missing => "missing",
            Self::BeforeCoverage => "before_coverage",
            Self::Discontinuity => "discontinuity",
            Self::QueryLimit => "query_limit",
            Self::UncertainExit => "uncertain_exit",
        }
    }
}

/// Millisecond correction and conservative bounds; null is unknown, never zero.
/// Bounds describe ledger uncertainty, at second-granularity execution anchors.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DurationCorrection {
    pub quality: TimingQuality,
    pub point_ms: Option<u64>,
    pub lower_bound_ms: Option<u64>,
    pub upper_bound_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct ExecutionDurationTiming {
    pub host_id: String,
    pub coverage_start_epoch_s: Option<i64>,
    pub covered_ms: u64,
    pub uncovered_ms: u64,
    /// Maximum bound width accepted as a point sample (1,000 ms).
    pub resolution_ms: u64,
    pub wall_excl_sleep: DurationCorrection,
    pub wall_excl_sleep_and_engine_down: DurationCorrection,
    /// Engine-unavailable interval union, before removing its overlap with sleep.
    pub engine_unavailable_min_ms: Option<u64>,
    pub engine_unavailable_max_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionDurationTimingRow {
    pub execution_id: String,
    pub execution_wall_ms: i64,
    pub timing: ExecutionDurationTiming,
    /// Per-execution active-time completeness and turn-level sleep overlap diagnostics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_timing: Option<ExecutionActiveTiming>,
}

/// Three-valued host-sleep overlap verdict for active turn measurements.
///
/// Missing turn bounds, partial sleep brackets, clock discontinuities, and
/// pre-coverage history remain [`Self::Unknown`] — never guessed as clean.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActiveSleepOverlap {
    /// At least one measured turn has proven positive host-sleep overlap
    /// (`suspended_min_ms > 0` with no discontinuity).
    Confirmed,
    /// Every measured turn has genuine start/end bounds within host-timing
    /// coverage, full continuous bracket coverage, and zero sleep overlap.
    Clean,
    /// Insufficient turn bounds, partial-bracket placement ambiguity,
    /// uncovered/pre-coverage ledger, discontinuity, or legacy capture.
    #[default]
    Unknown,
}

impl ActiveSleepOverlap {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Confirmed => "confirmed",
            Self::Clean => "clean",
            Self::Unknown => "unknown",
        }
    }
}

/// Why one or more turns could not be classified as proven sleep-clean or
/// confirmed sleep-overlapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActiveTimingUnknownReason {
    /// Turn carried a duration without genuine provider-emitted start and end timestamps.
    AbsentBounds,
    /// Turn partially overlapped a sleep-bearing bracket where sleep may have
    /// occurred outside the turn (`suspended_min_ms == 0 < suspended_max_ms`).
    PartialSleepBracket,
    /// Turn started before `metadata.host_timing_since` (or coverage start is absent).
    BeforeCoverage,
    /// No valid same-host timing bracket overlapped the turn window.
    Uncovered,
    /// Valid brackets covered only part of the turn window with gaps remaining.
    PartialCoverage,
    /// Reboot, clock reset, wall-clock jump, or overlapping brackets touched the turn window.
    Discontinuity,
    /// Ledger window query hit its row cap, withholding a clean verdict.
    QueryLimit,
    /// Observed turn boundaries were negative or inverted (`end < start`).
    InvalidBounds,
    /// Run predated per-turn boundary capture (`run_turn_timing_captures` absent).
    UnprovenLegacy,
    /// Recorded `work_runs.agent_active_ms` did not match the stored measured turn sum.
    SumMismatch,
}

impl ActiveTimingUnknownReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AbsentBounds => "absent_bounds",
            Self::PartialSleepBracket => "partial_sleep_bracket",
            Self::BeforeCoverage => "before_coverage",
            Self::Uncovered => "uncovered",
            Self::PartialCoverage => "partial_coverage",
            Self::Discontinuity => "discontinuity",
            Self::QueryLimit => "query_limit",
            Self::InvalidBounds => "invalid_bounds",
            Self::UnprovenLegacy => "unproven_legacy",
            Self::SumMismatch => "sum_mismatch",
        }
    }
}

/// Projected turn-boundary completeness and host-sleep overlap for one `work_runs` row.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
pub struct RunActiveTiming {
    /// True when capture proved all turns of this run are closed and measured,
    /// no subagent transcripts were unreadable, and the stored turn sum matches
    /// `work_runs.agent_active_ms`.
    #[serde(default)]
    #[builder(default)]
    pub complete: bool,
    /// Three-valued sleep-overlap verdict across this run's measured turns.
    #[serde(default)]
    #[builder(default)]
    pub sleep_overlap: ActiveSleepOverlap,
    /// True when subagent transcripts were unreadable or omitted by spoke custody.
    #[serde(default)]
    #[builder(default)]
    pub subagents_incomplete: bool,
    #[serde(default)]
    #[builder(default)]
    pub turns_absent_bounds: u32,
    #[serde(default)]
    #[builder(default)]
    pub turns_incomplete: u32,
    #[serde(default)]
    #[builder(default)]
    pub turns_measured: u32,
    #[serde(default)]
    #[builder(default)]
    pub turns_nested: u32,
    #[serde(default)]
    #[builder(default)]
    pub turns_partial_sleep_bracket: u32,
    #[serde(default)]
    #[builder(default)]
    pub turns_sleep_clean: u32,
    #[serde(default)]
    #[builder(default)]
    pub turns_sleep_overlap_confirmed: u32,
    #[serde(default)]
    #[builder(default)]
    pub turns_sleep_overlap_unknown: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub unknown_reasons: Vec<ActiveTimingUnknownReason>,
    /// Conservative sum of per-turn lower suspension bounds over bounded measured turns (ms).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_suspended_min_ms: Option<u64>,
    /// Conservative sum of per-turn upper suspension bounds over bounded measured turns (ms).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_suspended_max_ms: Option<u64>,
}

/// Per-execution active-time completeness and turn-level sleep overlap diagnostics.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
pub struct ExecutionActiveTiming {
    #[serde(default)]
    #[builder(default)]
    pub complete: bool,
    #[serde(default)]
    #[builder(default)]
    pub sleep_clean: bool,
    #[serde(default)]
    #[builder(default)]
    pub sleep_overlap: ActiveSleepOverlap,
    #[serde(default)]
    #[builder(default)]
    pub subagents_incomplete: bool,
    #[serde(default)]
    #[builder(default)]
    pub turns_absent_bounds: u32,
    #[serde(default)]
    #[builder(default)]
    pub turns_incomplete: u32,
    #[serde(default)]
    #[builder(default)]
    pub turns_measured: u32,
    #[serde(default)]
    #[builder(default)]
    pub turns_nested: u32,
    #[serde(default)]
    #[builder(default)]
    pub turns_partial_sleep_bracket: u32,
    #[serde(default)]
    #[builder(default)]
    pub turns_sleep_clean: u32,
    #[serde(default)]
    #[builder(default)]
    pub turns_sleep_overlap_confirmed: u32,
    #[serde(default)]
    #[builder(default)]
    pub turns_sleep_overlap_unknown: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub unknown_reasons: Vec<ActiveTimingUnknownReason>,
    /// Raw provider-reported active sum across recovered runs (unchanged).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_active_ms: Option<i64>,
}

/// Orthogonal breakdown of active turn completeness and host-sleep overlap
/// across an execution cohort. Provider-reported `complete_active` totals stay
/// unchanged; these counts explain exclusions from `complete_active` and
/// `sleep_clean_active`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
pub struct ActiveTimingSummary {
    /// Complete-active executions excluded from `sleep_clean_active` due to
    /// confirmed or unknown sleep overlap.
    #[serde(default)]
    #[builder(default)]
    pub complete_active_excluded_from_sleep_clean: u32,
    /// Eligible executions excluded from `complete_active` because at least one
    /// run had open/untimed turns or unreadable subagent transcripts.
    #[serde(default)]
    #[builder(default)]
    pub executions_incomplete_turns: u32,
    /// Complete-active executions explicitly proven free of host-sleep overlap.
    #[serde(default)]
    #[builder(default)]
    pub executions_sleep_clean: u32,
    /// Eligible executions with at least one measured turn confirmed to overlap
    /// host sleep (`suspended_min_ms > 0`).
    #[serde(default)]
    #[builder(default)]
    pub executions_sleep_overlap_confirmed: u32,
    /// Eligible executions with recorded active time (and no confirmed sleep
    /// overlap) whose sleep overlap could not be proven clean.
    #[serde(default)]
    #[builder(default)]
    pub executions_sleep_overlap_unknown: u32,
    /// Eligible executions with non-null `agent_active_ms` predating per-run
    /// turn-boundary capture.
    #[serde(default)]
    #[builder(default)]
    pub executions_unproven_completeness: u32,
    /// Eligible executions whose contributing runs include nested or subagent
    /// turns (intentional workload summation; summed active time is not capped
    /// at wall duration).
    #[serde(default)]
    #[builder(default)]
    pub executions_with_nested_turns: u32,
    #[serde(default)]
    #[builder(default)]
    pub turns_absent_bounds: u32,
    #[serde(default)]
    #[builder(default)]
    pub turns_incomplete: u32,
    #[serde(default)]
    #[builder(default)]
    pub turns_measured: u32,
    #[serde(default)]
    #[builder(default)]
    pub turns_nested: u32,
    #[serde(default)]
    #[builder(default)]
    pub turns_partial_sleep_bracket: u32,
    #[serde(default)]
    #[builder(default)]
    pub turns_sleep_clean: u32,
    #[serde(default)]
    #[builder(default)]
    pub turns_sleep_overlap_confirmed: u32,
    #[serde(default)]
    #[builder(default)]
    pub turns_sleep_overlap_unknown: u32,
}

/// Reply to [`crate::FrontendRequest::GetTokenUsageRows`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct TokenUsageRowsReport {
    #[serde(default)]
    #[builder(default)]
    pub observed_experiments: Vec<UsageObservedExperiment>,
    /// Fixed boundary before which no run has token data, echoed so a client
    /// does not hardcode it.
    pub capture_start_epoch_s: i64,
    pub coverage: UsageCoverage,
    pub generated_at_epoch_s: i64,
    /// Direct sum of every run in this reply, taskless included.
    pub overall: CostMeasurement,
    /// Call statistics over the same runs as `overall`.
    #[serde(default)]
    #[builder(default)]
    pub overall_calls: CallStats,
    /// Per-run tool-call class averages over the same runs as `overall`.
    #[serde(default)]
    #[builder(default)]
    pub overall_tool_calls: ToolCallStats,
    /// The engine's cap on runs in the task tree listing of one reply. The cap
    /// never applies to totals: `overall`, `coverage`, every group's figures and
    /// `dimension_values` cover every matching run.
    pub run_cap: u32,
    pub since_epoch_s: i64,
    pub spans_capture_boundary: bool,
    /// More runs matched than `run_cap`, so the task tree (`tasks`, `taskless`
    /// and the tasks under each leaf group) lists only the most recent
    /// `run_cap` of them and its per-task figures cover only those runs. Totals
    /// are unaffected and stay complete. See `runs_matched` and `runs_listed`.
    pub truncated: bool,
    /// Runs that matched the window and filters; every total covers all of them.
    #[serde(default)]
    #[builder(default)]
    pub runs_matched: u32,
    /// Runs the task tree lists: `runs_matched`, or `run_cap` when `truncated`.
    #[serde(default)]
    #[builder(default)]
    pub runs_listed: u32,
    pub until_epoch_s: i64,
    #[serde(default)]
    #[builder(default)]
    pub dimension_values: Vec<UsageDimensionValues>,
    /// Execution-duration statistics for the same request window. Selected by
    /// first execution start, independent of whether a run recorded tokens.
    /// Absent on reports from engines that do not compute duration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration: Option<ExecutionDurationReport>,
    #[serde(default)]
    #[builder(default)]
    pub group_by: Vec<UsageDimension>,
    #[serde(default)]
    #[builder(default)]
    pub groups: Vec<UsageGroup>,
    #[serde(default)]
    #[builder(default)]
    pub pricing_gaps: Vec<String>,
    /// Executions with no task (answer agent, automation triage, and a
    /// review guide whose owning task can no longer be resolved); empty when
    /// grouped.
    #[serde(default)]
    #[builder(default)]
    pub taskless: Vec<ExecutionUsageNode>,
    /// The task tree; empty when grouped.
    #[serde(default)]
    #[builder(default)]
    pub tasks: Vec<TaskUsageNode>,
    /// Direct sum of coordinator runs in this reply when present. Always
    /// included in `overall`; carried so clients can render a top-level
    /// Coordinator row without summing executions themselves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coordinator_measurement: Option<CostMeasurement>,
    /// Peak context, compactions and inbound-message turns over the same
    /// coordinator runs as `coordinator_measurement`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coordinator_context: Option<CoordinatorContextSummary>,
    /// Direct sum of background coordinator runs in this reply when present.
    /// Always included in `overall`; carried so clients can render a
    /// Background Coordinator row without summing executions themselves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bg_coordinator_measurement: Option<CostMeasurement>,
    /// Peak context, compactions and resolved-question counts over the same
    /// background coordinator runs as `bg_coordinator_measurement`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bg_coordinator_context: Option<CoordinatorContextSummary>,
    /// Paged overview, ungrouped: what `tasks` and `taskless` left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listing: Option<UsageListing>,
    /// The reply to a request for one node's rows. Every other list is empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<UsagePage>,
}

// ── Bucketed usage series (`GetTokenUsageSeries`) ─────────────────────────

/// Bucket granularity for [`TokenUsageSeriesRequest`]. When omitted on the
/// request, the engine chooses a width from the requested time span and
/// coarsens through this ladder if the reply would exceed the cell cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageBucketWidth {
    Hour,
    Day,
    Week,
    Month,
}

impl UsageBucketWidth {
    pub const ALL: [UsageBucketWidth; 4] = [Self::Hour, Self::Day, Self::Week, Self::Month];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Hour => "hour",
            Self::Day => "day",
            Self::Week => "week",
            Self::Month => "month",
        }
    }

    /// Nominal width of one bucket in seconds. Hour, day and week are exact
    /// UTC alignments; `month` is the mean 30-day length used for the cell-cap
    /// heuristic and `bucket_secs` on the wire. Actual month bucket starts are
    /// UTC calendar-month midnights (see `bucket_start_epoch_s`).
    pub const fn bucket_secs(self) -> i64 {
        match self {
            Self::Hour => 3_600,
            Self::Day => 86_400,
            Self::Week => 604_800,
            Self::Month => 2_592_000,
        }
    }

    /// The next coarser width on the ladder, or `None` at [`Self::Month`].
    pub const fn coarser(self) -> Option<Self> {
        match self {
            Self::Hour => Some(Self::Day),
            Self::Day => Some(Self::Week),
            Self::Week => Some(Self::Month),
            Self::Month => None,
        }
    }
}

impl fmt::Display for UsageBucketWidth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for UsageBucketWidth {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::ALL.into_iter().find(|width| width.as_str() == s).ok_or_else(|| {
            let known: Vec<_> = Self::ALL.iter().map(|width| width.as_str()).collect();
            format!("unknown bucket width {s:?}; expected one of {}", known.join(", "))
        })
    }
}

/// The payload of [`crate::FrontendRequest::GetTokenUsageSeries`]: the window
/// (half-open `[since_epoch_s, until_epoch_s)`), an optional bucket width
/// (`None` lets the engine choose from the window span and coarsen at the cell
/// cap), an optional single-level `group_by`, filters (AND across dimensions,
/// OR within one), and whether to add the pricing-table USD estimate.
/// Serialised flat beside the request's `type` tag.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct TokenUsageSeriesRequest {
    /// IANA zone for calendar-day buckets; omitted by older clients means UTC.
    #[serde(default)]
    pub time_zone: Option<String>,
    /// Experiment key selected by `experiment_arm`; absent means the whole recorded set.
    #[serde(default)]
    pub experiment: Option<String>,
    pub since_epoch_s: i64,
    pub until_epoch_s: i64,
    #[serde(default)]
    #[builder(default)]
    pub estimate_usd: bool,
    #[serde(default)]
    #[builder(default)]
    pub filters: Vec<UsageFilter>,
    #[serde(default)]
    pub bucket: Option<UsageBucketWidth>,
    #[serde(default)]
    pub group_by: Option<UsageDimension>,
}

/// Engine-computed normalizer ratios for one `(bucket, group)` cell. Every
/// ratio is `None` when its denominator is zero or when its numerator has no
/// measured runs; clients draw a gap, never a zero.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, bon::Builder)]
pub struct UsageRatios {
    /// Measured tokens over runs that record `agent_active_ms`, divided by
    /// those runs' `agent_active_ms / 3_600_000.0`. Both numerator and
    /// denominator exclude measured runs with unknown active time (such as
    /// Grok), which are counted in [`UsageSeriesCoverage::notes`].
    pub tokens_per_active_hour: Option<f64>,
    /// Bucket's measured `total_tokens / executions_completed`.
    pub tokens_per_completed_execution: Option<f64>,
    /// Attributed inclusive chain cost (`tasks_completed_cost.total_tokens`)
    /// divided by `tasks_completed`. May include runs outside the window.
    pub tokens_per_completed_task: Option<f64>,
    /// Bucket's measured `total_tokens / distinct_prs` (approximation: runs in
    /// a bucket may belong to PRs that finished in another bucket).
    pub tokens_per_pr: Option<f64>,
    /// Bucket's measured `total_tokens / runs_measured` over worker runs only:
    /// coordinator hour slices are not units of work, so they are left out of
    /// both the tokens and the run count.
    pub tokens_per_run: Option<f64>,
    /// All-in bucket spend, including coordinator slices, divided by distinct PRs,
    /// using the same distinct-PR
    /// count as `tokens_per_pr`. `None` when the bucket has no PR or no
    /// priced runs; the cell's `estimated_usd_partial` still marks a floor.
    #[serde(default)]
    pub usd_per_pr: Option<f64>,
    /// Worker estimated USD over the measured worker run count.
    #[serde(default)]
    pub usd_per_run: Option<f64>,
    /// Worker estimated USD over completed executions.
    #[serde(default)]
    pub usd_per_completed_execution: Option<f64>,
    /// Estimated USD of measured runs with active time over those active hours.
    #[serde(default)]
    pub usd_per_active_hour: Option<f64>,
    /// Full inclusive completed-task chain USD over completed tasks.
    #[serde(default)]
    pub usd_per_completed_task: Option<f64>,
}

/// One `(bucket, group)` cell in [`UsageBucket::cells`]. Emitted only when the
/// group has at least one fact in the bucket; a client never fabricates zeros.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct UsageCell {
    /// Distinct non-empty `pr_url` values over executions finished in this bucket.
    pub distinct_prs: u32,
    /// Executions with `status = 'completed'` and `finished_at` in this bucket.
    pub executions_completed: u32,
    /// Group key (`"(all)"` when ungrouped, otherwise the dimension value).
    pub group: String,
    /// Direct sum of runs created in this bucket for this group, preserving
    /// per-class NULL semantics (`tokens_partial` when any measured run lacks
    /// a class, never zero).
    pub measurement: CostMeasurement,
    /// Engine-computed normalizer ratios for this cell.
    pub ratios: UsageRatios,
    /// Chain-root tasks with `tasks.completed_at` in this bucket.
    pub tasks_completed: u32,
    /// Inclusive chain cost of those `tasks_completed` tasks, whenever spent
    /// (including runs outside the requested window).
    pub tasks_completed_cost: CostMeasurement,
    /// This group's measured `total_tokens` divided by the bucket's measured
    /// `total_tokens` across all groups (`None` when the cell has no measured
    /// runs or the bucket's measured total is zero).
    pub share_of_bucket_total_tokens: Option<f64>,
}

/// One time bucket in [`TokenUsageSeriesReport::buckets`], ascending by
/// `start_epoch_s`. A bucket with no fact is absent from the report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageBucket {
    pub start_epoch_s: i64,
    pub cells: Vec<UsageCell>,
}

/// A coverage note on [`UsageSeriesCoverage::notes`]: carries the note code
/// (`capture_started`, `dimension_started`, `retention_bounded`,
/// `pricing_gaps`, `bucket_coarsened`, `cell_cap_exceeded`,
/// `active_time_missing`), the optional boundary instant (`epoch_s`) so a
/// chart can shade before it, and a human-readable explanation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageSeriesNote {
    pub code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub epoch_s: Option<i64>,
    pub detail: String,
}

/// Range and data-quality coverage for [`TokenUsageSeriesReport`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
pub struct UsageSeriesCoverage {
    /// Priced share and unpriced models per driver over the in-window runs.
    /// Empty when no USD estimate was requested.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub by_driver: Vec<super::DriverUsageCoverage>,
    /// Caveat counts across the filtered in-window runs (e.g. `subagents_excluded` so
    /// a driver-mix shift reveals when comparability changes).
    #[serde(default)]
    #[builder(default)]
    pub by_caveat: Vec<UsageCaveatCount>,
    #[serde(default)]
    #[builder(default)]
    pub notes: Vec<UsageSeriesNote>,
    /// Measured in-window runs excluded from both numerator and denominator of
    /// `tokens_per_active_hour` because `agent_active_ms` is unknown.
    #[serde(default)]
    #[builder(default)]
    pub runs_excluded_from_active_hour: u32,
    /// Credit-billed in-window runs (for example Kiro) left out of the token
    /// series buckets, shares and ratios rather than being counted as zero.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    #[builder(default)]
    pub runs_excluded_credit_billed: u32,
    /// Credit-billed finished executions left out of `executions_completed`
    /// and `distinct_prs` (and their token ratios).
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    #[builder(default)]
    pub executions_excluded_credit_billed: u32,
    /// Completed chain-root tasks whose chain includes a credit-billed run,
    /// left out of `tasks_completed` and `tokens_per_completed_task`.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    #[builder(default)]
    pub tasks_excluded_credit_billed: u32,
    /// Credit-only totals of the left-out credit-billed runs in the window,
    /// grouped by provider credit unit.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub excluded_credit_totals: Vec<ProviderCreditTotals>,
    /// Later of the earliest fact in the reply and `capture_start_epoch_s`;
    /// `None` when the reply has no facts.
    pub data_from_epoch_s: Option<i64>,
    /// Earliest fact carrying a recorded value for the `group_by` dimension;
    /// `None` when ungrouped or when no fact carries a recorded value.
    pub dimension_from_epoch_s: Option<i64>,
}

/// Reply to [`crate::FrontendRequest::GetTokenUsageSeries`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct TokenUsageSeriesReport {
    /// IANA zone the engine used for day buckets, echoed from the request.
    /// `None` means UTC days: the request named no zone, or an older engine replied.
    #[serde(default)]
    pub time_zone: Option<String>,
    /// Account-wide quota and driver-wide token observations. Deliberately
    /// independent of task/model/experiment filters applied to usage cards.
    #[serde(default)]
    #[builder(default)]
    pub quota_buckets: Vec<super::DriverQuotaUsageBucket>,
    /// Why quota snapshot history is missing when the rest of this reply
    /// succeeded. Absent when history loaded or there was none to load.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_history_error: Option<String>,
    /// Longest snapshot pair the engine still treats as contiguous, matching
    /// twice the driver quota sampler cadence. The Over time captions print this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_gap_seconds: Option<i64>,
    /// How long driver quota snapshots are retained. The Over time captions print this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retention_days: Option<i64>,
    #[serde(default)]
    #[builder(default)]
    pub observed_experiments: Vec<UsageObservedExperiment>,
    /// Nominal width of one bucket in seconds (`3_600` for hour, `86_400` for
    /// day, `604_800` for week, nominal `2_592_000` for month). Days follow
    /// `time_zone` calendar midnights and may be 23 or 25 hours. For
    /// [`UsageBucketWidth::Month`], buckets are UTC calendar months (28–31
    /// days), so `bucket_secs` is nominal only: each month bucket ends where
    /// the next UTC calendar month starts, not at `start_epoch_s + bucket_secs`.
    pub bucket_secs: i64,
    /// Effective bucket width (requested or engine-chosen, possibly coarsened
    /// to stay under the cell cap). Hour and week buckets have fixed
    /// length `bucket_secs`; day buckets end at the next local midnight; `month` buckets are UTC calendar months, each
    /// ending where the next UTC calendar month starts.
    pub bucket_width: UsageBucketWidth,
    pub capture_start_epoch_s: i64,
    pub coverage: UsageSeriesCoverage,
    pub generated_at_epoch_s: i64,
    pub since_epoch_s: i64,
    pub spans_capture_boundary: bool,
    pub until_epoch_s: i64,
    #[serde(default)]
    #[builder(default)]
    pub buckets: Vec<UsageBucket>,
    /// Display labels for each key in `groups` (for product/project names and
    /// `"not recorded"`), keyed by the machine group value.
    #[serde(default)]
    #[builder(default)]
    pub group_labels: std::collections::BTreeMap<String, String>,
    /// Group keys in render order (`["(all)"]` when ungrouped).
    #[serde(default)]
    #[builder(default)]
    pub groups: Vec<String>,
    #[serde(default)]
    #[builder(default)]
    pub pricing_gaps: Vec<String>,
    #[serde(default)]
    pub group_by: Option<UsageDimension>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FrontendRequest;

    #[test]
    fn the_series_request_is_flat_beside_its_tag_and_defaults_bucket_and_grouping_to_none() {
        let request: FrontendRequest = serde_json::from_value(serde_json::json!({
            "type": "get_token_usage_series",
            "since_epoch_s": 10,
            "until_epoch_s": 20,
        }))
        .unwrap();
        let FrontendRequest::GetTokenUsageSeries(request) = request else {
            panic!("expected GetTokenUsageSeries");
        };
        assert_eq!(
            request,
            TokenUsageSeriesRequest::builder()
                .since_epoch_s(10)
                .until_epoch_s(20)
                .build()
        );
        assert!(request.bucket.is_none() && request.group_by.is_none());
        assert!(request.filters.is_empty() && !request.estimate_usd);
    }

    #[test]
    fn the_series_request_round_trips_with_bucket_grouping_and_filters() {
        let request = FrontendRequest::GetTokenUsageSeries(
            TokenUsageSeriesRequest::builder()
                .since_epoch_s(100)
                .until_epoch_s(200)
                .time_zone("America/Chicago")
                .bucket(UsageBucketWidth::Day)
                .group_by(UsageDimension::Driver)
                .filters(vec![UsageFilter {
                    dimension: UsageDimension::Driver,
                    values: vec!["claude".into(), "grok".into()],
                }])
                .estimate_usd(true)
                .build(),
        );
        let json = serde_json::to_value(&request).unwrap();
        assert_eq!(json["type"], "get_token_usage_series");
        assert_eq!(json["bucket"], "day");
        assert_eq!(json["group_by"], "driver");
        let decoded: FrontendRequest = serde_json::from_value(json).unwrap();
        let FrontendRequest::GetTokenUsageSeries(decoded) = decoded else {
            panic!("expected GetTokenUsageSeries");
        };
        assert_eq!(decoded.time_zone.as_deref(), Some("America/Chicago"));
        assert_eq!(decoded.bucket, Some(UsageBucketWidth::Day));
        assert_eq!(decoded.group_by, Some(UsageDimension::Driver));
        assert!(decoded.estimate_usd);
    }

    #[test]
    fn bucket_width_parses_and_coarsens_through_the_ladder() {
        for width in UsageBucketWidth::ALL {
            assert_eq!(width.as_str().parse::<UsageBucketWidth>(), Ok(width));
        }
        assert_eq!(UsageBucketWidth::Hour.coarser(), Some(UsageBucketWidth::Day));
        assert_eq!(UsageBucketWidth::Day.coarser(), Some(UsageBucketWidth::Week));
        assert_eq!(UsageBucketWidth::Week.coarser(), Some(UsageBucketWidth::Month));
        assert_eq!(UsageBucketWidth::Month.coarser(), None);
        let error = "decade".parse::<UsageBucketWidth>().unwrap_err();
        assert!(error.contains("hour") && error.contains("decade"), "{error}");
    }

    #[test]
    fn the_request_is_flat_beside_its_tag_and_defaults_to_rolling_revisions_up() {
        let request: FrontendRequest = serde_json::from_value(serde_json::json!({
            "type": "get_token_usage_rows",
            "since_epoch_s": 10,
            "until_epoch_s": 20,
        }))
        .unwrap();
        let FrontendRequest::GetTokenUsageRows(request) = request else {
            panic!("expected GetTokenUsageRows");
        };
        assert_eq!(
            request,
            TokenUsageRowsRequest::builder()
                .since_epoch_s(10)
                .until_epoch_s(20)
                .build()
        );
        assert!(
            request.roll_up_revisions,
            "a revision chain rolls up unless asked not to"
        );
        assert!(request.filters.is_empty() && request.group_by.is_empty() && !request.estimate_usd);
    }

    #[test]
    fn the_request_round_trips_with_filters_and_grouping() {
        let request = FrontendRequest::GetTokenUsageRows(
            TokenUsageRowsRequest::builder()
                .since_epoch_s(1)
                .until_epoch_s(2)
                .filters(vec![UsageFilter {
                    dimension: UsageDimension::Driver,
                    values: vec!["claude".into(), "codex".into()],
                }])
                .group_by(vec![UsageDimension::Driver, UsageDimension::TaskKind])
                .roll_up_revisions(false)
                .estimate_usd(true)
                .build(),
        );
        let json = serde_json::to_value(&request).unwrap();
        assert_eq!(json["type"], "get_token_usage_rows");
        assert_eq!(json["group_by"], serde_json::json!(["driver", "task_kind"]));
        assert_eq!(json["filters"][0]["dimension"], "driver");
        let decoded: FrontendRequest = serde_json::from_value(json).unwrap();
        let FrontendRequest::GetTokenUsageRows(decoded) = decoded else {
            panic!("expected GetTokenUsageRows");
        };
        assert!(!decoded.roll_up_revisions && decoded.estimate_usd);
        assert_eq!(decoded.group_by.len(), 2);
    }

    #[test]
    fn experiment_requests_round_trip_both_new_dimensions() {
        for request_type in ["get_token_usage_rows", "get_token_usage_series"] {
            let group_by = if request_type.ends_with("rows") {
                serde_json::json!(["experiment_arm", "pipeline_stage"])
            } else {
                serde_json::json!("experiment_arm")
            };
            let json = serde_json::json!({
                "type": request_type, "since_epoch_s": 1, "until_epoch_s": 2,
                "experiment": "retired_experiment", "group_by": group_by,
                "filters": [{"dimension": "pipeline_stage", "values": ["review_supervisor"]}]
            });
            let request: FrontendRequest = serde_json::from_value(json.clone()).unwrap();
            let encoded = serde_json::to_value(request).unwrap();
            assert_eq!(encoded["experiment"], json["experiment"]);
            assert_eq!(encoded["group_by"], group_by);
            assert_eq!(encoded["filters"], json["filters"]);
        }
    }

    #[test]
    fn harness_and_model_vendor_dimensions_round_trip_on_the_wire() {
        let request = FrontendRequest::GetTokenUsageRows(
            TokenUsageRowsRequest::builder()
                .since_epoch_s(1)
                .until_epoch_s(2)
                .group_by(vec![UsageDimension::Harness, UsageDimension::ModelVendor])
                .filters(vec![UsageFilter {
                    dimension: UsageDimension::ModelVendor,
                    values: vec!["anthropic".into()],
                }])
                .build(),
        );
        let json = serde_json::to_value(&request).unwrap();
        assert_eq!(json["group_by"], serde_json::json!(["harness", "model_vendor"]));
        assert_eq!(json["filters"][0]["dimension"], "model_vendor");
        let decoded: FrontendRequest = serde_json::from_value(json).unwrap();
        let FrontendRequest::GetTokenUsageRows(decoded) = decoded else {
            panic!("expected GetTokenUsageRows");
        };
        assert_eq!(
            decoded.group_by,
            vec![UsageDimension::Harness, UsageDimension::ModelVendor]
        );
        assert_eq!(decoded.filters[0].dimension, UsageDimension::ModelVendor);
    }

    #[test]
    fn a_dimension_parses_from_its_wire_name_and_unknown_names_are_listed() {
        for dimension in UsageDimension::ALL {
            assert_eq!(dimension.as_str().parse::<UsageDimension>(), Ok(dimension));
        }
        let error = "flavour".parse::<UsageDimension>().unwrap_err();
        assert!(error.contains("task_kind") && error.contains("flavour"), "{error}");
    }
}

// ── Spend by pipeline stage and driver (`GetTokenUsageStageBreakdown`) ──────
//
// The wire shapes behind the Token Usage window's "By stage" tab. The figures
// are the rows builder's, folded by the same accumulator that backs
// `boss cost rows`; only the grouping differs. The report is built without the
// rows run cap, so a long window is aggregated in full.

/// Request for [`crate::FrontendRequest::GetTokenUsageStageBreakdown`]: a
/// half-open window of run creation times and whether to add the pricing-table
/// USD estimate. Serialised flat beside the request's `type` tag.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsageStageBreakdownRequest {
    pub since_epoch_s: i64,
    pub until_epoch_s: i64,
    #[serde(default)]
    pub estimate_usd: bool,
}

/// One driver's share of a pipeline stage.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageStageDriverRow {
    /// The driver slug (`claude`, `codex`, ...), or `(none)` when a run
    /// recorded no driver.
    pub driver: String,
    pub label: String,
    pub measurement: CostMeasurement,
    /// This driver's fraction of the stage's measured tokens; `None` when the
    /// driver has no measured run or the stage has no measured tokens.
    #[serde(default)]
    pub share_of_stage_tokens: Option<f64>,
}

/// One pipeline stage: its direct total and the same total split by driver.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageStageRow {
    /// A value of the `pipeline_stage` usage dimension.
    pub stage: String,
    pub measurement: CostMeasurement,
    /// Highest spend first. Sums to `measurement` over the same runs.
    pub drivers: Vec<UsageStageDriverRow>,
    /// This stage's fraction of the window's measured tokens; `None` when the
    /// stage has no measured run or the window has no measured tokens.
    #[serde(default)]
    pub share_of_total_tokens: Option<f64>,
}

/// A readable group of pipeline stages, folded over the runs of its stages.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageStageBucketRow {
    /// `implementation`, `revisions`, `review`, `coordinator`,
    /// `post-merge-follow-ups`, `utility-calls` or `other`.
    pub bucket: String,
    /// The stages in this bucket, in the same order as the report's `stages`.
    pub stages: Vec<String>,
    /// Folded from the runs, not summed from stage rows, so unknown-class,
    /// floor and unpriced metadata survive.
    pub measurement: CostMeasurement,
    /// Same rule as [`UsageStageRow::share_of_total_tokens`].
    #[serde(default)]
    pub share_of_total_tokens: Option<f64>,
}

/// Reply to [`crate::FrontendRequest::GetTokenUsageStageBreakdown`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct TokenUsageStageBreakdownReport {
    /// Fixed boundary before which no run has token data.
    pub capture_start_epoch_s: i64,
    /// Coverage over the same runs as `overall`: unmeasured runs and
    /// credit-billed runs (for example Kiro) are counted here and left out of
    /// every token figure.
    pub coverage: UsageCoverage,
    pub generated_at_epoch_s: i64,
    /// Direct sum of every stage; the denominator for a stage's share.
    pub overall: CostMeasurement,
    pub since_epoch_s: i64,
    pub spans_capture_boundary: bool,
    /// The engine dropped runs to build this report. This builder applies no
    /// run cap, so it is always `false` today; a client must still treat
    /// `true` as partial.
    #[serde(default)]
    #[builder(default)]
    pub truncated: bool,
    pub until_epoch_s: i64,
    /// Models a requested USD estimate could not price.
    #[serde(default)]
    #[builder(default)]
    pub pricing_gaps: Vec<String>,
    /// Highest spend first; only stages with runs in the window appear.
    #[serde(default)]
    #[builder(default)]
    pub stages: Vec<UsageStageRow>,
    /// The stages grouped, in lifecycle order; empty buckets are omitted.
    #[serde(default)]
    #[builder(default)]
    pub buckets: Vec<UsageStageBucketRow>,
    /// The same runs sorted into waste categories. `None` only from an engine
    /// that predates the breakdown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waste: Option<crate::UsageWasteBreakdown>,
}
