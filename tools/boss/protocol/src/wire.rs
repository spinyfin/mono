use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::dispatch_focus::{DispatchFocusAction, DispatchFocusState};
use crate::engine_app::{EngineToAppRequest, EngineToAppResponse};
use crate::health_wire::EngineHealthReport;
use crate::host_registry_wire::HostSnapshot;
use crate::hosted_pane_status::HostedPaneStatus;
use crate::live_worker_state::LiveWorkerState;
use crate::metrics_wire::MetricLiveEntry;
use crate::tmux_worker_status::TmuxWorkerStatus;

mod type_imports;
use crate::{BoardRefusalAction, BoardRefusalCode};
use type_imports::*;

mod topics;
pub use topics::*;

mod envelope;
pub use envelope::{FrontendEventEnvelope, FrontendRequestEnvelope, TaskListQuery, UnpopulatePreservedTask};

fn default_pool_size() -> i64 {
    1
}

/// Serde default for [`FrontendRequest::ProbeRun`]'s `interrupt` field.
///
/// `true`, so a payload written before the field existed gets the
/// interrupting behaviour rather than the old wait-for-a-boundary one. That
/// direction is deliberate: the boundary-only path is the one that silently
/// lost probes, so an unspecified request must not opt into it by accident.
fn default_probe_interrupt() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FrontendRequest {
    /// Engine-side abandon for a non-terminal `ci_remediations`
    /// attempt. Distinct from `MarkCiRemediationFailed` (the
    /// worker-facing "I gave up" surface) in that the caller is
    /// explicitly stepping away (manual override). Idempotent on rows
    /// already terminal — returns [`FrontendEvent::WorkError`].
    AbandonCiRemediation {
        attempt_id: String,
        reason: String,
    },

    /// Engine-side abandon: flip a non-terminal attempt to `abandoned`
    /// with the supplied reason. Distinct from `mark-failed` in that the
    /// caller is explicitly stepping away (PR closed, parent merged
    /// externally, manual override) rather than declaring the worker
    /// gave up. Idempotent; rows already terminal yield a WorkError.
    AbandonConflictResolution {
        attempt_id: String,
        reason: String,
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
        #[serde(default = "default_pool_size")]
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

    /// Heuristic feedback-loop audit (design §Q4 follow-up, PR #370).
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
    /// broader non-terminal case). Operator-supplied `reason` is recorded
    /// in the engine audit trail and the terminalization log line so the
    /// cancellation is distinct from `orphaned` (engine lost the run) and
    /// `abandoned`.
    CancelExecution {
        execution_id: String,
        /// Operator-supplied reason for the audit trail. Optional; when
        /// absent the engine records a default of `explicit cancel`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        /// Restrict cancellation to never-started executions. Used by
        /// `bossctl executions cancel`; `bossctl work cancel` leaves this
        /// false so it can still tear down a running row.
        #[serde(default)]
        queued_only: bool,
    },

    /// Worker → engine marker (Phase 9 #30): record the worker's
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

    /// Worker-callable: post the read-only answer agent's reply (P3b of
    /// `comment-triggered-document-revisions.md`). The engine resolves
    /// `run_id` (the caller's own `BOSS_RUN_ID`, i.e. `work_executions.id`) to
    /// its bound comment and the comment's `running` `answer_agent_runs`
    /// row — the caller cannot target any other comment or run, by
    /// construction (see `boss comment reply`'s security note). On success:
    /// completes the run (`replied`), appends an `entry_kind = 'answer'`
    /// `comment_thread_entries` row, and transitions the comment
    /// `answering → answered`. Errors (unknown run, run not
    /// `answer_agent`-kind, no `running` row for its comment, or a duplicate
    /// call after the run already completed) surface as `WorkError` so the
    /// agent sees it failed rather than silently no-op-ing.
    CommentsPostAnswer {
        run_id: String,
        body: String,
    },

    /// Operator-authored reply in a bucket-2 comment's thread (P3c "Follow-up
    /// reclassification loop" of `comment-triggered-document-revisions.md`).
    /// Only valid while the comment is `answered` — replying to any other
    /// status is a `WorkError` (in particular, a comment still `answering`
    /// rejects a second follow-up rather than queuing it; design
    /// §"Concurrency/idempotency" describes queuing as the eventual UX, not
    /// yet implemented). On success: appends an `entry_kind =
    /// 'operator_followup'` `comment_thread_entries` row, transitions the
    /// comment `answered → awaiting_followup`, and — off the request's
    /// critical path, mirroring `CommentsCreate`'s classifier dispatch —
    /// reclassifies the follow-up with the accumulated thread as context.
    /// `question` re-enters bucket 2 (`awaiting_followup → answering`,
    /// answer agent runs again); `revision` bridges into
    /// the bucket-1&3 path (`awaiting_followup → active`), carrying the
    /// thread's answer-agent reply into the next `[Revise]` batch's
    /// directive.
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
    /// phase (Maint task 6). Called by the triage agent via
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
    /// `CreateInvestigation` in structure; gate enforcement and dispatch
    /// are implemented in Phase 2 and Phase 3 respectively. Ships dark in
    /// Phase 1: the wire type is parseable but no kind is dispatchable yet.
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

    /// Boss-tier RPC: bring the worker pane hosting `run_id` to the
    /// front in the macOS app. Resolves `run_id → slot_id` via the
    /// engine's worker registry and forwards a `FocusWorkerPane`
    /// engine→app request. Used by `bossctl agents focus`. Returns a
    /// `WorkError` if the run is unknown or has no allocated pane.
    FocusWorkerPane {
        run_id: String,
    },

    /// Generate a guide for an existing PR, capturing sources if needed.
    /// Resolves revisions to their chain root and requires a PR and repository.
    /// Works for open, merged, and closed PRs regardless of automatic rollout
    /// flags. Reuses a live attempt or an already used idempotency token;
    /// otherwise admits a new epoch and immutable version, preserving history.
    /// Replies with [`FrontendEvent::ReviewGuideRetryQueued`] or
    /// [`FrontendEvent::WorkError`].
    GenerateReviewGuide {
        root_task_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        idempotency_token: Option<String>,
    },

    /// Fetch one attention group by id (`atg_…` or `A<n>` short id).
    /// Replies with [`FrontendEvent::AttentionGroupResult`].
    GetAttentionGroup {
        id: String,
    },

    GetAttentionItem {
        id: String,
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

    /// Read the per-driver provider quota snapshot — what each driver's own
    /// provider reports the maintainer has consumed of the current
    /// subscription window. Served from the engine's cache; a probe cycle
    /// runs only when the cache is older than the service's TTL, or when
    /// `refresh` is set and the anti-hammer floor has elapsed. Never
    /// triggered by engine startup. Replies with
    /// [`FrontendEvent::DriverQuotaUsageResult`].
    ///
    /// `refresh` marks an explicit refresh from the Preferences pane; it
    /// bypasses the TTL but not the floor, and a refusal comes back as
    /// `refresh_throttled` on the snapshot rather than as an error or a
    /// silently unchanged timestamp. The handler replies from cache and
    /// pushes a second result if a cycle is due, so the request loop is
    /// never blocked on a probe.
    GetDriverQuotaUsage {
        #[serde(default)]
        refresh: bool,
    },

    /// Query the current driver traffic split (the four-way `grok` /
    /// `claude` / `codex` / `agy` allocation of eligible `standard`-reasoning
    /// implementation work) without changing it. Replies with
    /// [`FrontendEvent::DriverTrafficSplitResult`].
    GetDriverTrafficSplit,
    /// One-shot snapshot of the engine's user-visible configuration
    /// health — currently a single ANTHROPIC_API_KEY presence bit plus
    /// any rendered [`EngineHealthIssue`]s the UI should surface as a
    /// banner / settings-pane warning. Read-only; no side effects.
    /// Replies with [`FrontendEvent::EngineHealthResult`]. The macOS
    /// app calls this on session start so a missing API key cannot
    /// silently break summarization the way it did before #699.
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
    },

    /// Recorded review-finding dispositions and the rejection statistics over
    /// them, narrowed by the filter. Read-only. Replies with
    /// [`FrontendEvent::FindingDispositionReport`].
    GetFindingDispositionReport {
        filter: crate::FindingDispositionFilter,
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

    /// Read-only: the engine-defined metric series catalog — series ids,
    /// titles, value kinds, supported dimensions, default group-by,
    /// named presets, observed dimension values, and per-series coverage.
    /// Backs `boss metrics catalog` and the app Performance tab's chips.
    /// Denied to workers. Replies with [`FrontendEvent::MetricCatalogResult`].
    GetMetricCatalog,

    /// Read-only: one catalog series bucketed over
    /// `[since_epoch_s, until_epoch_s)`. `bucket` is `"hour"` / `"day"` /
    /// `"week"` / `"month"`; omitted, the engine picks from the range.
    /// `group_by` is a catalog dimension id, or omitted for a single
    /// group. Filters AND across dimensions and OR within a dimension's
    /// values. A reply is capped at 5,000 cells; the engine coarsens the
    /// bucket rather than truncating. Backs `boss metrics series`. Denied
    /// to workers. Replies with [`FrontendEvent::MetricSeriesResult`].
    GetMetricSeries {
        series: String,
        since_epoch_s: i64,
        until_epoch_s: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bucket: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        filters: Vec<MetricFilter>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        group_by: Option<String>,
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

    /// Read-only: fetch one markdown document's body from GitHub.
    ///
    /// Identified by the `(repo, path, ref)` triple
    /// [`Self::ListProductDesignDocs`] handed out — `git_ref` is the
    /// commit sha that listing was read at, so the body returned is the
    /// one the operator saw listed even if the branch has moved since.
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

    /// One immutable review-guide version's full Markdown content, by id.
    /// Fetched only when a viewer actually opens the guide — board/task
    /// detail replies use [`Self::GetReviewGuideSummary`] alone. Replies
    /// with [`FrontendEvent::ReviewGuideContent`] (`content: None` when the
    /// version id is unknown).
    GetReviewGuideContent {
        version_id: String,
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

    GetRun {
        id: String,
    },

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
        minimum_age_secs: i64,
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
    /// Fold-in note (see `tools/boss/docs/designs/token-usage-window.md` §4):
    /// when `GetMetricSeries` from the performance-metrics catalog lands,
    /// `boss-usage-report`'s series builder maps onto `MetricSeriesReport`
    /// (`measurement` → `Tokens`/`Usd`; counts and ratios → catalog series
    /// over the same projection) without changing the builder or its tests.
    /// Delete this variant only once the Over-time view consumes the catalog.
    ///
    /// The fields sit flat beside `type`; see [`crate::TokenUsageSeriesRequest`].
    /// Replies with [`FrontendEvent::TokenUsageSeries`].
    GetTokenUsageSeries(crate::TokenUsageSeriesRequest),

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

    /// Boss-tier RPC: place an explicit operator hold on the live run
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
    /// [`FrontendEvent::AttentionMergesList`]. Empty until the dedup
    /// creation/sweep paths (P1203 tasks 5/7) start writing rows.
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

    ListChores {
        product_id: String,
        /// Phase 3 dep filter (Q6). See [`Self::ListProjects`].
        #[serde(default)]
        dep_filter: Option<DependencyFilter>,
        /// See [`Self::ListTasks::include_deleted`].
        #[serde(default)]
        include_deleted: bool,
    },

    /// Read-only: list `ci_remediations` rows. The CLI surface is
    /// `boss engine ci list` (design Phase 11 #35). Filters are AND-ed;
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
    /// `boss engine conflicts list` (design Phase 5 / #13). Filters are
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
    /// `kind` discriminator. Design Phase 11 #36.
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
    /// 001 AI #5). Replies with [`FrontendEvent::FeatureFlagsList`].
    /// Read-only; no side effects.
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

    /// Open and historical operator questions for a task.
    ListOperatorQuestions {
        id: String,
    },

    /// All `planner_runs` audit rows for a project, newest first. Backs
    /// `boss project plan-runs <project>` — the operator's after-the-fact
    /// window into auto-populate invocations they could not watch. See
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
        /// Phase 3 dep filter (Q6). Restricts the returned list to
        /// rows that match a dependency-graph predicate before any
        /// CLI-side filters (status / match / id). Backwards-
        /// compatible: pre-Phase-3 callers omit the field and get the
        /// historical behaviour.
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
        /// Phase 3 dep filter (Q6). See [`Self::ListProjects`].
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
        /// Phase 3 dep filter (Q6). See [`Self::ListProjects`].
        #[serde(default)]
        dep_filter: Option<DependencyFilter>,
        /// When `true`, soft-deleted rows (`deleted_at IS NOT NULL`) are
        /// included in the result so the operator can find a tombstoned
        /// task to `restore` it. Defaults to `false` — pre-existing
        /// callers omit the field and keep the historical live-only view.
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

    /// Worker → engine marker (Phase 9 #30): flip a non-terminal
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

    /// Worker → engine marker (Phase 9 #30): record that the worker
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

    /// Worker → engine, *validated* terminal signal (Phase 9 #30,
    /// reconciled 2026-05-17 layered design call; re-validated per the
    /// T2764 postmortem, PR spinyfin/mono#2023): the worker claims it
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
    },

    /// Operator entry point for the auto-populate Planner/Materializer
    /// (design P783 §2 "Reusability" #2 — "plan this project now" /
    /// replan). Builds the same `PlannerInput` the design-PR-merge
    /// trigger builds — from the project's stored `design_doc_path`,
    /// fetched live from GitHub — and runs the identical claim →
    /// pre-seeded check → fetch → plan → validate → apply → audit →
    /// surface pipeline, stamping `planner_runs.caller = "operator"`.
    ///
    /// `dry_run` runs infer + validate and returns the proposal without
    /// materializing or claiming the per-project idempotency gate — a
    /// preview of what a real run would do. `force` bypasses the
    /// pre-seeded refusal (a project that already has implementation
    /// tasks); the Materializer's `(name, project_id)` dedup makes a
    /// forced re-populate additive, never destructive. `cap` overrides
    /// the planner's task-count guardrail (`None` keeps the engine
    /// default); proposals over the cap are rejected whole. Replies with
    /// [`FrontendEvent::PlanProjectResult`].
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
        #[serde(default = "default_probe_interrupt")]
        interrupt: bool,
    },

    /// Boss-tier RPC: read the current delivery state of one probe, by the
    /// `probe_id` a prior [`FrontendRequest::ProbeRun`] returned.
    ///
    /// Answers [`FrontendEvent::ProbeStatusResult`], or
    /// [`FrontendEvent::WorkError`] when the id is unknown to this engine
    /// process (probe ids are minted per process and are not persisted). This
    /// is the queryable half of honest probe reporting: acceptance says where
    /// the engine intends to deliver, this says how far it actually got.
    ProbeStatus {
        probe_id: String,
    },

    /// Boss-only RPC: mark the execution backing `run_id` as the
    /// terminal `orphaned` status and preserve its cube workspace
    /// lease so a fresh execution can resume against the same branch.
    /// Used by `bossctl agents reap` for orphans that the engine
    /// startup heuristics missed — e.g. when the cube lease is still
    /// within its TTL because the previous app crash was recent.
    /// Returns `WorkError` if the run id is unknown or already
    /// terminal.
    ReapRun {
        run_id: String,
    },

    /// Append an effort-level escalation event (design §Q5, PR
    /// #370 follow-up). Wire surface used by the sibling
    /// escalation-handler task; this task ships the row format and
    /// the read path. Engine assigns `id` and `created_at`; the
    /// caller passes the row's original / new level and the §Q4
    /// markers the heuristic recorded against the row at creation.
    /// Replies with [`FrontendEvent::EffortEscalationRecorded`].
    RecordEffortEscalation {
        work_item_id: String,
        original_level: crate::EffortLevel,
        new_level: crate::EffortLevel,
        markers: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rule_id: Option<String>,
    },

    /// Worker-facing telemetry surface closing the producer-side
    /// blind spot in `conflict_resolutions`
    /// (`merge-conflict-reduction-and-fast-resolution-for-parallel-tasks.md`
    /// T1): a normal (non-conflict-resolution) worker's own `cube
    /// workspace rebase` reported `REBASED_WITH_CONFLICTS` mid-task —
    /// resolved inline and never surfaced to `conflict_watch`. The CLI
    /// surface is `boss engine conflicts record-producer`. The engine
    /// resolves `product_id` / `work_item_id` / any existing `pr_url`
    /// from `execution_id`; the row is inserted already terminal
    /// (`status = 'succeeded'`, `event_source = 'producer_rebase'`) —
    /// by the time a worker calls this it has already resolved the
    /// conflict, so there is no separate pending/running lifecycle to
    /// track. Replies with [`FrontendEvent::ConflictResolution`].
    RecordProducerSideConflict {
        execution_id: String,
        head_branch: String,
        base_branch: String,
        conflicted_files: Vec<String>,
    },

    /// App-only acknowledgement of a destructive coordinator recreate — either
    /// the model-mismatch prompt or an operator-initiated reset. The expected
    /// token prevents a delayed confirmation from destroying a coordinator
    /// that recovery (or another confirmed recreate) has already replaced.
    RecreateCoordinator {
        expected_spawn_token: String,
        #[serde(default)]
        reason: CoordinatorRecreateReason,
        /// Explicit override when no fresh handoff is available.
        #[serde(default)]
        force_without_handoff: bool,
    },

    /// App self-identifies as the singleton app session. The engine
    /// rejects this unless `LOCAL_PEERPID` matches the app's pid (the
    /// engine's parent). After registration, `EngineRequest` events
    /// flow to this session only.
    RegisterAppSession,

    /// App reports the capability IDs compiled into this build. The
    /// engine updates its in-memory capability registry so the flag
    /// system can detect when a flag is enabled but its backing
    /// capability is absent. Sent once per session immediately after
    /// [`Self::RegisterAppSession`] is acknowledged. Replies with
    /// [`FrontendEvent::FeatureFlagsList`] so the flag pane
    /// immediately reflects accurate `capability_present` state.
    RegisterCapabilities {
        capability_ids: Vec<String>,
    },

    /// Boss-tier RPC: release a previously-placed [`Self::HoldRun`] hold
    /// on `run_id`, restoring the idle-park/auto-reap sweeps' normal
    /// behavior for it. Idempotent — releasing a run with no hold in
    /// place still replies `RunHoldReleased`. Used by `bossctl agents
    /// release-hold`. Replies with [`FrontendEvent::RunHoldReleased`].
    ReleaseHoldRun {
        run_id: String,
    },

    /// Release a project's staged auto-populate batch (design
    /// §"Operator review checkpoint"): flips `autostart = true` on every
    /// non-deleted task tagged with the project's live `planner_runs`
    /// row (`outcome = 'staged'`), so the normal dispatcher picks them up
    /// on its next pass. Errors if there is no staged run for the
    /// project (nothing to release, or it was already released).
    /// Replies with [`FrontendEvent::ReleaseProjectResult`].
    ReleaseProject {
        project_id: String,
    },

    /// App notifies the engine that a review terminal window has closed
    /// and the associated workspace lease should be released. This is
    /// fire-and-forget: the engine logs failures but does not reply.
    ReleaseReviewTerminal {
        lease_id: String,
    },

    /// Drop the `(dependent, prerequisite, relation)` edge. No-op if
    /// the edge does not exist (mirrors `boss <kind> delete` on an
    /// already-archived row).
    RemoveDependency {
        #[serde(flatten)]
        input: RemoveDependencyInput,
    },

    /// Deregister a remote host. Fails for the built-in `local` host
    /// (matching the `bossctl hosts remove` invariant). Replies with
    /// [`FrontendEvent::HostRemoved`] on success or
    /// [`FrontendEvent::Error`] on failure.
    RemoveHost {
        id: String,
    },

    /// Remove one user-defined capability tag from a host. Only user
    /// tags can be removed; auto-discovered tags are managed by the
    /// engine heartbeat. Replies with [`FrontendEvent::HostUpdated`].
    RemoveHostTag {
        host_id: String,
        tag: String,
    },

    ReorderProjectTasks {
        project_id: String,
        task_ids: Vec<String>,
        /// The card the user moved, set by the board's Move Up/Down. When
        /// present a refusal comes back as [`FrontendEvent::WorkItemRefused`]
        /// naming this card; when absent (the CLI) it is a plain `WorkError`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        moved_task_id: Option<String>,
    },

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

    /// Coordinator proposal only; confirmation requires the pinned app process.
    RequestCriticalPriority {
        ids: Vec<String>,
        ask: String,
    },

    RequestExecution {
        #[serde(flatten)]
        input: RequestExecutionInput,
    },

    /// App → engine: the Agents view is showing a live local worker it has
    /// no viewer (terminal pane) for, and asks the engine to send
    /// `AttachWorkerPane` for that run again. Sent when the view (or the
    /// page holding the worker) becomes visible, never on a timer — the
    /// engine's own bounded retry covers a failed attach while the user is
    /// not looking. Idempotent: an attach for a run the app already hosts
    /// succeeds without creating a second viewer. Fire-and-forget; the
    /// outcome arrives as `AttachWorkerPane` (or as
    /// `LiveWorkerState::viewer_attach_error` on the live-state topic).
    RequestWorkerPaneAttach {
        run_id: String,
    },

    /// Consume an unexpired request after an app confirmation or denial.
    ResolveCriticalPriorityRequest {
        id: String,
        confirm: bool,
    },

    /// App → engine, read-only: resolve the human label (work item short id
    /// and title, PR, and what the run was for) of each listed execution
    /// from the durable execution → work item → PR binding. The Agents view
    /// sends the ids of runs the engine has released, whose live-worker
    /// state is gone, so a finished pane keeps naming its work item. Replies
    /// with [`FrontendEvent::ExecutionLabelsResolved`] carrying one label per
    /// requested id (a deleted work item or unknown execution is a label
    /// with that status, never an error). No DB writes; no topic events.
    ResolveExecutionLabels {
        execution_ids: Vec<String>,
    },

    /// Read-only: resolve a project's design-doc pointer into the
    /// structured [`ResolveProjectDesignDocOutput`] the UI consumes.
    /// Engine-side this is `WorkDb::resolve_project_design_doc`
    /// composed with a cheap check against the engine's in-flight
    /// execution list to populate
    /// [`ProjectDesignDocState::Resolved::workspace_path`].
    /// No DB writes; no topic events.
    ResolveProjectDesignDoc {
        project_id: String,
    },

    /// Inverse of [`Self::DeleteWorkItem`]: clear the `deleted_at`
    /// tombstone on a soft-deleted task, making it visible again. The
    /// `id` accepts a canonical `task_…` id or a friendly short id
    /// (`T43`); the engine resolves the friendly form against
    /// soft-deleted rows too, so a tombstoned task is still findable.
    /// Idempotent — restoring an already-live row succeeds as a no-op.
    /// Replies with [`FrontendEvent::WorkItemRestored`] on success.
    RestoreWorkItem {
        id: String,
    },

    /// Boss-only break-glass RPC: instruct the app to tear down
    /// whatever pane is hosted in `slot_id` and free the slot in the
    /// app's own bookkeeping — WITHOUT resolving through a run id.
    /// Exists for "husk" panes: a pane the app still hosts but the
    /// engine has no live-tracked run for (crash, terminal-fail path
    /// bug, spawn-ack timeout). `bossctl agents retire-pane` resolves a
    /// crew name or run id to `slot_id` client-side (durable-state
    /// resolution, same as every other `agents` verb); the wire request
    /// itself stays slot-keyed since that is what actually identifies a
    /// pane to the app.
    ///
    /// Refuses with `WorkError` when the engine's own
    /// `LiveWorkerStateRegistry` still shows a live (non-terminal) run
    /// in `slot_id`, or shows a terminal entry contradicted by real
    /// recent hook/tool activity — either way that pane is not safe to
    /// tear down blind, and the caller must use `agents stop` instead.
    /// When the registry has no entry at all but durable state
    /// corroborates a still-running process for an inferred-terminal
    /// execution (the shape a worker the engine lost track of takes),
    /// this no longer refuses: it performs the same durable-state
    /// teardown `agents stop` uses, then completes the retirement.
    /// Idempotent otherwise: a slot the app doesn't recognise (already
    /// released, never allocated) still replies `PaneRetired`.
    RetirePane {
        slot_id: u8,
    },

    /// User-facing reset for an `in_review` PR that has been blocked
    /// by the CI auto-fix flow. Accepts either a work-item id or a
    /// `ci_remediations` attempt id (the engine resolves an attempt id
    /// to its parent's `work_item_id`). Resets `tasks.ci_attempts_used`
    /// to 0 and, when the parent is `blocked: ci_failure_exhausted`,
    /// flips it back to `in_review` so the next merge-poller sweep
    /// re-fires the auto-fix path. Design Phase 11 #35; see also Q11.
    RetryCiRemediation {
        /// Either a `ci_remediations` attempt id (`cir_…`) or a
        /// work-item id. The engine handles both shapes.
        selector: String,
    },

    /// Reset a terminal-failure attempt back to `pending` so the
    /// dispatcher re-spawns a worker. Valid for rows whose status
    /// is `failed` or `abandoned`; calling on a non-terminal row
    /// (`pending` / `running`) is rejected. The parent work item is
    /// re-flipped to `blocked: merge_conflict` and the new
    /// `blocked_attempt_id` points at the reset row. See Phase 5 #13.
    ///
    /// Also valid for a `deferred` row, where it means "resolve this
    /// conflict now": the deferral ends as `human_request`, the parent
    /// stays in review, and the conflict watcher starts the resolution on
    /// its next pass. The reply carries the ended deferral row.
    RetryConflictResolution {
        attempt_id: String,
    },

    /// Retry generation from an already selected comparison. Unlike
    /// `GenerateReviewGuide`, this explicitly replaces a live attempt.
    /// Replaying an idempotency token returns its original attempt. Replies
    /// with `ReviewGuideRetryQueued`, or `WorkError` if no comparison exists.
    RetryReviewGuide {
        root_task_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        idempotency_token: Option<String>,
    },

    /// Boss-tier RPC: ask the macOS app to scroll the kanban to a
    /// specific work item's card and play a short transient highlight.
    /// `id` accepts a canonical id (`task_…`, `proj_…`) or a
    /// short-id form (`T607`). Idempotent — repeat calls re-pulse
    /// without animation overlap. Replies with [`FrontendEvent::WorkItemRevealed`]
    /// on success or [`FrontendEvent::WorkError`] on failure (item not
    /// found, item deleted, app not running, unknown id format).
    RevealWorkItem {
        id: String,
    },

    /// Mark an active decision as `revoked` (no longer in force, no
    /// successor). Idempotent when already revoked. Replies with
    /// [`FrontendEvent::DecisionUpdated`].
    RevokeDecision {
        id: String,
    },

    /// Enqueue an out-of-schedule triage fire for an automation.
    /// `force = true` bypasses the open-task cap. Replies with
    /// [`FrontendEvent::AutomationRunEnqueued`] when the fire was accepted,
    /// or [`FrontendEvent::WorkError`] if the cap gate blocks it (and
    /// `force` was not set).
    RunAutomation {
        automation_id: String,
        force: bool,
    },

    /// Boss-tier RPC: write `text` into the worker pane hosting
    /// `run_id` as if the user typed it. Resolves `run_id → slot_id`
    /// via the worker registry and delivers through tmux `send-keys`.
    /// Used by `bossctl agents send`. Returns `WorkError` if the run
    /// is unknown, has no tmux-hosted pane, or the write is refused.
    SendInputToWorker {
        run_id: String,
        text: String,
    },

    /// Pause or resume automation-originated activity. When `paused = true`
    /// the engine holds NEW automation activity: the automation scheduler
    /// (and `bossctl` / `boss automation run`'s manual fire) stop starting
    /// triage passes, and `drain_ready_queue` stops claiming executions
    /// bound for the automation pool (both fresh triage executions and
    /// tasks a triage worker produces) until a subsequent
    /// `SetAutomationPaused { paused: false, .. }` call. Already-running
    /// automation workers are NOT interrupted — they complete normally,
    /// including recording whatever task their triage decision produces.
    /// The flag is persisted to `state.db` so it survives an engine
    /// restart. Idempotent: pausing while already paused (or resuming
    /// while already running) is a no-op.
    ///
    /// `reason` is **required** when `paused = true` — the engine rejects
    /// a missing or empty reason with [`FrontendEvent::WorkError`] rather
    /// than falling back to a default, so automation can never be paused
    /// anonymously. Ignored when `paused = false`; resuming always clears
    /// any previously-stored reason. `bossctl automation pause` also
    /// requires `--reason` client-side (clap rejects the invocation
    /// outright when it is omitted) — no default is synthesized at
    /// either layer.
    ///
    /// Independent of [`FrontendRequest::SetDispatchPaused`]: a dispatch
    /// pause already holds automation-pool *spawns* (automation rows are
    /// not exempt from it, same as main-pool rows) but does not stop the
    /// automation scheduler from creating new triage executions — they
    /// just queue `ready` until dispatch resumes. This flag additionally
    /// stops those triage passes from starting in the first place, which
    /// matters when the goal is curbing runaway automation-produced work
    /// items rather than just throttling dispatch. Toggling one flag never
    /// changes the other. Replies with [`FrontendEvent::AutomationStateResult`].
    SetAutomationPaused {
        paused: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },

    /// Set (or clear) a work item's per-PR `tasks.ci_attempt_budget`
    /// override. Pass `Some(n)` (clamped server-side to `0..=10`) or
    /// `None` (clear → product default applies). Backs
    /// `boss engine ci budget set`.
    SetCiBudget {
        work_item_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        budget: Option<i64>,
    },

    /// Human engine setting, independent of the four-way driver allocation.
    SetCodexSolPercentage {
        percentage: u8,
    },

    /// Replace the coordinator session handoff with `body`. Written by the
    /// coordinator session itself (`boss handoff write`), never
    /// synthesized by the engine. The engine stamps the write with the
    /// current time and the writing session's spawn token, which is what
    /// lets the next session judge staleness. Rejected with
    /// [`FrontendEvent::WorkError`] when `body` is blank or exceeds the
    /// engine's size cap — a handoff is a brief, not a transcript. Replies
    /// with [`FrontendEvent::CoordinatorHandoffSet`].
    /// Requires coordinator peer ancestry and the private session authorization;
    /// an omitted credential from an older client fails closed.
    SetCoordinatorHandoff {
        body: String,
        /// Session credential from the private start brief, never an environment variable.
        #[serde(default)]
        authorization: String,
    },

    /// Set the interactive-pool (Bridge Crew, Lower Decks, Deck 3, Deck 4)
    /// concurrency cap that `drain_ready_queue` enforces separately from the
    /// underlying 32-slot main worker pool (see `MAX_CONCURRENT_INTERACTIVE_WORKERS`).
    /// `limit` must be at least 1 — `0` is rejected with
    /// [`FrontendEvent::WorkError`], since it would wedge all mainline
    /// dispatch with no error surface; values above `MAX_WORKER_POOL_SIZE`
    /// (there are no backing slots or panes above that) are clamped down to
    /// it. Persisted to `state.db` so it survives an engine restart.
    /// Raising the cap kicks the scheduler so newly-available capacity is
    /// used immediately rather than sitting idle until the next
    /// naturally-triggered drain pass; lowering it takes effect on the very
    /// next drain pass, since the cap check is re-read live on every pass.
    /// Spilled automation counts toward this cap exactly like mainline work
    /// (see `claim_worker_spill`); the review pool is NOT gated by it and
    /// keeps dispatching from its own pool regardless. Replies with
    /// [`FrontendEvent::DispatchConcurrencyResult`] or
    /// [`FrontendEvent::WorkError`] when `limit == 0`.
    SetDispatchConcurrency {
        limit: usize,
    },

    /// Pause or resume global dispatch. When `paused = true` the engine
    /// stops dispatching new executions from every source (auto-dispatch,
    /// reconciliation, dependency-gate-clear, manual start) until a
    /// subsequent `SetDispatchPaused { paused: false, .. }` call.
    /// Already-running executions are NOT interrupted — they complete
    /// normally. The flag is persisted to `state.db` so it survives an
    /// engine restart. Idempotent: pausing while already paused (or
    /// resuming while already running) is a no-op.
    ///
    /// `reason` is **required** when `paused = true` — the engine rejects
    /// a missing or empty reason with [`FrontendEvent::WorkError`] rather
    /// than falling back to a default, so dispatch can never be paused
    /// anonymously (this is what
    /// [`crate::PauseReason`] enforces at the engine layer). Ignored when
    /// `paused = false`; resuming always clears any previously-stored
    /// reason, so a later pause never inherits a stale one. `bossctl
    /// dispatch pause` also requires `--reason` client-side (clap rejects
    /// the invocation outright when it is omitted) — no default is
    /// synthesized at either layer. Programmatic pausers (e.g. the
    /// spawn-capability circuit breaker) always supply their own specific
    /// reason.
    ///
    /// Independent of [`FrontendRequest::SetAutomationPaused`]: this pause
    /// already holds automation-pool executions from claiming a slot (they
    /// are not exempt, same as main-pool rows) but does NOT stop the
    /// automation scheduler from creating new triage executions or a
    /// running triage worker from recording a produced task — those keep
    /// queueing and drain once dispatch resumes. Pausing dispatch never
    /// sets or implies the automation-pause flag, and vice versa. Replies
    /// with [`FrontendEvent::DispatchStateResult`].
    ///
    /// `scope` chooses what the pause holds (see [`DispatchPauseScope`]).
    /// Absent means the default, [`DispatchPauseScope::NewWork`]: new work is
    /// held and PR-review / review-guide executions stay exempt.
    /// [`DispatchPauseScope::AllSpawns`] holds every pool, reviews included —
    /// for when the spawn path itself is suspect. Ignored when
    /// `paused = false`.
    SetDispatchPaused {
        paused: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope: Option<DispatchPauseScope>,
    },

    /// Set the driver traffic split: how eligible `standard`-reasoning
    /// implementation work (`task_implementation`, `chore_implementation`,
    /// `revision_implementation`) is allocated four ways between the
    /// `grok`, `claude`, `codex`, and `agy` drivers.
    ///
    /// The four shares must sum to exactly 100. A split that does not is
    /// **rejected** with [`FrontendEvent::WorkError`] — never clamped,
    /// redistributed, or normalised into something valid-looking. Any one,
    /// two, or three shares may be `0`, and a share of `0` sends that driver
    /// literally nothing — 0% is off for allocated work. Explicit per-item
    /// or product pins still route to a driver at 0%.
    ///
    /// Persisted to `state.db` as a single value, so an edit is one atomic
    /// write no concurrent dispatch can observe half-applied, and it
    /// survives an engine restart. Applies to executions created from this
    /// point on only — an execution already dispatched keeps whatever
    /// driver it was recorded with at creation time; nothing live is
    /// reassigned. Assignment within the eligible slice is a deterministic
    /// hash of the work item's own id against the split's boundaries, not a
    /// per-attempt coin flip, so the same row under the same split always
    /// lands on the same driver. Changing the split moves the boundaries
    /// and therefore reallocates some not-yet-dispatched rows, which is
    /// intended. An explicit `--driver` on a row, or a product's
    /// `default_driver`, always wins over the split.
    /// Replies with [`FrontendEvent::DriverTrafficSplitResult`].
    SetDriverTrafficSplit {
        split: DriverTrafficSplit,
    },

    /// Toggle one feature flag on or off. The engine updates the
    /// in-memory map and rewrites the on-disk file atomically; the
    /// new value is visible to consumer-side `is_enabled` calls the
    /// moment this request returns. The reply
    /// ([`FrontendEvent::FeatureFlagSet`]) confirms the persisted
    /// state and is the round-trip "the engine has reloaded" signal
    /// the debug pane uses to render the toggle as committed.
    SetFeatureFlag {
        name: String,
        enabled: bool,
    },

    /// Enable or disable a registered host. Disabled hosts receive no
    /// new work dispatches. Replies with [`FrontendEvent::HostUpdated`]
    /// on success or [`FrontendEvent::Error`] when the id is unknown.
    SetHostEnabled {
        id: String,
        enabled: bool,
    },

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

    /// Replace the `[backup.offsite]` off-machine backup configuration.
    /// The engine validates (an enabled config needs an absolute
    /// `destination`; retention cannot be 0/0), persists to
    /// `settings.toml` atomically, and replies with
    /// [`FrontendEvent::OffsiteBackupSettings`] carrying the saved
    /// values. The engine reads this section at startup, so a change
    /// takes effect on the next engine restart.
    SetOffsiteBackup {
        enabled: bool,
        #[serde(default)]
        destination: Option<String>,
        keep_hourly: u32,
        keep_daily: u32,
    },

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

    /// Set one per-installation setting. The engine persists to
    /// `settings.toml` atomically; consumer-side reads see the new
    /// value the moment this returns. The reply
    /// ([`FrontendEvent::SettingSet`]) confirms the persisted value.
    SetSetting {
        key: String,
        enabled: bool,
    },
    /// Set (or clear) a task's per-task doc pointer. Independent of
    /// `kind` — any leaf work item may carry one. Persists the three
    /// `tasks.doc_*` columns per [`SetTaskDocPointerInput`]'s semantics
    /// and replies with the updated `Task` row wrapped in a
    /// `WorkItemUpdated` event — same shape `UpdateWorkItem` returns.
    /// Publishes a `work_invalidated` topic event on the task's product
    /// so other connected clients see the change (and `get_work_tree`
    /// re-resolves `doc_link_state`).
    SetTaskDocPointer {
        #[serde(flatten)]
        input: SetTaskDocPointerInput,
    },

    /// Token-authenticated shutdown. The engine writes a random token
    /// to `~/Library/Application Support/Boss/engine-control.token`
    /// (mode 0600) at startup; callers that want to ask the engine to
    /// exit cleanly read the token file and send it here. The engine
    /// validates the token verbatim and, on match, replies with
    /// [`FrontendEvent::ShutdownAccepted`] then triggers the same
    /// graceful-shutdown path SIGTERM takes. A mismatch replies with
    /// [`FrontendEvent::ShutdownRejected`] and records an audit entry.
    ///
    /// Replaces SIGTERM as the everyday "restart engine" gesture — see
    /// issue #705. The macOS app, `boss engine stop`, and bossctl all
    /// take this route; SIGTERM remains the OS-shutdown fallback.
    Shutdown {
        token: String,
    },

    /// App reports that it can once again host worker panes — sent after
    /// `GhosttyRuntime` observes `NSWorkspace.didWakeNotification` /
    /// `screensDidWakeNotification` and confirms an active display is
    /// present. Without this, a sleep/wake cycle that briefly stranded a
    /// viewer attach (`ghostty_surface_new` returning NULL for the #800
    /// no-active-display condition) only gets redispatched on the next
    /// periodic sweep/heartbeat tick, which can lag the wake by up to a
    /// minute. The engine reacts by kicking the scheduler immediately so
    /// any work stranded by the sleep is redispatched as soon as the app
    /// can host it again. Fire-and-forget; no response expected.
    SpawnCapabilityRestored,

    /// Start a complete project's postmortem, or return the existing one.
    /// Refuses while open tasks or planning remain.
    StartProjectPostmortem {
        project_id: String,
    },

    /// Boss-tier RPC: tear down (token-verified) the tmux session hosting
    /// `run_id`, detach the app viewer, and release the cube workspace
    /// its execution still holds.
    /// Used by `bossctl agents stop`. Idempotent — duplicate requests
    /// (or one racing with completion-detection) collapse to a no-op
    /// on the second pass.
    StopRun {
        run_id: String,
    },

    /// Worker → engine: store one image for the worker's own verification and
    /// local inspection,
    /// synchronously validated and copied into the engine's blob store
    /// before the reply.
    ///
    /// **The worker submits a path, not bytes.** The engine opens the file
    /// itself, which keeps a multi-megabyte PNG off the socket and makes the
    /// stored bytes the ones actually on disk rather than a re-encoding. That
    /// only works because worker and engine share a machine — the same
    /// local-peer constraint the proposal API already carries, and the same
    /// [`ProposalErrorCode::NoLocalPeer`] refusal for a caller that does not.
    ///
    /// Because the engine reads a path the *worker* chose, the path is
    /// confined: it must resolve inside the attributed execution's cube
    /// workspace or under a system temp dir, and the bytes must be a real PNG
    /// or JPEG by magic number. A worker cannot use this verb to pull an
    /// arbitrary file into an HTTP-served store.
    ///
    /// Validated against the caps in `boss_protocol::types::attachment`
    /// (size, pixel dimensions, per-execution and per-work-item counts).
    /// Every violation is a **loud** typed refusal — nothing is downscaled,
    /// truncated, or silently dropped.
    ///
    /// Idempotent on `(execution_id, content_digest)`: resubmitting the same
    /// image inside one run returns the existing row with
    /// `already_stored: true` rather than duplicating it, so a retried
    /// command is safe. There is no caller-supplied idempotency key because
    /// the bytes already are one.
    ///
    /// Replies with [`FrontendEvent::AttachmentStored`] or
    /// [`FrontendEvent::ProposalRejected`].
    SubmitAttachment {
        run_id: String,
        /// Path to the image, as the worker sees it. Absolute, or relative to
        /// the engine's cwd — which is almost never what a worker means, so
        /// the CLI absolutises it against the worker's cwd before sending.
        path: String,
        /// One line on what the image shows. Optional but strongly
        /// encouraged: it is the caption the gallery renders, and "what am I
        /// looking at" is the local inspector's first question.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        caption: Option<String>,
    },

    /// Worker → engine: submit one typed proposal, synchronously validated
    /// and persisted before the reply.
    ///
    /// This is the mediated replacement for the marker/fenced-block seams.
    /// Its defining property is that a malformed submission comes back as a
    /// typed, field-level [`FrontendEvent::ProposalRejected`] *while the
    /// worker is still running*, so it can fix and retry — rather than
    /// failing a transcript scrape at Stop, when nothing can be done about it.
    ///
    /// **Attribution is verified identity.** The engine derives which
    /// execution is proposing from the socket peer's pid (walked up to a
    /// registered worker run), never from a field on this request.
    /// `run_id` — the caller's own `BOSS_RUN_ID`, i.e. `work_executions.id` —
    /// is a **cross-check, not a credential**: the engine rejects when it
    /// disagrees with the peer-resolved run, which catches a misconfigured
    /// env or a command copy-pasted between worker panes. A connection with
    /// no local peer pid (a remote SSH worker) is rejected outright in v1.
    ///
    /// **Idempotent** on `(execution_id, idempotency_key)`: a resubmission
    /// returns the existing row with `already_submitted: true` rather than
    /// erroring or duplicating, so a retried command and a resumed run are
    /// both safe. Omit `idempotency_key` and the engine derives one from the
    /// execution id, kind, and a content hash of the canonicalised payload.
    ///
    /// Rate-capped per execution (32 total, 8 per kind) — runaway-loop
    /// protection, not scarcity. Replies with
    /// [`FrontendEvent::ProposalSubmitted`] or
    /// [`FrontendEvent::ProposalRejected`].
    SubmitProposal {
        run_id: String,
        kind: ProposalKind,
        /// The kind-matched payload object (see the per-kind payload structs
        /// in `boss_protocol::types::proposal`). Carried as raw JSON rather
        /// than a typed enum so validation happens in the engine, where a
        /// missing/misspelled/mistyped key becomes a per-field complaint
        /// instead of one positional serde error at the wire boundary.
        payload: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        idempotency_key: Option<String>,
    },

    Subscribe {
        topics: Vec<String>,
    },

    /// Mark an active decision as `superseded` by a successor decision.
    /// Both ids must be on the same product; the successor must be
    /// `active`. Replies with [`FrontendEvent::DecisionUpdated`] carrying
    /// the superseded (predecessor) row.
    SupersedeDecision {
        id: String,
        successor_id: String,
    },

    /// Trigger an immediate reconcile pass for a single product's external
    /// tracker binding. Runs the same per-product logic as the periodic
    /// loop but synchronously in response to an explicit request. Useful
    /// for `boss product sync-external-tracker <selector>`. Replies with
    /// [`FrontendEvent::ExternalTrackerSyncStarted`] when the pass starts,
    /// or [`FrontendEvent::WorkError`] if the product has no binding.
    SyncProductExternalTracker {
        product_id: String,
    },

    /// Tail the most recent transcript chunk for `run_id`. `run_id`
    /// may be either an `exec_*` (execution) or `run_*` (work_runs)
    /// id — `bossctl agents transcript` passes the execution id (the
    /// alias the live registry uses); programmatic callers may pass
    /// the work_runs id.
    ///
    /// The engine resolves the transcript path via the dispatcher's
    /// in-memory cache, falling back to either DB namespace, and
    /// returns the trailing `lines` lines (raw JSONL — the caller
    /// decides how to render).
    ///
    /// Error shapes (all `WorkError`, distinguishable by message
    /// prefix so callers can branch):
    /// - `transcript not yet available for run <id>: …` — the run is
    ///   known and live, but no hook has carried a `transcript_path`
    ///   yet. Transient; retry in a few seconds. (Use this prefix to
    ///   distinguish a still-buffering live worker from a genuinely
    ///   unknown id — pre-fix the engine reported both as `unknown
    ///   run`, which masked the live-vs-stale distinction.)
    /// - `run <id> has no transcript path recorded` — the run/execution
    ///   is known but terminal and never persisted a transcript path.
    /// - `unknown run: <id>` — no live entry, no DB row matches.
    TailRunTranscript {
        run_id: String,
        lines: usize,
    },

    /// Re-fire the automated review pipeline for a PR on demand —
    /// `bossctl review start --pr <n>`. Enqueues a fresh `pr_review`
    /// execution against the work item bound to `pr_number`, the same
    /// dispatch path the engine's dead-review auto-recovery sweep uses
    /// (see `pr_review_recovery`). Useful for post-hoc review after an
    /// incident (a prior reviewer died without producing findings) or a
    /// deliberate re-review after significant new commits.
    ///
    /// `repo` disambiguates when the same PR number exists in more than
    /// one repo (mirrors `FindWorkItemsByPr`'s ambiguity handling).
    ///
    /// Replies with [`FrontendEvent::PrReviewTriggered`] on success, or
    /// `WorkError` when: no work item is bound to the PR (or the match
    /// is ambiguous and `repo` doesn't narrow it to one), the item has
    /// no open PR, the item is terminal, or a live execution already
    /// claims the item.
    TriggerPrReview {
        pr_number: i64,
        #[serde(default)]
        repo: Option<String>,
    },

    /// Store the Trunk org API token, provisioned by `boss engine trunk
    /// set-token` (read from stdin/prompt on the CLI side — never argv).
    /// Persisted to the OS keychain; never logged, never written to the
    /// DB or repo. Replies with [`FrontendEvent::TrunkStatus`] reflecting
    /// the newly stored token.
    TrunkSetToken {
        token: String,
    },

    /// Report whether a Trunk org API token is configured (env override or
    /// keychain). Once a `trunk_queue`-mechanism product exists, the reply
    /// will also carry a live `getQueue` smoke-check result in
    /// `queue_check`; until then that field is always unset. Replies with
    /// [`FrontendEvent::TrunkStatus`].
    TrunkStatus,

    /// Remove the external-tracker binding from a work item. Clears the
    /// `external_ref_*` columns without touching other fields. Replies with
    /// [`FrontendEvent::WorkItemUpdated`] carrying the updated row, or
    /// [`FrontendEvent::WorkError`] if the work item is not found.
    UnlinkWorkItemExternalRef {
        work_item_id: String,
    },

    /// Undo an auto-populate batch (design §"Undo / rollback"):
    /// soft-deletes every task tagged with `run_id`'s `planner_runs.id`
    /// that has no execution yet (i.e. was never released and
    /// dispatched), and deletes the `planner_runs` row itself — clearing
    /// the per-project idempotency gate so a corrected re-plan can run.
    /// Tasks that already have an execution are preserved, not deleted,
    /// and reported back so the operator decides what to do with them.
    /// Replies with [`FrontendEvent::UnpopulateProjectResult`].
    UnpopulateProject {
        project_id: String,
        /// The `planner_runs.id` (`run_…`) to undo.
        run_id: String,
    },

    Unsubscribe {
        topics: Vec<String>,
    },

    /// Apply an `AutomationPatch` to an automation. `None` fields are
    /// left unchanged. Replies with [`FrontendEvent::AutomationUpdated`].
    UpdateAutomation {
        id: String,
        patch: AutomationPatch,
    },

    /// Change the dispatch focus set (focus mode is on while it is non-empty).
    /// Targets are project or product ids, short ids, or product slugs; an
    /// unresolvable target rejects the whole request and changes nothing.
    /// `Clear` takes no targets. Persisted so it survives an engine restart,
    /// and kicks the scheduler so rows that just came into scope (or out of
    /// a cleared focus) dispatch immediately. Replies with
    /// [`FrontendEvent::DispatchFocusResult`] or [`FrontendEvent::WorkError`].
    UpdateDispatchFocus {
        action: DispatchFocusAction,
        #[serde(default)]
        targets: Vec<String>,
    },

    /// Apply an `IdeaPatch` to an idea. `None` fields are left unchanged.
    /// Replies with [`FrontendEvent::IdeaUpdated`].
    UpdateIdea {
        id: String,
        patch: IdeaPatch,
    },

    UpdateWorkItem {
        id: String,
        /// Boxed so `FrontendRequest` stays within clippy's
        /// `large_enum_variant` budget; serde output is identical.
        patch: Box<WorkItemPatch>,
    },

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

    /// Snapshot every engine worker pool's (main, automation, review)
    /// own claimed-slot bookkeeping — capacity, idle count, and each
    /// held slot's `worker_id → execution_id` mapping — cross-referenced
    /// against `LiveWorkerStateRegistry` so a claim with no backing live
    /// worker is flagged. Read-only. This is the diagnostic surface for
    /// "pool reports N/M busy but `bossctl agents list` shows fewer live
    /// workers": before this existed, diagnosing a leaked claim required
    /// manually diffing `agents list` against `pool_capacity` from
    /// `dispatch.jsonl` rejections.
    WorkerPoolSummary,

    /// Snapshot the cube workspace pool. Proxies to
    /// `cube --json workspace list`; the engine adds no editorial — the
    /// returned vector mirrors cube's view, optionally annotated with
    /// the engine's own knowledge of which leases back which executions.
    WorkspacePoolSummary,
}

mod coordinator_chat;
pub use coordinator_chat::{
    CoordinatorChatFetchOutcome, CoordinatorChatOperation, CoordinatorChatOutcome, CoordinatorChatSendAttachment,
    CoordinatorChatTopicUpdate,
};
#[cfg(test)]
mod coordinator_chat_tests;

mod coordinator_recreate;
pub use coordinator_recreate::CoordinatorRecreateReason;

mod events;
pub use events::{FrontendEvent, FrontendEventWorkerVisitor};

mod invalidation;
pub use invalidation::{InvalidationClass, MAX_RUNTIME_PATCH_ITEMS, WorkRuntimePatchItem};

// Snapshot / pool-summary DTOs: split out to keep this file under the size limit.
mod snapshot_wire;
pub use snapshot_wire::{
    FeatureFlagSnapshot, OffsiteBackupSettings, OperatorDecisionNotification, SettingSnapshot, TrunkQueueCheckDto,
    WorkerPoolClaimEntry, WorkerPoolEntry, WorkspacePoolEntry,
};

mod topic_event_payload;
pub use topic_event_payload::{PaneCaptureState, TopicEventPayload};

#[cfg(test)]
mod coordinator_reset_tests;
#[cfg(test)]
mod editorial_controls_tests;
#[cfg(test)]
mod feature_flags_wire_tests;
#[cfg(test)]
mod frontend_event_wire_tests;
#[cfg(test)]
mod sorted_request_variants_test;
#[cfg(test)]
mod topic_and_envelope_tests;
