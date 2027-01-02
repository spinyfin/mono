//! The flat rows the work database projects for one usage window.
//!
//! Plain data with no behaviour: the database layer fills these from joined
//! `work_runs`, `work_executions` and `tasks` rows, and the builders in
//! [`crate::rows`] fold them into the wire tree. Every optional field is
//! `None` exactly when the column is NULL; nothing here coalesces a NULL to a
//! default, because a NULL token count means "unknown", never zero.

use boss_protocol::{DriverSource, RunProviderCredits};

/// Effective driver of an execution and how it was obtained.
///
/// Carrying the slug and source as one enum makes an inconsistent pair (such as
/// a driver slug paired with [`DriverSource::Unknown`]) unrepresentable.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum RecordedDriver {
    /// `work_executions.driver` recorded at spawn.
    LaunchTuple(String),
    /// Resolved from current routing when `work_executions.driver` was NULL.
    Resolved(String),
    /// Neither a launch tuple nor current routing yielded a driver.
    #[default]
    Unknown,
}

impl RecordedDriver {
    /// Non-empty driver slug, if known.
    pub fn slug(&self) -> Option<&str> {
        match self {
            Self::LaunchTuple(slug) | Self::Resolved(slug) if !slug.is_empty() => Some(slug.as_str()),
            _ => None,
        }
    }

    /// Wire source corresponding to this recorded driver.
    pub fn source(&self) -> DriverSource {
        match self {
            Self::LaunchTuple(slug) if !slug.is_empty() => DriverSource::LaunchTuple,
            Self::Resolved(slug) if !slug.is_empty() => DriverSource::Resolved,
            _ => DriverSource::Unknown,
        }
    }
}

/// An implementation peer's active interval, independent of the token window.
#[derive(Debug, Clone, PartialEq)]
pub struct UsageExecutionInterval {
    pub execution_id: String,
    pub started_at_epoch_s: i64,
    pub finished_at_epoch_s: Option<i64>,
}

/// One `work_runs` row with its owning execution. Task context is looked up
/// by [`Self::task_key`] in [`UsageWindowRecords::tasks`]; an execution with
/// no task (answer agent, automation triage) simply has no entry there.
#[derive(Debug, Clone, PartialEq, bon::Builder)]
#[builder(on(String, into))]
pub struct UsageRunRecord {
    #[builder(default)]
    pub cost_attribution: boss_protocol::CostAttribution,
    /// All started implementation peers on this work item, including pre-window runs.
    #[builder(default)]
    pub execution_peers: Vec<UsageExecutionInterval>,
    /// Resolved launch family for taskless review guides.
    pub experiment_family_id: Option<String>,
    /// Canonical arm set from the launch record; NULL means not recorded.
    pub experiment_arms: Option<String>,
    pub review_member_role: Option<String>,
    pub run_id: String,
    pub run_status: String,
    /// `work_runs.created_at` as epoch seconds: the column the window is half-open on.
    pub run_created_at_epoch_s: i64,
    pub run_host_id: String,
    pub execution_id: String,
    pub work_item_id: String,
    pub execution_kind: String,
    pub execution_status: String,
    pub execution_created_at_epoch_s: i64,
    pub run_started_at_epoch_s: Option<i64>,
    pub run_finished_at_epoch_s: Option<i64>,
    pub rounds: Option<i64>,
    pub agent_active_ms: Option<i64>,
    /// `work_runs.model`: what the transcript observed, `<synthetic>` included.
    pub run_model: Option<String>,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub cache_creation_tokens: Option<i64>,
    pub cache_creation_5m_tokens: Option<i64>,
    pub cache_creation_1h_tokens: Option<i64>,
    pub cache_read_tokens: Option<i64>,
    /// `work_runs.usage_unavailable`: why the run has no, or incomplete,
    /// provider usage. `None` means usage was observed.
    pub usage_unavailable: Option<String>,
    /// `work_runs.first_call_context_tokens`: the prompt size of the run's first
    /// model call. `None` where the driver's transcript does not expose it.
    pub first_call_context_tokens: Option<i64>,
    /// `work_runs.first_call_cache_write_tokens`: tokens the first call wrote
    /// to the prompt cache. `None` where the driver does not report writes.
    pub first_call_cache_write_tokens: Option<i64>,
    /// `work_runs.peak_context_tokens`: the largest prompt any call sent.
    pub peak_context_tokens: Option<i64>,
    /// `work_runs.compactions`: context compactions the transcript records.
    /// `None` is "not exposed", never a recorded zero.
    pub compactions: Option<i64>,
    /// Turns started by an inbound message rather than by the user. Recorded
    /// for coordinator slices only; `None` for worker runs, which are not
    /// started or driven by inbound messages in the same sense.
    pub inbound_turns: Option<i64>,
    /// `work_runs.tool_calls_json`: serialized `boss_protocol::RunToolCalls`
    /// JSON captured from Claude transcripts and Codex rollouts. `None` where
    /// unavailable (Grok, Antigravity, pre-migration runs, coordinator slices).
    pub tool_calls_json: Option<String>,
    /// Provider credits recorded for this run in a non-token unit (for example
    /// Kiro credits). `None` when no credits were recorded.
    pub provider_credits: Option<RunProviderCredits>,
    /// Projected turn-boundary completeness and host-sleep overlap evidence.
    /// `None` for runs predating turn-timing capture or drivers without turn timing.
    pub active_timing: Option<boss_protocol::RunActiveTiming>,
    pub execution_started_at_epoch_s: Option<i64>,
    pub execution_finished_at_epoch_s: Option<i64>,
    pub execution_pr_url: Option<String>,
    pub execution_host_id: Option<String>,
    /// Effective driver and how it was obtained.
    #[builder(default)]
    pub driver: RecordedDriver,
    /// `work_executions.model`: the model alias the execution launched with.
    pub execution_model: Option<String>,
    /// `work_executions.effort_level`: the effort the execution launched with.
    pub execution_effort: Option<String>,
    /// `work_executions.reasoning`: the reasoning mode the execution launched
    /// with; `None` for executions that predate launch-time capture.
    pub execution_reasoning: Option<String>,
    /// `work_executions.effort_value`: resolved driver-level reasoning effort
    /// at launch; `"none"` when the driver has no knob, NULL when unknown.
    pub execution_effort_value: Option<String>,
    /// Provenance of [`Self::execution_effort_value`].
    pub execution_effort_source: Option<String>,
    /// `work_executions.run_done_outcome`: typed worker done-declaration
    /// outcome (`delivered`, `no_changes_needed`, `blocked`), when declared.
    pub execution_run_done_outcome: Option<String>,
    /// Recorded engine error/reason text for this execution (`work_executions.last_error`,
    /// falling back to `work_runs.error_text`). Drives `UsageDimension::EndReason`.
    pub execution_error_text: Option<String>,
    /// Stable `task_status_audit.reason_code` recorded when the execution
    /// transitioned to `abandoned`, when available.
    pub execution_abandon_reason: Option<String>,
    /// Whether `work_executions.launch_failed` was recorded for this execution.
    #[builder(default)]
    pub execution_launch_failed: bool,
    /// The task this run's spend belongs to when the execution binds to
    /// something else: a review guide execution's `work_item_id` is a source
    /// comparison, and this is `work_executions.owner_task_id` — the task
    /// that owns the PR the guide explains, written when the execution is
    /// created (the same value as `WorkExecution::owning_task_id` on list
    /// paths). `None` for every execution that binds to its task directly,
    /// for one that has no task, and for a guide whose owner was never
    /// recorded: the comparison was already pruned before the owner column
    /// was backfilled, or the root task row no longer exists.
    pub owning_task_id: Option<String>,
}

impl UsageRunRecord {
    /// The id to look this run's task up by: the owning task when the
    /// execution does not bind to one itself, else the execution's work item.
    pub fn task_key(&self) -> &str {
        self.owning_task_id.as_deref().unwrap_or(&self.work_item_id)
    }
}

/// One task a run belongs to, or the chain root of such a task.
///
/// [`UsageWindowRecords::tasks`] carries every task the window's runs
/// reference plus each one's chain root, so a root with no run of its own in
/// the window is still available to nest its revisions under.
#[derive(Debug, Clone, PartialEq, bon::Builder)]
#[builder(on(String, into))]
pub struct UsageTaskRecord {
    pub created_via: Option<String>,
    /// Whether the task was soft-deleted (`tasks.deleted_at` is set). The row
    /// keeps the status it had when deleted.
    #[builder(default)]
    pub deleted: bool,
    pub task_id: String,
    pub name: String,
    pub kind: String,
    pub status: String,
    pub product_id: String,
    /// The chain root the database resolved for this task: the task itself
    /// unless it is a revision, otherwise the non-revision task that owns the
    /// PR. Resolved with the same walk the rest of the engine uses, so legacy
    /// nesting and broken parents behave identically here.
    pub chain_root_id: String,
    /// Every run this task's executions have ever had, whatever the window.
    /// The builder subtracts the window's share to report how many runs a
    /// figure leaves out.
    pub run_count_all_time: u32,
    pub short_id: Option<i64>,
    pub product_name: Option<String>,
    pub project_id: Option<String>,
    pub project_name: Option<String>,
    pub pr_url: Option<String>,
    pub completed_at_epoch_s: Option<i64>,
    /// `tasks.reasoning`: the task's current setting, not what a run used.
    pub reasoning: Option<String>,
    /// `tasks.effort_level`: the task's current setting, not what a run used.
    pub effort_level: Option<String>,
}

/// One `work_executions` row selected for duration, including executions with
/// no `work_runs` row and executions still running at `as_of`.
///
/// Distinct from [`UsageExecutionRecord`]: that type is finished-only for the
/// series builder and requires `finished_at`. Duration needs never-started and
/// unfinished rows, so both timestamps are optional.
#[derive(Debug, Clone, PartialEq, bon::Builder)]
#[builder(on(String, into))]
pub struct UsageDurationExecutionRecord {
    #[builder(default)]
    pub cost_attribution: boss_protocol::CostAttribution,
    /// Query-time ledger projection; absent when execution boundaries are unavailable.
    pub timing: Option<boss_protocol::ExecutionDurationTiming>,
    /// Canonical arm set from the launch record; NULL means not recorded.
    pub experiment_arms: Option<String>,
    pub review_member_role: Option<String>,
    pub execution_id: String,
    pub work_item_id: String,
    pub execution_kind: String,
    pub execution_status: String,
    pub execution_created_at_epoch_s: i64,
    pub execution_finished_at_epoch_s: Option<i64>,
    pub execution_started_at_epoch_s: Option<i64>,
    pub execution_pr_url: Option<String>,
    pub execution_host_id: Option<String>,
    /// Effective driver and how it was obtained.
    #[builder(default)]
    pub driver: RecordedDriver,
    pub execution_model: Option<String>,
    pub execution_effort: Option<String>,
    pub execution_reasoning: Option<String>,
    pub execution_effort_value: Option<String>,
    pub execution_effort_source: Option<String>,
    pub execution_run_done_outcome: Option<String>,
    pub execution_error_text: Option<String>,
    pub execution_abandon_reason: Option<String>,
    #[builder(default)]
    pub execution_launch_failed: bool,
    pub owning_task_id: Option<String>,
    /// Canonical experiment family root (the chain root, or the source PR's
    /// root for a review guide). Filled by the work-db projection; `None` in
    /// synthetic records that do not model family membership.
    pub experiment_family_root: Option<String>,
}

impl UsageDurationExecutionRecord {
    /// As [`UsageRunRecord::task_key`].
    pub fn task_key(&self) -> &str {
        self.owning_task_id.as_deref().unwrap_or(&self.work_item_id)
    }
}

/// One recovered `work_runs` row of a duration-selected execution.
///
/// Carries only what complete-active needs. Selection is by execution, not by
/// the token window, so a run created outside `[since, until)` still counts.
#[derive(Debug, Clone, PartialEq, bon::Builder)]
#[builder(on(String, into))]
pub struct UsageDurationRunRecord {
    pub execution_id: String,
    pub run_id: String,
    pub agent_active_ms: Option<i64>,
    /// Whether `agent_active_ms` is proven to cover every turn of this run
    /// (no open, truncated, or untimed turns). `None` when the storage layer
    /// does not record per-run turn completeness; non-null totals without
    /// `Some(true)` are treated as lower bounds (`Partial`).
    pub active_time_complete: Option<bool>,
    /// Projected turn-boundary completeness and host-sleep overlap evidence.
    /// `None` when the run predates turn-timing capture.
    pub active_timing: Option<boss_protocol::RunActiveTiming>,
    /// Launch-time experiment predicate matches from `work_runs.experiment_matches`.
    /// `None` when the column is absent or unreadable; `Some(vec![])` when the
    /// launch evaluated predicates and this run matched none of them.
    pub experiment_matches: Option<Vec<String>>,
}

/// Everything the rows builder needs for one window.
#[derive(Debug, Clone, Default, PartialEq, bon::Builder)]
#[builder(on(String, into))]
pub struct UsageWindowRecords {
    pub host_timing_since_epoch_s: Option<i64>,
    #[builder(default)]
    pub runs: Vec<UsageRunRecord>,
    #[builder(default)]
    pub tasks: Vec<UsageTaskRecord>,
    /// Executions whose first start (or, if never started, `created_at`) falls
    /// in the request window. Includes rows with no token-bearing run.
    #[builder(default)]
    pub duration_executions: Vec<UsageDurationExecutionRecord>,
    /// Every recovered run of [`Self::duration_executions`], once each.
    #[builder(default)]
    pub duration_runs: Vec<UsageDurationRunRecord>,
    /// Every execution with a run on any revision chain the window touches,
    /// whenever it ran. Only the stage breakdown reads these, to tell a PR's
    /// first revision of a kind from a repeat.
    #[builder(default)]
    pub chain_executions: Vec<ChainExecutionRecord>,
}

/// One execution on a PR's revision chain.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct ChainExecutionRecord {
    pub execution_id: String,
    pub chain_root_id: String,
    pub task_id: String,
    /// The execution's card is a revision, not the card that owns the PR.
    pub is_revision: bool,
    pub execution_kind: String,
    pub created_via: Option<String>,
    pub created_at_epoch_s: i64,
}

/// One `work_executions` row that finished in the requested window.
///
/// Carried separately from [`UsageRunRecord`] because an execution can finish
/// inside `[since, until)` while its run was created before `since` (or with
/// no `work_runs` row at all). Drives `executions_completed` and
/// `distinct_prs` in [`crate::series`].
#[derive(Debug, Clone, PartialEq, bon::Builder)]
#[builder(on(String, into))]
pub struct UsageExecutionRecord {
    #[builder(default)]
    pub cost_attribution: boss_protocol::CostAttribution,
    /// Canonical arm set from the launch record; NULL means not recorded.
    pub experiment_arms: Option<String>,
    pub review_member_role: Option<String>,
    pub execution_id: String,
    pub work_item_id: String,
    pub execution_kind: String,
    pub execution_status: String,
    pub execution_created_at_epoch_s: i64,
    pub execution_finished_at_epoch_s: i64,
    pub execution_started_at_epoch_s: Option<i64>,
    pub execution_pr_url: Option<String>,
    pub execution_host_id: Option<String>,
    /// Effective driver and how it was obtained.
    #[builder(default)]
    pub driver: RecordedDriver,
    /// `work_executions.model`: the model alias the execution launched with.
    pub execution_model: Option<String>,
    /// `work_executions.effort_level`: the effort the execution launched with.
    pub execution_effort: Option<String>,
    /// As [`UsageRunRecord::execution_reasoning`].
    pub execution_reasoning: Option<String>,
    /// As [`UsageRunRecord::execution_effort_value`].
    pub execution_effort_value: Option<String>,
    /// As [`UsageRunRecord::execution_effort_source`].
    pub execution_effort_source: Option<String>,
    /// As [`UsageRunRecord::execution_run_done_outcome`].
    pub execution_run_done_outcome: Option<String>,
    /// As [`UsageRunRecord::execution_error_text`].
    pub execution_error_text: Option<String>,
    /// As [`UsageRunRecord::execution_abandon_reason`].
    pub execution_abandon_reason: Option<String>,
    /// As [`UsageRunRecord::execution_launch_failed`].
    #[builder(default)]
    pub execution_launch_failed: bool,
    /// As [`UsageRunRecord::owning_task_id`].
    pub owning_task_id: Option<String>,
}

impl UsageExecutionRecord {
    /// As [`UsageRunRecord::task_key`].
    pub fn task_key(&self) -> &str {
        self.owning_task_id.as_deref().unwrap_or(&self.work_item_id)
    }
}

/// Error returned when converting a [`UsageDurationExecutionRecord`] without a
/// `finished_at` timestamp into a finished-only [`UsageExecutionRecord`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MissingFinishedAtError;

impl TryFrom<UsageDurationExecutionRecord> for UsageExecutionRecord {
    type Error = MissingFinishedAtError;

    fn try_from(record: UsageDurationExecutionRecord) -> Result<Self, Self::Error> {
        let execution_finished_at_epoch_s = record.execution_finished_at_epoch_s.ok_or(MissingFinishedAtError)?;
        Ok(Self {
            cost_attribution: record.cost_attribution,
            experiment_arms: record.experiment_arms,
            review_member_role: record.review_member_role,
            execution_id: record.execution_id,
            work_item_id: record.work_item_id,
            execution_kind: record.execution_kind,
            execution_status: record.execution_status,
            execution_created_at_epoch_s: record.execution_created_at_epoch_s,
            execution_finished_at_epoch_s,
            execution_started_at_epoch_s: record.execution_started_at_epoch_s,
            execution_pr_url: record.execution_pr_url,
            execution_host_id: record.execution_host_id,
            driver: record.driver,
            execution_model: record.execution_model,
            execution_effort: record.execution_effort,
            execution_reasoning: record.execution_reasoning,
            execution_effort_value: record.execution_effort_value,
            execution_effort_source: record.execution_effort_source,
            execution_run_done_outcome: record.execution_run_done_outcome,
            execution_error_text: record.execution_error_text,
            execution_abandon_reason: record.execution_abandon_reason,
            execution_launch_failed: record.execution_launch_failed,
            owning_task_id: record.owning_task_id,
        })
    }
}

/// Everything the series builder needs for one window.
///
/// * `runs` holds every `work_runs` row created in `[since, until)` **plus**
///   out-of-window runs of executions that finished in `[since, until)`
///   (so grouping by model/coverage/host sees the observed latest run) **plus**
///   every all-time `work_runs` row belonging to the revision chain of any
///   root task completed in `[since, until)` (so `tasks_completed_cost`
///   includes out-of-window runs, including runs created at or after `until`
///   such as a post-merge review of an already-done root). The builder filters to `[since, until)` for
///   bucket `measurement` and uses all chain runs for `tasks_completed_cost`.
/// * `finished_executions` holds every `work_executions` row with
///   `finished_at` in `[since, until)`.
/// * `tasks` holds every task referenced by `runs` or `finished_executions`,
///   every chain-root task completed in `[since, until)`, and every revision
///   in those completed tasks' chains, each carrying its resolved
///   `chain_root_id`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsageSeriesRecords {
    pub runs: Vec<UsageRunRecord>,
    pub finished_executions: Vec<UsageExecutionRecord>,
    pub tasks: Vec<UsageTaskRecord>,
}
