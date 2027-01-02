//! First alphabetic partition of typed RPC requests.

macro_rules! rpc_request_list {
    ($($replies:tt)*) => {
        $crate::rpc::request_list_tail::rpc_request_list_tail! {
        {
// Retry/abandon, automation configuration and decisions are operator
// controls, distinct from the worker's own result declarations.
#[rpc(reply = CiRemediationMarkedAbandoned, contract = ordered_replayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Manually abandon a non-terminal CI remediation attempt, distinct from
/// worker-facing `MarkCiRemediationFailed`. Already-terminal attempts
/// return [`FrontendEvent::WorkError`].
AbandonCiRemediation {
    attempt_id: String,
    reason: String,
},
#[rpc(reply = ConflictResolutionMarkedAbandoned, contract = ordered_replayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Manually abandon a non-terminal conflict attempt with the supplied
/// reason (PR closed, parent merged externally, or manual override).
/// Unlike worker-facing `mark-failed`, this records an explicit decision
/// to step away. Already-terminal attempts yield a WorkError.
AbandonConflictResolution {
    attempt_id: String,
    reason: String,
},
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
#[rpc(reply = AttentionItemUpdated, contract = ordered_unreplayable(
            WorkerAccess::Redirect(WorkerRedirect::DeferredScope),
            ProgressionAccess::Deny,
        ), background = false)]
/// Accept an open `deferred_scope` item with no followup task.
AcceptDeferredScopeAttention {
    id: String,
},
// Structural edits, dependency surgery and actions on others'
// attentions have no worker-facing equivalent; denials point to the
// blocked proposal escape hatch.
#[rpc(reply = AttentionGroupActioned, contract = ordered_unreplayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny), background = false)]
/// Action an open/partially-answered attention group — produce the
/// downstream artifact (one revision, one design task, or a batch
/// of new tasks) and transition the group to `actioned`. Replies
/// with [`FrontendEvent::AttentionGroupActioned`].
ActionAttentionGroup {
    /// Group id (`atg_…`) or `A<n>` short id.
    id: String,
    /// When `true`, mark every unanswered member as `skipped`
    /// before actioning so the caller doesn't need to touch every
    /// row explicitly.
    #[serde(default)]
    skip_unanswered: bool,
    /// Per-member edits to apply before task creation, keyed by
    /// member (`atn_…`) id — the "filed-with-modifications" /
    /// re-parenting half of the accept gesture. Ignored for `question`
    /// groups (only `followup` groups produce per-member artifacts).
    /// An id with no matching accepted member is silently ignored: it
    /// can name a member the caller skipped in the same call.
    #[serde(default)]
    member_overrides: HashMap<String, FollowupMemberOverride>,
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
// Runtime mutations include hosts, execution creation/cancellation,
// pane input and subscriptions; the firehose must remain isolated.
#[rpc(reply = HostResult, contract = ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny), background = false)]
/// Register a new remote SSH host. The engine stores the row, then
/// pushes the `boss-remote-run` wrapper, verifies `cube` is invocable
/// over non-interactive SSH, and runs capability discovery against the
/// host — the same `host_provisioning` sequence `bossctl hosts add`
/// drives. Discovered capabilities are persisted with `source =
/// "auto"`. On success replies with [`FrontendEvent::HostResult`]. On
/// failure replies with [`FrontendEvent::Error`] with a human-readable
/// message. The host row is created before provisioning; if any step
/// fails the host is left disabled (same policy as the CLI).
AddHost {
    id: String,
    ssh_target: String,
    #[serde(default = "crate::wire::serde_defaults::default_pool_size")]
    pool_size: i64,
    #[serde(default)]
    tags: Vec<String>,
},
#[rpc(reply = HostUpdated, contract = ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny), background = false)]
/// Add one user-defined capability tag to a registered host.
/// Replies with [`FrontendEvent::HostUpdated`] on success.
AddHostTag {
    host_id: String,
    tag: String,
},
#[rpc(reply = AttentionGroupUpdated, contract = ordered_unreplayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny), background = false)]
/// Record the human's answer for one attention member (`atn_…`).
/// Replies with [`FrontendEvent::AttentionGroupUpdated`] carrying
/// the group's updated state.
AnswerAttention {
    /// The individual attention id (`atn_…`).
    id: String,
    /// The captured answer. Shape depends on the attention's
    /// `question_type`: `"yes"`/`"no"` for `yes_no`; the chosen
    /// value for `multiple_choice`; free text for `prompt`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    answer: Option<String>,
    /// Mark this member `skipped` rather than `answered`.
    #[serde(default)]
    skip: bool,
    /// Mark this member `dismissed` without answering.
    #[serde(default)]
    dismiss: bool,
},
// An answer is operator authorization; a worker cannot grant its own.
// Other comment actions and planner/merge controls drive the operator's
// workflow; the worker may reply, but cannot resolve or rewrite it.
#[rpc(reply = WorkItemUpdated, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Answer a blocked worker's question by question id or task selector.
AnswerOperatorQuestion {
    id: String,
    answer: crate::OperatorAnswer,
    /// Record the answer without requesting an explicit start or launching
    /// the answered work; the scheduler dispatches it under its normal
    /// pause and admission rules (`boss task answer --no-autostart`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    suppress_start: bool,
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
#[rpc(reply = CaptureJob, contract = ordered_replayable(WorkerAccess::Allow, ProgressionAccess::Deny), background = false)]
/// Worker → engine: cancel a capture job this execution owns.
/// Idempotent: a terminal cancelled job is returned again.
CancelCapture {
    run_id: String,
    request_id: String,
},
#[rpc(reply = ExecutionCancelled, contract = ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny), background = false)]
/// Cancel a non-terminal execution. Marks the execution row
/// `cancelled`, releases any cube workspace lease it still holds,
/// and performs a token-verified teardown of the run's tmux session
/// (if one was allocated), detaching any app viewer.
/// Already-terminal rows return `WorkError` (not a silent no-op).
///
/// When `queued_only` is true (used by `bossctl executions cancel`),
/// only never-started rows (`queued` / `ready` / `waiting_dependency`)
/// are accepted. Live or mid-flight rows are refused with a message
/// that points at `bossctl agents stop` (or `work cancel` for the
/// broader non-terminal case). The caller-supplied `reason` is recorded
/// in the engine audit trail and the terminalization log line so the
/// cancellation is distinct from `orphaned` (engine lost the run) and
/// `abandoned`.
CancelExecution {
    execution_id: String,
    /// Caller-supplied reason for the audit trail. Optional; when
    /// absent the engine records a default of `explicit cancel`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    /// Restrict cancellation to never-started executions. Used by
    /// `bossctl executions cancel`; `bossctl work cancel` leaves this
    /// false so it can still tear down a running row.
    #[serde(default)]
    queued_only: bool,
},
// Capture status and watch are job-scoped reads.
#[rpc(reply = CaptureJob, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Deny), background = false)]
/// Worker → engine: read the durable state of a capture job this
/// execution owns. Host identity is omitted from the reply.
CaptureStatus { run_id: String, request_id: String },
// Submit and cancel are keyed by request UUID; upload chunks replay the
// same offset.
#[rpc(reply = [CaptureJob, CaptureLocalFallbackAuthorized], contract = ordered_replayable(WorkerAccess::Allow, ProgressionAccess::Deny), background = false)]
/// Worker → engine: submit a remote capture job, or authorize a local
/// fallback after a matching remote-unavailable result.
///
/// Idempotent by `request_id`. The engine derives worker and workspace
/// identity from the authenticated connection; `run_id` is a cross-check.
/// A local-fallback authorization never returns fleet secrets and never
/// launches an app.
CaptureSubmit {
    run_id: String,
    request_id: String,
    /// Canonical repository slug (`owner/repo`) or the product remote URL.
    repository: String,
    commit_sha: String,
    #[serde(default)]
    source: crate::CaptureSourceKind,
    plan_json: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    selected_states: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    required_render_profile: Option<String>,
    wait_timeout_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    build_timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    capture_timeout_ms: Option<u64>,
    output_dir: String,
    /// When set, authorize a local run against this prior remote-unavailable
    /// request instead of admitting a new remote job.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    local_after_unavailable: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tree_digest: Option<String>,
    /// Workspace-source overlay assembled by [`Self::CaptureUploadSourceChunk`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    upload_id: Option<String>,
},
#[rpc(reply = CaptureSourceChunkAccepted, contract = ordered_replayable(WorkerAccess::Allow, ProgressionAccess::Deny), background = false)]
/// Worker → engine: one bounded workspace-overlay chunk. Decoded size is
/// at most [`crate::MAX_CAPTURE_CHUNK_BYTES`]. Replay of the same offset
/// with the same bytes is idempotent.
CaptureUploadSourceChunk {
    run_id: String,
    request_id: String,
    upload_id: String,
    offset: u64,
    data_base64: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    manifest_json: Option<String>,
    #[serde(default)]
    eof: bool,
},
// A bounded network wait must not retain a bulk slot/query connection.
#[rpc(reply = CaptureJob, contract = ordered_replayable(WorkerAccess::Allow, ProgressionAccess::Deny), background = false)]
/// Worker → engine: wait once for the next capture-job cursor advance or
/// a terminal state, then reply. Not a stream.
CaptureWatch {
    run_id: String,
    request_id: String,
    #[serde(default)]
    cursor: u64,
    timeout_ms: u64,
},
// CI classifications and marks are attempt-scoped worker declarations.
#[rpc(reply = CiRemediationClassified, contract = ordered_unreplayable(WorkerAccess::Allow, ProgressionAccess::Deny), background = false)]
/// Worker → engine marker: record the worker's
/// post-log triage decision on a `ci_remediations` attempt.
/// Canonical values: `tractable`, `flaky_or_infra`, `unfixable`.
/// Pure metadata column on the attempt row; no state-machine
/// effect — the worker still calls `mark-failed` (`unfixable` /
/// give up), `mark-retriggered` (`flaky_or_infra` → re-ran),
/// or simply pushes (`tractable` → fix landed) to drive the
/// terminal status.
ClassifyCiRemediation {
    attempt_id: String,
    triage_class: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    queue_ci_evidence: Option<crate::QueueCiEvidence>,
},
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
// Fetch reads the conversation projection. Send, cancel and permission
// answers are app-only mutations and must not be replayed. The tier
// only excludes worker tiers; the handler enforces app-only.
#[rpc(reply = CoordinatorChatResult, contract = match operation {
            CoordinatorChatOperation::Fetch { .. }
            | CoordinatorChatOperation::FetchHistory { .. }
            | CoordinatorChatOperation::ListThreads { .. } => {
                bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny)
            }
            CoordinatorChatOperation::Send { .. }
            | CoordinatorChatOperation::Cancel
            | CoordinatorChatOperation::SetCleared { .. }
            | CoordinatorChatOperation::WithdrawMessage { .. }
            | CoordinatorChatOperation::AnswerPermission { .. }
            | CoordinatorChatOperation::CloseThread { .. }
            | CoordinatorChatOperation::ReopenThread { .. }
            | CoordinatorChatOperation::MarkThreadSeen { .. } => {
                ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny)
            }
        }, background = false, bind = operation)]
/// App-only coordinator chat: send a message, cancel the in-flight turn,
/// answer a permission request, or fetch items after a sequence number.
/// The operation sits flat beside `type` under `op`; see
/// [`CoordinatorChatOperation`]. Replies with
/// [`FrontendEvent::CoordinatorChatResult`].
CoordinatorChat {
    #[serde(flatten)]
    operation: CoordinatorChatOperation,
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
// Attention writes must use the mediated human-attention proposal.
#[rpc(reply = AttentionCreated, contract = ordered_unreplayable(
            WorkerAccess::Redirect(WorkerRedirect::Attention),
            ProgressionAccess::Deny,
        ), background = false)]
/// Create a new attention (question or followup member). The engine
/// finds or creates the owning group based on the association and
/// source fields in the input. Replies with
/// [`FrontendEvent::AttentionCreated`].
CreateAttention {
    /// Boxed so `FrontendRequest` stays within clippy's
    /// `large_enum_variant` budget; serde output is identical.
    #[serde(flatten)]
    input: Box<CreateAttentionInput>,
},
#[rpc(reply = AttentionItemCreated, contract = ordered_unreplayable(
            WorkerAccess::Redirect(WorkerRedirect::Attention),
            ProgressionAccess::Deny,
        ), background = false)]
CreateAttentionItem {
    #[serde(flatten)]
    input: CreateAttentionItemInput,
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
#[rpc(reply = WorkItemCreated, contract = guarded_create(
            input.force_duplicate,
            WorkerAccess::Redirect(WorkerRedirect::FollowupTask),
            ProgressionAccess::Deny,
        ), background = false, bind = input)]
CreateChore {
    #[serde(flatten)]
    input: CreateChoreInput,
},
#[rpc(reply = DecisionCreated, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Record a product-scoped decision (`wontfix` / `decided`).
/// Replies with [`FrontendEvent::DecisionCreated`].
/// Design: retire-the-coordinator-s-memory T-B2-decision.
CreateDecision {
    #[serde(flatten)]
    input: CreateDecisionInput,
},
#[rpc(reply = ExecutionCreated, contract = ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny), background = false)]
CreateExecution {
    #[serde(flatten)]
    input: CreateExecutionInput,
},
#[rpc(reply = IdeaCreated, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Create a new idea (markdown draft) for a product. Replies with
/// [`FrontendEvent::IdeaCreated`] on success.
CreateIdea {
    #[serde(flatten)]
    input: CreateIdeaInput,
},
#[rpc(reply = WorkItemCreated, contract = guarded_create(
            input.force_duplicate,
            WorkerAccess::Redirect(WorkerRedirect::FollowupTask),
            ProgressionAccess::Deny,
        ), background = false, bind = input)]
/// Create a `kind = 'investigation'` task. Parallel to
/// `CreateChore` but uses `investigation` kind and supports an
/// optional `project_id`. Workers dispatched against investigation
/// tasks receive a doc-output prelude and open PRs against the
/// product's `docs_repo` or `BOSS_USER_DOCS_REPO`.
CreateInvestigation {
    #[serde(flatten)]
    input: CreateInvestigationInput,
},
#[rpc(reply = WorkItemsCreated, contract = ordered_unreplayable(
            WorkerAccess::Redirect(WorkerRedirect::FollowupTask),
            ProgressionAccess::Deny,
        ), background = false)]
/// Batch create N chores in one engine round-trip. See
/// `CreateManyTasks` for atomicity semantics.
CreateManyChores {
    #[serde(flatten)]
    input: CreateManyChoresInput,
},
#[rpc(reply = WorkItemsCreated, contract = ordered_unreplayable(
            WorkerAccess::Redirect(WorkerRedirect::FollowupTask),
            ProgressionAccess::Deny,
        ), background = false)]
/// Batch create N tasks in one engine round-trip. Atomic: the
/// whole batch is wrapped in a single sqlite transaction and
/// rolled back on the first per-item failure. Replies with
/// `WorkItemsCreated` carrying the full list of inserted rows.
CreateManyTasks {
    #[serde(flatten)]
    input: CreateManyTasksInput,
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
#[rpc(reply = WorkItemCreated, contract = ordered_unreplayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny), background = false)]
/// Create a `kind = 'revision'` task bound to an existing parent task
/// whose PR is open and unmerged. The worker's deliverable is a new
/// commit on the parent's PR branch — no new PR is opened. Mirrors
/// `CreateInvestigation` in structure.
CreateRevision {
    #[serde(flatten)]
    input: CreateRevisionInput,
},
#[rpc(reply = RunCreated, contract = ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny), background = false)]
CreateRun {
    #[serde(flatten)]
    input: CreateRunInput,
},
// Payload-dependent: the duplicate guard is off under `force_duplicate`.
// Worker/progression do not follow that flag.
// New work goes through followup-task proposals, including CreateManyChores
// and CreateManyTasks; workers cannot directly expand the work taxonomy.
#[rpc(reply = WorkItemCreated, contract = guarded_create(
            input.force_duplicate,
            WorkerAccess::Redirect(WorkerRedirect::FollowupTask),
            ProgressionAccess::Deny,
        ), background = false, bind = input)]
CreateTask {
    #[serde(flatten)]
    input: CreateTaskInput,
},
#[rpc(reply = AttentionItemConverted, contract = ordered_unreplayable(
            WorkerAccess::Redirect(WorkerRedirect::DeferredScope),
            ProgressionAccess::Deny,
        ), background = false)]
/// File a followup task from an open `deferred_scope` item, prefilled
/// from its `summary`/`reason` plus source-task/PR provenance.
CreateTaskFromDeferredScopeAttention {
    attention_id: String,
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
#[rpc(reply = WorkItemDeleted, contract = ordered_unreplayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny), background = false)]
DeleteWorkItem {
    id: String,
},
#[rpc(reply = AutomationUpdated, contract = ordered_replayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Set `enabled = false` on an automation. Idempotent.
/// Replies with [`FrontendEvent::AutomationUpdated`].
DisableAutomation {
    id: String,
},
#[rpc(reply = AttentionGroupUpdated, contract = ordered_unreplayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny), background = false)]
/// Dismiss an attention group or a single member without producing a
/// downstream artifact. Accepts both `atg_…` group ids and `atn_…`
/// member ids; the engine discriminates by prefix. Replies with
/// [`FrontendEvent::AttentionGroupUpdated`].
DismissAttention {
    /// `atg_…` to dismiss the whole group; `atn_…` to dismiss one
    /// member.
    id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
},
#[rpc(reply = WorkItemUpdated, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Close an open question without applying any answer effects.
DismissOperatorQuestion {
    id: String,
    #[serde(default)]
    question_id: Option<String>,
    #[serde(default)]
    note: Option<String>,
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
#[rpc(reply = [], contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// App's reply to a previous `FrontendEvent::EngineRequest`.
/// `request_id` echoes the value the engine sent.
EngineResponse {
    request_id: String,
    response: EngineToAppResponse,
},
// Admission evaluation exposes runtime dispatch policy.
#[rpc(reply = DispatchAdmissionEvaluated, contract = bulk_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny), background = false)]
/// Read-only: answer "would this work item dispatch right now, and if
/// not, why not?" — the current dispatch-pause snapshot plus every
/// other non-overridable blocker (interactive concurrency cap, unmet
/// dependencies, churn-guard parking, `autostart: false`, ineligible
/// status), computed by the exact same function the mutating
/// `RequestExecution { bypass_dispatch_pause: true, .. }` path
/// consults. No DB writes; no topic events. The macOS app calls this
/// before a drag-to-Doing that would request execution, so it can
/// render a pause-only confirmation (or bounce the card back when a
/// non-overridable blocker is present) without reproducing engine
/// admission rules client-side. Replies with
/// [`FrontendEvent::DispatchAdmissionEvaluated`]. See
/// `docs/designs/operator-forced-dispatch-while-dispatch-is-paused.md`.
EvaluateDispatchAdmission {
    work_item_id: String,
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
#[rpc(reply = FeatureFlagCleanup, contract = ordered_unreplayable_human_only(WorkerAccess::Runtime, ProgressionAccess::Deny), background = false)]
/// Preview a flag cleanup, or file it with an explicit permanent value.
/// App-local flags report their observed value; engine flags never trust it.
FeatureFlagCleanup {
    name: String,
    #[serde(default)]
    keep_enabled: Option<bool>,
    #[serde(default)]
    app_local_enabled: Option<bool>,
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
#[rpc(reply = WorkerPaneFocused, contract = ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny), background = false)]
/// Boss-tier RPC: bring the worker pane hosting `run_id` to the
/// front in the macOS app. Resolves `run_id → slot_id` via the
/// engine's worker registry and forwards a `FocusWorkerPane`
/// engine→app request. Used by `bossctl agents focus`. Returns a
/// `WorkError` if the run is unknown or has no allocated pane.
FocusWorkerPane {
    run_id: String,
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
#[rpc(reply = [ReviewGuideGenerationRefused, ReviewGuideRetryQueued], contract = ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny), background = false)]
/// Generate a guide for an existing PR, capturing sources if needed.
/// Resolves revisions to their chain root and requires a PR and repository.
/// Works for open, merged, and closed PRs regardless of automatic rollout
/// flags. Reuses a live attempt or an already used idempotency token;
/// otherwise admits a new epoch and immutable version, preserving history.
/// Replies with [`FrontendEvent::ReviewGuideRetryQueued`],
/// [`FrontendEvent::ReviewGuideGenerationRefused`] when the work item is
/// not eligible for a guide (design/investigation deliverable), or
/// [`FrontendEvent::WorkError`] for an operational failure.
GenerateReviewGuide {
    root_task_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    idempotency_token: Option<String>,
    /// True when the app asked because a person opened the guide.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    on_open: bool,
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
// Payload-dependent: a redelivery re-pushes the handoff.
// The handoff contains the operator's standing instructions to the
// coordinator's successor; workers may neither read nor rewrite it.
#[rpc(reply = CoordinatorHandoffResult, contract = RequestContract::new(
            if *redeliver {
                ReplayContract::Never
            } else {
                ReplayContract::Always
            },
            AdmissionLane::Bulk,
            WorkerAccess::Coordinator,
            ProgressionAccess::Deny,
            CoordinatorAccess::Allow,
        ), background = !*redeliver, bind = redeliver)]
/// Read the stored coordinator session handoff (see
/// [`CoordinatorHandoffView`]), or `None` when no coordinator session
/// has ever written one. Backs `boss handoff show`. Replies with
/// [`FrontendEvent::CoordinatorHandoffResult`]; a stored handoff that
/// cannot be decoded is a [`FrontendEvent::WorkError`], never an empty
/// success — "nothing stored" and "stored but unreadable" are
/// different states and the caller must be able to tell them apart.
GetCoordinatorHandoff {
    /// Explicitly request credential recovery through the main session inbox.
    #[serde(default)]
    redeliver: bool,
},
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
// Engine health and pool configuration are runtime state.
#[rpc(reply = EngineHealthResult, contract = live_read(WorkerAccess::Runtime, ProgressionAccess::Deny), background = true)]
/// Snapshot of the engine's user-visible configuration health and active
/// operational conditions; replies with [`FrontendEvent::EngineHealthResult`].
GetEngineHealth,
#[rpc(reply = EnginePoolConfig, contract = live_read(WorkerAccess::Runtime, ProgressionAccess::Deny), background = true)]
/// One-shot read of the pool sizes and coordinator model the engine
/// pushes as [`FrontendEvent::EnginePoolConfig`] at session
/// registration. Read-only and idempotent; replies with that same
/// event, correlated by request id. The app sends it on
/// `resync_required`, because the registration push is uncorrelated
/// and can be evicted from the session queue.
GetEnginePoolConfig,
// Engine version permits version-skew diagnosis without runtime state.
#[rpc(reply = EngineVersionResult, contract = live_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
/// Ask the engine to identify itself. Replies with
/// [`FrontendEvent::EngineVersionResult`] carrying the stamped
/// Boss version, build SHA, build time, and binary-content
/// fingerprint of the running engine binary. Used by the macOS app
/// on attach to detect whether the running engine matches the
/// app's bundled engine; if they differ the app stops the old
/// engine and spawns the new one from the bundle, ensuring the
/// user always gets the version that shipped with the app they
/// launched.
GetEngineVersion,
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
#[rpc(reply = ExecutionRouteDecisions, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Deny), background = true)]
/// Read-only routing diagnostics from stored engine state.
GetExecutionRouteDecisions {
    execution_id: String,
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
// Payload-dependent: a wait must not hold a bulk slot. Snapshot
// reads share the merge poller's already-published observation and
// never probe GitHub from the handler. Own-PR attribution matches
// GetWorkerContext/GetPrBody/GetPrStatus.
#[rpc(reply = PrChecksResult, contract = RequestContract::new(
            ReplayContract::Always,
            if *wait || timeout_secs.is_some() {
                AdmissionLane::Ordered
            } else {
                AdmissionLane::Bulk
            },
            WorkerAccess::Allow,
            ProgressionAccess::Allow,
            CoordinatorAccess::Allow,
        ), background = !*wait && timeout_secs.is_none(), bind = [wait, timeout_secs])]
/// Worker → engine: the caller's own PR's CI checks from the shared
/// merge-poller observation, never a per-worker GitHub fetch.
///
/// Attribution matches [`Self::GetWorkerContext`] exactly.
///
/// `wait: false` (the default) is a snapshot: missing, stale, or
/// incomplete data fails explicitly with
/// [`FrontendEvent::PrChecksResult`] `outcome = no_data` (or `error` /
/// `no_pr`). `wait: true` holds until CI settles for the announced
/// head, the timeout elapses, or the observation is cancelled.
/// `timeout_secs` bounds a wait (default 2 hours, engine-capped);
/// supplying it without `wait` is treated as a wait.
///
/// Replies with [`FrontendEvent::PrChecksResult`], or
/// [`FrontendEvent::ProposalRejected`] when attribution fails.
GetPrChecks {
    run_id: String,
    #[serde(default)]
    wait: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    timeout_secs: Option<u64>,
    /// The pushed head of the caller's workspace. Used, for this request
    /// only, when the engine has not observed a publication for the PR:
    /// some drivers do not report command output, and an engine restart
    /// forgets announcements. Never replaces an announced head.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pushed_head: Option<String>,
},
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
// Payload-dependent: a refresh probe must not hold a bulk slot.
// Own-PR reads use peer pid → execution → work item, with a run_id
// cross-check, just like GetWorkerContext/GetPrBody. Refresh stays on
// the engine's bounded, rate-limited probe path; it grants no raw
// GitHub access to the caller.
#[rpc(reply = PrStatusResult, contract = RequestContract::new(
            ReplayContract::Always,
            if *refresh {
                AdmissionLane::Ordered
            } else {
                AdmissionLane::Bulk
            },
            WorkerAccess::Allow,
            ProgressionAccess::Allow,
            CoordinatorAccess::Allow,
        ), background = !*refresh, bind = refresh)]
/// Worker → engine, read-only: the caller's own PR's mergeability as
/// Boss last observed it — `mergeable`, `merge_state_status`,
/// `head_sha`, and `observed_at`, sourced from the merge poller's
/// stored state, never a live GitHub call by default.
///
/// Attribution matches [`Self::GetWorkerContext`] exactly.
///
/// `refresh: true` requests a single, bounded, on-demand `gh pr view`
/// probe instead of the stored snapshot — for the case where the
/// caller just pushed and needs current state. The refresh is
/// engine-wide rate-limited: if the budget is exhausted, the stored
/// snapshot is returned instead with `refresh_throttled: true`, never
/// blocked or errored. `refresh: false` (the default) never issues a
/// GitHub call.
///
/// Replies with [`FrontendEvent::PrStatusResult`], or
/// [`FrontendEvent::ProposalRejected`] when attribution fails.
GetPrStatus {
    run_id: String,
    #[serde(default)]
    refresh: bool,
},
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
#[rpc(reply = RouterState, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Deny), background = true)]
/// Read-only routing diagnostics from stored engine state.
GetRouterState,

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
        }
        { $($replies)* }
        }
    };
}
pub(super) use rpc_request_list;
