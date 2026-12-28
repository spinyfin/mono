//! Requests sent by clients to the engine, alphabetically through QueryExecutions.
//! The remaining variants live in `requests_tail.rs`; the macro joins one enum
//! so Rust exhaustiveness checks and the serialized request shape stay intact.

use super::*;

#[path = "requests_tail.rs"]
mod requests_tail;
use requests_tail::remaining_requests;

remaining_requests! {
    /// Manually abandon a non-terminal CI remediation attempt, distinct from
    /// worker-facing `MarkCiRemediationFailed`. Already-terminal attempts
    /// return [`FrontendEvent::WorkError`].
    AbandonCiRemediation {
        attempt_id: String,
        reason: String,
    },

    /// Manually abandon a non-terminal conflict attempt with the supplied
    /// reason (PR closed, parent merged externally, or manual override).
    /// Unlike worker-facing `mark-failed`, this records an explicit decision
    /// to step away. Already-terminal attempts yield a WorkError.
    AbandonConflictResolution {
        attempt_id: String,
        reason: String,
    },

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

    /// Accept an open `deferred_scope` item with no followup task.
    AcceptDeferredScopeAttention {
        id: String,
    },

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

    /// Declare a `blocks` edge from `dependent` to `prerequisite`.
    /// Idempotent: re-adding an existing edge is a no-op. Cycles are
    /// rejected at the engine before insert.
    AddDependency {
        #[serde(flatten)]
        input: AddDependencyInput,
    },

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
        #[serde(default = "serde_defaults::default_pool_size")]
        pool_size: i64,
        #[serde(default)]
        tags: Vec<String>,
    },

    /// Add one user-defined capability tag to a registered host.
    /// Replies with [`FrontendEvent::HostUpdated`] on success.
    AddHostTag {
        host_id: String,
        tag: String,
    },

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

    /// Worker → engine: cancel a capture job this execution owns.
    /// Idempotent: a terminal cancelled job is returned again.
    CancelCapture {
        run_id: String,
        request_id: String,
    },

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

    /// Worker → engine: read the durable state of a capture job this
    /// execution owns. Host identity is omitted from the reply.
    CaptureStatus {
        run_id: String,
        request_id: String,
    },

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

    /// Worker → engine: wait once for the next capture-job cursor advance or
    /// a terminal state, then reply. Not a stream.
    CaptureWatch {
        run_id: String,
        request_id: String,
        #[serde(default)]
        cursor: u64,
        timeout_ms: u64,
    },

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

    /// Operator-only recovery of a ready execution held on predecessor preservation.
    ClearPredecessor {
        work_item_id: String,
        #[serde(default)]
        discard_predecessor_work: bool,
    },

    /// App/Boss only: approve once, returning the same revision on retries.
    CommentsApproveEdit {
        entry_id: String,
        #[serde(default)]
        instruction: Option<String>,
    },

    /// Read-only summary of the `[Revise]` banner's state for an
    /// artifact: `{ revisable, unresolved_count, in_revision_count,
    /// doc_kind }`. A small companion read to `CommentsList` that lets a
    /// client render the banner without loading every comment. Design:
    /// `tools/boss/docs/designs/comment-triggered-document-revisions.md`
    /// §"2d. Banner state on the comment read path".
    CommentsBannerState {
        artifact_kind: String,
        artifact_id: String,
    },

    /// Create an `active` comment on an artifact. Returns the row.
    CommentsCreate {
        /// Required for pr_review_guide artifacts; absent for existing documents.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        guide_version_id: Option<String>,
        #[serde(flatten)]
        input: CreateCommentInput,
    },

    /// Soft-dismiss: transition a comment to `resolved`.
    CommentsDismiss {
        comment_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        actor: Option<String>,
    },

    /// App/Boss only: retain the proposal history without actionable controls.
    CommentsDismissEdit {
        entry_id: String,
    },

    /// Read-only: fetch one comment by id together with its thread entries
    /// and full answer-agent-run history. Backs `boss comment show` so the
    /// coordinator never needs raw `sqlite3` against `state.db` for a stuck
    /// thread. Replies with [`FrontendEvent::CommentsGetResult`], or
    /// [`FrontendEvent::WorkError`] when the id is unknown.
    CommentsGet {
        comment_id: String,
    },

    /// List comments for an artifact. Excludes `resolved` / `dismissed`
    /// (and `orphaned` unless `include_resolved`) by default.
    CommentsList {
        artifact_kind: String,
        artifact_id: String,
        #[serde(default)]
        include_resolved: bool,
    },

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

    /// General status transition (`active` / `resolved` / `orphaned`).
    /// Re-activation is accepted; hard delete is not exposed.
    CommentsSetStatus {
        comment_id: String,
        status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        actor: Option<String>,
    },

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

    /// App-only coordinator chat: send a message, cancel the in-flight turn,
    /// answer a permission request, or fetch items after a sequence number.
    /// The operation sits flat beside `type` under `op`; see
    /// [`CoordinatorChatOperation`]. Replies with
    /// [`FrontendEvent::CoordinatorChatResult`].
    CoordinatorChat {
        #[serde(flatten)]
        operation: CoordinatorChatOperation,
    },

    /// Interactive coordinator and human-terminal thread operations (`boss
    /// coordinator thread`). The operation sits flat beside `type` under `op`;
    /// see [`CoordinatorThreadsOperation`]. Refused to `Worker`, `Progression`,
    /// and `BackgroundCoordinator`. Replies with
    /// [`FrontendEvent::CoordinatorThreadsResult`].
    CoordinatorThreads {
        #[serde(flatten)]
        operation: CoordinatorThreadsOperation,
    },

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

    CreateAttentionItem {
        #[serde(flatten)]
        input: CreateAttentionItemInput,
    },

    /// Create a new automation for a product. Replies with
    /// [`FrontendEvent::AutomationCreated`] on success.
    CreateAutomation {
        #[serde(flatten)]
        input: CreateAutomationInput,
    },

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

    CreateChore {
        #[serde(flatten)]
        input: CreateChoreInput,
    },

    /// Record a product-scoped decision (`wontfix` / `decided`).
    /// Replies with [`FrontendEvent::DecisionCreated`].
    /// Design: retire-the-coordinator-s-memory T-B2-decision.
    CreateDecision {
        #[serde(flatten)]
        input: CreateDecisionInput,
    },

    CreateExecution {
        #[serde(flatten)]
        input: CreateExecutionInput,
    },

    /// Create a new idea (markdown draft) for a product. Replies with
    /// [`FrontendEvent::IdeaCreated`] on success.
    CreateIdea {
        #[serde(flatten)]
        input: CreateIdeaInput,
    },

    /// Create a `kind = 'investigation'` task. Parallel to
    /// `CreateChore` but uses `investigation` kind and supports an
    /// optional `project_id`. Workers dispatched against investigation
    /// tasks receive a doc-output prelude and open PRs against the
    /// product's `docs_repo` or `BOSS_USER_DOCS_REPO`.
    CreateInvestigation {
        #[serde(flatten)]
        input: CreateInvestigationInput,
    },

    /// Batch create N chores in one engine round-trip. See
    /// `CreateManyTasks` for atomicity semantics.
    CreateManyChores {
        #[serde(flatten)]
        input: CreateManyChoresInput,
    },

    /// Batch create N tasks in one engine round-trip. Atomic: the
    /// whole batch is wrapped in a single sqlite transaction and
    /// rolled back on the first per-item failure. Replies with
    /// `WorkItemsCreated` carrying the full list of inserted rows.
    CreateManyTasks {
        #[serde(flatten)]
        input: CreateManyTasksInput,
    },

    CreateProduct {
        #[serde(flatten)]
        input: CreateProductInput,
    },

    CreateProject {
        #[serde(flatten)]
        input: CreateProjectInput,
    },

    /// Create a `kind = 'revision'` task bound to an existing parent task
    /// whose PR is open and unmerged. The worker's deliverable is a new
    /// commit on the parent's PR branch — no new PR is opened. Mirrors
    /// `CreateInvestigation` in structure.
    CreateRevision {
        #[serde(flatten)]
        input: CreateRevisionInput,
    },

    CreateRun {
        #[serde(flatten)]
        input: CreateRunInput,
    },

    CreateTask {
        #[serde(flatten)]
        input: CreateTaskInput,
    },

    /// File a followup task from an open `deferred_scope` item, prefilled
    /// from its `summary`/`reason` plus source-task/PR provenance.
    CreateTaskFromDeferredScopeAttention {
        attention_id: String,
    },

    /// One-shot diagnostic snapshot of the live-status pipeline.
    /// Returns the engine build SHA, ANTHROPIC_API_KEY presence, and
    /// per-slot detail covering trigger / outcome / transcript path —
    /// see [`crate::LiveStatusDebugReport`]. Wired through to
    /// `bossctl live-status debug`. Read-only; no side effects.
    DebugLiveStatusPipeline,

    /// Permanently delete an automation and its run history.
    /// Replies with [`FrontendEvent::AutomationDeleted`].
    DeleteAutomation {
        id: String,
    },

    /// Permanently delete an idea. Replies with [`FrontendEvent::IdeaDeleted`].
    DeleteIdea {
        id: String,
    },

    DeleteWorkItem {
        id: String,
    },

    /// Set `enabled = false` on an automation. Idempotent.
    /// Replies with [`FrontendEvent::AutomationUpdated`].
    DisableAutomation {
        id: String,
    },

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

    /// Close an open question without applying any answer effects.
    DismissOperatorQuestion {
        id: String,
        #[serde(default)]
        question_id: Option<String>,
        #[serde(default)]
        note: Option<String>,
    },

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

    /// Set `enabled = true` on an automation. Idempotent.
    /// Replies with [`FrontendEvent::AutomationUpdated`].
    EnableAutomation {
        id: String,
    },

    /// App's reply to a previous `FrontendEvent::EngineRequest`.
    /// `request_id` echoes the value the engine sent.
    EngineResponse {
        request_id: String,
        response: EngineToAppResponse,
    },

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

    /// Preview a flag cleanup, or file it with an explicit permanent value.
    /// App-local flags report their observed value; engine flags never trust it.
    FeatureFlagCleanup {
        name: String,
        #[serde(default)]
        keep_enabled: Option<bool>,
        #[serde(default)]
        app_local_enabled: Option<bool>,
    },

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
    FindWorkItemsByPr {
        pr_number: i64,
    },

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

    /// Boss-tier RPC: bring the worker pane hosting `run_id` to the
    /// front in the macOS app. Resolves `run_id → slot_id` via the
    /// engine's worker registry and forwards a `FocusWorkerPane`
    /// engine→app request. Used by `bossctl agents focus`. Returns a
    /// `WorkError` if the run is unknown or has no allocated pane.
    FocusWorkerPane {
        run_id: String,
    },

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

    /// Developer-mode Boss defect search, reference, or filing. Replies with GatekeeperEvent.
    GatekeeperBossBug {
        event_id: String,
        action: crate::GatekeeperBugAction,
    },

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

    /// Fetch one attention group by id (`atg_…` or `A<n>` short id).
    /// Replies with [`FrontendEvent::AttentionGroupResult`].
    GetAttentionGroup {
        id: String,
    },

    GetAttentionItem {
        id: String,
    },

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

    /// Fetch a single automation by its canonical `auto_…` id.
    /// Replies with [`FrontendEvent::AutomationResult`] or
    /// [`FrontendEvent::WorkError`] when not found.
    GetAutomation {
        id: String,
    },

    /// Return the count of open tasks produced by an automation.
    /// "Open" = any non-terminal status: `todo`, `ready`, `active` (doing),
    /// `in_review`, `blocked`. Note: the kanban label "doing" maps to the DB
    /// value `active`; the query uses the stored value.
    /// Replies with [`FrontendEvent::AutomationOpenTaskCount`].
    GetAutomationOpenTaskCount {
        automation_id: String,
    },

    /// Query the current automation-pause state without changing it.
    /// Independent of [`FrontendRequest::GetDispatchState`] — see
    /// [`FrontendRequest::SetAutomationPaused`] for the scope of what
    /// this flag holds. Replies with [`FrontendEvent::AutomationStateResult`].
    GetAutomationState,

    /// Read-only: snapshot a work item's CI attempt budget — the
    /// `tasks.ci_attempt_budget` override, the product's default, the
    /// effective value the engine uses, and the live
    /// `tasks.ci_attempts_used` counter. Backs the
    /// `boss engine ci budget show <work-item-id>` verb.
    GetCiBudget {
        work_item_id: String,
    },

    /// Read-only: fetch a single `ci_remediations` row by id. Returns
    /// [`FrontendEvent::CiRemediation`] on success and
    /// [`FrontendEvent::WorkError`] when the id is unknown.
    GetCiRemediation {
        attempt_id: String,
    },

    /// Current share of eligible Codex executions assigned to Sol (default 100; lower values send the remainder to Astra).
    GetCodexSolPercentage,

    /// Read live engine-known operational conditions; replies with [`FrontendEvent::ConditionsResult`].
    GetConditions,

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

    /// Read-only: fetch a single attempt row by id. Returns
    /// [`FrontendEvent::ConflictResolution`] on success and
    /// [`FrontendEvent::WorkError`] when the id is unknown.
    GetConflictResolution {
        attempt_id: String,
    },

    /// Worker → engine, read-only: configured conflict recipes and keep-both rules.
    /// Attribution matches [`Self::GetPrBody`]. Replies with [`FrontendEvent::ConflictRulesResult`].
    GetConflictRules {
        run_id: String,
        /// Bypass spoke caches; required before acting on deletion permission.
        #[serde(default)]
        refresh: bool,
    },

    GetCoordinatorConversation(crate::CoordinatorConversationRequest),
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

    /// Fetch a product decision by canonical id. Replies with
    /// [`FrontendEvent::DecisionResult`] or [`FrontendEvent::WorkError`].
    GetDecision {
        id: String,
    },

    /// Query the current interactive-pool concurrency cap without changing
    /// it. Replies with [`FrontendEvent::DispatchConcurrencyResult`].
    GetDispatchConcurrency,

    /// Query the dispatch focus set and how many ready executions it is
    /// holding, without changing anything. Replies with
    /// [`FrontendEvent::DispatchFocusResult`].
    GetDispatchFocus,

    /// Query the current dispatch-pause state without changing it.
    /// Replies with [`FrontendEvent::DispatchStateResult`].
    GetDispatchState,

    /// Bounded completed families; never changes the live board delta baseline.
    GetDoneHistory {
        query: crate::DoneHistoryQuery,
    },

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

    /// Query the current driver traffic split (the six-way `grok` /
    /// `claude` / `codex` / `agy` / `agy-3p` / `kiro` allocation of eligible
    /// implementation work) without changing it. Replies with
    /// [`FrontendEvent::DriverTrafficSplitResult`].
    GetDriverTrafficSplit,
    /// Snapshot of the engine's user-visible configuration health and active
    /// operational conditions; replies with [`FrontendEvent::EngineHealthResult`].
    GetEngineHealth,

    /// One-shot read of the pool sizes and coordinator model the engine
    /// pushes as [`FrontendEvent::EnginePoolConfig`] at session
    /// registration. Read-only and idempotent; replies with that same
    /// event, correlated by request id. The app sends it on
    /// `resync_required`, because the registration push is uncorrelated
    /// and can be evicted from the session queue.
    GetEnginePoolConfig,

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

    GetExecution {
        id: String,
    },

    /// The exact launch prompt a worker execution was handed, as persisted at
    /// launch, with the launch's recorded experiment outcomes. Read-only;
    /// backs `bossctl agents prompt`. `launch_id` omitted selects the newest
    /// launch. Replies with [`FrontendEvent::ExecutionLaunchPrompt`].
    GetExecutionLaunchPrompt {
        execution_id: String,
        #[serde(default)]
        launch_id: Option<i64>,
    },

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

    /// Recorded review-finding dispositions and the rejection statistics over
    /// them, narrowed by the filter. Read-only. Replies with
    /// [`FrontendEvent::FindingDispositionReport`].
    GetFindingDispositionReport {
        filter: crate::FindingDispositionFilter,
    },

    GetGatekeeperDigest {
        product_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        work_item_id: Option<String>,
        #[serde(default)]
        limit: Option<u32>,
    },

    GetGatekeeperEvent {
        event_id: String,
    },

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

    /// Full details for one registered host, including all capabilities.
    /// Replies with [`FrontendEvent::HostResult`] or
    /// [`FrontendEvent::Error`] when the id is unknown.
    GetHost {
        id: String,
    },

    /// Fetch a single idea by its canonical `idea_…` id. Replies with
    /// [`FrontendEvent::IdeaResult`] or [`FrontendEvent::WorkError`] when
    /// not found.
    GetIdea {
        id: String,
    },

    /// Every recorded press of a Merge control in the app's click journal,
    /// joined with the engine's `requested` merge receipts, narrowed by the
    /// filter. Read-only. Replies with [`FrontendEvent::MergeClickHistory`].
    GetMergeClickHistory {
        filter: crate::MergeClickHistoryFilter,
    },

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

    /// Read the `[backup.offsite]` off-machine backup configuration.
    /// Replies with [`FrontendEvent::OffsiteBackupSettings`]. Read-only.
    GetOffsiteBackup,

    /// Worker → engine, read-only: the caller's own PR's body as Boss
    /// snapshotted it at the start of this execution's run (see
    /// `WorkDb::get_execution_pr_body_before`) — never a live GitHub read.
    ///
    /// Attribution matches [`Self::GetWorkerContext`] exactly (same
    /// `run_id` cross-check, same peer-pid resolution, same
    /// `ProposalRejected` failure shape).
    ///
    /// Replies with [`FrontendEvent::PrBodyResult`], or
    /// [`FrontendEvent::ProposalRejected`] when attribution fails.
    GetPrBody {
        run_id: String,
    },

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
    GetPrDiff {
        pr_url: String,
        #[serde(default)]
        refresh: bool,
    },

    /// Read requested sides of one file at a previously returned PR snapshot.
    /// An evicted snapshot must be reloaded with GetPrDiff. Replies with
    /// PrFileContentsResult, or a correlated WorkError on transport failure.
    GetPrFileContents {
        #[serde(flatten)]
        query: crate::PrFileContentsQuery,
    },

    /// Read-only: fetch one markdown document's body from GitHub.
    ///
    /// Identified by the `(repo, path, ref)` triple
    /// [`Self::ListProductDesignDocs`] handed out — `git_ref` is the
    /// commit SHA that listing was read at, so the body returned is the
    /// version returned by the listing even if the branch has moved since.
    /// The engine serves a cached copy immediately when it has one,
    /// then revalidates against GitHub (HTTP conditional request; an
    /// immutable commit SHA skips the network). GitHub remains the
    /// source of truth; the cache is not a mirror. Replies with
    /// [`FrontendEvent::ProductDesignDocContent`], possibly more than
    /// once (immediate cache, then a revalidation update).
    GetProductDesignDoc {
        repo_remote_url: String,
        path: String,
        git_ref: String,
    },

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

    /// Read the pre-merge reviewer pair. Replies with [`FrontendEvent::ReviewDriversResult`].
    GetReviewDrivers,

    /// One immutable review-guide version's full Markdown content, by id.
    /// Fetched only when a viewer actually opens the guide — board/task
    /// detail replies use [`Self::GetReviewGuideSummary`] alone. Replies with [`FrontendEvent::ReviewGuideContent`] (`content: None` when the version id is unknown).
    GetReviewGuideContent {
        version_id: String,
        /// True when this fetch is from opening the guide, not a refresh.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        on_open: bool,
    },

    /// Series identity and current lifecycle for a PR's review guide, keyed
    /// by the PR's revision-chain root task id. Includes the live findings
    /// supplement; fetch the immutable guide with [`Self::GetReviewGuideContent`]. Replies with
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

    /// What automated reviews found in a time window and what became of it.
    /// Read-only; replies with [`FrontendEvent::ReviewYieldReport`].
    GetReviewYieldReport(crate::ReviewYieldRequest),

    GetRun {
        id: String,
    },
    /// Read-only run history for `boss runs list`; replies with [`FrontendEvent::RunHistory`].
    GetRunHistory(crate::GetRunHistoryRequest),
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

    /// Snapshot of every registered per-installation setting and its
    /// current value. Used by the macOS Settings window to render the
    /// current state on open. Replies with
    /// [`FrontendEvent::SettingsList`]. Read-only; no side effects.
    GetSettings,

    /// Compare eligible PR families by their original Sol/Astra arm.
    GetSolComparisonReport {
        #[serde(default)]
        since_epoch_s: Option<i64>,
        #[serde(default)]
        until_epoch_s: Option<i64>,
    },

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

    /// Per-work-item runtime snapshot — single-item flavour of the
    /// `task_runtimes` block carried in `WorkTree`. Used by
    /// `boss chore show` / `boss task show` to enrich the rendered work
    /// item with the active execution and run ids without re-fetching
    /// the entire product tree. Replies with
    /// [`FrontendEvent::TaskRuntimeResult`]. Returns the same
    /// `TaskRuntime` shape `WorkTree` uses; every `Option` is `None`
    /// when the work item has no executions yet.
    GetTaskRuntime {
        work_item_id: String,
    },

    /// Run-grain token usage for a time window as a task → execution → run tree
    /// with every figure computed by the engine. Read-only; backs `boss cost
    /// rows` and the Token Usage window. The fields sit flat beside `type`; see
    /// [`crate::TokenUsageRowsRequest`]. Replies with [`FrontendEvent::TokenUsageRows`].
    GetTokenUsageRows(crate::TokenUsageRowsRequest),

    /// Bucketed token usage over time with engine-computed normalizer ratios
    /// (tokens per run, per completed execution, per active hour, per
    /// completed task, per distinct PR) and honest range coverage. Read-only;
    /// backs `boss cost series` and the Token Usage window's Over-time tab.
    ///
    /// The fields sit flat beside `type`; see [`crate::TokenUsageSeriesRequest`].
    /// Replies with [`FrontendEvent::TokenUsageSeries`].
    /// Retain until the Over-time view consumes the catalog; see token-usage-window.md §4.
    GetTokenUsageSeries(crate::TokenUsageSeriesRequest),

    /// Token spend by pipeline stage, each stage split by driver, over a
    /// window. Read-only; backs the Token Usage window's By stage tab. It
    /// folds the same facts as [`Self::GetTokenUsageRows`] but applies no
    /// run cap.
    ///
    /// The fields sit flat beside `type`; see
    /// [`crate::TokenUsageStageBreakdownRequest`]. Replies with
    /// [`FrontendEvent::TokenUsageStageBreakdown`].
    GetTokenUsageStageBreakdown(crate::TokenUsageStageBreakdownRequest),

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

    /// Worker → engine, read-only: the sanitized one-call context bundle —
    /// own task + project + product, sibling tasks in the project (each
    /// with dependency edges), edges touching the caller's own task, open
    /// attention groups on its work item, and its work item's proposals
    /// across executions with dispositions.
    ///
    /// No work-item argument, deliberately — exactly like
    /// [`Self::ListProposals`], scope is derived from the socket peer's
    /// attributed execution, never from a caller-supplied id. `run_id` is
    /// the caller's own `BOSS_RUN_ID`, a cross-check rather than a
    /// credential.
    ///
    /// Replies with [`FrontendEvent::WorkerContextResult`], or
    /// [`FrontendEvent::ProposalRejected`] when attribution fails — reused
    /// from the proposal API, which faces the identical attribution
    /// failure modes (see `engine/app/src/app/context.rs`).
    GetWorkerContext {
        run_id: String,
    },

    GetWorkItem {
        id: String,
    },

    /// Look up a work item by its per-product short_id (the friendly
    /// numeric id, e.g. 42 for `#42`). Searches both `tasks` and
    /// `projects` tables. Replies with `WorkItemResult` on success or
    /// `WorkError` when no match exists.
    GetWorkItemByShortId {
        product_id: String,
        short_id: i64,
    },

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

    /// Unified chronological history for a work item, its revision family, and
    /// its bound PR, plus summary metrics (current state, elapsed duration,
    /// run count, and token/USD cost breakdown). Replies with
    /// [`FrontendEvent::WorkItemHistory`].
    GetWorkItemHistory {
        work_item_id: String,
        #[serde(default = "crate::types::default_true")]
        estimate_usd: bool,
    },

    /// Repository choices without fetching historical cards.
    GetWorkRepositoryUrls {
        product_id: String,
    },

    /// Re-read a few cards of one product without assembling its board. The
    /// reply ([`FrontendEvent::WorkRuntimePatch`]) carries each named card
    /// and the other members of its revision chain (their derived flags
    /// depend on each other), each projected as `GetWorkTree` projects it,
    /// plus its `TaskRuntime`, all from one database snapshot. Ids that are
    /// not live cards of the product (deleted, archived, moved to another
    /// product) come back in `absent` rather than as an error. Backs the
    /// app's handling of a runtime-class [`InvalidationClass`] push.
    GetWorkRuntimePatch {
        product_id: String,
        item_ids: Vec<String>,
    },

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

    /// Abort an in-progress device-flow authorization. The engine
    /// stops the poll loop and transitions to `Disconnected`. No-op
    /// if no flow is in progress.
    GitHubAuthCancel,

    /// Delete the stored OAuth token and return to `Disconnected`.
    /// The deletion is local only (no server-side revocation).
    GitHubAuthDisconnect,

    /// Begin the GitHub OAuth device-flow authorization for github.com.
    /// The engine starts the flow, requests a device code, and pushes
    /// [`FrontendEvent::GitHubAuthState`] events as the flow advances.
    /// If a flow is already in progress this is a no-op.
    GitHubAuthStart,

    /// Request the current GitHub auth state. The engine replies
    /// immediately with a [`FrontendEvent::GitHubAuthState`] push
    /// reflecting the latest known state.
    GitHubAuthStatus,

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
    /// Grant one extra CI-fix attempt after automatic repair is exhausted.
    GrantCiFixAttempt(crate::GrantCiFixAttempt),
    /// Boss-tier RPC: place an explicit hold on the live run
    /// `run_id`, exempting it from the idle-park
    /// ([`crate::LiveWorkerState`]'s owning
    /// `WorkerCompletionHandler::nudge_or_park`) and auto-reap
    /// (`stale_worker_sweep`) sweeps until released
    /// ([`Self::ReleaseHoldRun`]) or the run ends. `reason` is an
    /// optional free-text note surfaced on `agents list`/`agents status`.
    /// Does NOT protect the run from a direct `bossctl agents stop` /
    /// `agents reap` — those break-glass verbs still work on a held run.
    /// Used by `bossctl agents hold`. Replies with
    /// [`FrontendEvent::RunHeld`], or `WorkError` if `run_id` is not a
    /// live run.
    HoldRun {
        run_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },

    /// Boss-tier RPC: interrupt the worker pane hosting `run_id` —
    /// equivalent to the human pressing Esc inside that pane.
    /// Resolves `run_id → slot_id` and delivers Esc through tmux.
    /// Cancels the worker's in-flight turn without killing the run.
    /// Used by `bossctl agents interrupt`. Returns a `WorkError` if
    /// the run is unknown or has no tmux-hosted pane.
    InterruptWorkerPane {
        run_id: String,
    },

    /// App sends this when its window becomes active (user switching back
    /// from another app, e.g. after reviewing a PR on GitHub). The engine
    /// schedules an immediate pass of every PR-state reconciler so the
    /// kanban reflects upstream changes without waiting for the next
    /// periodic tick. Engine-side quiescing (15 s window) prevents
    /// repeated GitHub API calls on rapid focus-toggle events.
    /// Replies with [`FrontendEvent::PrReconcilersKicked`].
    KickPrReconcilers,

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

    /// Read-only: every `answer_agent_runs` row for a comment, oldest
    /// first. Backs `boss comment runs` (and is the answer-agent half of
    /// `boss comment show`). Replies with
    /// [`FrontendEvent::AnswerAgentRunsList`], or
    /// [`FrontendEvent::WorkError`] when the comment id is unknown.
    ListAnswerAgentRuns {
        comment_id: String,
    },

    /// Worker → engine, read-only: every `work_attachments` row filed
    /// against the caller's own work item, **across executions**, newest
    /// first.
    ///
    /// Scope is the work item, not the execution, for the same reason
    /// [`Self::ListProposals`] is: a revision chain produces several runs
    /// against one work item, and the local-inspection question is "what
    /// evidence exists for this work item", not "what did this one run
    /// render". The caller
    /// cannot widen the scope — the work item is derived from the socket
    /// peer's attributed execution, never from a field on this request.
    ///
    /// `run_id` is the caller's own `BOSS_RUN_ID` and is a **cross-check,
    /// not a credential** — see [`Self::SubmitProposal`]. Replies with
    /// [`FrontendEvent::AttachmentsList`], or
    /// [`FrontendEvent::ProposalRejected`] when attribution fails.
    ListAttachments {
        run_id: String,
    },

    /// App-facing, read-only counterpart of [`Self::ListAttachments`]: every
    /// `work_attachments` row for `work_item_id`, newest first, including
    /// reclaimed tombstones.
    ///
    /// `ListAttachments` resolves its caller from the socket peer, which
    /// only works for a worker's own run — the app is not a registered
    /// worker run, so it needs a verb that names the work item explicitly,
    /// exactly as [`Self::ListExecutions`] does for execution history.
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

    ListAttentionItems {
        execution_id: String,
    },

    ListAttentionItemsForWorkItem {
        work_item_id: String,
    },

    /// List the `attention_merges` provenance rows recorded against one
    /// canonical `Attention` id — every fold that was reconciled into it.
    /// Feeds the Notifications UI's merge-provenance affordance ("edited by
    /// merge" marker + "folded N duplicate reports" detail). Replies with
    /// [`FrontendEvent::AttentionMergesList`].
    ListAttentionMerges {
        attention_id: String,
    },

    /// List the `automation_dedup_suppressions` trace for an automation,
    /// newest first — every candidate task the dedup gate refused because
    /// an open sibling already tracked the finding. Replies with
    /// [`FrontendEvent::AutomationDedupSuppressionsList`].
    ListAutomationDedupSuppressions {
        automation_id: String,
    },

    /// List the `automation_runs` history for an automation, newest first.
    /// Replies with [`FrontendEvent::AutomationRunsList`].
    ListAutomationRuns {
        automation_id: String,
    },

    /// List all automations for a product, ordered `created_at ASC`.
    /// Replies with [`FrontendEvent::AutomationsList`].
    ListAutomations {
        product_id: String,
    },

    /// List tasks that were produced by a specific automation
    /// (`tasks.source_automation_id = automation_id`), ordered by
    /// `created_at DESC`. Replies with [`FrontendEvent::AutomationTasksList`].
    ListAutomationTasks {
        automation_id: String,
    },

    /// List all candidates, including closed candidates that the owner can restore.
    ListCandidates { product_id: String },

    ListChores {
        product_id: String,
        /// Dependency filter. See [`Self::ListProjects`].
        #[serde(default)]
        dep_filter: Option<DependencyFilter>,
        /// See [`Self::ListTasks::include_deleted`].
        #[serde(default)]
        include_deleted: bool,
    },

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

    /// Pending critical-priority confirmations, visible only to the app.
    ListCriticalPriorityRequests,

    /// List product-scoped decision records, newest first. By default
    /// only `active` rows are returned; set `include_inactive` to also
    /// include `superseded` / `revoked`. Replies with
    /// [`FrontendEvent::DecisionsList`].
    ListDecisions {
        product_id: String,
        #[serde(default)]
        include_inactive: bool,
    },

    /// List every open `deferred_scope` item across a product, paired with
    /// the id of the work item whose execution recorded it.
    ListDeferredScopeAttentions {
        product_id: String,
    },

    /// Return the prerequisite and/or dependent edges for one work
    /// item. `direction` defaults to `both`.
    ListDependencies {
        #[serde(flatten)]
        input: ListDependenciesInput,
    },

    /// Resolved counterpart of [`Self::ListDependencies`]: returns
    /// the same incoming / outgoing split, but each entry carries the
    /// peer's status and name already joined in. Used by `boss
    /// <kind> show` so the human / JSON renderer needs one round-trip
    /// instead of N+1.
    ListDependenciesDetailed {
        #[serde(flatten)]
        input: ListDependenciesInput,
    },

    /// List recorded editorial-action audit rows for a product, ordered
    /// `created_at DESC` (freshest first). `limit` caps the result set;
    /// defaults to 50 when absent. Returns
    /// [`FrontendEvent::EditorialActionsList`].
    ListEditorialActions {
        product_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u32>,
    },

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

    ListExecutions {
        work_item_id: Option<String>,
        /// When `true` and `work_item_id` names a chain root, the
        /// response includes executions from every revision task in
        /// the chain as well as the root's own executions.
        #[serde(default)]
        include_revision_chain: bool,
    },

    /// Snapshot of every registered engine feature flag and its current
    /// value. Backs the macOS app's Feature Flags debug pane (incident
    /// 001 AI #5) and `bossctl flags list`. Replies with
    /// [`FrontendEvent::FeatureFlagsList`]. Read-only; no side effects.
    ListFeatureFlags,

    /// Read-only query: every slot the app currently hosts a session in,
    /// classified against the engine's live registry AND its durable
    /// state — live, "engine lost track of it but durable state still
    /// corroborates a running process" (`LiveProcessNoRegistry`),
    /// "durable status says a worker should exist; no live-state entry"
    /// (`DurableOccupantNoRegistry`), occupancy that live tmux could not
    /// corroborate (`OccupancyInconclusive`), or a true husk. Powers
    /// `bossctl agents list --all` and worker-reference
    /// resolution (crew name / slot id / run id) for every `agents` verb,
    /// both of which are otherwise structurally blind to a pane the live
    /// registry has dropped — `ListWorkerLiveStates` only reflects the
    /// engine's own `LiveWorkerStateRegistry`, which by definition has no
    /// entry for one. Replies with
    /// [`FrontendEvent::HostedPaneStatusList`]; an empty list (not an
    /// error) when no app session is registered or the app hosts
    /// nothing.
    ListHostedPaneStatuses,

    /// All registered hosts with their enabled state and capabilities.
    /// Includes the built-in `local` host. Replies with
    /// [`FrontendEvent::HostsList`].
    ListHosts,

    /// List ideas for a product, newest first. `status` filters to one
    /// lifecycle state (draft / graduated / archived); `None` returns
    /// every idea regardless of status. Replies with
    /// [`FrontendEvent::IdeasList`].
    ListIdeas {
        product_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<crate::IdeaStatus>,
    },

    /// Snapshot of which slots currently have the live-status
    /// summarizer disabled. The UI uses this to render the toggle
    /// state on the Agents-tab worker row.
    ListLiveStatusDisabledSlots,

    /// Open and historical questions requiring a decision for a task.
    ListOperatorQuestions {
        id: String,
    },

    /// All `planner_runs` audit rows for a project, newest first. Backs
    /// `boss project plan-runs <project>`, an audit view of auto-populate
    /// invocations. See
    /// `tools/boss/docs/designs/auto-populate-project-tasks-on-design-pr-merge.md`
    /// §"Durable audit trail". Replies with [`FrontendEvent::PlannerRunsList`].
    ListPlannerRuns {
        project_id: String,
    },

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

    ListProducts,

    ListProjects {
        product_id: String,
        /// Restricts the returned list to
        /// rows that match a dependency-graph predicate before any
        /// CLI-side filters (status / match / id). Omit to leave the list
        /// unrestricted by dependencies.
        #[serde(default)]
        dep_filter: Option<DependencyFilter>,
    },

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
    /// and is a **cross-check, not a credential** — see [`Self::SubmitProposal`].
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

    /// Read-only: enumerate `kind = 'revision'` rows for a product.
    /// Revisions are also returned by [`Self::ListTasks`]; this request
    /// remains the dedicated bulk path that can scope to a single parent
    /// via `parent_id`. Replies with [`FrontendEvent::RevisionsList`].
    ListRevisions {
        product_id: String,
        /// Dependency filter. See [`Self::ListProjects`].
        #[serde(default)]
        dep_filter: Option<DependencyFilter>,
        /// Restrict results to revisions whose `parent_task_id` matches this
        /// canonical task id. When absent, all revisions in the product are
        /// returned.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_id: Option<String>,
        /// See [`Self::ListTasks::include_deleted`].
        #[serde(default)]
        include_deleted: bool,
    },

    ListRuns {
        execution_id: String,
    },

    /// Every recorded change to a task's `deferred` and `autostart` flags,
    /// oldest first, each with its actor and basis. Backs the
    /// `field_audit` key of `boss task show --json`. Replies with
    /// [`FrontendEvent::TaskFieldAuditList`].
    ListTaskFieldAudit {
        id: String,
    },

    ListTasks {
        #[serde(default)]
        query: TaskListQuery,
        product_id: String,
        project_id: Option<String>,
        /// Dependency filter. See [`Self::ListProjects`].
        #[serde(default)]
        dep_filter: Option<DependencyFilter>,
        /// When `true`, soft-deleted rows (`deleted_at IS NOT NULL`) are
        /// included so a tombstoned task can be found and restored.
        /// Defaults to `false` — pre-existing callers omit the field and
        /// keep the historical live-only view.
        #[serde(default)]
        include_deleted: bool,
    },

    /// Read tmux's current session evidence for every live worker. This is
    /// intentionally on-demand rather than part of the hook-driven live-state
    /// push, because every response shells out to tmux.
    /// Replies with [`FrontendEvent::TmuxWorkerStatusesList`].
    ListTmuxWorkerStatuses,

    /// Snapshot of every allocated worker slot's live state — what
    /// model it's running, what activity (working / waiting / idle /
    /// errored / terminated), most recent tool, etc. Source of truth
    /// for the kanban Doing-icon and the per-pane titlebar pill.
    /// Subscribers can also listen on the `worker.live_states` topic
    /// for push updates whenever any slot's state changes.
    ListWorkerLiveStates,

    /// Worker → engine marker: flip a non-terminal
    /// `ci_remediations` attempt to `failed` with a reason. Mirrors
    /// [`Self::MarkConflictResolutionFailed`] — the worker calls
    /// this when it classifies the failure as `unfixable` (or
    /// otherwise gives up without pushing). The parent stays
    /// `blocked: ci_failure`.
    MarkCiRemediationFailed {
        attempt_id: String,
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        queue_ci_evidence: Option<crate::QueueCiEvidence>,
    },

    /// Worker → engine, *validated* terminal signal: "there is no CI
    /// to fix — the PR's required checks are already green." CLI:
    /// `boss engine ci mark-noop --attempt-id <cir_…> [--observed-sha
    /// <sha>] [--reason <r>]`. Unlike other `Mark*` verbs, the engine
    /// does NOT take the worker's word: it re-probes LIVE CI for the
    /// PR's CURRENT head SHA (the merge-poller's `gh pr view …
    /// statusCheckRollup` source) and only honors the claim when
    /// every required check is verified passing on that exact SHA.
    /// Verified-green retires the attempt and unblocks the parent
    /// ([`FrontendEvent::CiRemediationNoopValidated`]); red/pending
    /// (or a moved SHA) rejects and keeps the row actionable
    /// ([`FrontendEvent::CiRemediationNoopRejected`]).
    ///
    /// `observed_sha` is advisory only — the verdict always re-derives
    /// from the live head SHA. `reason` is free-form (default `already_green`).
    MarkCiRemediationNoop {
        attempt_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        observed_sha: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },

    /// Worker → engine marker: record that the worker
    /// re-triggered the failing build via the per-provider CLI
    /// (`bk build retry` / `gh run rerun --failed`). `new_id` is the
    /// provider-emitted identifier for the new run/build (Buildkite
    /// returns a fresh build id; GHA reuses the original run id).
    /// The engine stamps it as a debug breadcrumb; the merge-poller's
    /// CI probe observes the re-run's outcome on the next sweep.
    /// `retrigger`-kind attempts stay `running` after this call
    /// because their terminal status is set by the next probe; no
    /// status flip happens here.
    MarkCiRemediationRetriggered {
        attempt_id: String,
        new_id: String,
    },

    /// Worker → engine, *validated* terminal signal: the worker claims it
    /// rebased onto base HEAD, force-pushed, and CI came back green
    /// without changing any code. Unlike a trust-the-worker marker, the
    /// engine does NOT honor this claim on say-so: it independently
    /// re-probes LIVE CI for the PR's CURRENT head SHA (the same gate
    /// [`Self::MarkCiRemediationNoop`] uses) and only flips the attempt
    /// to `succeeded` — with `consumes_budget = 0`, refunding the
    /// detection-side `ci_attempts_used` bump, and publishing
    /// `CiRemediationSucceeded` — when every required check is verified
    /// passing on that exact SHA
    /// ([`FrontendEvent::CiRemediationSucceededViaRebase`]). A claim made
    /// before the re-run has settled (still pending) or on a head that is
    /// actually red is rejected with the live status and the row stays
    /// actionable — no budget refund, no auto-merge re-arm, no
    /// `CiRemediationSucceeded` event
    /// ([`FrontendEvent::CiRemediationSucceededViaRebaseRejected`]).
    /// Idempotent — a second call on the already-`succeeded` row echoes
    /// the existing receipt without re-probing.
    MarkCiRemediationSucceededViaRebase {
        attempt_id: String,
    },

    /// Worker-facing escape hatch for the merge-conflict resolution
    /// flow: flip a `conflict_resolutions` attempt to `failed` with a
    /// reason. The CLI surface is `boss engine conflicts mark-failed
    /// <attempt-id> --reason <r>` — workers call it when they hit one
    /// of the stop conditions (semantic obsolescence, product decision
    /// required, architectural mismatch) and decide not to push. `reason`
    /// must be one of [`crate::CONFLICT_MARK_FAILED_REASONS`]; any other
    /// string is rejected. See
    /// `tools/boss/docs/designs/merge-conflict-handling-in-review.md`
    /// Q4 / Q11.
    MarkConflictResolutionFailed {
        attempt_id: String,
        reason: String,
        /// Required (and validated) when `reason` is
        /// `architectural_mismatch`; ignored for every other reason.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        evidence: Option<crate::ArchitecturalMismatchEvidence>,
    },

    /// User-initiated "Merge When Ready" for a Review-lane task's PR.
    /// The engine resolves the task's PR and its product's merge
    /// mechanism, then fires the appropriate operation:
    /// - `direct` (default; also covers a GitHub-native merge queue):
    ///   - repo has a merge queue → enqueue the PR
    ///   - no merge queue, checks passing → merge directly
    ///   - no merge queue, checks pending → enable auto-merge
    /// - `trunk_queue`: submit the PR to the product's Trunk merge queue
    ///   (`POST submitPullRequest`) and record a standing merge intent the
    ///   queue poller tracks to a terminal state. A missing/rejected Trunk
    ///   API token surfaces as a loud [`FrontendEvent::WorkError`] — never
    ///   a silent fallback to the `direct` verb. A second click while an
    ///   intent is already active is a no-op that re-reports success
    ///   without re-submitting.
    ///
    /// Pre-flight guards: the task must be a task/chore (not a project),
    /// have `status == "in_review"`, and carry a non-empty `pr_url`.
    /// Any failure returns [`FrontendEvent::WorkError`]. On success,
    /// replies with [`FrontendEvent::MergeWhenReadyAccepted`] and kicks
    /// the PR-reconciler so the kanban reflects the new state promptly.
    MergeWhenReady {
        work_item_id: String,
        /// Revisions explicitly acknowledged by the human. New revisions
        /// or changed statuses require another confirmation.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        confirmed_revisions: Vec<crate::OpenMergeRevision>,
        /// Design plan the person reviewed when they clicked Merge, when known.
        /// JSON that omits the key deserializes as `None`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        design_plan_consent: Option<crate::DesignPlanMergeConsent>,
    },

    /// Bulk snapshot of every registered counter and gauge, bypassing
    /// the 30s flush-staleness window. Used by the macOS app's Metrics
    /// debug pane to render a full listing in one round-trip instead of
    /// one `MetricsShowLive` call per metric. Replies with
    /// [`FrontendEvent::MetricsListLiveResult`]. Includes stale
    /// (rehydrated from `state.db` but no current handle) entries so
    /// the pane can surface historical counters that no longer exist in
    /// the running binary.
    MetricsListLive,

    /// Reset one or all counter / gauge values to zero — both
    /// in-memory and in `state.db` — in a single atomic step.
    /// `name = None` means "reset everything". Routes through engine
    /// RPC so the in-memory atomic and the database row are cleared in
    /// lockstep; a direct SQLite write would leave the atomic stale
    /// until the next flush. Replies with
    /// [`FrontendEvent::MetricsResetDone`].
    MetricsReset {
        name: Option<String>,
    },

    /// Read a single metric's current in-memory value, bypassing the
    /// 30s flush-staleness window. Used by `bossctl metrics show
    /// --live`. The engine replies with
    /// [`FrontendEvent::MetricsShowLiveResult`]; `entry` is `None`
    /// when no counter or gauge with `name` is registered.
    MetricsShowLive {
        name: String,
    },

    /// A kanban drag-and-drop landed on the board. The app reports *where*
    /// the card was dropped ([`BoardDropTarget`] — column, plus the group
    /// within it when the drop landed on one); the engine decides what that
    /// drop *means*.
    ///
    /// This exists because a status patch cannot express a drop. Both board
    /// levels are derived from engine state, so the same drop is a reorder or
    /// a transition depending on where the card already was — and the app,
    /// which sees only the layout, cannot tell the two apart. Concretely: an
    /// `in_review` row whose PR is in a merge queue renders in the Done
    /// column's "Merging" group, so "dropped on Done" says nothing about
    /// whether that row is finished. See the `boss-engine-board-gesture`
    /// crate docs for the whole argument.
    ///
    /// The engine resolves the drop against the row's own derived board
    /// position and then applies at most one of: nothing (a reorder), a
    /// status transition, or an autostart change. Replies with
    /// [`FrontendEvent::WorkItemUpdated`] carrying the row as it stands
    /// afterwards — unchanged, for a reorder — or
    /// [`FrontendEvent::WorkError`] when the drop names no meaningful
    /// gesture.
    ///
    /// This is the drag path only. An *explicit* status choice (the work
    /// card popover's "Move" buttons, `boss chore update --status`) still
    /// goes through [`FrontendRequest::UpdateWorkItem`], where "set this
    /// status" is exactly what the caller meant and no inference is needed.
    MoveWorkItemOnBoard {
        id: String,
        target: BoardDropTarget,
        /// Set when the app confirmed a pause-only override dialog for this
        /// drop (see `EvaluateDispatchAdmission` /
        /// `docs/designs/operator-forced-dispatch-while-dispatch-is-paused.md`).
        /// Only meaningful when this drop resolves to a transition that
        /// would request execution; ignored otherwise. Entry-point
        /// provenance is implicitly `app_drag` for every request on this
        /// RPC, so it is not repeated on the wire here.
        #[serde(default)]
        bypass_dispatch_pause: bool,
        /// The pause `paused_since_epoch_s` generation the app observed
        /// from `EvaluateDispatchAdmission` before showing the confirmation
        /// — `None` when `bypass_dispatch_pause` is `false`. See
        /// [`RequestExecutionInput::observed_pause_since_epoch_s`] for the
        /// staleness contract this feeds.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        observed_pause_since_epoch_s: Option<u64>,
        /// An explicit status choice (the work-card popover's Move buttons)
        /// for a card the board already shows in the target column — e.g.
        /// unblocking a blocked card from its own column. Bypasses drop
        /// resolution (which reads a same-column drop as a reorder) and
        /// applies this status through the same patch path, so refusals still
        /// return as [`FrontendEvent::WorkItemRefused`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        explicit_status: Option<crate::TaskStatus>,
    },

    /// Boss-tier RPC: ask the macOS app to open `path` (an absolute or
    /// caller-cwd-relative markdown file, resolved to absolute by the
    /// `bossctl open` caller before it reaches the wire) in the same
    /// in-app renderer window File ▸ Open uses. The engine — not the
    /// app — validates that the path exists, is readable, and has a
    /// markdown extension, so the SwiftUI layer stays a thin reader.
    /// Opening the same path twice focuses the existing renderer
    /// window rather than opening a duplicate (the window is keyed by
    /// its content, which is identical for a repeat open). Replies
    /// with [`FrontendEvent::DocumentOpened`] on success or
    /// [`FrontendEvent::WorkError`] on failure (path not found, not
    /// readable, not markdown, or no app session registered).
    OpenDocument {
        path: String,
    },

    /// App asks the engine for a terminal into the workspace of a work
    /// item's already-live execution (Doing-column debugging affordance).
    /// Unlike [`Self::OpenReviewTerminal`], this does NOT lease a new
    /// workspace — it reads the `workspace_path` already held by the
    /// running worker's execution row, so the terminal opens alongside
    /// the worker without disturbing its session. The engine replies with
    /// [`FrontendEvent::LiveWorkspaceTerminalReady`] on success or
    /// [`FrontendEvent::WorkError`] if the work item has no live
    /// execution / leased workspace.
    OpenLiveWorkspaceTerminal {
        work_item_id: String,
    },

    /// App asks the engine to lease a workspace for the given Review-
    /// column work item, fetch the PR branch, and create a fresh jj
    /// commit off `<branch>@origin`. The engine replies with
    /// [`FrontendEvent::ReviewTerminalReady`] on success or
    /// [`FrontendEvent::WorkError`] on failure.
    OpenReviewTerminal {
        work_item_id: String,
    },

    ParkWorkItem {
        id: String,
        parked: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        /// Set, move or remove the date the engine un-parks the item on.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wake: Option<ParkWake>,
    },

    /// Materialise a worker-submitted project plan. When no plan exists, an
    /// explicit request routes recovery to a design worker. `dry_run` only
    /// validates the stored plan and never creates work. `force` allows
    /// additive materialisation beside existing tasks; `cap` overrides the
    /// task-count guardrail. Replies with [`FrontendEvent::PlanProjectResult`].
    PlanProject {
        project_id: String,
        #[serde(default)]
        force: bool,
        #[serde(default)]
        dry_run: bool,
        /// Override the planner task cap. `None` (or omitted) uses the
        /// engine default (`DEFAULT_MAX_TASKS`). Maps from CLI `--cap`.
        #[serde(default)]
        cap: Option<usize>,
    },

    /// Preview one driver's traffic level without persisting. Replies with
    /// [`FrontendEvent::DriverTrafficSplitResult`] whose flattened levels
    /// status has `preview = true`. Does not publish on
    /// `TOPIC_DRIVER_TRAFFIC_SPLIT`. The last driver that is on cannot be
    /// previewed as Off.
    PreviewDriverTrafficLevel {
        driver: String,
        level: DriverTrafficLevel,
    },

    /// Boss-tier RPC: queue a probe prompt for `run_id` and deliver it at the
    /// earliest opportunity the worker's pane actually offers.
    ///
    /// Transport follows the worker's pane posture, not the caller: if the
    /// pane will take a write — parked at its prompt, or mid-turn on a driver
    /// that buffers pane input, as Claude Code does — the engine writes the
    /// text during this call and the agent takes it as a prompt without
    /// needing a boundary. Only a pane that cannot be written to holds the
    /// text for the next `PostToolUse` boundary and then the next `Stop`.
    /// Waiting for a `Stop` was the old default, and for a worker in a long
    /// autonomous run that is effectively its terminal one — so a probe meant
    /// to steer arrived after the work it was meant to redirect.
    ///
    /// The engine evaluates deliverability **before** accepting, and answers
    /// with exactly one of two events. On acceptance,
    /// [`FrontendEvent::ProbeQueued`] carries the engine-minted `probe_id`
    /// and the [`crate::ProbeDeliveryExpectation`] the engine believes it can
    /// keep. When the probe cannot be delivered at all — no live pane for the
    /// run, or a terminal worker — it answers
    /// [`FrontendEvent::ProbeRefused`] and queues nothing. Accepting a probe
    /// that will never arrive is the failure mode this split exists to
    /// prevent: the caller could not distinguish it from "arriving shortly".
    ///
    /// One probe is delivered per reply cycle: while a probe is in flight
    /// (written, reply not yet emitted) the rest of the run's queue waits, so
    /// several probes arrive in order rather than piling into the composer at
    /// once. A chore-update notice is written on a separate path and is not
    /// serialized against probes — the agent consumes whichever text reached
    /// its composer first, exactly as it would for a human typing.
    ///
    /// The worker's reply is surfaced asynchronously via
    /// [`FrontendEvent::ProbeReplied`] on the [`probe_topic`] for
    /// `run_id`, and delivery progress can be polled with
    /// [`FrontendRequest::ProbeStatus`]. Mid-turn probes are prefixed with
    /// `[nudge]` in the transcript so the worker and human
    /// readers can identify coordinator-injected text.
    ProbeRun {
        run_id: String,
        text: String,
        /// Queue **priority**, not transport: when `true` the probe is pushed
        /// to the front of the run's queue so it lands before any probe
        /// already waiting there. It does not select a delivery boundary —
        /// the engine picks the earliest one the pane allows either way — and
        /// it is not a precondition for mid-turn delivery.
        #[serde(default)]
        urgent: bool,
        /// Interrupt the worker's in-flight turn so the text lands **now**,
        /// rather than waiting for a boundary the worker may never reach.
        ///
        /// Defaults to `true`, including for a payload from a client too old
        /// to send the field, because that is the behaviour the common case
        /// needs: a probe exists to redirect a worker that is *currently*
        /// going the wrong way, and the boundary a non-interrupting probe
        /// waits for is — for an autonomous run that ends by opening its PR —
        /// the run's last. Waiting for it means the text is read by nobody.
        ///
        /// When `true` the engine answers [`FrontendEvent::ProbeDelivered`]
        /// with the *settled* delivery state: the call blocks for the
        /// driver's declared interrupt budget plus the injection's
        /// verification window, so the caller is told what actually happened
        /// instead of what was accepted. When `false` the engine queues the
        /// probe and answers [`FrontendEvent::ProbeQueued`] exactly as before.
        ///
        /// Setting this to `false` is a real choice with a real cost on the
        /// other side: interrupting aborts whatever the worker was doing —
        /// possibly a partial edit or an in-flight build — so a probe that
        /// genuinely can wait for a boundary should say so and let the
        /// worker finish.
        #[serde(default = "serde_defaults::default_probe_interrupt")]
        interrupt: bool,
    },

    /// Boss-tier RPC: read the current delivery state of one probe, by the
    /// `probe_id` a prior [`FrontendRequest::ProbeRun`] returned.
    ///
    /// Answers [`FrontendEvent::ProbeStatusResult`], or [`FrontendEvent::WorkError`]
    /// when the id is unknown to this engine process (probe ids are minted per
    /// process and are not persisted). This is the queryable half of honest probe
    /// reporting: acceptance says where the engine intends to deliver, this says
    /// how far it actually got.
    ProbeStatus {
        probe_id: String,
    },

    /// Read-only cross-item execution filtering and count cross-tabs.
    QueryExecutions {
        query: crate::ExecutionQuery,
    },


}
