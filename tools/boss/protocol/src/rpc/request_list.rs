//! Request half of [`super`] `define_rpcs!` declarations.
//! Kept in its own file so `rpc` stays under the repo file-size limit.

macro_rules! rpc_request_list {
    ($($replies:tt)*) => {
        boss_protocol_macros::define_rpcs! {
        {
// Deferred work needs a proposal, not acceptance by its own author.
#[rpc(reply = WorkItemCreated, contract = ordered_replayable_human_only(WorkerAccess::Taxonomy, ProgressionAccess::Deny), background = false)]
/// Create a Backlog task from a candidate. Repeated acceptance returns the same task.
AcceptCandidate {
    id: String,
    /// Leave any project and create a standalone chore.
    #[serde(default)]
    no_project: bool,
    /// Place the task in this project instead of the origin's.
    #[serde(default)]
    project_id: Option<String>,
},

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

#[rpc(reply = WorkItemCreated, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Background coordinator only: add a human-driven gate (a new work
/// item only a person completes, named `name` with brief `brief`) as a
/// `blocks` prerequisite of `work_item_id`, in the same project, while
/// handling evaluating event `event_id`. The gate counts as the event's
/// one created item; resolving the event with an answer-less `answer`
/// outcome then parks the item behind it. Replies with
/// [`FrontendEvent::WorkItemCreated`] for the gate.
AddGatekeeperHumanGate {
    event_id: String,
    work_item_id: String,
    name: String,
    brief: String,
},

// Operator diagnostics, editorial evaluation and label resolution
// drive coordinator workflows, rather than exposing work-model reads.
#[rpc(reply = EffortAuditReport, contract = bulk_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Heuristic feedback-loop audit.
/// Aggregates recorded escalation events for `product_id`
/// against the §Q4 marker corpus and returns a snapshot report
/// of under-classification rates per marker. Read-only; backs
/// the `boss product audit-effort` CLI verb. `window_days`
/// trims the event set to a rolling window (events older than
/// `now - window` are excluded); `None` means "all recorded
/// events." Replies with [`FrontendEvent::EffortAuditReport`].
AuditProductEffort {
    product_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    window_days: Option<u32>,
},

// Capture status and watch are job-scoped reads.
#[rpc(reply = CaptureJob, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Deny), background = false)]
/// Worker → engine: read the durable state of a capture job this
/// execution owns. Host identity is omitted from the reply.
CaptureStatus { run_id: String, request_id: String },

#[rpc(reply = PredecessorCleared, contract = ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny), background = false)]
/// Operator-only recovery of a ready execution held on predecessor preservation.
ClearPredecessor {
    work_item_id: String,
    #[serde(default)]
    discard_predecessor_work: bool,
},

#[rpc(reply = CommentResult, contract = ordered_replayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// App/Boss only: approve once, returning the same revision on retries.
CommentsApproveEdit {
    entry_id: String,
    #[serde(default)]
    instruction: Option<String>,
},

// Comment reads include the thread a revision/answer worker must read.
#[rpc(reply = CommentsBannerState, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
/// Read-only summary of the `[Revise]` banner's state for an
/// artifact: `{ revisable, unresolved_count, in_revision_count,
/// doc_kind }`. A small companion read to `CommentsList` that lets a
/// client render the banner without loading every comment. Design:
/// `tools/boss/docs/designs/comment-triggered-document-revisions.md`
/// §"2d. Banner state on the comment read path".
CommentsBannerState { artifact_kind: String, artifact_id: String },

// Creating, dismissing and editing comments drives the operator's workflow.
#[rpc(reply = CommentResult, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Create an `active` comment on an artifact. Returns the row.
CommentsCreate {
    /// Required for pr_review_guide artifacts; absent for existing documents.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    guide_version_id: Option<String>,
    #[serde(flatten)]
    input: CreateCommentInput,
},

#[rpc(reply = CommentResult, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Soft-dismiss: transition a comment to `resolved`.
CommentsDismiss {
    comment_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    actor: Option<String>,
},

#[rpc(reply = CommentResult, contract = ordered_replayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// App/Boss only: retain the proposal history without actionable controls.
CommentsDismissEdit {
    entry_id: String,
},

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

// The answer handler binds comment and run to the caller's execution.
#[rpc(reply = CommentResult, contract = ordered_unreplayable(WorkerAccess::Allow, ProgressionAccess::Deny), background = false)]
/// Post the read-only answer agent's reply and optional structured edit.
/// The engine binds `run_id` to the caller's execution and comment, then
/// atomically completes the run and appends the answer. Only an `answering`
/// comment transitions to `answered`; late answers retain their thread entry.
/// Invalid proposals and duplicate local replies return `WorkError`.
CommentsPostAnswer {
    run_id: String,
    body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    proposed_edit: Option<crate::ProposedEditInput>,
},

#[rpc(reply = CommentResult, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Human-authored follow-up on an answered question. Other statuses return
/// `WorkError`; replies while answering are not queued. Appends an operator
/// thread entry, transitions `answered → awaiting_followup`, then classifies
/// the accumulated conversation off the request's critical path. Questions
/// re-enter `answering`; revisions become `active` and carry the thread into
/// the next revision directive.
CommentsPostFollowup {
    comment_id: String,
    body: String,
    author: String,
},

// Grounded review dispositions are bound to the caller's revision run.
#[rpc(reply = CommentResult, contract = ordered_unreplayable(WorkerAccess::Allow, ProgressionAccess::Deny), background = false)]
/// Worker-callable: record a grounded per-comment outcome for a
/// guide-feedback revision. The target revision is the caller's own
/// `BOSS_RUN_ID` (`work_executions.id`); the comment must be claimed
/// by that revision. Replies with [`FrontendEvent::CommentResult`].
CommentsRecordGuideOutcome {
    run_id: String,
    comment_id: String,
    disposition: GuideCommentDisposition,
    body: String,
    #[serde(default)]
    request_regeneration: bool,
},

#[rpc(reply = CommentsResolved, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Resolve every active comment on an artifact against the renderer's
/// current plain-text projection. The engine runs the
/// `TextQuoteSelector` resolver, persists fuzzy re-anchors (setting
/// `last_resolved_with = 'fuzzy'`) and flips unresolvable comments to
/// `orphaned`, then returns each comment with its [`CommentResolution`].
CommentsResolve {
    #[serde(default)]
    guide_version_id: Option<String>,
    artifact_kind: String,
    artifact_id: String,
    /// The doc's current rendered plain-text projection.
    plain_text: String,
    #[serde(default)]
    plain_text_projection_version: i64,
},

#[rpc(reply = CommentsReviseDocResult, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Batch-address every unaddressed `revision` comment
/// on a design/investigation-owned `pr_doc` artifact or a
/// `pr_review_guide` series: creates a revision (open PR) or, for
/// documents only, a chore (merged/closed/no-PR) — the `[Revise]` /
/// **Revise PR** banner action. App-or-Boss tier. Replies with
/// [`FrontendEvent::CommentsReviseDocResult`]. Design:
/// `tools/boss/docs/designs/comment-triggered-document-revisions.md`
/// §"Buckets 1 & 3" and `automatic-pr-review-guides.md`
/// §"Comments target the implementation".
CommentsReviseDoc {
    #[serde(flatten)]
    input: ReviseDocInput,
},

#[rpc(reply = CommentResult, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Manually reclassify a comment's intent (sidebar intent badge).
/// Sets `intent_overridden_by = 'user'` and re-runs routing from the new
/// intent's entry point — the override doubles as the classification,
/// so no re-classification LLM call is triggered. Comment-intent-
/// classification design § "Misclassification / override".
CommentsSetIntent {
    comment_id: String,
    /// `revision` | `question`.
    intent: String,
},

#[rpc(reply = CommentResult, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// General status transition (`active` / `resolved` / `orphaned`).
/// Re-activation is accepted; hard delete is not exposed.
CommentsSetStatus {
    comment_id: String,
    status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    actor: Option<String>,
},

#[rpc(reply = CommentResult, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Renderer callback after a fuzzy re-resolve: persists the new anchor
/// coordinates so subsequent loads exact-match. Records the fuzzy
/// outcome on the row.
CommentsUpdateAnchor {
    comment_id: String,
    anchor: CommentAnchor,
    new_doc_version: String,
    #[serde(default)]
    plain_text_projection_version: i64,
},

// Consolidated CLI/coordinator threads RPC: read operations use the
// bulk lane and are replay-safe; mutations stay ordered and
// unreplayable. Refused to Worker and Progression here and to
// BackgroundCoordinator in background_confinement.rs.
#[rpc(reply = CoordinatorThreadsResult, contract = match operation {
            CoordinatorThreadsOperation::List { .. } | CoordinatorThreadsOperation::Show { .. } => {
                bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny)
            }
            CoordinatorThreadsOperation::Tag { .. }
            | CoordinatorThreadsOperation::Untag { .. }
            | CoordinatorThreadsOperation::Rename { .. }
            | CoordinatorThreadsOperation::Close { .. }
            | CoordinatorThreadsOperation::Reopen { .. } => {
                ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny)
            }
        }, background = false, bind = operation)]
/// Interactive coordinator and human-terminal thread operations (`boss
/// coordinator thread`). The operation sits flat beside `type` under `op`;
/// see [`CoordinatorThreadsOperation`]. Refused to `Worker`, `Progression`,
/// and `BackgroundCoordinator`. Replies with
/// [`FrontendEvent::CoordinatorThreadsResult`].
CoordinatorThreads {
    #[serde(flatten)]
    operation: CoordinatorThreadsOperation,
},

#[rpc(reply = AutomationCreated, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Create a new automation for a product. Replies with
/// [`FrontendEvent::AutomationCreated`] on success.
CreateAutomation {
    #[serde(flatten)]
    input: CreateAutomationInput,
},

// Triage creates stay direct and provenance-checked; only outcome
// declarations are mediated (design §"Risks / open questions").
#[rpc(reply = WorkItemCreated, contract = ordered_unreplayable(WorkerAccess::Allow, ProgressionAccess::Deny), background = false)]
/// Create a single maintenance task produced by an automation's triage
/// phase. Called by the triage agent via
/// `boss task create --automation <A-id>`. The engine resolves the
/// automation, transactionally re-checks its open-task cap (the
/// backstop against a misbehaving agent fanning out multiple tasks),
/// stamps `tasks.source_automation_id`, inherits the automation's repo,
/// and — because the produced task is `autostart` — requests its
/// execution (which the dispatcher routes to the automations pool).
/// Replies with [`FrontendEvent::WorkItemCreated`] on success, or
/// [`FrontendEvent::WorkError`] when the automation is unknown, the
/// open-task cap is already reached, or the pre-file dedup gate
/// (investigation `automation-duplicate-work-2026-07-14.md` §4 Layer 1)
/// suppresses the create as a likely duplicate of an already-open
/// automation-sourced task.
///
/// `target_files` / `target_symbols` are the files/symbols the triage
/// agent declares this task will touch (`--target-file`/
/// `--target-symbol`, repeatable). Stored in `task_targets` and used by
/// the dedup gate; empty is allowed (an undeclared candidate is never
/// gated) but weakens the gate for every automation on this product.
CreateAutomationTask {
    automation_id: String,
    name: String,
    description: Option<String>,
    #[serde(default)]
    target_files: Vec<String>,
    #[serde(default)]
    target_symbols: Vec<String>,
},

#[rpc(reply = DecisionCreated, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Record a product-scoped decision (`wontfix` / `decided`).
/// Replies with [`FrontendEvent::DecisionCreated`].
/// Design: retire-the-coordinator-s-memory T-B2-decision.
CreateDecision {
    #[serde(flatten)]
    input: CreateDecisionInput,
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

// Operator controls over automations, attentions and work items.
#[rpc(reply = AutomationDeleted, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Permanently delete an automation and its run history.
/// Replies with [`FrontendEvent::AutomationDeleted`].
DeleteAutomation {
    id: String,
},

#[rpc(reply = IdeaDeleted, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Permanently delete an idea. Replies with [`FrontendEvent::IdeaDeleted`].
DeleteIdea { id: String },

#[rpc(reply = AutomationUpdated, contract = ordered_replayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Set `enabled = false` on an automation. Idempotent.
/// Replies with [`FrontendEvent::AutomationUpdated`].
DisableAutomation {
    id: String,
},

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

#[rpc(reply = AutomationUpdated, contract = ordered_replayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Set `enabled = true` on an automation. Idempotent.
/// Replies with [`FrontendEvent::AutomationUpdated`].
EnableAutomation {
    id: String,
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

#[rpc(reply = [NonBlockingReviewFindingsRouted, NonBlockingReviewFindingsRoutingRejected], contract = { ordered_unreplayable_human_only(WorkerAccess::Coordinator, ProgressionAccess::Deny) }, background = false)]
/// Owner-facing RPC: route all or selected non-blocking automated PR review
/// findings into a revision on the open PR. Omitting `finding_ids` routes
/// all unassigned eligible findings; an explicit empty list is rejected.
/// Replies with [`FrontendEvent::NonBlockingReviewFindingsRouted`] or
/// [`FrontendEvent::NonBlockingReviewFindingsRoutingRejected`].
FixNonBlockingReviewFindings {
    work_item_id: String,
    verdict_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    head_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    finding_ids: Option<Vec<String>>,
},

#[rpc(reply = [NonBlockingReviewFindingsRouted, NonBlockingReviewFindingsRoutingRejected], contract = { ordered_unreplayable_human_only(WorkerAccess::Coordinator, ProgressionAccess::Deny) }, background = false)]
/// Owner-facing RPC: route all or selected non-blocking automated PR review
/// findings into dependent follow-up work gated on the PR owner / chain root
/// completing. Omitting `finding_ids` routes all unassigned eligible
/// findings; an explicit empty list is rejected. Replies with
/// [`FrontendEvent::NonBlockingReviewFindingsRouted`] or
/// [`FrontendEvent::NonBlockingReviewFindingsRoutingRejected`].
FollowUpNonBlockingReviewFindings {
    work_item_id: String,
    verdict_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    head_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    finding_ids: Option<Vec<String>>,
},

#[rpc(reply = GatekeeperEvent, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Developer-mode Boss defect search, reference, or filing. Replies with GatekeeperEvent.
GatekeeperBossBug {
    event_id: String,
    action: crate::GatekeeperBugAction,
},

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
    /// Keep only events in these categories (combined with `kinds` as a
    /// union). Empty adds no restriction.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    categories: Vec<crate::ActivityCategory>,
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

#[rpc(reply = PrDiffResult, contract = { bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny) }, background = true)]
/// Read-only cached fetch of a pull request's unified diff from GitHub
/// (no persistent Boss-side mirror).
///
/// Takes a canonical GitHub PR URL
/// (`https://github.com/{owner}/{repo}/pull/{number}`) and an explicit
/// `refresh` flag to bypass the bounded in-memory cache.
///
/// Replies with [`FrontendEvent::PrDiffResult`] on success, or
/// [`FrontendEvent::WorkError`] on failure (never an empty successful
/// diff).
/// Read-only cached GitHub PR diff for the app / coordinator viewer.
/// Takes an arbitrary PR URL (not peer-attributed to a worker's own
/// execution), so workers and progression sessions stay denied.
GetPrDiff {
    pr_url: String,
    #[serde(default)]
    refresh: bool,
},

#[rpc(reply = PrFileContentsResult, contract = { bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny) }, background = true)]
/// Read requested sides of one file at a previously returned PR snapshot.
/// An evicted snapshot must be reloaded with GetPrDiff. Replies with
/// PrFileContentsResult, or a correlated WorkError on transport failure.
/// Read-only cached GitHub PR diff for the app / coordinator viewer.
/// Takes an arbitrary PR URL (not peer-attributed to a worker's own
/// execution), so workers and progression sessions stay denied.
GetPrFileContents {
    #[serde(flatten)]
    query: crate::PrFileContentsQuery,
},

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

// Auth, run control and external links are not worker actions.
#[rpc(reply = GitHubAuthState, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Abort an in-progress device-flow authorization. The engine
/// stops the poll loop and transitions to `Disconnected`. No-op
/// if no flow is in progress.
GitHubAuthCancel,

#[rpc(reply = GitHubAuthState, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Delete the stored OAuth token and return to `Disconnected`.
/// The deletion is local only (no server-side revocation).
GitHubAuthDisconnect,

#[rpc(reply = GitHubAuthState, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Begin the GitHub OAuth device-flow authorization for github.com.
/// The engine starts the flow, requests a device code, and pushes
/// [`FrontendEvent::GitHubAuthState`] events as the flow advances.
/// If a flow is already in progress this is a no-op.
GitHubAuthStart,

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

#[rpc(reply = WorkItemUpdated, contract = ordered_unreplayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny), background = false)]
/// Manually link a work item to a specific upstream tracker issue.
/// The engine stores `kind`/`canonical_id` on the row; `raw` and
/// `web_url` are populated on the next reconcile tick via
/// `fetch_item`. Replies with [`FrontendEvent::WorkItemUpdated`]
/// carrying the updated row, or [`FrontendEvent::WorkError`] if the
/// work item or tracker kind is not found.
LinkWorkItemExternalRef {
    #[serde(flatten)]
    input: LinkExternalRefInput,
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

// Priority confirmation: a worker cannot approve its own escalation.
#[rpc(reply = CriticalPriorityRequests, contract = ordered_replayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny), background = false)]
/// Pending critical-priority confirmations, visible only to the app.
ListCriticalPriorityRequests,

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

// Effort changes require the explicit escalation proposal.
#[rpc(reply = EffortEscalationRecorded, contract = ordered_unreplayable( WorkerAccess::Redirect(WorkerRedirect::EffortEscalation), ProgressionAccess::Deny, ), background = false)]
/// Append an effort-level escalation event. The engine assigns `id`
/// and `created_at`; the caller passes the original and new levels
/// and the markers recorded against the row at creation.
/// Replies with [`FrontendEvent::EffortEscalationRecorded`].
RecordEffortEscalation {
    work_item_id: String,
    original_level: crate::EffortLevel,
    new_level: crate::EffortLevel,
    markers: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rule_id: Option<String>,
},

#[rpc(reply = CandidateUpdated, contract = ordered_unreplayable_human_only(WorkerAccess::Taxonomy, ProgressionAccess::Deny), background = false)]
/// Close a candidate without creating work.
RejectCandidate {
    id: String,
    reason: Option<crate::CandidateRejectReason>,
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

#[rpc(reply = WorkItemCreated, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Background coordinator only: replace an item filed in the wrong product with one in the product that owns
/// the named repository (or the named product), in one transaction. The replacement carries the brief,
/// effort, reasoning and autostart setting; dependency edges move to it (new edge first, then the old one is
/// removed); open worker questions on the old item close and it is archived with a reason naming the
/// replacement. Refused when the old item has a live run or a pull request. Replies with
/// [`FrontendEvent::WorkItemCreated`] for the replacement.
RepairMisfiledItem {
    event_id: String,
    item_id: String,
    #[serde(default)]
    product_id: Option<String>,
    #[serde(default)]
    target_repo: Option<String>,
    reason: String,
},

#[rpc(reply = SelectedProductReported, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// App reports which product its chooser is now set to, so the
/// engine — not the app, and not a coordinator-side cache — is the
/// system of record for the current selection. `product_id` is
/// `None` when nothing is selected (the app cleared its chooser,
/// e.g. after the selected product was archived).
///
/// Sent on every selection change and once on (re)connect, so a
/// restarted engine relearns the selection from the app rather than
/// persisting it. The engine holds it in memory for the lifetime of
/// the reporting app session and drops it when that session goes
/// away — a stale selection from a dead app would be exactly the
/// confident-but-wrong answer [`Self::GetSelectedProduct`] exists to
/// prevent.
///
/// Only the registered app session may call this: it is a report of
/// UI state, not a way to set it. A report from any other session is
/// rejected, so no CLI can steer the chooser through this path.
ReportSelectedProduct {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    product_id: Option<String>,
},

#[rpc(reply = CriticalPriorityRequested, contract = ordered_unreplayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny), background = false)]
/// Coordinator proposal only; confirmation requires the pinned app process.
RequestCriticalPriority {
    ids: Vec<String>,
    ask: String,
},

#[rpc(reply = ResearchWorkspaceResult, contract = ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny), background = false)]
/// Interactive coordinator and user research workspace lease/release
/// (`bossctl workspace lease` / `bossctl workspace release`). The
/// operation sits flat beside `type` under `op`; see
/// [`crate::ResearchWorkspaceOperation`]. Refused to `Worker`,
/// `Progression`, and `BackgroundCoordinator`. Replies with
/// [`FrontendEvent::ResearchWorkspaceResult`].
ResearchWorkspace {
    #[serde(flatten)]
    operation: crate::ResearchWorkspaceOperation,
},

#[rpc(reply = CriticalPriorityResolved, contract = { ordered_unreplayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny) }, background = false)]
/// Consume an unexpired request after an app confirmation or denial.
ResolveCriticalPriorityRequest {
    id: String,
    confirm: bool,
},

#[rpc(reply = GatekeeperEvent, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
ResolveGatekeeperEvent {
    event_id: String,
    outcome: crate::GatekeeperOutcome,
    resolution: crate::GatekeeperResolution,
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

// Restoring candidates and work items is a taxonomy change.
#[rpc(reply = CandidateUpdated, contract = ordered_unreplayable_human_only(WorkerAccess::Taxonomy, ProgressionAccess::Deny), background = false)]
/// Reopen a rejected or lapsed candidate for review.
RestoreCandidate { id: String },

#[rpc(reply = DecisionUpdated, contract = ordered_replayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Mark an active decision as `revoked` (no longer in force, no
/// successor). Idempotent when already revoked. Replies with
/// [`FrontendEvent::DecisionUpdated`].
RevokeDecision {
    id: String,
},

#[rpc(reply = AutomationRunEnqueued, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Enqueue an out-of-schedule triage fire for an automation.
/// `force = true` bypasses the open-task cap. Replies with
/// [`FrontendEvent::AutomationRunEnqueued`] when the fire was accepted,
/// or [`FrontendEvent::WorkError`] if the cap gate blocks it (and
/// `force` was not set).
RunAutomation {
    automation_id: String,
    force: bool,
},

#[rpc(reply = LiveStatusEnabledSet, contract = ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny), background = false)]
/// Per-slot toggle for the live-status summarizer. When
/// `enabled = false`, the engine stops calling the summarizer for
/// `slot_id` and clears any existing `live_status`; the UI falls
/// back to the static pane_summary. Persisted in the engine
/// metadata table so the choice survives engine restarts.
/// Idempotent — toggling to the current state is a benign no-op.
SetLiveStatusEnabled {
    slot_id: u8,
    enabled: bool,
},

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
/// Bind (or unbind) an external tracker on a product. When `unset`
/// is `true`, both `external_tracker_kind` and
/// `external_tracker_config` are cleared. Otherwise both `kind` and
/// `config` must be present; the engine passes `config` through the
/// tracker impl's `validate_config` before persisting. Replies with
/// [`FrontendEvent::WorkItemUpdated`] carrying the updated product
/// row, or [`FrontendEvent::WorkError`] on validation failure.
SetProductExternalTracker {
    #[serde(flatten)]
    input: SetProductExternalTrackerInput,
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

#[rpc(reply = ProjectPostmortemResult, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Start a complete project's postmortem, or return the existing one.
/// Refuses while open tasks or planning remain.
StartProjectPostmortem {
    project_id: String,
},

#[rpc(reply = DecisionUpdated, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Mark an active decision as `superseded` by a successor decision.
/// Both ids must be on the same product; the successor must be
/// `active`. Replies with [`FrontendEvent::DecisionUpdated`] carrying
/// the superseded (predecessor) row.
SupersedeDecision {
    id: String,
    successor_id: String,
},

#[rpc(reply = ExternalTrackerSyncStarted, contract = { ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny) }, background = false)]
/// Trigger an immediate reconcile pass for a single product's external
/// tracker binding. Runs the same per-product logic as the periodic
/// loop but synchronously in response to an explicit request. Useful
/// for `boss product sync-external-tracker <selector>`. Replies with
/// [`FrontendEvent::ExternalTrackerSyncStarted`] when the pass starts,
/// or [`FrontendEvent::WorkError`] if the product has no binding.
SyncProductExternalTracker {
    product_id: String,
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

#[rpc(reply = GatekeeperEvent, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Background coordinator only: accept (optionally with edits), reject with a recorded reason, or forward as a
/// human card one pending member (`atn_…` or `prp_…`) of an evaluating `followup_proposals` gatekeeper event.
/// Replies with [`FrontendEvent::GatekeeperEvent`].
TriageFollowupProposal {
    event_id: String,
    member_id: String,
    action: crate::GatekeeperFollowupAction,
},

#[rpc(reply = PrReviewTriggered, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Re-fire the automated review pipeline for a PR on demand (`bossctl review start --pr <n>`). Enqueues a fresh
/// `pr_review` execution against the work item bound to `pr_number` (the same path `pr_review_recovery` uses),
/// useful for post-hoc review after a dead reviewer or deliberate re-review after new commits. `repo`
/// disambiguates when the same PR number exists in multiple repos (mirrors `FindWorkItemsByPr`). Replies with
/// [`FrontendEvent::PrReviewTriggered`], or `WorkError` if unbound/ambiguous, no open PR, terminal, or live.
TriggerPrReview {
    pr_number: i64,
    #[serde(default)]
    repo: Option<String>,
},

#[rpc(reply = TrunkStatus, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Store the Trunk org API token provisioned by `boss engine trunk set-token` (read from stdin/prompt, never
/// argv). Persisted to the OS keychain; never logged or written to the DB/repo. Replies with
/// [`FrontendEvent::TrunkStatus`].
TrunkSetToken {
    token: String,
},

#[rpc(reply = TrunkStatus, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
/// Report whether a Trunk org API token is configured (env override or keychain). Once a `trunk_queue`-mechanism
/// product exists, also carries a live `getQueue` smoke-check result in `queue_check`. Replies with
/// [`FrontendEvent::TrunkStatus`].
TrunkStatus,

#[rpc(reply = WorkItemUpdated, contract = ordered_unreplayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny), background = false)]
/// Remove the external-tracker binding from a work item. Clears the
/// `external_ref_*` columns without touching other fields. Replies with
/// [`FrontendEvent::WorkItemUpdated`] carrying the updated row, or
/// [`FrontendEvent::WorkError`] if the work item is not found.
UnlinkWorkItemExternalRef {
    work_item_id: String,
},

#[rpc(reply = AutomationUpdated, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Apply an `AutomationPatch` to an automation. `None` fields are left unchanged. Replies with [`FrontendEvent::AutomationUpdated`].
UpdateAutomation {
    id: String,
    patch: AutomationPatch,
},

#[rpc(reply = DispatchFocusResult, contract = ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny), background = false)]
/// Persist the dispatch focus set and immediately reschedule eligible work.
/// Non-empty sets enable focus mode; `Clear` takes no targets.
/// Targets accept project/product ids, short ids, or product slugs; any
/// unresolved target rejects the entire request without changes.
/// Replies with [`FrontendEvent::DispatchFocusResult`] or [`FrontendEvent::WorkError`].
UpdateDispatchFocus {
    action: DispatchFocusAction,
    #[serde(default)]
    targets: Vec<String>,
},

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

#[rpc(reply = GatekeeperNotesWritten, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
WriteGatekeeperNotes {
    #[serde(flatten)]
    input: crate::WriteGatekeeperNotesInput,
},
        }
        {
            $($replies)*
        }
        }
    };
}
pub(super) use rpc_request_list;
