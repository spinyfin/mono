//! Typed requests generated alongside the unchanged frontend wire enums.
//!
//! Each declaration owns its request fields, reply, admission and access rule,
//! and background read permission. Unconverted variants still live in `wire`.

use crate::*;

/// A request and the successful reply shapes accepted by the typed client.
pub trait RpcRequest: Into<FrontendRequest> {
    type Reply: TryFrom<FrontendEvent, Error = Box<FrontendEvent>> + Into<FrontendEvent>;
}

/// Background access for converted requests; legacy requests remain separately classified.
pub fn background_read(request: &FrontendRequest) -> Option<bool> {
    declared_background_read(request)
}

boss_protocol_macros::define_rpcs! {
{
// Structural taxonomy changes have no direct worker route. This also covers
// priority confirmation and product defaults: a worker cannot approve its own
// escalation or change policy for sibling work.
#[rpc(reply = DependencyAdded, contract = ordered_replayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny), background = false)]
/// Declare a `blocks` edge from `dependent` to `prerequisite`.
/// Idempotent: re-adding an existing edge is a no-op. Cycles are
/// rejected at the engine before insert.
AddDependency {
    #[serde(flatten)]
    input: AddDependencyInput,
},

// Capture status and watch are job-scoped reads.
#[rpc(reply = CaptureJob, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Deny), background = false)]
/// Worker → engine: read the durable state of a capture job this
/// execution owns. Host identity is omitted from the reply.
CaptureStatus { run_id: String, request_id: String },

// Comment reads include the thread a revision/answer worker must read.
#[rpc(reply = CommentsBannerState, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
/// Read-only summary of the `[Revise]` banner's state for an
/// artifact: `{ revisable, unresolved_count, in_revision_count,
/// doc_kind }`. A small companion read to `CommentsList` that lets a
/// client render the banner without loading every comment. Design:
/// `tools/boss/docs/designs/comment-triggered-document-revisions.md`
/// §"2d. Banner state on the comment read path".
CommentsBannerState { artifact_kind: String, artifact_id: String },

// Comment reads include the thread a revision/answer worker must read.
#[rpc(reply = CommentsGetResult, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
/// Read-only: fetch one comment by id together with its thread entries
/// and full answer-agent-run history. Backs `boss comment show` so the
/// coordinator never needs raw `sqlite3` against `state.db` for a stuck
/// thread. Replies with [`FrontendEvent::CommentsGetResult`], or
/// [`FrontendEvent::WorkError`] when the id is unknown.
CommentsGet { comment_id: String },

// Comment reads include the thread a revision/answer worker must read.
#[rpc(reply = CommentsList, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
/// List comments for an artifact. Excludes `resolved` / `dismissed`
/// (and `orphaned` unless `include_resolved`) by default.
CommentsList {
    artifact_kind: String,
    artifact_id: String,
    #[serde(default)]
    include_resolved: bool,
},

#[rpc(reply = IdeaCreated, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Create a new idea (markdown draft) for a product. Replies with
/// [`FrontendEvent::IdeaCreated`] on success.
CreateIdea {
    #[serde(flatten)]
    input: CreateIdeaInput,
},

#[rpc(reply = WorkItemCreated, contract = ordered_unreplayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny), background = false)]
CreateProduct {
    #[serde(flatten)]
    input: CreateProductInput,
},

#[rpc(reply = WorkItemCreated, contract = ordered_unreplayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny), background = false)]
CreateProject {
    #[serde(flatten)]
    input: CreateProjectInput,
},

// Runtime reads stay isolated (design §"Non-goals").
#[rpc(reply = LiveStatusDebugReportEvent, contract = bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny), background = true)]
/// One-shot diagnostic snapshot of the live-status pipeline.
/// Returns the engine build SHA, ANTHROPIC_API_KEY presence, and
/// per-slot detail covering trigger / outcome / transcript path —
/// see [`crate::LiveStatusDebugReport`]. Wired through to
/// `bossctl live-status debug`. Read-only; no side effects.
DebugLiveStatusPipeline,

#[rpc(reply = IdeaDeleted, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Permanently delete an idea. Replies with [`FrontendEvent::IdeaDeleted`].
DeleteIdea { id: String },

// A job-scoped read of a capture result, open to workers like capture status.
#[rpc(reply = CaptureResultChunk, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Deny), background = false)]
/// Worker → engine: read one bounded result artifact chunk. Decoded size
/// is at most [`crate::MAX_CAPTURE_CHUNK_BYTES`]. Retryable.
DownloadCaptureResultChunk {
    run_id: String,
    request_id: String,
    artifact: String,
    #[serde(default)]
    offset: u64,
    max_bytes: u64,
},

// Editorial evaluation is an operator diagnostic that drives coordinator
// workflows, rather than exposing work-model reads.
#[rpc(reply = EditorialRulesEvaluated, contract = bulk_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Evaluate a product's editorial rules against a candidate PR body
/// (and optional title) without touching GitHub. Returns
/// [`FrontendEvent::EditorialRulesEvaluated`] with the decision,
/// per-finding descriptions, and the rewritten body when applicable.
/// Mirrors `boss editorial test --body-file` but over the IPC socket
/// so the macOS app can present the result inline.
EvaluateEditorialRules {
    product_id: String,
    body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    title: Option<String>,
},

// Runtime reads stay isolated (design §"Non-goals"). Transcripts are especially
// sensitive: they could expose another worker's session.
#[rpc(reply = [ExecutionTranscriptResult, ExecutionTranscriptUnavailable], contract = bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny), background = true)]
/// Resolve and render the full transcript for a completed or
/// in-progress execution, keyed on the durable execution id.
///
/// The engine reads from `work_runs.transcript_path` (via the
/// durable `work_executions` row) rather than the live supervisor
/// — this sidesteps the "unknown run" divergence and makes
/// historical executions, retries, and remediations all reachable.
///
/// Returns [`FrontendEvent::ExecutionTranscriptResult`] on success
/// or [`FrontendEvent::ExecutionTranscriptUnavailable`] when the
/// transcript file is absent or the execution never recorded one.
ExecutionTranscript {
    execution_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    run_id: Option<String>,
},

#[rpc(reply = WorkItemsByPrResult, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
/// Look up the work item(s) bound to a GitHub PR number, spanning
/// the *entire* `tasks` table — every kind (`project_task`,
/// `chore`, `design`, `investigation`, `revision`) across every
/// product. Unlike `ListTasks` / `ListChores` there is no kind or
/// product partition, so a chore- or revision-backed PR is just as
/// findable as a project task. The PR number is parsed from each
/// row's stored `pr_url`.
///
/// Replies with [`FrontendEvent::WorkItemsByPrResult`] carrying one
/// [`PrWorkItemMatch`] per owning row (a row whose `pr_url` resolves
/// to `pr_number`), each bundling the revisions in that PR's chain.
/// More than one match means the same PR number exists in more than
/// one repo — the caller disambiguates by repo. An empty list means
/// no work item is bound to the PR. Repo filtering and ambiguity
/// messaging are left to the caller, which has the repo-selector
/// vocabulary.
FindWorkItemsByPr { pr_number: i64 },

#[rpc(reply = ActivityFeed, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
/// Cross-item Activity feed, newest first. The engine selects and groups
/// significant events from `task_status_audit`; clients only display the
/// resulting page. Replies with [`FrontendEvent::ActivityFeed`].
GetActivityFeed {
    /// Product id, slug, or name; all products when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    product: Option<String>,
    /// Keep only these event kinds. Empty means every kind.
    #[serde(default)]
    kinds: Vec<crate::WorkItemHistoryEventKind>,
    /// Keep only `key` or `normal` events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    importance: Option<crate::ActivityImportance>,
    /// Maximum events in the page. The engine's bounded ledger scan is
    /// independent, so a sparse page can still carry a cursor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    limit: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cursor: Option<crate::ActivityCursor>,
},

// Model reads expose sibling work, dependencies and prior attentions so workers
// can understand context and avoid duplicate proposals.
#[rpc(reply = AttentionGroupResult, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
/// Fetch one attention group by id (`atg_…` or `A<n>` short id).
/// Replies with [`FrontendEvent::AttentionGroupResult`].
GetAttentionGroup { id: String },

// Model reads expose sibling work, dependencies and prior attentions so workers
// can understand context and avoid duplicate proposals.
#[rpc(reply = AttentionItemResult, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
GetAttentionItem { id: String },

// Attention health report is an operator/coordinator diagnostic read, matching
// GetStuckReport and GetGatekeeperDigest.
#[rpc(reply = AttentionReport, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
/// Read-only attention health report across card questions, attention
/// groups, engine signals, automation-created tasks, and the background
/// reviewer filter. When `since_epoch_s` is set, flow and outcome counts
/// are scoped to events at or after that Unix timestamp (seconds), while
/// open-backlog measurements reflect current state. Replies with
/// [`FrontendEvent::AttentionReport`].
GetAttentionReport {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    since_epoch_s: Option<i64>,
},

// Coordinator diagnostics/control reads are outside the exposed model: planner,
// editorial, CI/conflict operator state, auth and merge state.
#[rpc(reply = AutomationResult, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
/// Fetch a single automation by its canonical `auto_…` id.
/// Replies with [`FrontendEvent::AutomationResult`] or
/// [`FrontendEvent::WorkError`] when not found.
GetAutomation { id: String },

// Automation state is coordinator configuration. Triage gets its id in its
// brief; CreateAutomationTask rechecks caps and dedup engine-side.
#[rpc(reply = AutomationOpenTaskCount, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
/// Return the count of open tasks produced by an automation.
/// "Open" = any non-terminal status: `todo`, `ready`, `active` (doing),
/// `in_review`, `blocked`. Note: the kanban label "doing" maps to the DB
/// value `active`; the query uses the stored value.
/// Replies with [`FrontendEvent::AutomationOpenTaskCount`].
GetAutomationOpenTaskCount { automation_id: String },

// Automation state is coordinator configuration.
#[rpc(reply = AutomationStateResult, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
/// Query the current automation-pause state without changing it.
/// Independent of [`FrontendRequest::GetDispatchState`] — see
/// [`FrontendRequest::SetAutomationPaused`] for the scope of what
/// this flag holds. Replies with [`FrontendEvent::AutomationStateResult`].
GetAutomationState,

#[rpc(reply = CiBudget, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
/// Read-only: snapshot a work item's CI attempt budget — the
/// `tasks.ci_attempt_budget` override, the product's default, the
/// effective value the engine uses, and the live
/// `tasks.ci_attempts_used` counter. Backs the
/// `boss engine ci budget show <work-item-id>` verb.
GetCiBudget { work_item_id: String },

#[rpc(reply = CiRemediation, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
/// Read-only: fetch a single `ci_remediations` row by id. Returns
/// [`FrontendEvent::CiRemediation`] on success and
/// [`FrontendEvent::WorkError`] when the id is unknown.
GetCiRemediation { attempt_id: String },

#[rpc(reply = CodexSolPercentage, contract = bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny), background = true)]
/// Current share of eligible Codex executions assigned to Sol (default 100; lower values send the remainder to Astra).
GetCodexSolPercentage,

#[rpc(reply = ConditionsResult, contract = bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny), background = true)]
/// Read live engine-known operational conditions; replies with [`FrontendEvent::ConditionsResult`].
GetConditions,

#[rpc(reply = ConflictHotspots, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
/// Read-only: aggregate `conflict_diagnosis` for one product into a
/// hotspot report (`boss engine conflicts hotspots`):
/// per-file frequency, per-file-pair co-conflict frequency, per-class
/// counts. `top` caps each ranked list. Replies with
/// [`FrontendEvent::ConflictHotspots`].
GetConflictHotspots {
    product_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    top: Option<u32>,
},

#[rpc(reply = ConflictResolution, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
/// Read-only: fetch a single attempt row by id. Returns
/// [`FrontendEvent::ConflictResolution`] on success and
/// [`FrontendEvent::WorkError`] when the id is unknown.
GetConflictResolution { attempt_id: String },

#[rpc(reply = ConflictRulesResult, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
/// Worker → engine, read-only: configured conflict recipes and keep-both rules.
/// Attribution matches [`FrontendRequest::GetPrBody`]. Replies with [`FrontendEvent::ConflictRulesResult`].
GetConflictRules {
    run_id: String,
    /// Bypass spoke caches; required before acting on deletion permission.
    #[serde(default)]
    refresh: bool,
},

#[rpc(reply = CoordinatorConversationResult, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
GetCoordinatorConversation(crate::CoordinatorConversationRequest),

// Cost and usage reports are operator/coordinator diagnostics, not work context.
#[rpc(reply = CostWindowReport, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
/// Cost recorded in `[since_epoch_s, until_epoch_s)`, broken down
/// by execution kind, model, reasoning mode, and effort level.
/// Read-only; backs `boss cost window`. `estimate_usd` requests
/// the optional pricing-table USD estimate alongside the token
/// totals. Replies with [`FrontendEvent::CostWindowReport`].
GetCostWindowReport {
    since_epoch_s: i64,
    until_epoch_s: i64,
    #[serde(default)]
    estimate_usd: bool,
},

#[rpc(reply = DecisionResult, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
/// Fetch a product decision by canonical id. Replies with
/// [`FrontendEvent::DecisionResult`] or [`FrontendEvent::WorkError`].
GetDecision { id: String },

#[rpc(reply = DispatchConcurrencyResult, contract = bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny), background = true)]
/// Query the current interactive-pool concurrency cap without changing
/// it. Replies with [`FrontendEvent::DispatchConcurrencyResult`].
GetDispatchConcurrency,

#[rpc(reply = DispatchFocusResult, contract = bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny), background = true)]
/// Query the dispatch focus set and how many ready executions it is
/// holding, without changing anything. Replies with
/// [`FrontendEvent::DispatchFocusResult`].
GetDispatchFocus,

#[rpc(reply = DispatchStateResult, contract = bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny), background = true)]
/// Query the current dispatch-pause state without changing it.
/// Replies with [`FrontendEvent::DispatchStateResult`].
GetDispatchState,

#[rpc(reply = DoneHistoryPage, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
/// Bounded completed families; never changes the live board delta baseline.
GetDoneHistory { query: crate::DoneHistoryQuery },

#[rpc(reply = DriverQuotaUsageResult, contract = bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny), background = true)]
/// Read cached provider quota and optionally retained history with token totals.
/// Replies with [`FrontendEvent::DriverQuotaUsageResult`], then pushes probe results
/// if the 15-minute cache TTL expired. Engine startup never waits on probes.
/// A separate token-free background cycle starts 15 minutes after startup.
/// `refresh` bypasses the TTL but keeps the anti-hammer floor; refusals set
/// `refresh_throttled`. The handler replies immediately from cache so the
/// request loop never waits for probes.
GetDriverQuotaUsage {
    /// Restrict an explicit retry to this driver (shared provider probes stay shared).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    driver: Option<String>,
    #[serde(default)]
    refresh: bool,
    /// Inclusive history start (epoch s); adds [`crate::DriverQuotaHistory`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    since_epoch_s: Option<i64>,
    /// Inclusive history end (epoch s); defaults to now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    until_epoch_s: Option<i64>,
},

#[rpc(reply = DriverTrafficSplitResult, contract = bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny), background = true)]
/// Query the current driver traffic split (the six-way `grok` /
/// `claude` / `codex` / `agy` / `agy-3p` / `kiro` allocation of eligible
/// implementation work) without changing it. Replies with
/// [`FrontendEvent::DriverTrafficSplitResult`].
GetDriverTrafficSplit,

// GetExecution/ListExecutions intentionally expose sibling model rows: status,
// PR bindings and timestamps, while the outbound sanitizer strips transcript
// paths and other runtime fields.
#[rpc(reply = ExecutionResult, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
GetExecution { id: String },

// A launch prompt is the full text a worker was given, which is runtime state
// like the transcript.
#[rpc(reply = ExecutionLaunchPrompt, contract = bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny), background = true)]
/// The exact launch prompt a worker execution was handed, as persisted at
/// launch, with the launch's recorded experiment outcomes. Read-only;
/// backs `bossctl agents prompt`. `launch_id` omitted selects the newest
/// launch. Replies with [`FrontendEvent::ExecutionLaunchPrompt`].
GetExecutionLaunchPrompt {
    execution_id: String,
    #[serde(default)]
    launch_id: Option<i64>,
},

#[rpc(reply = ExperimentOutcomesReport, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
/// PR-family outcomes per arm of one token experiment, or for every
/// family when `experiment` is omitted, plus the list of registered
/// experiments and where each stands. Read-only; backs
/// `boss cost experiment [<key>]`. Replies with
/// [`FrontendEvent::ExperimentOutcomesReport`].
GetExperimentOutcomes {
    /// The experiment key to read. Omitted: every family, as one arm.
    #[serde(default)]
    experiment: Option<String>,
    /// Optional inclusive lower bound on family first launch (`opened_at`),
    /// in Unix epoch seconds. Omitted: no lower bound (all-time).
    #[serde(default)]
    since_epoch_s: Option<i64>,
    /// Optional exclusive upper bound on family first launch (`opened_at`),
    /// in Unix epoch seconds. Omitted: no upper bound (all-time).
    #[serde(default)]
    until_epoch_s: Option<i64>,
    /// Restrict both arms to families that reached the experiment's affected stage/predicate.
    #[serde(default)]
    reached_stage: bool,
},

// Work-item-scoped finding dispositions are part of `boss task show` (same read
// boundary as `ListOperatorQuestions` / `ListTaskFieldAudit`); aggregate
// reports without a `work_item_id` stay Coordinator-only.
#[rpc(reply = FindingDispositionReport, contract = {
            if filter.work_item_id.is_some() {
                bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow)
            } else {
                bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny)
            }
        }, background = true, bind = filter)]
/// Recorded review-finding dispositions and the rejection statistics over
/// them, narrowed by the filter. Read-only. Replies with
/// [`FrontendEvent::FindingDispositionReport`].
GetFindingDispositionReport { filter: crate::FindingDispositionFilter },

#[rpc(reply = GatekeeperDigest, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
GetGatekeeperDigest {
    product_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    work_item_id: Option<String>,
    #[serde(default)]
    limit: Option<u32>,
},

#[rpc(reply = GatekeeperEvent, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
GetGatekeeperEvent { event_id: String },

#[rpc(reply = GatekeeperPrFilePage, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
/// Read one page of the pull request the background coordinator's active
/// event belongs to, at the pull request's current head. The engine
/// resolves the pull request from the event, so no URL is accepted.
/// Without `path` the pages list the changed files; with `path` they hold
/// that file's full text. Replies with
/// [`FrontendEvent::GatekeeperPrFilePage`]. Read-only.
GetGatekeeperPrFile {
    event_id: String,
    /// 1-based page number; defaults to the first page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    page: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    path: Option<String>,
},

#[rpc(reply = HostResult, contract = bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny), background = true)]
/// Full details for one registered host, including all capabilities.
/// Replies with [`FrontendEvent::HostResult`] or
/// [`FrontendEvent::Error`] when the id is unknown.
GetHost { id: String },

// Ideas are human/coordinator drafts, deliberately not work items; a worker's
// task does not depend on reading or editing those drafts.
#[rpc(reply = IdeaResult, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
/// Fetch a single idea by its canonical `idea_…` id. Replies with
/// [`FrontendEvent::IdeaResult`] or [`FrontendEvent::WorkError`] when
/// not found.
GetIdea { id: String },

// Merge click history is a read of app-recorded clicks and engine merge
// receipts; the restricted `boss` session may read it.
#[rpc(reply = MergeClickHistory, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
/// Every recorded press of a Merge control in the app's click journal,
/// joined with the engine's `requested` merge receipts, narrowed by the
/// filter. Read-only. Replies with [`FrontendEvent::MergeClickHistory`].
GetMergeClickHistory { filter: crate::MergeClickHistoryFilter },

#[rpc(reply = NonBlockingReviewFindingsResult, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Read-only: fetch structured selectable non-blocking review findings and
/// their current routing state for a PR family, plus live routing
/// capability (`routing_enabled`). When `verdict_id` is omitted, resolves
/// the current-head completed non-blocking verdict for the work item's PR
/// family. Replies with [`FrontendEvent::NonBlockingReviewFindingsResult`]
/// or [`FrontendEvent::NonBlockingReviewFindingsRoutingRejected`].
GetNonBlockingReviewFindings {
    work_item_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    verdict_id: Option<String>,
},

#[rpc(reply = OffsiteBackupSettings, contract = bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny), background = true)]
/// Read the `[backup.offsite]` off-machine backup configuration.
/// Replies with [`FrontendEvent::OffsiteBackupSettings`]. Read-only.
GetOffsiteBackup,

#[rpc(reply = PrBodyResult, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
/// Worker → engine, read-only: the caller's own PR's body as Boss
/// snapshotted it at the start of this execution's run (see
/// `WorkDb::get_execution_pr_body_before`) — never a live GitHub read.
///
/// Attribution matches [`FrontendRequest::GetWorkerContext`] exactly (same
/// `run_id` cross-check, same peer-pid resolution, same
/// `ProposalRejected` failure shape).
///
/// Replies with [`FrontendEvent::PrBodyResult`], or
/// [`FrontendEvent::ProposalRejected`] when attribution fails.
GetPrBody { run_id: String },

// Product design docs read the product's own repo, already accessible through
// the worker's shell; this adds no authority over other repos.
#[rpc(reply = ProductDesignDocContent, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
/// Read-only: fetch one markdown document's body from GitHub.
///
/// Identified by the `(repo, path, ref)` triple
/// [`FrontendRequest::ListProductDesignDocs`] handed out — `git_ref` is the
/// commit SHA that listing was read at, so the body returned is the
/// version returned by the listing even if the branch has moved since.
/// The engine serves a cached copy immediately when it has one,
/// then revalidates against GitHub (HTTP conditional request; an
/// immutable commit SHA skips the network). GitHub remains the
/// source of truth; the cache is not a mirror. Replies with
/// [`FrontendEvent::ProductDesignDocContent`], possibly more than
/// once (immediate cache, then a revalidation update).
GetProductDesignDoc { repo_remote_url: String, path: String, git_ref: String },

// Quota weights are a cost diagnostic, like the cost and usage reports.
#[rpc(reply = QuotaCalibrationResult, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
/// Read the estimated quota weights the engine fits per driver and quota
/// window from its recorded quota readings and token counts, with the
/// sample counts and fit quality behind them, plus Kiro's credit pool.
/// Read-only; backs `boss cost quota-weights`. Replies with
/// [`FrontendEvent::QuotaCalibrationResult`].
GetQuotaCalibration {
    /// Fit the engine's current recorded history for this reply instead
    /// of returning the fit it stored on its schedule. Stores nothing.
    #[serde(default)]
    recompute: bool,
},

#[rpc(reply = ReviewDriversResult, contract = bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny), background = false)]
/// Read the pre-merge reviewer pair. Replies with [`FrontendEvent::ReviewDriversResult`].
GetReviewDrivers,

#[rpc(reply = ReviewGuideContent, contract = bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny), background = true)]
/// One immutable review-guide version's full Markdown content, by id.
/// Fetched only when a viewer actually opens the guide — board/task
/// detail replies use [`FrontendRequest::GetReviewGuideSummary`] alone. Replies with [`FrontendEvent::ReviewGuideContent`] (`content: None` when the version id is unknown).
GetReviewGuideContent {
    version_id: String,
    /// True when this fetch is from opening the guide, not a refresh.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    on_open: bool,
},

#[rpc(reply = ReviewGuideSummary, contract = bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny), background = true)]
/// Series identity and current lifecycle for a PR's review guide, keyed
/// by the PR's revision-chain root task id. Includes the live findings
/// supplement; fetch the immutable guide with [`FrontendRequest::GetReviewGuideContent`]. Replies with
/// [`FrontendEvent::ReviewGuideSummary`] (`summary: None` when no
/// comparison has been captured for this root task yet).
///
/// `series_id`, when set, scopes the lookup to that specific PR series
/// rather than whichever series on the root observed most recently. A
/// caller polling an already-open guide must pass the series id it is
/// displaying, so a replacement PR opened on the same root task cannot
/// silently swap the findings shown for the guide still on screen.
GetReviewGuideSummary {
    root_task_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    series_id: Option<String>,
},

#[rpc(reply = ReviewYieldReport, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// What automated reviews found in a time window and what became of it.
/// Read-only; replies with [`FrontendEvent::ReviewYieldReport`].
GetReviewYieldReport(crate::ReviewYieldRequest),

// GetRun/ListRuns require own-execution scoping at the connection gate.
#[rpc(reply = RunResult, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
GetRun { id: String },

#[rpc(reply = RunHistory, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Read-only run history for `boss runs list`; replies with [`FrontendEvent::RunHistory`].
GetRunHistory(crate::GetRunHistoryRequest),

#[rpc(reply = SelectedProductResult, contract = bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny), background = true)]
/// Which product the Boss UI's product chooser is currently set to,
/// as last reported by the registered app session
/// ([`FrontendRequest::ReportSelectedProduct`]). Replies with
/// [`FrontendEvent::SelectedProductResult`] carrying a
/// [`SelectedProductState`].
///
/// Read-only in both directions: it neither changes the selection
/// nor asks the app anything, so it cannot be used to drive the UI.
/// It also never guesses — when the app is not connected, has not
/// reported, or reported a product that no longer exists, the reply
/// says exactly which of those happened rather than falling back to
/// a default or first product. That distinction is the whole point:
/// short ids are per-product, so a wrong-product answer resolves
/// *successfully* to the wrong work item.
GetSelectedProduct,

#[rpc(reply = SettingsList, contract = bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny), background = true)]
/// Snapshot of every registered per-installation setting and its
/// current value. Used by the macOS Settings window to render the
/// current state on open. Replies with
/// [`FrontendEvent::SettingsList`]. Read-only; no side effects.
GetSettings,

#[rpc(reply = SolComparisonReport, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
/// Compare eligible PR families by their original Sol/Astra arm.
GetSolComparisonReport {
    #[serde(default)]
    since_epoch_s: Option<i64>,
    #[serde(default)]
    until_epoch_s: Option<i64>,
},

#[rpc(reply = StuckReport, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
/// Read-only age and provenance report for inactive work items.
GetStuckReport {
    #[serde(default)]
    minimum_age_secs: i64,
    /// When set, include only items that entered their current
    /// stuck/parked state at or after this Unix epoch second, and scope
    /// the questions-filed counts to `[entered_since_epoch_s, now]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    entered_since_epoch_s: Option<i64>,
},

#[rpc(reply = TaskRuntimeResult, contract = bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny), background = true)]
/// Per-work-item runtime snapshot — single-item flavour of the
/// `task_runtimes` block carried in `WorkTree`. Used by
/// `boss chore show` / `boss task show` to enrich the rendered work
/// item with the active execution and run ids without re-fetching
/// the entire product tree. Replies with
/// [`FrontendEvent::TaskRuntimeResult`]. Returns the same
/// `TaskRuntime` shape `WorkTree` uses; every `Option` is `None`
/// when the work item has no executions yet.
GetTaskRuntime { work_item_id: String },

#[rpc(reply = TokenUsageRows, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
/// Run-grain token usage for a time window as a task → execution → run tree
/// with every figure computed by the engine. Read-only; backs `boss cost
/// rows` and the Token Usage window. The fields sit flat beside `type`; see
/// [`crate::TokenUsageRowsRequest`]. Replies with [`FrontendEvent::TokenUsageRows`].
GetTokenUsageRows(crate::TokenUsageRowsRequest),

#[rpc(reply = TokenUsageSeries, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
/// Bucketed token usage over time with engine-computed normalizer ratios
/// (tokens per run, per completed execution, per active hour, per
/// completed task, per distinct PR) and honest range coverage. Read-only;
/// backs `boss cost series` and the Token Usage window's Over-time tab.
///
/// The fields sit flat beside `type`; see [`crate::TokenUsageSeriesRequest`].
/// Replies with [`FrontendEvent::TokenUsageSeries`].
/// Retain until the Over-time view consumes the catalog; see token-usage-window.md §4.
GetTokenUsageSeries(crate::TokenUsageSeriesRequest),

#[rpc(reply = TokenUsageStageBreakdown, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
/// Token spend by pipeline stage, each stage split by driver, over a
/// window. Read-only; backs the Token Usage window's By stage tab. It
/// folds the same facts as [`FrontendRequest::GetTokenUsageRows`] but applies no
/// run cap.
///
/// The fields sit flat beside `type`; see
/// [`crate::TokenUsageStageBreakdownRequest`]. Replies with
/// [`FrontendEvent::TokenUsageStageBreakdown`].
GetTokenUsageStageBreakdown(crate::TokenUsageStageBreakdownRequest),

#[rpc(reply = TopCostConsumers, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
/// The highest-token-cost runs recorded in `[since_epoch_s,
/// until_epoch_s)`, ranked descending by total tokens. Read-only;
/// backs `boss cost top`. Replies with
/// [`FrontendEvent::TopCostConsumers`].
GetTopCostConsumers {
    since_epoch_s: i64,
    until_epoch_s: i64,
    limit: u32,
    #[serde(default)]
    estimate_usd: bool,
},

#[rpc(reply = WorkerContextResult, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
/// Worker → engine, read-only: the sanitized one-call context bundle —
/// own task + project + product, sibling tasks in the project (each
/// with dependency edges), edges touching the caller's own task, open
/// attention groups on its work item, and its work item's proposals
/// across executions with dispositions.
///
/// No work-item argument, deliberately — exactly like
/// [`FrontendRequest::ListProposals`], scope is derived from the socket peer's
/// attributed execution, never from a caller-supplied id. `run_id` is
/// the caller's own `BOSS_RUN_ID`, a cross-check rather than a
/// credential.
///
/// Replies with [`FrontendEvent::WorkerContextResult`], or
/// [`FrontendEvent::ProposalRejected`] when attribution fails — reused
/// from the proposal API, which faces the identical attribution
/// failure modes (see `engine/app/src/app/context.rs`).
GetWorkerContext { run_id: String },

#[rpc(reply = WorkItemResult, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
GetWorkItem { id: String },

#[rpc(reply = WorkItemResult, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
/// Look up a work item by its per-product short_id (the friendly
/// numeric id, e.g. 42 for `#42`). Searches both `tasks` and
/// `projects` tables. Replies with `WorkItemResult` on success or
/// `WorkError` when no match exists.
GetWorkItemByShortId { product_id: String, short_id: i64 },

#[rpc(reply = WorkItemCostReport, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
/// Cost for one work item, aggregated across every execution and
/// run it has ever had. Read-only; backs `boss cost task`.
/// `estimate_usd` requests the optional pricing-table USD estimate
/// alongside the token totals. `include_revisions` widens the report to
/// every revision task in the item's chain, so the figure answers "what
/// did this item cost, all in"; the default keeps the item's own
/// executions only. Replies with [`FrontendEvent::WorkItemCostReport`].
GetWorkItemCostReport {
    work_item_id: String,
    #[serde(default)]
    estimate_usd: bool,
    #[serde(default)]
    include_revisions: bool,
},

#[rpc(reply = WorkItemHistory, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
/// Unified chronological history for a work item, its revision family, and
/// its bound PR, plus summary metrics (current state, elapsed duration,
/// run count, and token/USD cost breakdown). Replies with
/// [`FrontendEvent::WorkItemHistory`].
GetWorkItemHistory {
    work_item_id: String,
    #[serde(default = "crate::types::default_true")]
    estimate_usd: bool,
},

#[rpc(reply = WorkRepositoryUrls, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
/// Repository choices without fetching historical cards.
GetWorkRepositoryUrls { product_id: String },

#[rpc(reply = WorkRuntimePatch, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
/// Re-read a few cards of one product without assembling its board. The
/// reply ([`FrontendEvent::WorkRuntimePatch`]) carries each named card
/// and the other members of its revision chain (their derived flags
/// depend on each other), each projected as `GetWorkTree` projects it,
/// plus its `TaskRuntime`, all from one database snapshot. Ids that are
/// not live cards of the product (deleted, archived, moved to another
/// product) come back in `absent` rather than as an error. Backs the
/// app's handling of a runtime-class [`InvalidationClass`] push.
GetWorkRuntimePatch { product_id: String, item_ids: Vec<String> },

#[rpc(reply = [WorkTree, WorkTreeUpdate], contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
GetWorkTree {
    product_id: String,
    /// Opt in to session-local snapshot/delta replies.
    #[serde(default)]
    delta: bool,
    /// App-side per-product population-fetch sequence number. Purely a correlation id: the macOS app mints a 1-based
    /// per-product `fetch_seq` for every `GetWorkTree` it issues and
    /// stamps it on its `population-timing-*.jsonl` lines. Propagating
    /// it here lets the engine stamp the same value on its
    /// `engine-population-timing-*.jsonl` segment events, so the two
    /// sides can be joined on `(product_id, fetch_seq)` for one fetch.
    /// Optional for backward compatibility: older app builds omit it
    /// and the engine falls back to its own envelope `request_id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fetch_seq: Option<i64>,
    /// Optional selective Done-section loading contract; when omitted, returns the full board tree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    done_sections: Option<crate::DoneSectionSelection>,
},

#[rpc(reply = GitHubAuthState, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
/// Request the current GitHub auth state. The engine replies
/// immediately with a [`FrontendEvent::GitHubAuthState`] push
/// reflecting the latest known state.
GitHubAuthStatus,

#[rpc(reply = IdeaGraduated, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Graduate a `draft` idea into a chore or project: a thin,
/// deterministic wrapper — not a general promote/convert mechanism —
/// that inserts the target row and flips the idea to `graduated` with
/// `graduated_to_id` set, in one transaction. Graduating to a project
/// puts the idea's markdown into the auto-minted design seed task's
/// description, born `autostart = false` so the gesture never silently
/// dispatches a design worker. `effort_level` / `reasoning` apply only
/// to `target = chore` (a project's design task has no such knobs) —
/// supplying either with `target = project` is a `WorkError`. `name`
/// overrides the idea's own name as the produced row's title; `None`
/// reuses the idea's name. Refuses (`WorkError`) unless the idea is
/// currently `draft`. Replies with [`FrontendEvent::IdeaGraduated`].
GraduateIdea {
    id: String,
    target: IdeaGraduationKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    effort_level: Option<crate::EffortLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reasoning: Option<crate::ReasoningMode>,
},

#[rpc(reply = AnswerAgentRunsList, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
/// Read-only: every `answer_agent_runs` row for a comment, oldest
/// first. Backs `boss comment runs` (and is the answer-agent half of
/// `boss comment show`). Replies with
/// [`FrontendEvent::AnswerAgentRunsList`], or
/// [`FrontendEvent::WorkError`] when the comment id is unknown.
ListAnswerAgentRuns { comment_id: String },

// Peer-attributed evidence listing resolves the caller's own execution.
#[rpc(reply = AttachmentsList, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
/// Worker → engine, read-only: every `work_attachments` row filed
/// against the caller's own work item, **across executions**, newest
/// first.
///
/// Scope is the work item, not the execution, for the same reason
/// [`FrontendRequest::ListProposals`] is: a revision chain produces several runs
/// against one work item, and the local-inspection question is "what
/// evidence exists for this work item", not "what did this one run
/// render". The caller
/// cannot widen the scope — the work item is derived from the socket
/// peer's attributed execution, never from a field on this request.
///
/// `run_id` is the caller's own `BOSS_RUN_ID` and is a **cross-check,
/// not a credential** — see [`FrontendRequest::SubmitProposal`]. Replies with
/// [`FrontendEvent::AttachmentsList`], or
/// [`FrontendEvent::ProposalRejected`] when attribution fails.
ListAttachments { run_id: String },

// Unscoped app listing names any work item; workers already have the
// peer-attributed ListAttachments surface for their own evidence.
#[rpc(reply = AttachmentsList, contract = bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny), background = true)]
/// App-facing, read-only counterpart of [`FrontendRequest::ListAttachments`]: every
/// `work_attachments` row for `work_item_id`, newest first, including
/// reclaimed tombstones.
///
/// `ListAttachments` resolves its caller from the socket peer, which
/// only works for a worker's own run — the app is not a registered
/// worker run, so it needs a verb that names the work item explicitly,
/// exactly as [`FrontendRequest::ListExecutions`] does for execution history.
///
/// When `include_revision_chain` is `true` and `work_item_id` names a
/// chain root, the response also includes every revision task's own
/// attachments — the screenshot viewer's grouped "Original" / "R1" /
/// "R2" display needs the whole chain in one call. Replies with
/// [`FrontendEvent::AttachmentsList`].
ListAttachmentsForWorkItem {
    work_item_id: String,
    #[serde(default)]
    include_revision_chain: bool,
},

#[rpc(reply = AttentionGroupsList, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
/// List attention groups for a product, with optional filters.
/// Replies with [`FrontendEvent::AttentionGroupsList`].
ListAttentionGroups {
    product_id: String,
    /// Filter to groups associated with this project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    project_id: Option<String>,
    /// Filter to groups associated with this task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    task_id: Option<String>,
    /// Filter by kind (`"question"` | `"followup"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    kind: Option<String>,
    /// Filter by state. Defaults to open + partially_answered when
    /// `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    state: Option<String>,
},

#[rpc(reply = AttentionItemsList, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
ListAttentionItems { execution_id: String },

#[rpc(reply = AttentionItemsForWorkItemList, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
ListAttentionItemsForWorkItem { work_item_id: String },

#[rpc(reply = AttentionMergesList, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
/// List the `attention_merges` provenance rows recorded against one
/// canonical `Attention` id — every fold that was reconciled into it.
/// Feeds the Notifications UI's merge-provenance affordance ("edited by
/// merge" marker + "folded N duplicate reports" detail). Replies with
/// [`FrontendEvent::AttentionMergesList`].
ListAttentionMerges { attention_id: String },

#[rpc(reply = AutomationDedupSuppressionsList, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
/// List the `automation_dedup_suppressions` trace for an automation,
/// newest first — every candidate task the dedup gate refused because
/// an open sibling already tracked the finding. Replies with
/// [`FrontendEvent::AutomationDedupSuppressionsList`].
ListAutomationDedupSuppressions { automation_id: String },

#[rpc(reply = AutomationRunsList, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
/// List the `automation_runs` history for an automation, newest first.
/// Replies with [`FrontendEvent::AutomationRunsList`].
ListAutomationRuns { automation_id: String },

#[rpc(reply = AutomationsList, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
/// List all automations for a product, ordered `created_at ASC`.
/// Replies with [`FrontendEvent::AutomationsList`].
ListAutomations { product_id: String },

#[rpc(reply = AutomationTasksList, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
/// List tasks that were produced by a specific automation
/// (`tasks.source_automation_id = automation_id`), ordered by
/// `created_at DESC`. Replies with [`FrontendEvent::AutomationTasksList`].
ListAutomationTasks { automation_id: String },

#[rpc(reply = CandidatesList, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
/// List all candidates, including closed candidates that the owner can restore.
ListCandidates { product_id: String },

#[rpc(reply = ChoresList, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
ListChores {
    product_id: String,
    /// Dependency filter. See [`FrontendRequest::ListProjects`].
    #[serde(default)]
    dep_filter: Option<DependencyFilter>,
    /// See [`FrontendRequest::ListTasks::include_deleted`].
    #[serde(default)]
    include_deleted: bool,
},

#[rpc(reply = CiRemediationsList, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
/// Read-only: list `ci_remediations` rows. The CLI surface is
/// `boss engine ci list`. Filters are AND-ed;
/// an empty `status` list matches every status. Ordering is
/// `created_at DESC, id DESC` so the freshest attempt is first.
ListCiRemediations {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    product_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    status: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    work_item_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    limit: Option<u32>,
},

#[rpc(reply = ConflictResolutionsList, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
/// Read-only: list `conflict_resolutions` rows. The CLI surface is
/// `boss engine conflicts list`. Filters are
/// AND-ed; an empty `status` list matches every status. Ordering is
/// `created_at DESC, id DESC` so the freshest attempt is first.
ListConflictResolutions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    product_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    status: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    work_item_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    limit: Option<u32>,
},

// BOSS_COORDINATOR.md is coordinator-facing by construction, keeping
// coordinator instructions out of worker context.
#[rpc(reply = CoordinatorGuidanceList, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
/// Read-only, coordinator-only: each product's `BOSS_COORDINATOR.md`
/// (see [`CoordinatorGuidanceView`]) read from GitHub at the default
/// branch's current HEAD. Backs `boss guidance show`. `product_id`
/// narrows to one product; `None` covers every non-archived product.
/// Every outcome — loaded, missing, over the size cap, fetch failed,
/// no repo — is reported per product; a GitHub failure is a
/// [`crate::CoordinatorGuidanceState::Failed`] entry, never an omission.
/// Replies with [`FrontendEvent::CoordinatorGuidanceList`]; an unknown
/// `product_id` is a [`FrontendEvent::WorkError`].
ListCoordinatorGuidance {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    product_id: Option<String>,
},

#[rpc(reply = DecisionsList, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
/// List product-scoped decision records, newest first. By default
/// only `active` rows are returned; set `include_inactive` to also
/// include `superseded` / `revoked`. Replies with
/// [`FrontendEvent::DecisionsList`].
ListDecisions {
    product_id: String,
    #[serde(default)]
    include_inactive: bool,
},

#[rpc(reply = DeferredScopeAttentionsList, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
/// List every open `deferred_scope` item across a product, paired with
/// the id of the work item whose execution recorded it.
ListDeferredScopeAttentions { product_id: String },

#[rpc(reply = DependencyList, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
/// Return the prerequisite and/or dependent edges for one work
/// item. `direction` defaults to `both`.
ListDependencies {
    #[serde(flatten)]
    input: ListDependenciesInput,
},

#[rpc(reply = DependencyDetail, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
/// Resolved counterpart of [`FrontendRequest::ListDependencies`]: returns
/// the same incoming / outgoing split, but each entry carries the
/// peer's status and name already joined in. Used by `boss
/// <kind> show` so the human / JSON renderer needs one round-trip
/// instead of N+1.
ListDependenciesDetailed {
    #[serde(flatten)]
    input: ListDependenciesInput,
},

#[rpc(reply = EditorialActionsList, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
/// List recorded editorial-action audit rows for a product, ordered
/// `created_at DESC` (freshest first). `limit` caps the result set;
/// defaults to 50 when absent. Returns
/// [`FrontendEvent::EditorialActionsList`].
ListEditorialActions {
    product_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    limit: Option<u32>,
},

#[rpc(reply = EngineAttemptsList, contract = bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny), background = true)]
/// Read-only: list rows from any of the three attempt subsystems
/// (`conflict_resolutions`, `rebase_attempts`, `ci_remediations`),
/// projected through the [`EngineAttemptListEntry`] shape with a
/// `kind` discriminator.
///
/// `kinds` is the set of `kind` values to include; an empty vec
/// matches all three. `status` is AND-ed across all included
/// kinds (each row is filtered by its own table's `status`
/// column). Ordering: `created_at DESC` across the merged set.
///
/// `include_background_work` (default `false`) additionally
/// populates [`FrontendEvent::EngineAttemptsList`]'s
/// `background_work` snapshot — the "Background task visibility"
/// toolbar badge (design
/// `background-task-visibility-toolbar-affordance-for-engine-background-work.md`).
/// It is independent of `kinds`/`status`/`work_item_id`, which
/// filter only the `attempts` list. `limit: Some(0)` is the
/// background-only polling form: `attempts` comes back empty
/// while `background_work` is still populated when requested, so
/// a five-second poller does not re-fetch attempt history it
/// already has.
ListEngineAttempts {
    /// Recover card state for current PRs, without reading history or blobs.
    #[serde(default)]
    open_prs_only: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    kinds: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    product_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    status: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    work_item_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    limit: Option<u32>,
    #[serde(default)]
    include_background_work: bool,
},

#[rpc(reply = ExecutionsList, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
ListExecutions {
    work_item_id: Option<String>,
    /// When `true` and `work_item_id` names a chain root, the
    /// response includes executions from every revision task in
    /// the chain as well as the root's own executions.
    #[serde(default)]
    include_revision_chain: bool,
},

#[rpc(reply = FeatureFlagsList, contract = bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny), background = true)]
/// Snapshot of every registered engine feature flag and its current
/// value. Backs the macOS app's Feature Flags debug pane (incident
/// 001 AI #5) and `bossctl flags list`. Replies with
/// [`FrontendEvent::FeatureFlagsList`]. Read-only; no side effects.
ListFeatureFlags,

#[rpc(reply = HostsList, contract = bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny), background = true)]
/// All registered hosts with their enabled state and capabilities.
/// Includes the built-in `local` host. Replies with
/// [`FrontendEvent::HostsList`].
ListHosts,

#[rpc(reply = IdeasList, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
/// List ideas for a product, newest first. `status` filters to one
/// lifecycle state (draft / graduated / archived); `None` returns
/// every idea regardless of status. Replies with
/// [`FrontendEvent::IdeasList`].
ListIdeas {
    product_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    status: Option<crate::IdeaStatus>,
},

#[rpc(reply = LiveStatusDisabledSlotsList, contract = bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny), background = true)]
/// Snapshot of which slots currently have the live-status
/// summarizer disabled. The UI uses this to render the toggle
/// state on the Agents-tab worker row.
ListLiveStatusDisabledSlots,

#[rpc(reply = OperatorQuestionsList, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
/// Open and historical questions requiring a decision for a task.
ListOperatorQuestions { id: String },

#[rpc(reply = PlannerRunsList, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
/// All `planner_runs` audit rows for a project, newest first. Backs
/// `boss project plan-runs <project>`, an audit view of auto-populate
/// invocations. See
/// `tools/boss/docs/designs/auto-populate-project-tasks-on-design-pr-merge.md`
/// §"Durable audit trail". Replies with [`FrontendEvent::PlannerRunsList`].
ListPlannerRuns { project_id: String },

#[rpc(reply = ProductDesignDocsList, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
/// Read-only: list the markdown files at HEAD of the repo
/// configured on `product_id`, for the Designs tab.
///
/// The engine resolves the repo from the product's
/// `repo_remote_url` (never from its name), reads the tree from
/// GitHub, and classifies the outcome into
/// [`DesignDocTreeState`] so the UI never has to interpret a raw
/// GitHub error. No local checkout is consulted at any point.
///
/// The engine keeps a per-repo listing cache validated against the
/// repo's current HEAD sha on every call, so a normal request is
/// cheap but never stale. `refresh` additionally evicts the cached
/// entry (including the memoised default branch) before resolving —
/// it is the "reload" affordance, not a staleness workaround.
/// Replies with [`FrontendEvent::ProductDesignDocsList`].
ListProductDesignDocs {
    product_id: String,
    #[serde(default)]
    refresh: bool,
},

#[rpc(reply = ProductsList, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
ListProducts,

#[rpc(reply = ProjectsList, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
ListProjects {
    product_id: String,
    /// Restricts the returned list to
    /// rows that match a dependency-graph predicate before any
    /// CLI-side filters (status / match / id). Omit to leave the list
    /// unrestricted by dependencies.
    #[serde(default)]
    dep_filter: Option<DependencyFilter>,
},

// Proposal reads independently re-derive the execution from the peer.
#[rpc(reply = ProposalsList, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
/// Worker → engine, read-only: every `worker_proposals` row filed
/// against the caller's own work item, **across executions**, with its
/// current disposition (`state`, `decision_reason`, `applied_ref`).
///
/// Scope is the work item, not the execution, deliberately: a resumed or
/// successor run must be able to see "rejected: duplicate of an existing
/// task" from a prior execution and adjust, rather than re-proposing
/// into the same wall (dispositions must be visible across executions,
/// not just in-run — see
/// `tools/boss/docs/designs/worker-proposal-api-replace-fragile-worker-to-engine-seams.md`).
/// The caller cannot widen the scope — the work item is derived from
/// the socket peer's attributed execution, never from a field on this
/// request.
///
/// `run_id` is the caller's own `BOSS_RUN_ID` (i.e. `work_executions.id`)
/// and is a **cross-check, not a credential** — see [`FrontendRequest::SubmitProposal`].
/// Replies with [`FrontendEvent::ProposalsList`], or
/// [`FrontendEvent::ProposalRejected`] when attribution fails.
ListProposals {
    run_id: String,
    /// Restrict to one kind. `None` returns every kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    kind: Option<ProposalKind>,
    /// Restrict to one disposition. `None` returns every state,
    /// including `rejected` / `expired` history — which is the point of
    /// the verb.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    state: Option<ProposalState>,
},

#[rpc(reply = RevisionsList, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
/// Read-only: enumerate `kind = 'revision'` rows for a product.
/// Revisions are also returned by [`FrontendRequest::ListTasks`]; this request
/// remains the dedicated bulk path that can scope to a single parent
/// via `parent_id`. Replies with [`FrontendEvent::RevisionsList`].
ListRevisions {
    product_id: String,
    /// Dependency filter. See [`FrontendRequest::ListProjects`].
    #[serde(default)]
    dep_filter: Option<DependencyFilter>,
    /// Restrict results to revisions whose `parent_task_id` matches this
    /// canonical task id. When absent, all revisions in the product are
    /// returned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parent_id: Option<String>,
    /// See [`FrontendRequest::ListTasks::include_deleted`].
    #[serde(default)]
    include_deleted: bool,
},

// GetRun/ListRuns require own-execution scoping at the connection gate.
#[rpc(reply = RunsList, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
ListRuns { execution_id: String },

#[rpc(reply = TaskFieldAuditList, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
/// Every recorded change to a task's `deferred` and `autostart` flags,
/// oldest first, each with its actor and basis. Backs the
/// `field_audit` key of `boss task show --json`. Replies with
/// [`FrontendEvent::TaskFieldAuditList`].
ListTaskFieldAudit { id: String },

#[rpc(reply = TasksList, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
ListTasks {
    #[serde(default)]
    query: TaskListQuery,
    product_id: String,
    project_id: Option<String>,
    /// Dependency filter. See [`FrontendRequest::ListProjects`].
    #[serde(default)]
    dep_filter: Option<DependencyFilter>,
    /// When `true`, soft-deleted rows (`deleted_at IS NOT NULL`) are
    /// included so a tombstoned task can be found and restored.
    /// Defaults to `false` — pre-existing callers omit the field and
    /// keep the historical live-only view.
    #[serde(default)]
    include_deleted: bool,
},

#[rpc(reply = DriverTrafficSplitResult, contract = bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny), background = true)]
/// Preview one driver's traffic level without persisting. Replies with
/// [`FrontendEvent::DriverTrafficSplitResult`] whose flattened levels
/// status has `preview = true`. Does not publish on
/// `TOPIC_DRIVER_TRAFFIC_SPLIT`. The last driver that is on cannot be
/// previewed as Off.
PreviewDriverTrafficLevel { driver: String, level: DriverTrafficLevel },

#[rpc(reply = ExecutionQueryResult, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Read-only cross-item execution filtering and count cross-tabs.
QueryExecutions { query: crate::ExecutionQuery },

#[rpc(reply = CiJobLog, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Deny), background = true)]
    /// `bossctl ci log`. Replies with [`crate::CiJobLogExcerpt`].
    ReadCiJobLog {
        /// The calling worker's run id (`boss ci log`), confining the
        /// read to that run's own PR. `None` from non-worker callers.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run_id: Option<String>,
        /// A PR reference; workers may also pass a bare number.
        pr: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        job: Option<String>,
    },

#[rpc(reply = DependencyRemoved, contract = ordered_unreplayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny), background = false)]
/// Drop the `(dependent, prerequisite, relation)` edge. No-op if
/// the edge does not exist (mirrors `boss <kind> delete` on an
/// already-archived row).
RemoveDependency {
    #[serde(flatten)]
    input: RemoveDependencyInput,
},

#[rpc(reply = ProjectTasksReordered, contract = ordered_unreplayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny), background = false)]
ReorderProjectTasks {
    project_id: String,
    task_ids: Vec<String>,
    /// The card the user moved, set by the board's Move Up/Down. When
    /// present a refusal comes back as [`FrontendEvent::WorkItemRefused`]
    /// naming this card; when absent (the CLI) it is a plain `WorkError`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    moved_task_id: Option<String>,
},

// Resolving a project's own design document has the same read-only authority as
// GetProductDesignDoc/ListProductDesignDocs.
#[rpc(reply = ProjectDesignDocResolved, contract = bulk_unreplayable(WorkerAccess::Allow, ProgressionAccess::Allow), background = false)]
/// Read-only: resolve a project's design-doc pointer into the
/// structured [`ResolveProjectDesignDocOutput`] the UI consumes.
/// Engine-side this is `WorkDb::resolve_project_design_doc`
/// composed with a cheap check against the engine's in-flight
/// execution list to populate
/// [`ProjectDesignDocState::Resolved::workspace_path`].
/// No DB writes; no topic events.
ResolveProjectDesignDoc { project_id: String },

#[rpc(reply = WorkItemUpdated, contract = ordered_replayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny), background = false)]
/// Set (or clear) a product's `default_driver`. `driver` is a
/// driver slug stored verbatim; `None` clears the column (the
/// engine resolves `NULL` to `"claude"`). The engine does NOT
/// validate the slug — driver registration is engine-side.
/// Returns the updated product wrapped in `WorkItemUpdated`.
SetProductDefaultDriver {
    product_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    driver: Option<String>,
},

#[rpc(reply = WorkItemUpdated, contract = ordered_replayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny), background = false)]
/// Set (or clear) a product's `default_model` per the
/// effort-and-model-estimation design (PR #370). `model` is a
/// claude model slug stored verbatim; `None` clears the column.
/// The engine does NOT validate the slug — claude is the source
/// of truth on what `--model` accepts (design §Q3). Returns the
/// updated product wrapped in `WorkItemUpdated`.
SetProductDefaultModel {
    product_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model: Option<String>,
},

#[rpc(reply = WorkItemUpdated, contract = ordered_replayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny), background = false)]
/// Set (or clear) a product's editorial rules. `rules = None` in
/// the input clears the stored blob; the product reverts to the
/// engine defaults (strip known Boss identifiers, no template
/// enforcement). Returns [`FrontendEvent::WorkItemUpdated`] carrying
/// the updated product row, or [`FrontendEvent::WorkError`] if the
/// product is not found.
SetProductEditorialRules {
    #[serde(flatten)]
    input: SetProductEditorialRulesInput,
},

#[rpc(reply = WorkItemUpdated, contract = ordered_replayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny), background = false)]
/// Set (or clear) a product's `merge_mechanism` (per the Trunk
/// merge-queue integration design's "Per-product merge mechanism"
/// setting). `mechanism` is the raw setting string (`"direct"` /
/// `"trunk_queue"`); `None` clears the column, which resolves to
/// `direct`. The engine validates the value against
/// `MergeMechanism::parse` and rejects unknown values. Returns the
/// updated product wrapped in `WorkItemUpdated`.
SetProductMergeMechanism {
    product_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mechanism: Option<String>,
},

// Design workers record where they wrote the project deliverable, explicitly
// permitted by the design's worker-tier verb policy.
#[rpc(reply = WorkItemUpdated, contract = ordered_replayable(WorkerAccess::Allow, ProgressionAccess::Deny), background = false)]
/// Set (or clear) a project's design-doc pointer. Persists the
/// three `projects.design_doc_*` columns per
/// [`SetProjectDesignDocInput`]'s semantics and replies with the
/// updated `Project` row wrapped in a `WorkItemUpdated` event —
/// same shape `UpdateWorkItem` returns for any other property
/// edit, so existing kanban subscribers refresh without special
/// casing. Publishes a `work_invalidated` topic event on the
/// project's product so other connected clients see the change.
SetProjectDesignDoc {
    #[serde(flatten)]
    input: SetProjectDesignDocInput,
},

// Runtime reads stay isolated (design §"Non-goals"). Transcripts are especially
// sensitive: they could expose another worker's session.
#[rpc(reply = RunTranscriptTail, contract = bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny), background = true)]
/// Tail the most recent transcript chunk for `run_id` (`exec_*` or `run_*` id; `bossctl agents transcript`
/// passes the execution id, programmatic callers may pass the `work_runs` id). Resolves the transcript path via
/// the dispatcher's in-memory cache, falling back to either DB namespace, and returns trailing `lines` raw JSONL.
///
/// Error shapes (all `WorkError`, distinguishable by message prefix so callers can branch):
/// - `transcript not yet available for run <id>: …` — known and live, but no hook has carried a `transcript_path`
///   yet; transient, retry in a few seconds (distinguishes a buffering live worker from an unknown id).
/// - `run <id> has no transcript path recorded` — known and terminal, never persisted a transcript path.
/// - `unknown run: <id>` — no live entry and no DB row matches.
TailRunTranscript { run_id: String, lines: usize },

#[rpc(reply = TrunkStatus, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
/// Report whether a Trunk org API token is configured (env override or keychain). Once a `trunk_queue`-mechanism
/// product exists, also carries a live `getQueue` smoke-check result in `queue_check`. Replies with
/// [`FrontendEvent::TrunkStatus`].
TrunkStatus,

#[rpc(reply = IdeaUpdated, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Apply an `IdeaPatch` to an idea. `None` fields are left unchanged. Replies with [`FrontendEvent::IdeaUpdated`].
UpdateIdea { id: String, patch: IdeaPatch },

#[rpc(reply = CoordinatorResetRequestStatus, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Verify a pending inbox message for its expected purpose and current
/// coordinator generation. Reset ids expire when the reset ends; authorization
/// ids expire at turn end, after the coalesce bound, on delivery failure, confirmation timeout, or session replacement.
/// Replies with [`FrontendEvent::CoordinatorResetRequestStatus`].
VerifyCoordinatorResetRequest {
    request_id: String,
    /// False for reset requests, true for credential deliveries.
    #[serde(default)]
    authorization: bool,
},

#[rpc(reply = WorkerConversation, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// A page of a worker run's conversation, newest first page when `before_seq` is absent. For live
/// updates, subscribe to [`worker_conversation_topic`](crate::worker_conversation_topic) first. App only.
/// Replies with [`FrontendEvent::WorkerConversation`].
WorkerConversation {
    run_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    before_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    limit: Option<u32>,
},
}
{
/// Response to [`FrontendRequest::GetActivityFeed`].
    #[worker(passthrough)]
    ActivityFeed { feed: Box<crate::ActivityFeed> },
/// Reply to [`FrontendRequest::ListAnswerAgentRuns`]: every
/// `answer_agent_runs` row for `comment_id`, oldest first.
#[worker(passthrough)]
AnswerAgentRunsList { comment_id: String, answer_agent_runs: Vec<AnswerAgentRun> },
/// Response to [`FrontendRequest::ListAttachments`] (worker-tier) and
/// [`FrontendRequest::ListAttachmentsForWorkItem`] (app-tier): every
/// attachment filed against `work_item_id` across all its executions,
/// newest first, including reclaimed tombstones (so a stale local
/// gallery link has an explanation rather than a mystery).
/// `evidence_base_url` carries the same meaning as on
/// [`FrontendEvent::AttachmentStored`], but is only ever populated on the
/// worker-tier reply — the app tier reads attachment bytes directly off
/// disk and always sends `None` here, deliberately never minting a
/// loopback URL for the app to follow.
#[worker(passthrough)]
AttachmentsList {
    work_item_id: String,
    attachments: Vec<WorkAttachment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    evidence_base_url: Option<String>,
},
/// Reply for [`FrontendRequest::GetAttentionGroup`]. `members` are
/// the group's rows in display order.
#[worker(passthrough)]
AttentionGroupResult {
    group: AttentionGroup,
    #[serde(default)]
    members: Vec<Attention>,
},
/// Reply for [`FrontendRequest::ListAttentionGroups`]. `members`
/// carries the member rows for every group in `groups`, flattened
/// across groups (the client buckets them by `Attention::group_id`)
/// so the Notifications window can render inline answer controls
/// without a follow-up round-trip per group.
#[worker(passthrough)]
AttentionGroupsList {
    product_id: String,
    groups: Vec<AttentionGroup>,
    #[serde(default)]
    members: Vec<Attention>,
},
#[worker(passthrough)]
AttentionItemResult { item: WorkAttentionItem },
#[worker(passthrough)]
AttentionItemsForWorkItemList { work_item_id: String, items: Vec<WorkAttentionItem> },
#[worker(passthrough)]
AttentionItemsList { execution_id: String, items: Vec<WorkAttentionItem> },
/// Reply to [`FrontendRequest::ListAttentionMerges`]. `merges` are the
/// `attention_merges` rows recorded against `attention_id`, chronological.
#[worker(passthrough)]
AttentionMergesList { attention_id: String, merges: Vec<AttentionMerge> },
/// Response to [`FrontendRequest::GetAttentionReport`].
#[worker(passthrough)]
AttentionReport { report: crate::AttentionReport },
/// Response to [`FrontendRequest::ListAutomationDedupSuppressions`].
#[worker(passthrough)]
AutomationDedupSuppressionsList { automation_id: String, suppressions: Vec<AutomationDedupSuppression> },
/// Response to [`FrontendRequest::GetAutomationOpenTaskCount`].
#[worker(passthrough)]
AutomationOpenTaskCount { automation_id: String, count: i64 },
/// Response to [`FrontendRequest::GetAutomation`].
#[worker(passthrough)]
AutomationResult {
    automation: Automation,
    /// Current open-task count for the automation, so the app need not follow up with `get_automation_open_task_count`.
    /// Absent on old engines; the app then keeps what it already has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    open_task_count: Option<i64>,
    /// Newest `automation_runs` row (uncollapsed, so `repeat_count` is
    /// `1`). Lets the app update a row's last-run summary in place
    /// instead of asking for the whole run history after every push.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_run: Option<AutomationRun>,
},
/// Response to [`FrontendRequest::ListAutomationRuns`].
#[worker(passthrough)]
AutomationRunsList { automation_id: String, runs: Vec<AutomationRun> },
/// Response to [`FrontendRequest::ListAutomations`].
#[worker(passthrough)]
AutomationsList {
    product_id: String,
    automations: Vec<Automation>,
    /// Open-task count keyed by automation id, batched in the same
    /// round-trip via a correlated subquery. Absent (empty map) on old
    /// engines that do not populate this field.
    #[serde(default)]
    open_task_counts: std::collections::HashMap<String, i64>,
    /// Newest `automation_runs` row keyed by automation id, for the
    /// automations that have fired. Batched here so the sidebar can show
    /// each row's last-run summary without the app fetching the whole run
    /// history of every automation, hidden or not. Absent (empty map) on
    /// old engines.
    #[serde(default)]
    last_runs: std::collections::HashMap<String, AutomationRun>,
},
/// Response to [`FrontendRequest::SetAutomationPaused`] and
/// [`FrontendRequest::GetAutomationState`]. Carries the current
/// automation-pause state and, when paused, the epoch-seconds
/// timestamp at which it was set. Independent of
/// [`FrontendEvent::DispatchStateResult`] — see
/// [`FrontendRequest::SetAutomationPaused`] for the scope.
#[worker(passthrough)]
AutomationStateResult {
    paused: bool,
    /// Epoch seconds when automation was paused. `None` when `paused = false`.
    #[serde(skip_serializing_if = "Option::is_none")]
    paused_since_epoch_s: Option<u64>,
    /// Why automation is paused. `None` when `paused = false` —
    /// resuming always clears the stored reason. Always `Some` while
    /// paused; see [`FrontendRequest::SetAutomationPaused`] for why the
    /// engine cannot enter a paused state without one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
},
/// Response to [`FrontendRequest::ListAutomationTasks`].
#[worker(passthrough)]
AutomationTasksList { automation_id: String, tasks: Vec<Task> },
#[worker(passthrough)]
CandidatesList { product_id: String, candidates: Vec<crate::CandidateDetails> },
/// Durable capture-job view. Host identity and credentials are omitted.
#[worker(transform = capture_job)]
CaptureJob { job: crate::CaptureJobView },
/// One bounded result-download chunk.
#[worker(passthrough)]
CaptureResultChunk { chunk: crate::CaptureResultChunk },
#[worker(passthrough)]
ChoresList { product_id: String, chores: Vec<Task> },
/// Response to [`FrontendRequest::GetCiBudget`].
#[worker(passthrough)]
CiBudget { budget: CiBudgetSnapshot },
#[worker(passthrough)]
CiJobLog { log: crate::CiJobLogExcerpt },
/// Response to [`FrontendRequest::GetCiRemediation`]: a single
/// `ci_remediations` row by id.
#[worker(passthrough)]
CiRemediation { attempt: crate::CiRemediation },
/// Response to [`FrontendRequest::ListCiRemediations`]: the
/// filtered set of `ci_remediations` rows, ordered freshest-first.
#[worker(passthrough)]
CiRemediationsList { attempts: Vec<crate::CiRemediation> },
#[worker(passthrough)]
CodexSolPercentage { percentage: u8 },
/// Reply to `comments_banner_state`.
#[worker(passthrough)]
CommentsBannerState {
    artifact_kind: String,
    artifact_id: String,
    #[serde(flatten)]
    state: crate::CommentsBannerState,
},
/// Reply to [`FrontendRequest::CommentsGet`]: one comment with its
/// thread entries and full answer-agent-run history (the shape
/// `boss comment show` / `bossctl comments show` print).
#[worker(passthrough)]
CommentsGetResult {
    comment: WorkComment,
    thread_entries: Vec<CommentThreadEntry>,
    answer_agent_runs: Vec<AnswerAgentRun>,
},
/// Reply to `comments_list`. Each comment carries its thread entries and
/// whether an answer-agent run is currently in flight for it — design
/// `comment-triggered-document-revisions.md` §"UI / thread behavior".
#[worker(passthrough)]
CommentsList { artifact_kind: String, artifact_id: String, comments: Vec<CommentWithThread> },
/// Response to [`FrontendRequest::GetConditions`]: live engine-known
/// operational conditions and whether `current_conditions_feed` is enabled.
#[worker(passthrough)]
ConditionsResult { enabled: bool, conditions: Vec<crate::health_wire::EngineCondition> },
/// Response to [`FrontendRequest::GetConflictHotspots`].
#[worker(passthrough)]
ConflictHotspots { report: ConflictHotspotReport },
/// Response to [`FrontendRequest::GetConflictResolution`]: a single
/// row by id.
#[worker(passthrough)]
ConflictResolution { attempt: crate::ConflictResolution },
/// Response to [`FrontendRequest::ListConflictResolutions`]: the
/// filtered set of rows, ordered freshest-first.
#[worker(passthrough)]
ConflictResolutionsList { attempts: Vec<crate::ConflictResolution> },
/// Reply for [`FrontendRequest::GetConflictRules`]: the per-path conflict
/// rules the engine is configured with (empty when none are configured),
/// and whether the resolver should repair a divergent jj change before it
/// resolves (the `conflict_divergence_repair` kill switch; an engine that
/// predates the field leaves it at its default, on).
#[worker(passthrough)]
ConflictRulesResult {
    rules: ConflictRulesView,
    #[serde(default = "crate::types::default_true")]
    repair_divergence: bool,
},
/// Reply for [`FrontendRequest::GetCoordinatorConversation`]: a redacted,
/// fenced page of recent interactive coordinator conversation entries.
#[worker(passthrough)]
CoordinatorConversationResult { page: crate::CoordinatorConversationPage },
/// Reply for [`FrontendRequest::ListCoordinatorGuidance`]: one entry
/// per product asked about, each carrying the explicit state of its
/// `BOSS_COORDINATOR.md` and the commit sha it was resolved at.
#[worker(passthrough)]
CoordinatorGuidanceList { guidance: Vec<CoordinatorGuidanceView> },
/// Reply for [`FrontendRequest::VerifyCoordinatorResetRequest`].
#[worker(passthrough)]
CoordinatorResetRequestStatus { pending: bool },
/// Response to [`FrontendRequest::GetCostWindowReport`].
#[worker(passthrough)]
CostWindowReport { report: crate::WindowCostReport },
/// Response to [`FrontendRequest::GetDecision`].
#[worker(passthrough)]
DecisionResult { decision: Decision },
/// Response to [`FrontendRequest::ListDecisions`].
#[worker(passthrough)]
DecisionsList { product_id: String, decisions: Vec<Decision> },
#[worker(passthrough)]
DeferredScopeAttentionsList { product_id: String, items: Vec<DeferredScopeAttention> },
/// Engine confirms a dependency edge has been added. Returns the
/// row that was inserted (or the existing row if the call was an
/// idempotent re-add).
#[worker(passthrough)]
DependencyAdded { edge: WorkItemDependency },
/// Resolved edge listing — same shape as
/// [`FrontendEvent::DependencyList`] but each side carries the peer's
/// status and name already joined in.
#[worker(passthrough)]
DependencyDetail { detail: WorkItemDependencyDetail },
/// Edge listing for a single work item, with prerequisites and
/// dependents in two parallel lists.
#[worker(passthrough)]
DependencyList { view: WorkItemDependencyView },
/// Engine confirms a dependency edge has been removed (or that no
/// matching edge existed to begin with — also a success).
#[worker(passthrough)]
DependencyRemoved {
    dependent_id: String,
    prerequisite_id: String,
    relation: String,
    removed: bool,
},
/// Response to [`FrontendRequest::SetDispatchConcurrency`] and
/// [`FrontendRequest::GetDispatchConcurrency`]. `limit` is the current
/// effective interactive-pool concurrency cap; `max` is the hard
/// ceiling (`MAX_WORKER_POOL_SIZE`) any requested value clamps to.
/// `clamped_from` is `Some(requested)` when the most recent `Set` call
/// asked for more than `max` and got rounded down; always `None` on a
/// `Get` or an unclamped `Set`.
#[worker(passthrough)]
DispatchConcurrencyResult {
    limit: usize,
    max: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    clamped_from: Option<usize>,
},
/// Response to [`FrontendRequest::GetDispatchFocus`] and
/// [`FrontendRequest::UpdateDispatchFocus`]: the focus set as it stands
/// after the request, and how many ready executions it is holding.
#[worker(passthrough)]
DispatchFocusResult { focus: DispatchFocusState },
/// Response to [`FrontendRequest::SetDispatchPaused`] and
/// [`FrontendRequest::GetDispatchState`]. Carries the current pause state
/// and, when paused, the epoch-seconds timestamp at which it was set.
#[worker(passthrough)]
DispatchStateResult {
    paused: bool,
    /// Epoch seconds when dispatch was paused. `None` when `paused = false`.
    #[serde(skip_serializing_if = "Option::is_none")]
    paused_since_epoch_s: Option<u64>,
    /// Whether the pause exempts `pr_review` executions (operator pause); `false` for a breaker pause.
    #[serde(default)]
    reviews_exempt: bool,
    /// Why dispatch is paused. `None` when `paused = false` — resuming
    /// always clears the stored reason. Always `Some` while paused;
    /// see [`FrontendRequest::SetDispatchPaused`] for why the engine
    /// cannot enter a paused state without one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    /// What the pause holds. `None` when `paused = false`. Always
    /// consistent with `reviews_exempt` (`NewWork` iff exempt); carried
    /// separately so a client names the scope instead of inferring it
    /// from a boolean.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scope: Option<DispatchPauseScope>,
    /// Who paused: `"operator"` or `"breaker"`. `None` when
    /// `paused = false`. Separate from `scope` so an operator all-spawns
    /// hold is not mistaken for the circuit breaker's pause.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    origin: Option<String>,
},
#[worker(passthrough)]
DoneHistoryPage { page: crate::DoneHistoryPage },
/// Response to [`FrontendRequest::GetDriverQuotaUsage`]. Carries one
/// entry per implemented driver — each either a provider-reported
/// figure or a typed failure, never a blank that reads as headroom.
#[worker(passthrough)]
DriverQuotaUsageResult { snapshot: DriverQuotaSnapshot },
/// Response to [`FrontendRequest::SetDriverTrafficSplit`],
/// [`FrontendRequest::GetDriverTrafficSplit`],
/// [`FrontendRequest::SetDriverTrafficLevel`], and
/// [`FrontendRequest::PreviewDriverTrafficLevel`], and published on
/// `TOPIC_DRIVER_TRAFFIC_SPLIT` to subscribed sessions whenever the
/// configured split or quota availability changes (a set that changes
/// nothing publishes nothing). `split` is the stored configured split; its six shares sum to
/// exactly 100 and a 0% share is off. Flattened [`DriverEffectiveRouting`]
/// and [`DriverTrafficLevelsStatus`] fields are additive: older payloads omit them.
/// A preview reply sets `preview` and must not be treated as confirmed.
#[worker(passthrough)]
DriverTrafficSplitResult {
    split: DriverTrafficSplit,
    #[serde(flatten, default)]
    routing: DriverEffectiveRouting,
    #[serde(flatten, default)]
    levels: DriverTrafficLevelsStatus,
},
/// Response to [`FrontendRequest::ListEditorialActions`]: the audit
/// rows for the product, ordered freshest-first.
#[worker(passthrough)]
EditorialActionsList { product_id: String, actions: Vec<EditorialAction> },
/// Response to [`FrontendRequest::EvaluateEditorialRules`]: the
/// outcome of running the product's rules against the supplied body.
/// `decision` is `"allow"`, `"rewrite"`, or `"deny"`. `findings`
/// lists human-readable descriptions of every triggered rule.
/// `rewritten_body` is present (and differs from the input) when
/// `decision == "rewrite"`.
#[worker(passthrough)]
EditorialRulesEvaluated {
    product_id: String,
    decision: String,
    findings: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rewritten_body: Option<String>,
},
/// Response to [`FrontendRequest::ListEngineAttempts`]: the
/// projected and merged row set, ordered freshest-first across the
/// three attempt subsystems.
///
/// `background_work` is empty unless the request set
/// `include_background_work` — additive and backward-compatible,
/// so existing callers keep reading identically. When populated it
/// is ordered independently of `attempts`: known starts oldest
/// first, then items without a start ordered by `source_id`. There
/// is no separate `visible_count` field: `background_work.len()` is
/// the badge count by construction, so the app reads the array
/// length verbatim rather than a second field that could desync.
/// See
/// `background-task-visibility-toolbar-affordance-for-engine-background-work.md`.
#[worker(passthrough)]
EngineAttemptsList {
    attempts: Vec<EngineAttemptListEntry>,
    #[serde(default)]
    background_work: Vec<BackgroundWorkItem>,
},
/// Reply for [`FrontendRequest::GetExecutionLaunchPrompt`]. `prompt` is
/// present only when `state` is `recorded`.
#[worker(passthrough)]
ExecutionLaunchPrompt {
    execution_id: String,
    state: LaunchPromptState,
    launch: Option<LaunchPromptSummary>,
    prompt: Option<String>,
},
#[worker(passthrough)]
ExecutionQueryResult { result: crate::ExecutionQueryResult },
#[worker(transform = execution_result)]
ExecutionResult { execution: WorkExecution },
#[worker(transform = executions_list)]
ExecutionsList { work_item_id: Option<String>, executions: Vec<WorkExecution> },
/// Rendered transcript for an execution. Segments are ordered by
/// `seq` (conversation order). `is_live` is true when the execution
/// is still running; `complete` is the inverse. The app renders
/// segments lazily — one segment at a time — to avoid building a
/// full MarkdownUI AST for the entire document.
#[worker(passthrough)]
ExecutionTranscriptResult {
    execution_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    run_id: Option<String>,
    segments: Vec<TranscriptSegment>,
    /// True when the execution status is still running / waiting_human.
    is_live: bool,
    /// True when the execution has a terminal status (complement of `is_live`).
    complete: bool,
},
/// The transcript file for an execution is unavailable — the
/// worker may never have started a Claude Code session, the JSONL
/// was rotated or GC'd, or no `transcript_path` row was ever
/// recorded. `reason` is a human-readable explanation.
#[worker(passthrough)]
ExecutionTranscriptUnavailable {
    execution_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    run_id: Option<String>,
    reason: String,
},
/// Response to [`FrontendRequest::GetExperimentOutcomes`].
#[worker(passthrough)]
ExperimentOutcomesReport { report: crate::ExperimentOutcomesReport },
/// Response to [`FrontendRequest::ListFeatureFlags`]: a snapshot
/// of every registered engine feature flag plus its current
/// effective value, and the live experiment-state listing computed
/// from the engine's registry. Order is registry order so the debug
/// pane renders flags in a stable, predictable sequence.
#[worker(passthrough)]
FeatureFlagsList {
    flags: Vec<FeatureFlagSnapshot>,
    #[serde(default)]
    experiments: Vec<ExperimentListEntry>,
},
/// Response to [`FrontendRequest::GetFindingDispositionReport`].
#[worker(passthrough)]
FindingDispositionReport { report: crate::FindingDispositionReport },
#[worker(passthrough)]
GatekeeperDigest { digest: crate::GatekeeperDigest },
#[worker(passthrough)]
GatekeeperEvent { detail: crate::GatekeeperEventDetail },
/// Response to [`FrontendRequest::GetGatekeeperPrFile`].
#[worker(passthrough)]
GatekeeperPrFilePage { page: crate::GatekeeperPrFilePage },
/// Pushed whenever the GitHub OAuth auth state changes — in
/// response to [`FrontendRequest::GitHubAuthStatus`] and
/// proactively as the device-flow poll loop advances. The UI
/// renders whatever state the engine pushes without polling.
#[worker(passthrough)]
GitHubAuthState { state: GitHubAuthStateDto },
/// Response to [`FrontendRequest::GetHost`] or
/// [`FrontendRequest::AddHost`]: one host with all capabilities.
#[worker(passthrough)]
HostResult { host: HostSnapshot },
/// Response to [`FrontendRequest::ListHosts`]: every registered
/// host (including `local`) with its capabilities.
#[worker(passthrough)]
HostsList { hosts: Vec<HostSnapshot> },
/// Response to [`FrontendRequest::CreateIdea`].
#[worker(passthrough)]
IdeaCreated { idea: Idea },
/// Response to [`FrontendRequest::DeleteIdea`].
#[worker(passthrough)]
IdeaDeleted { idea_id: String },
/// Response to [`FrontendRequest::GraduateIdea`]. Exactly one of
/// `chore` / `project` is `Some`, matching the request's `target`.
/// Boxed: an inline `Task` / `Project` here would make this variant far
/// larger than its siblings (clippy::large_enum_variant) — serializes
/// identically. See [`FrontendEvent::AttentionItemConverted`] for the
/// same pattern.
#[worker(passthrough)]
IdeaGraduated {
    idea: Idea,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    chore: Option<Box<Task>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    project: Option<Box<Project>>,
},
/// Response to [`FrontendRequest::GetIdea`].
#[worker(passthrough)]
IdeaResult { idea: Idea },
/// Response to [`FrontendRequest::ListIdeas`].
#[worker(passthrough)]
IdeasList { product_id: String, ideas: Vec<Idea> },
/// Response to [`FrontendRequest::UpdateIdea`].
#[worker(passthrough)]
IdeaUpdated { idea: Idea },
/// One-shot diagnostic snapshot of the live-status pipeline, in
/// response to [`FrontendRequest::DebugLiveStatusPipeline`]. The
/// full shape is documented on [`crate::LiveStatusDebugReport`].
#[worker(passthrough)]
LiveStatusDebugReportEvent { report: crate::LiveStatusDebugReport },
/// Snapshot of which slots currently have the live-status
/// summarizer disabled. The UI uses this to render the toggle
/// state on the Agents-tab worker row.
#[worker(passthrough)]
LiveStatusDisabledSlotsList { slot_ids: Vec<u8> },
/// Response to [`FrontendRequest::GetMergeClickHistory`].
#[worker(passthrough)]
MergeClickHistory { report: crate::MergeClickHistoryReport },
/// Response to [`FrontendRequest::GetNonBlockingReviewFindings`]:
/// structured selectable findings, per-finding routing state, destination
/// summaries, and whether the runtime kill switch allows routing mutations.
#[worker(passthrough)]
NonBlockingReviewFindingsResult {
    work_item_id: String,
    chain_root_id: String,
    verdict_id: String,
    head_sha: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pr_url: Option<String>,
    routing_enabled: bool,
    total_count: u32,
    routed_count: u32,
    remaining_count: u32,
    findings: Vec<SelectableReviewFinding>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    destinations: Vec<NonBlockingFindingDestination>,
},
/// Response to [`FrontendRequest::GetOffsiteBackup`] and
/// [`FrontendRequest::SetOffsiteBackup`]: the persisted off-machine
/// backup configuration.
#[worker(passthrough)]
OffsiteBackupSettings {
    #[serde(flatten)]
    settings: crate::OffsiteBackupSettings,
},
#[worker(passthrough)]
OperatorQuestionsList { questions: Vec<crate::OperatorQuestionRecord> },
/// Response to [`FrontendRequest::ListPlannerRuns`]: every
/// `planner_runs` audit row for the project, newest first, plus the latest
/// stored project plan and its editorial review state when present.
#[worker(passthrough)]
PlannerRunsList {
    project_id: String,
    runs: Vec<crate::PlannerRun>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    project_plan: Option<crate::ProjectPlanRecord>,
},
/// Reply for [`FrontendRequest::GetPrBody`]: the caller's own PR's body
/// as Boss snapshotted it at the start of this execution's run.
#[worker(passthrough)]
PrBodyResult { body: PrBodyView },
/// Response to [`FrontendRequest::GetProductDesignDoc`]: one
/// document's body, or the reason it could not be read. The
/// `(repo, path, ref)` triple is echoed so the reader pane can
/// confirm the reply matches the document it is currently showing
/// and drop a late reply for a previous selection.
#[worker(passthrough)]
ProductDesignDocContent {
    repo_remote_url: String,
    path: String,
    git_ref: String,
    content: DesignDocContent,
},
/// Response to [`FrontendRequest::ListProductDesignDocs`]: the
/// markdown listing at HEAD of the product's repo, or the
/// classified reason there isn't one. `product_id` is echoed so a
/// client that switched products mid-flight can discard a reply
/// for the product it is no longer showing.
#[worker(passthrough)]
ProductDesignDocsList { product_id: String, state: DesignDocTreeState },
#[worker(passthrough)]
ProductsList { products: Vec<Product> },
/// Response to [`FrontendRequest::ResolveProjectDesignDoc`]: the
/// resolved pointer state for a single project. Carried inline
/// (not flattened) so the kanban can deserialise straight into a
/// `ResolveProjectDesignDocOutput` without going through the
/// envelope.
#[worker(passthrough)]
ProjectDesignDocResolved { output: ResolveProjectDesignDocOutput },
#[worker(passthrough)]
ProjectsList { product_id: String, projects: Vec<Project> },
#[worker(passthrough)]
ProjectTasksReordered { project_id: String, task_ids: Vec<String> },
/// Response to [`FrontendRequest::ListProposals`]: every proposal filed
/// against `work_item_id` across all its executions, newest first, with
/// dispositions attached. `work_item_id` echoes the scope the engine
/// derived from the caller's attributed execution.
#[worker(passthrough)]
ProposalsList { work_item_id: String, proposals: Vec<WorkerProposal> },
/// Response to [`FrontendRequest::GetQuotaCalibration`]. Every weight in
/// it is an engine estimate, never a provider figure.
#[worker(passthrough)]
QuotaCalibrationResult { report: crate::QuotaCalibrationReport },
/// Response to [`FrontendRequest::SetReviewDrivers`] and
/// [`FrontendRequest::GetReviewDrivers`], and published on
/// `TOPIC_REVIEW_DRIVERS` to subscribed sessions after a successful set.
/// `current` is the stored pair; `eligible` is the sorted list of
/// review-capable drivers that may occupy a slot.
#[worker(passthrough)]
ReviewDriversResult { current: ReviewDrivers, eligible: Vec<String> },
/// Response to [`FrontendRequest::GetReviewGuideContent`]. `content` is
/// `None` when `version_id` does not resolve to a stored version.
/// `version_id` is echoed from the request (even on a `None` result) so
/// the client can drop a reply for a version it has since navigated
/// away from — its own response-identity guard — rather than
/// misapplying a stale "not found" to whatever it is showing now.
#[worker(passthrough)]
ReviewGuideContent { version_id: String, content: Option<ReviewGuideVersion> },
/// Response to [`FrontendRequest::GetReviewGuideSummary`]. `None` when
/// no comparison has been captured for this root task yet — distinct
/// from an unknown/deleted root task, which replies `WorkError`.
#[worker(passthrough)]
ReviewGuideSummary { summary: Option<crate::ReviewGuideSummary> },
/// Response to [`FrontendRequest::GetReviewYieldReport`].
#[worker(passthrough)]
ReviewYieldReport { report: crate::ReviewYieldReport },
#[worker(passthrough)]
RevisionsList { product_id: String, revisions: Vec<Task> },
/// Response to [`FrontendRequest::GetRunHistory`].
#[worker(passthrough)]
RunHistory { report: crate::RunsListReport },
#[worker(transform = run_result)]
RunResult { run: WorkRun },
#[worker(transform = runs_list)]
RunsList { execution_id: String, runs: Vec<WorkRun> },
/// Trailing transcript chunk for a run. `lines` are the raw JSONL
/// lines the engine read off the recorded transcript path
/// (newest-last), verbatim in the producing driver's own dialect —
/// callers that render text/markdown must normalize them through
/// `driver` first (see `boss_engine::driver_transcript`) rather than
/// assuming the Claude/Codex schema every raw line matches. `truncated`
/// is set when the file had more lines than were returned. `driver` is
/// the slug that governed the run (e.g. `"claude"`, `"codex"`,
/// `"grok"`), or `None` when it could not be resolved.
#[worker(passthrough)]
RunTranscriptTail {
    run_id: String,
    transcript_path: String,
    lines: Vec<String>,
    truncated: bool,
    driver: Option<String>,
},
/// Response to [`FrontendRequest::GetSelectedProduct`]: what the
/// engine knows about the Boss UI's product chooser, including the
/// specific reason when it knows nothing. Flattened, so the JSON is
/// `{"type":"selected_product_result","status":"selected",…}` —
/// `status` is the field a caller branches on, never an inferred
/// default.
#[worker(passthrough)]
SelectedProductResult {
    #[serde(flatten)]
    state: SelectedProductState,
},
/// Response to [`FrontendRequest::GetSettings`]: a snapshot of every
/// registered per-installation setting and its current value.
#[worker(passthrough)]
SettingsList {
    settings: Vec<SettingSnapshot>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    string_settings: Vec<StringSettingSnapshot>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    int_settings: Vec<IntSettingSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    coordinators: Option<CoordinatorsConfigSnapshot>,
},
#[worker(passthrough)]
SolComparisonReport { report: crate::SolComparisonReport },
/// Response to [`FrontendRequest::GetStuckReport`].
#[worker(passthrough)]
StuckReport { report: crate::StuckReport },
/// Reply for [`FrontendRequest::ListTaskFieldAudit`].
#[worker(passthrough)]
TaskFieldAuditList { work_item_id: String, rows: Vec<crate::TaskFieldAuditRow> },
/// Reply for [`FrontendRequest::GetTaskRuntime`]. Carries the
/// engine's view of the currently dispatched (or most-recent)
/// execution and run for one work item. Fields are `None` when no
/// execution exists yet.
#[worker(passthrough)]
TaskRuntimeResult { runtime: TaskRuntime },
#[worker(passthrough)]
TasksList { product_id: String, project_id: Option<String>, tasks: Vec<Task> },
/// Response to [`FrontendRequest::GetTokenUsageRows`].
#[worker(passthrough)]
TokenUsageRows { report: crate::TokenUsageRowsReport },
/// Response to [`FrontendRequest::GetTokenUsageSeries`].
#[worker(passthrough)]
TokenUsageSeries { report: crate::TokenUsageSeriesReport },
/// Response to [`FrontendRequest::GetTokenUsageStageBreakdown`].
#[worker(passthrough)]
TokenUsageStageBreakdown { report: crate::TokenUsageStageBreakdownReport },
/// Response to [`FrontendRequest::GetTopCostConsumers`].
#[worker(passthrough)]
TopCostConsumers { report: crate::TopCostReport },
/// Reply to [`FrontendRequest::TrunkSetToken`] / [`FrontendRequest::TrunkStatus`].
/// `source` is `"env"` / `"keychain"` when `configured` is `true`, `None`
/// otherwise. `queue_check` is the live `getQueue` smoke-check outcome —
/// `None` when no token is configured, or when there is no
/// `trunk_queue`-mechanism product yet to probe against (`note` explains
/// which).
#[worker(passthrough)]
TrunkStatus {
    configured: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    queue_check: Option<TrunkQueueCheckDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    note: Option<String>,
},
/// Reply for [`FrontendRequest::GetWorkerContext`]: the sanitized
/// one-call bundle for the caller's own work item, resolved from its
/// attributed execution. Boxed: an inline `WorkerContextBundle` here
/// would make this variant far larger than its siblings
/// (clippy::large_enum_variant) — serializes identically.
#[worker(passthrough)]
WorkerContextResult { bundle: Box<WorkerContextBundle> },
/// Reply for [`FrontendRequest::WorkerConversation`].
#[worker(passthrough)]
WorkerConversation { run_id: String, view: Box<WorkerConversationView> },
/// Response to [`FrontendRequest::GetWorkItemCostReport`].
#[worker(passthrough)]
WorkItemCostReport { report: crate::TaskCostReport },
#[worker(passthrough)]
WorkItemCreated { item: WorkItem },
/// Response to [`FrontendRequest::GetWorkItemHistory`].
#[worker(passthrough)]
WorkItemHistory { history: Box<crate::WorkItemHistory> },
#[worker(passthrough)]
WorkItemResult { item: WorkItem },
/// Reply for [`FrontendRequest::FindWorkItemsByPr`]. `matches` carries
/// one entry per work item whose `pr_url` resolves to `pr_number`
/// (across all kinds and products); each entry bundles the revisions
/// in that PR's chain. An empty `matches` means no work item is bound
/// to the PR; more than one entry means the PR number is ambiguous
/// across repos.
#[worker(passthrough)]
WorkItemsByPrResult { pr_number: i64, matches: Vec<PrWorkItemMatch> },
#[worker(passthrough)]
WorkItemUpdated { item: WorkItem },
#[worker(passthrough)]
WorkRepositoryUrls { product_id: String, urls: Vec<String> },
/// Reply for [`FrontendRequest::GetWorkRuntimePatch`]: the named cards
/// (and their revision-chain relatives) re-read without a board
/// assembly. `absent` lists requested ids that are not live cards of
/// `product_id`; a consumer treats any as a structural change.
#[worker(passthrough)]
WorkRuntimePatch {
    product_id: String,
    items: Vec<WorkRuntimePatchItem>,
    #[serde(default)]
    absent: Vec<String>,
},
#[worker(transform = work_tree)]
WorkTree {
    product: Product,
    projects: Vec<Project>,
    tasks: Vec<Task>,
    chores: Vec<Task>,
    #[serde(default)]
    task_runtimes: Vec<TaskRuntime>,
    #[serde(default)]
    dependencies: Vec<WorkItemDependency>,
    #[serde(default)]
    ideas: Vec<Idea>,
    #[serde(default)]
    attention_items: Vec<WorkAttentionItem>,
    #[serde(default)]
    attention_groups: Vec<AttentionGroup>,
    #[serde(default)]
    attention_members: Vec<Attention>,
    #[serde(default)]
    planner_runs: Vec<crate::PlannerRunSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    done_sections: Vec<crate::DoneSectionSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    dependency_refs: Vec<crate::WorkItemReference>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    external_dependency_refs: Vec<crate::ExternalDependencyRef>,
},
/// Ordered board update, independent of global topic revisions.
#[worker(transform = work_tree_update)]
WorkTreeUpdate { update: crate::work_tree_delta::WorkTreeUpdate },
}
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn typed_reply_builders_keep_wire_defaults() {
        let typed = replies::DispatchStateResult::builder().paused(false).build();
        let legacy: FrontendEvent =
            serde_json::from_value(json!({"type":"dispatch_state_result", "paused":false})).unwrap();
        assert_eq!(
            serde_json::to_value(FrontendEvent::from(typed)).unwrap(),
            serde_json::to_value(legacy).unwrap()
        );
    }

    fn request_round_trip<R>(json: serde_json::Value)
    where
        R: RpcRequest + TryFrom<FrontendRequest, Error = Box<FrontendRequest>>,
    {
        let legacy: FrontendRequest = serde_json::from_value(json).unwrap();
        let expected = serde_json::to_vec(&legacy).unwrap();
        let typed = R::try_from(legacy).unwrap();
        assert_eq!(serde_json::to_vec(&typed.into()).unwrap(), expected);
    }

    #[test]
    fn typed_requests_keep_unit_named_flattened_and_tuple_wire_shapes() {
        request_round_trip::<ListProducts>(json!({"type":"list_products"}));
        request_round_trip::<ListIdeas>(json!({"type":"list_ideas", "product_id":"product"}));
        request_round_trip::<ListDependencies>(json!({"type":"list_dependencies", "work_item":"task"}));
        request_round_trip::<GetReviewYieldReport>(json!({
            "type":"get_review_yield_report", "since_epoch_s":1, "until_epoch_s":2,
        }));
    }

    #[test]
    fn typed_draft_reads_keep_worker_and_progression_denials() {
        for request in [
            GetIdea { id: "idea".into() }.into(),
            ListIdeas {
                product_id: "product".into(),
                status: None,
            }
            .into(),
        ] {
            let contract = request_contract(&request);
            assert_eq!(contract.worker, WorkerAccess::Coordinator);
            assert_eq!(contract.progression, ProgressionAccess::Deny);
            assert_eq!(background_read(&request), Some(true));
        }
        let request = CaptureStatus {
            run_id: "run".into(),
            request_id: "capture".into(),
        }
        .into();
        assert_eq!(request_contract(&request).worker, WorkerAccess::Allow);
        assert_eq!(request_contract(&request).progression, ProgressionAccess::Deny);
        assert_eq!(background_read(&request), Some(false));
        assert_eq!(background_read(&FrontendRequest::GetEngineVersion), None);
    }

    #[test]
    fn alternate_transcript_replies_and_wrong_reply_errors_keep_the_wire_payload() {
        let event: FrontendEvent = serde_json::from_value(json!({
            "type":"execution_transcript_unavailable", "execution_id":"execution", "reason":"not available",
        }))
        .unwrap();
        let expected = serde_json::to_vec(&event).unwrap();
        let reply = replies::ExecutionTranscriptReply::try_from(event).unwrap();
        assert_eq!(serde_json::to_vec(&FrontendEvent::from(reply)).unwrap(), expected);
        let event = FrontendEvent::WorkError {
            message: "unknown idea".into(),
        };
        let returned = replies::IdeasList::try_from(event.clone()).unwrap_err();
        assert_eq!(
            serde_json::to_vec(&returned).unwrap(),
            serde_json::to_vec(&event).unwrap()
        );
    }
}
