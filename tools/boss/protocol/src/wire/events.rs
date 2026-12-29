//! `FrontendEvent` — split out of `wire.rs` to keep it under the repo's
//! file-size check (CHECKS.yaml `file/size`, 3000-line limit). Pure
//! structural move — no behavioural change. `use super::*` inherits the
//! parent module's full import set rather than re-deriving the subset
//! this enum actually needs.

use super::*;
use crate::{
    ExperimentListEntry, LaunchPromptState, LaunchPromptSummary, NonBlockingFindingDestination,
    NonBlockingFindingRouteAction, NonBlockingReviewRoutingRejectionReason, NonBlockingReviewRoutingSummary,
    SelectableReviewFinding,
};

// Every payload must explicitly select reviewed pass-through or a typed hook.
// Revisit worker exposure whenever a payload changes; passthrough is not a
// permanent exemption for future fields. Transformations live in worker-policy.

crate::rpc::rpc_events! {
    /// Engine confirms the calling session is now the registered app
    /// session, and any prior registration was invalidated.
    #[worker(passthrough)]
    AppSessionRegistered,

    /// Success reply to [`FrontendRequest::SubmitAttachment`]: the bytes are
    /// in the engine's content-addressed store and the row is durable.
    ///
    /// `already_stored` distinguishes "this call ingested the image" from "an
    /// identical image with the same caption was already stored for this
    /// execution and this call was a no-op". Both are successes — replay
    /// safety is the point.
    ///
    /// `evidence_base_url` is the origin the evidence HTTP surface is served
    /// on (`http://127.0.0.1:<port>`). `None` means the surface is disabled
    /// or failed to bind, which is exactly when a caller must **not** invent
    /// a URL — the image is stored and inspectable via `bossctl attachments`,
    /// but there is no local gallery link to follow until the surface binds.
    #[worker(passthrough)]
    AttachmentStored {
        attachment: WorkAttachment,
        already_stored: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        evidence_base_url: Option<String>,
    },
    /// Reply for [`FrontendRequest::CreateAttention`]. Also pushed as a
    /// live-update event on the owning product's work-tree topic so the
    /// Notifications window and doc viewer update without polling.
    #[worker(passthrough)]
    AttentionCreated {
        attention: Attention,
        group: AttentionGroup,
    },
    /// Pushed after [`FrontendRequest::ActionAttentionGroup`] succeeds.
    /// Carries the group in its terminal `actioned` state plus the
    /// produced artifact reference so the UI can render a jump link.
    /// `members` are the group's now-terminal rows.
    #[worker(passthrough)]
    AttentionGroupActioned {
        group: AttentionGroup,
        #[serde(default)]
        members: Vec<Attention>,
    },

    /// Pushed whenever a group's state or a member's answer_state
    /// changes (e.g. after [`FrontendRequest::AnswerAttention`] or
    /// [`FrontendRequest::DismissAttention`]). `members` carries the
    /// group's refreshed rows so the UI reflects the new answer states.
    #[worker(passthrough)]
    AttentionGroupUpdated {
        group: AttentionGroup,
        #[serde(default)]
        members: Vec<Attention>,
    },
    /// `task` is the followup filed from the source `deferred_scope` item.
    /// Boxed: an inline `Task` here would make this variant far larger than
    /// its siblings (clippy::large_enum_variant) — serializes identically.
    #[worker(passthrough)]
    AttentionItemConverted { item: WorkAttentionItem, task: Box<Task> },
    #[worker(passthrough)]
    AttentionItemCreated { item: WorkAttentionItem },

    #[worker(passthrough)]
    AttentionItemUpdated { item: WorkAttentionItem },

    /// Response to [`FrontendRequest::CreateAutomation`].
    #[worker(passthrough)]
    AutomationCreated {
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

    /// Response to [`FrontendRequest::DeleteAutomation`].
    #[worker(passthrough)]
    AutomationDeleted { automation_id: String },

    /// Response to [`FrontendRequest::RunAutomation`] when the fire was
    /// accepted and enqueued.
    #[worker(passthrough)]
    AutomationRunEnqueued { automation_id: String },
    /// Snapshot of an `automation_runs` row. Used to surface individual
    /// run records over the wire (e.g. for future CLI `boss automation runs`).
    #[worker(passthrough)]
    AutomationRunResult { run: AutomationRun },

    /// Response to [`FrontendRequest::UpdateAutomation`],
    /// [`FrontendRequest::EnableAutomation`], or
    /// [`FrontendRequest::DisableAutomation`].
    #[worker(passthrough)]
    AutomationUpdated {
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
    /// Progress of a cold board build for `product_id`, pushed on the
    /// product's work topic while a `GetWorkTree` full read runs. Purely
    /// informational: it never carries board state and is never a reply, so
    /// a consumer must not treat it as the snapshot arriving.
    ///
    /// `stage` names the current stage on [`BoardPopulationPhase::Stage`]
    /// events (a `population_timing` segment such as `db.tasks`); `items`
    /// and `bytes` are set once known (items from the task/chore query on,
    /// bytes on [`BoardPopulationPhase::Done`]).
    #[worker(passthrough)]
    BoardPopulationProgress {
        product_id: String,
        phase: crate::BoardPopulationPhase,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stage: Option<String>,
        elapsed_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        items: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bytes: Option<u64>,
    },

    #[worker(passthrough)]
    CandidateUpdated { candidate: crate::CandidateDetails },

    /// Local-fallback authorization. Never includes fleet secrets.
    #[worker(passthrough)]
    CaptureLocalFallbackAuthorized {
        authorization: crate::CaptureLocalFallbackAuthorization,
    },
    /// Typed capture refusal. Fleet secrets are never included.
    #[worker(passthrough)]
    CaptureRefused { refusal: crate::CaptureRefusal },

    /// Acknowledgement of one accepted source-upload chunk.
    #[worker(passthrough)]
    CaptureSourceChunkAccepted { ack: crate::CaptureSourceChunkAck },

    /// Response to [`FrontendRequest::SetCiBudget`]: the post-update
    /// snapshot of the work item's CI budget.
    #[worker(passthrough)]
    CiBudgetUpdated { budget: CiBudgetSnapshot },
    /// Activity-feed push: the engine observed the parent PR back at
    /// CI clean and cleared the `blocked: ci_failure` status, but there
    /// was no active remediation attempt to retire (the prior attempt was
    /// already terminal — failed, abandoned, or succeeded via the rebase
    /// path). Distinct from `CiRemediationSucceeded` because the
    /// clearance was NOT driven by an auto-fix: the UI should clear the
    /// `ci failing` badge but must NOT set the `ci auto-fixed` badge.
    ///
    /// `attempt` is the PR's newest CI attempt as the engine now records it
    /// (absent when the PR never had one). Clients keep the newest attempt
    /// per PR and treat a `pending`/`running` one as "still failing", so the
    /// clear must replace their copy: an attempt the engine retired without
    /// its own lifecycle push would otherwise re-raise the badge.
    #[worker(passthrough)]
    CiFailureCleared {
        product_id: String,
        work_item_id: String,
        pr_url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attempt: Option<EngineAttemptListEntry>,
    },
    /// Response to [`FrontendRequest::GrantCiFixAttempt`]: the granted
    /// attempt, the spawned revision id, and the parent's CI budget after
    /// the extra attempt was charged.
    #[worker(passthrough)]
    CiFixAttemptGranted {
        work_item_id: String,
        attempt: CiRemediation,
        revision_task_id: String,
        budget: CiBudgetSnapshot,
    },

    #[worker(passthrough)]
    CiJobRetried { receipt: crate::CiJobRetryReceipt },
    /// Soft alert (design §Phase 12 #39): a PR's required CI has been
    /// `InFlight` continuously for the duration named in `level`
    /// without producing a definitive result — most commonly because
    /// the provider never started a queued job. `level` is the
    /// human-readable bucket the engine crossed on this probe (e.g.
    /// `"30m"` or `"2h"`); `elapsed_seconds` carries the precise
    /// observed duration. Emitted at most once per bucket per
    /// `(work_item_id, head_sha)` pair so the UI / log doesn't churn
    /// on every poll.
    #[worker(passthrough)]
    CiNeverStartsAlert {
        product_id: String,
        work_item_id: String,
        pr_url: String,
        head_sha: String,
        level: String,
        elapsed_seconds: i64,
    },

    /// Activity-feed push: a CI-remediation attempt was abandoned
    /// (engine declined to spawn — opt-out, suppression, or
    /// budget-related path).
    #[worker(passthrough)]
    CiRemediationAbandoned {
        attempt: EngineAttemptListEntry,
        product_id: String,
        work_item_id: String,
        attempt_id: String,
        pr_url: String,
        failure_reason: String,
    },
    /// Response to [`FrontendRequest::ClassifyCiRemediation`]: the
    /// `ci_remediations` row after the `triage_class` column has been
    /// stamped.
    #[worker(passthrough)]
    CiRemediationClassified { attempt: CiRemediation },
    /// Activity-feed push: the engine has given up auto-fixing this
    /// PR's CI. The parent is now `blocked: ci_failure_exhausted` and
    /// the user is the next actor — typically via
    /// `boss engine ci retry <work-item-id>`.
    #[worker(passthrough)]
    CiRemediationExhausted {
        product_id: String,
        work_item_id: String,
        pr_url: String,
        attempts_used: i64,
        budget: i64,
    },
    /// Activity-feed push: a CI-remediation attempt terminated in
    /// `failed`. Emitted when the worker calls
    /// `boss engine ci mark-failed` or when the completion path's
    /// catch-all fires. The parent remains `blocked: ci_failure`.
    #[worker(passthrough)]
    CiRemediationFailed {
        attempt: EngineAttemptListEntry,
        product_id: String,
        work_item_id: String,
        attempt_id: String,
        pr_url: String,
        failure_reason: String,
    },
    /// Activity-feed push / notification: a CI-remediation worker
    /// classified the failure as flaky/infra and re-triggered the failing
    /// job rather than pushing a code change (`boss engine ci
    /// mark-retriggered`). The engine has stamped the
    /// `ci_flaky_retriggered` signal on the parent and will NOT keep
    /// probing the worker for a diff — the task is now "awaiting CI retry /
    /// human decision." `new_run_id` is the provider id of the re-triggered
    /// run the human can watch; the recommended human action is
    /// `boss engine ci retry <work-item-id>` (or to intervene). Distinct
    /// from `CiRemediationSucceeded` (CI is not yet green) and from
    /// `CiRemediationFailed` (the worker did not give up — it deflected to
    /// infra).
    #[worker(passthrough)]
    CiRemediationFlakyRetriggered {
        product_id: String,
        work_item_id: String,
        attempt_id: String,
        pr_url: String,
        new_run_id: String,
    },
    /// Response to [`FrontendRequest::AbandonCiRemediation`]: the row
    /// after the flip to `abandoned`.
    #[worker(passthrough)]
    CiRemediationMarkedAbandoned { attempt: CiRemediation },
    /// Response to [`FrontendRequest::MarkCiRemediationFailed`]: the
    /// row after the flip to `failed`.
    #[worker(passthrough)]
    CiRemediationMarkedFailed { attempt: CiRemediation },
    /// REJECTED response to [`FrontendRequest::MarkCiRemediationNoop`]:
    /// the engine re-probed live CI and did NOT find it green on the
    /// PR's current head SHA (`live_sha`). `status` is a human-readable
    /// description of what the probe actually saw (failing checks,
    /// still-pending, PR closed). The attempt row is untouched and
    /// stays actionable — the worker has not escaped the failure. The
    /// CLI surfaces this as a non-zero exit so the receipt is an
    /// honest pass/fail.
    #[worker(passthrough)]
    CiRemediationNoopRejected {
        attempt_id: String,
        work_item_id: String,
        pr_url: String,
        status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        live_sha: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        observed_sha: Option<String>,
    },
    /// HONORED response to [`FrontendRequest::MarkCiRemediationNoop`]:
    /// the engine independently re-probed live CI and verified every
    /// required check passing on `validated_sha` (the PR's current
    /// head SHA at probe time). The attempt has been flipped to
    /// `succeeded` and the parent unblocked out of the remediation
    /// loop. `observed_sha` echoes what the worker reported, so the
    /// CLI can note when the head advanced and the engine re-validated
    /// against the new SHA.
    #[worker(passthrough)]
    CiRemediationNoopValidated {
        attempt: CiRemediation,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        validated_sha: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        observed_sha: Option<String>,
    },
    /// Response to [`FrontendRequest::MarkCiRemediationRetriggered`]:
    /// the row after the engine logged the retrigger. `new_id` echoes
    /// the provider id the worker passed in for the CLI's "marker
    /// recorded" line.
    #[worker(passthrough)]
    CiRemediationRetriggered { attempt: CiRemediation, new_id: String },
    /// Response to [`FrontendRequest::RetryCiRemediation`]: the parent
    /// work item's CI budget after the retry path ran. Echoes the
    /// `work_item_id` the engine resolved (so a caller that passed an
    /// attempt id can confirm the parent). `was_exhausted` indicates
    /// whether the parent was in `blocked: ci_failure_exhausted` at
    /// the time of the call (and is now back at `in_review`); `false`
    /// means the parent wasn't exhausted and the retry was a counter
    /// reset only.
    #[worker(passthrough)]
    CiRemediationRetryDone {
        work_item_id: String,
        budget: CiBudgetSnapshot,
        was_exhausted: bool,
    },

    /// Activity-feed push: a fresh CI-remediation attempt has been
    /// created for an in-review PR (design §"CI worker spawn",
    /// Phase 8 #22). `attempt_kind` is `"fix"` or `"retrigger"` —
    /// the engine's pre-spawn triage decision.
    #[worker(passthrough)]
    CiRemediationStarted {
        attempt: EngineAttemptListEntry,
        product_id: String,
        work_item_id: String,
        attempt_id: String,
        pr_url: String,
        attempt_kind: String,
    },
    /// Activity-feed push: the engine observed the parent PR back at
    /// CI clean and retired the remediation attempt. The parent has
    /// been flipped from `blocked: ci_failure` back to `in_review`;
    /// the attempt row is `succeeded`.
    #[worker(passthrough)]
    CiRemediationSucceeded {
        attempt: EngineAttemptListEntry,
        product_id: String,
        work_item_id: String,
        attempt_id: String,
        pr_url: String,
    },
    /// HONORED response to
    /// [`FrontendRequest::MarkCiRemediationSucceededViaRebase`]: the
    /// engine independently re-probed live CI and verified every
    /// required check passing on the PR's current head SHA before
    /// flipping the row. `budget_refunded` reports whether the engine
    /// decremented `tasks.ci_attempts_used` — `false` when the attempt
    /// was a `retrigger` (which didn't consume budget to begin with) or
    /// when the row was already terminal (idempotent echo).
    #[worker(passthrough)]
    CiRemediationSucceededViaRebase {
        attempt: CiRemediation,
        budget_refunded: bool,
    },
    /// REJECTED response to
    /// [`FrontendRequest::MarkCiRemediationSucceededViaRebase`]: the
    /// engine re-probed live CI and did NOT find it green on the PR's
    /// current head SHA (`live_sha`). `status` is a human-readable
    /// description of what the probe actually saw (failing checks,
    /// still-pending, PR closed). The attempt row is untouched and
    /// stays actionable — no budget refund, no `CiRemediationSucceeded`
    /// event. The CLI surfaces this as a non-zero exit so the receipt is
    /// an honest pass/fail (a worker calling this verb
    /// before CI has settled must get a rejection, not a recorded lie).
    #[worker(passthrough)]
    CiRemediationSucceededViaRebaseRejected {
        attempt_id: String,
        work_item_id: String,
        pr_url: String,
        status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        live_sha: Option<String>,
    },

    /// Reply to `comments_create` / `comments_dismiss` /
    /// `comments_set_status` / `comments_update_anchor` / `comments_post_answer`.
    #[worker(passthrough)]
    CommentResult { comment: WorkComment },

    /// Reply to `comments_resolve`: each active comment paired with its
    /// resolution against the supplied plain text.
    #[worker(passthrough)]
    CommentsResolved {
        artifact_kind: String,
        artifact_id: String,
        comments: Vec<ResolvedComment>,
    },
    /// Reply to `CommentsReviseDoc`.
    #[worker(passthrough)]
    CommentsReviseDocResult { outcome: ReviseDocOutcome },

    /// Activity-feed push: a conflict-resolution attempt terminated in
    /// `abandoned`. Distinct from `failed` in that the engine stepped
    /// away on purpose (PR closed, parent merged externally, manual
    /// override). The parent has typically already moved out of
    /// `blocked: merge_conflict` by some other path.
    #[worker(passthrough)]
    ConflictResolutionAbandoned {
        attempt: EngineAttemptListEntry,
        product_id: String,
        work_item_id: String,
        attempt_id: String,
        pr_url: String,
        failure_reason: String,
    },
    /// Activity-feed push: a conflict-resolution attempt terminated in
    /// `failed`. Emitted when the worker calls
    /// `boss engine conflicts mark-failed`, when the completion path's
    /// catch-all (`no_push_no_stop_condition`) fires, or any other
    /// terminal-failure transition. The parent remains `blocked:
    /// merge_conflict`; the user is the next actor.
    #[worker(passthrough)]
    ConflictResolutionFailed {
        attempt: EngineAttemptListEntry,
        product_id: String,
        work_item_id: String,
        attempt_id: String,
        pr_url: String,
        failure_reason: String,
    },
    /// Response to [`FrontendRequest::AbandonConflictResolution`]: the
    /// row after the flip to `abandoned`.
    #[worker(passthrough)]
    ConflictResolutionMarkedAbandoned { attempt: ConflictResolution },
    /// Response to
    /// [`FrontendRequest::MarkConflictResolutionFailed`]: the
    /// post-update `conflict_resolutions` row. Carries the full row
    /// so the CLI can pretty-print "attempt foo flipped to failed,
    /// reason bar" without a follow-up `get`.
    #[worker(passthrough)]
    ConflictResolutionMarkedFailed { attempt: ConflictResolution },
    /// Response to [`FrontendRequest::RetryConflictResolution`]: the
    /// row after the reset to `pending`. The engine has already
    /// re-flipped the parent work item back to `blocked:
    /// merge_conflict` so the dispatcher can pick up the new attempt.
    #[worker(passthrough)]
    ConflictResolutionRetried { attempt: ConflictResolution },

    /// Activity-feed push: a fresh conflict-resolution attempt has been
    /// created for an in-review PR and a worker is about to take over
    /// (Phase 4 / design Q8). Broadcast on the parent product's
    /// work-tree topic so the macOS app can render an activity-feed
    /// entry without having to poll.
    #[worker(passthrough)]
    ConflictResolutionStarted {
        attempt: EngineAttemptListEntry,
        product_id: String,
        work_item_id: String,
        attempt_id: String,
        pr_url: String,
    },
    /// Activity-feed push: the engine observed the parent PR back at
    /// mergeable and retired the conflict-resolution attempt. The
    /// parent has been flipped from `blocked: merge_conflict` back to
    /// `in_review`; the attempt row is `succeeded`; the worker's cube
    /// workspace lease has been released (if not already).
    #[worker(passthrough)]
    ConflictResolutionSucceeded {
        attempt: EngineAttemptListEntry,
        product_id: String,
        work_item_id: String,
        attempt_id: String,
        pr_url: String,
    },

    /// Reply for [`FrontendRequest::CoordinatorChat`].
    #[worker(passthrough)]
    CoordinatorChatResult { outcome: CoordinatorChatOutcome },

    /// Reply for [`FrontendRequest::SetCoordinatorHandoff`] when
    /// `coordinator_handoff_cas` is enabled and the caller's expected write id
    /// no longer matches the stored handoff.
    #[worker(passthrough)]
    CoordinatorHandoffConflict {
        current_write_id: String,
        current_body: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<crate::types::CoordinatorHandoffConflictDetail>,
    },
    /// Reply for [`FrontendRequest::GetCoordinatorHandoff`]. `handoff` is
    /// `None` only when no coordinator session has ever written one; a
    /// stored-but-undecodable handoff is reported as `WorkError` instead.
    /// `authorization_delivery` is present only for a caller with
    /// coordinator ancestry who explicitly asks the engine to redeliver
    /// the handoff write credential to the main session's inbox; it
    /// reports whether that redelivery was accepted or which step failed.
    #[worker(passthrough)]
    CoordinatorHandoffResult {
        handoff: Option<CoordinatorHandoffView>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        authorization_delivery: Option<CoordinatorHandoffAuthorizationDelivery>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        structured: Option<crate::types::StructuredHandoffView>,
    },
    /// Reply for [`FrontendRequest::SetCoordinatorHandoff`]: the handoff
    /// as persisted, stamped with the write time and writer session.
    #[worker(passthrough)]
    CoordinatorHandoffSet {
        handoff: CoordinatorHandoffView,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mutation_result: Option<crate::types::CoordinatorHandoffMutationResult>,
    },
    /// Response to [`FrontendRequest::RecreateCoordinator`] once the
    /// replacement coordinator session exists. Carries the request's id so
    /// the app can settle its in-flight/retry ledger; the attachment itself
    /// is a separate engine->app request.
    #[worker(passthrough)]
    CoordinatorRecreated,

    /// Reply for [`FrontendRequest::CoordinatorThreads`].
    #[worker(passthrough)]
    CoordinatorThreadsResult { outcome: CoordinatorThreadsOutcome },

    #[worker(passthrough)]
    CriticalPriorityRequested { id: String },
    #[worker(passthrough)]
    CriticalPriorityRequests { requests: Vec<serde_json::Value> },
    #[worker(passthrough)]
    CriticalPriorityResolved { id: String },
    /// Response to [`FrontendRequest::CreateDecision`].
    #[worker(passthrough)]
    DecisionCreated { decision: Decision },

    /// Response to [`FrontendRequest::RevokeDecision`] or
    /// [`FrontendRequest::SupersedeDecision`].
    #[worker(passthrough)]
    DecisionUpdated { decision: Decision },

    /// A dependency was refused because it closes a dispatch-gating cycle.
    #[worker(passthrough)]
    DependencyCycleRejected { error: crate::DependencyCycleError },

    /// Reply for [`FrontendRequest::EvaluateDispatchAdmission`].
    #[worker(passthrough)]
    DispatchAdmissionEvaluated { admission: DispatchAdmission },

    /// Engine acknowledges an open-document request — the macOS app
    /// has opened (or focused an already-open window for) the
    /// document renderer for `path`. Response to
    /// [`FrontendRequest::OpenDocument`].
    #[worker(passthrough)]
    DocumentOpened { path: String },

    /// Response to [`FrontendRequest::AuditProductEffort`]. Carries
    /// the per-marker under-classification analysis for one
    /// product. Read-only snapshot; the engine recomputes from
    /// scratch each call.
    #[worker(passthrough)]
    EffortAuditReport { report: crate::EffortAuditReport },
    /// Response to [`FrontendRequest::RecordEffortEscalation`].
    /// Carries the inserted row with engine-assigned `id` and
    /// `created_at`.
    #[worker(passthrough)]
    EffortEscalationRecorded { event: crate::EffortEscalation },

    /// Response to [`FrontendRequest::GetEngineHealth`]: the engine's
    /// current user-visible configuration health. Empty `issues` means
    /// the engine is healthy; a non-empty list is the UI's signal to
    /// render the banner / settings-pane warning.
    #[worker(passthrough)]
    EngineHealthResult { report: EngineHealthReport },
    /// Engine's live pool-size configuration, pushed to the macOS app
    /// immediately after [`FrontendEvent::AppSessionRegistered`] so the
    /// app's `WorkersWorkspaceModel` knows the exact slot ranges to
    /// accept for `AttachWorkerPane` requests. The engine is the source
    /// of truth; the app must configure itself from this on every
    /// connection rather than relying on independently-maintained
    /// hardcoded counts that drift when pool sizes change.
    #[worker(passthrough)]
    EnginePoolConfig {
        worker_slots: u8,
        automation_slots: u8,
        review_slots: u8,
        /// `--model` slug for the Boss coordinator session. Sourced from the
        /// engine's effective interactive coordinator model (`BOSS_COORDINATOR_MODEL`
        /// override, else `coordinator.model` setting, default `"opus"`) —
        /// independent of the worker effort→model table.
        coordinator_model: String,
        /// Desired interactive coordinator reasoning effort level.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        coordinator_effort: Option<String>,
        /// Desired vs running configuration for interactive and background coordinators.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        coordinators: Option<CoordinatorsConfigSnapshot>,
    },
    /// Engine asks the registered app session to perform a pane
    /// operation. The app must reply with a
    /// [`FrontendRequest::EngineResponse`] carrying the same
    /// `request_id`.
    #[worker(passthrough)]
    EngineRequest {
        request_id: String,
        request: EngineToAppRequest,
    },
    /// Response to [`FrontendRequest::GetEngineVersion`]: identifies
    /// the running engine binary. `binary_fingerprint` is the most
    /// reliable signal — it is a truncated SHA-256 of the engine
    /// binary's on-disk bytes (same algorithm as
    /// `boss_engine::build_info::binary_fingerprint`). The macOS app
    /// computes the same hash for its bundled engine file and compares;
    /// a mismatch means the running engine pre-dates the current app
    /// bundle and should be replaced. `version` is the stamped Boss
    /// version (`1.0.N` on a release tag, `1.0.N-dev-<sha>` otherwise,
    /// or `"unknown"` if unstamped). `git_sha` and `build_time` are
    /// included for human-readable logging; they may be "unknown"
    /// in Cargo (non-Bazel) builds.
    #[worker(passthrough)]
    EngineVersionResult {
        version: String,
        git_sha: String,
        build_time: String,
        binary_fingerprint: String,
    },
    #[worker(passthrough)]
    Error { message: String },
    /// Engine confirms an execution has been cancelled. The cancelled
    /// row's status is now `cancelled`; resource teardown (pane
    /// release, cube workspace release) is asynchronous.
    #[worker(transform = execution_cancelled)]
    ExecutionCancelled { execution: WorkExecution },
    #[worker(transform = execution_created)]
    ExecutionCreated { execution: WorkExecution },
    /// Response to [`FrontendRequest::ResolveExecutionLabels`]: one
    /// [`crate::ExecutionWorkLabel`] per requested execution id, in request
    /// order.
    #[worker(passthrough)]
    ExecutionLabelsResolved { labels: Vec<crate::ExecutionWorkLabel> },

    #[worker(transform = execution_requested)]
    ExecutionRequested { execution: WorkExecution },

    /// Response to [`FrontendRequest::SyncProductExternalTracker`].
    /// Emitted when the engine begins the on-demand reconcile pass
    /// for the named product. The pass runs synchronously; this event
    /// is the "pass started" confirmation rather than a streaming
    /// progress push.
    #[worker(passthrough)]
    ExternalTrackerSyncStarted { product_id: String },
    /// Cleanup preview or the existing/new chore to reveal. No runtime secrets.
    #[worker(passthrough)]
    FeatureFlagCleanup {
        name: String,
        current_state: String,
        suggested_enabled: Option<bool>,
        task_id: Option<String>,
        product_id: String,
    },
    /// Response to [`FrontendRequest::SetFeatureFlag`]: the engine has
    /// updated and persisted the named flag to `enabled`. Receiving
    /// this event is the debug pane's "reload confirmed" signal — the
    /// new value is in effect immediately for all subsequent
    /// consumer-side checks.
    #[worker(passthrough)]
    FeatureFlagSet { name: String, enabled: bool },

    #[worker(passthrough)]
    GatekeeperNotesWritten,

    #[worker(passthrough)]
    GatekeeperRejected {
        event_id: Option<String>,
        reason: crate::GatekeeperRefusal,
        message: String,
    },
    #[worker(passthrough)]
    GatekeeperSupersededByOperator { event_id: String },

    #[worker(passthrough)]
    Hello { session_id: String },
    /// Reply to [`FrontendRequest::ListHostedPaneStatuses`]. Empty when
    /// the app hosts no panes at all.
    #[worker(passthrough)]
    HostedPaneStatusList { panes: Vec<HostedPaneStatus> },
    /// Response to [`FrontendRequest::RemoveHost`]: the host has been
    /// deleted. `id` is the id that was removed.
    #[worker(passthrough)]
    HostRemoved { id: String },

    /// Response to [`FrontendRequest::SetHostEnabled`],
    /// [`FrontendRequest::AddHostTag`], or
    /// [`FrontendRequest::RemoveHostTag`]: the updated host snapshot.
    #[worker(passthrough)]
    HostUpdated { host: HostSnapshot },

    /// Response to [`FrontendRequest::SetLiveStatusEnabled`]. Carries
    /// the resulting enabled flag for the slot so the caller can
    /// distinguish "applied" from "already in that state" if it
    /// wants.
    #[worker(passthrough)]
    LiveStatusEnabledSet { slot_id: u8, enabled: bool },
    /// Response to [`FrontendRequest::OpenLiveWorkspaceTerminal`]: the
    /// work item has a live execution with an already-leased cube
    /// workspace at `workspace_path`. The app should open a Ghostty
    /// terminal window rooted there. There is no matching "release"
    /// request — the lease belongs to the running worker, not to this
    /// terminal window, so it is left untouched when the window closes.
    #[worker(passthrough)]
    LiveWorkspaceTerminalReady {
        work_item_id: String,
        workspace_path: String,
    },

    /// No merge was initiated. Resend with these revisions only after
    /// explicit confirmation that merging should proceed while fixes are
    /// outstanding.
    #[worker(passthrough)]
    MergeConfirmationRequired {
        work_item_id: String,
        revisions: Vec<crate::OpenMergeRevision>,
    },
    /// Response to the merge request: a neutral acknowledgement of the current
    /// merge status, not necessarily a new submission. Values from the engine's
    /// MergeAction::as_str are: "merge_requested" (GitHub accepted the request),
    /// "trunk_enqueued" (submitted to Trunk), "trunk_already_enqueued" (already
    /// live in Trunk; no resubmission), "resolving_conflicts" (conflict resolution
    /// requested), "merge_request_recorded" (a standing request is retained,
    /// including a failed or conflict-superseded intent), "already_merged",
    /// "rebasing_onto_base", "rebase_waiting_for_checks", and "merge_in_progress".
    /// The last three report preparation already underway or waiting on checks.
    #[worker(passthrough)]
    MergeWhenReadyAccepted {
        work_item_id: String,
        pr_url: String,
        action: String,
    },
    /// Response to [`FrontendRequest::MetricsListLive`]: every
    /// registered counter and gauge as a flat list, sorted by name.
    /// Stale entries (rehydrated from `state.db` but no matching
    /// handle in the current binary) are included so the debug pane
    /// can surface historical values. Counters and gauges are
    /// interleaved in name order — the `kind` field distinguishes them.
    #[worker(passthrough)]
    MetricsListLiveResult { entries: Vec<MetricLiveEntry> },
    /// Response to [`FrontendRequest::MetricsReset`]. Reports how
    /// many counters and gauges were zeroed so the caller can print a
    /// meaningful confirmation. `name = None` means "all" was
    /// requested.
    #[worker(passthrough)]
    MetricsResetDone {
        name: Option<String>,
        counters_reset: u64,
        gauges_reset: u64,
    },
    /// Response to [`FrontendRequest::MetricsShowLive`]: the
    /// in-memory snapshot for `name`. `entry` is `None` when no
    /// counter or gauge with that name is registered in the current
    /// engine binary.
    #[worker(passthrough)]
    MetricsShowLiveResult { entry: Option<MetricLiveEntry> },

    /// Response to [`FrontendRequest::FixNonBlockingReviewFindings`] or
    /// [`FrontendRequest::FollowUpNonBlockingReviewFindings`]: newly routed and
    /// already-routed finding IDs, created/existing destination items, and the
    /// refreshed verdict-level routing summary.
    #[worker(passthrough)]
    NonBlockingReviewFindingsRouted {
        work_item_id: String,
        chain_root_id: String,
        verdict_id: String,
        head_sha: String,
        action: NonBlockingFindingRouteAction,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        routed_finding_ids: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        already_routed_finding_ids: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        destinations: Vec<NonBlockingFindingDestination>,
        summary: NonBlockingReviewRoutingSummary,
    },
    /// Typed refusal for non-blocking review finding reads/mutations (disabled
    /// runtime switch, stale head, foreign verdict, invalid selection,
    /// conflicting reroute, closed/merged PR).
    #[worker(passthrough)]
    NonBlockingReviewFindingsRoutingRejected {
        work_item_id: String,
        verdict_id: String,
        reason: NonBlockingReviewRoutingRejectionReason,
        message: String,
    },

    /// Full open-decision snapshot on the global `work.decisions` topic.
    /// Sent at subscription and whenever the set or its display text changes.
    #[worker(passthrough)]
    OperatorDecisionSnapshot {
        questions: Vec<super::OperatorDecisionNotification>,
    },
    #[worker(passthrough)]
    OperatorQuestionError { error: crate::OperatorQuestionError },

    /// Engine acknowledges a [`FrontendRequest::RetirePane`] — the
    /// husk pane in `slot_id` has been instructed to tear down (or the
    /// app reported the slot as already unknown/idle) and any
    /// lingering engine-side bookkeeping for the slot has been
    /// cleared.
    #[worker(passthrough)]
    PaneRetired { slot_id: u8 },

    /// Response to [`FrontendRequest::PlanProject`]. `outcome` is one of
    /// the `PLANNER_OUTCOME_*` tags (e.g. `"staged"`, `"no_breakdown"`,
    /// `"rejected_cycle"`, `"rejected_invalid_breakdown"`) for a real run, or a `"preview_"`-prefixed
    /// variant for a `dry_run` preview (see the CLI's rendering of this
    /// event). `message` is a human-readable summary. `proposal` carries
    /// the full task-graph proposal only when the plan produced a valid
    /// one — a real `staged` apply or a successful dry-run preview.
    #[worker(passthrough)]
    PlanProjectResult {
        project_id: String,
        outcome: String,
        message: String,
        #[serde(default)]
        created: usize,
        #[serde(default)]
        edges: usize,
        #[serde(default)]
        skipped: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        proposal: Option<crate::PlannerOutput>,
    },

    /// Reply for [`FrontendRequest::GetPrChecks`]: the caller's own PR's
    /// CI observation from the shared merge poller.
    #[worker(passthrough)]
    PrChecksResult { checks: PrChecksView },
    /// Reply for [`FrontendRequest::GetPrDiff`]: read-only cached PR diff
    /// snapshot fetched on demand from GitHub.
    #[worker(passthrough)]
    PrDiffResult { diff: crate::PrDiffView },
    /// Operator recovery completed; this response is never broadcast to workers.
    #[worker(passthrough)]
    PredecessorCleared { message: String },
    /// Requested old/new file contents at an immutable PR snapshot.
    #[worker(passthrough)]
    PrFileContentsResult { contents: crate::PrFileContents },
    /// Engine **finished** delivering an interrupting probe and is reporting
    /// what actually happened, answering a
    /// [`crate::FrontendRequest::ProbeRun`] with `interrupt: true`.
    ///
    /// This is the honest counterpart to [`Self::ProbeQueued`]. `ProbeQueued`
    /// reports an intention — a boundary the engine expects to use — and the
    /// caller has to poll to learn whether it worked. This reports the
    /// settled [`ProbeDeliveryState`], because the interrupting path runs
    /// synchronously inside the RPC: it cuts the worker's turn short,
    /// confirms the turn ended, writes the text, and waits for confirmation
    /// before answering. A caller receiving this needs no follow-up
    /// `ProbeStatus` query for the delivery verdict.
    ///
    /// `state` is authoritative, including when it is a failure:
    /// [`ProbeDeliveryState::InterruptFailed`] means the turn would not end
    /// and **nothing was typed into the pane**. `interrupt` says what was
    /// done about the in-flight turn to get there, and `interrupt_attempts`
    /// how many of the driver's declared attempts were spent — `0` when no
    /// gesture was sent at all.
    #[worker(passthrough)]
    ProbeDelivered {
        run_id: String,
        probe_id: String,
        /// Echoes the `urgent` flag from the originating `ProbeRun` request.
        #[serde(default)]
        urgent: bool,
        /// The delivery state the engine actually recorded, not an
        /// expectation. `consumed`/`buffered` mean the worker has the text;
        /// `unconfirmed` means it was written but not proven; the
        /// undeliverable states mean it was not.
        state: ProbeDeliveryState,
        /// What the engine did about the worker's in-flight turn.
        interrupt: ProbeInterruptOutcome,
        /// How many interrupt attempts were spent. `0` when the worker was
        /// already parked, when it reached a boundary on its own first, or
        /// when its driver declares no interrupt mechanism.
        #[serde(default)]
        interrupt_attempts: u8,
        /// Operator-facing note about how the probe reached `state` — the
        /// same text `bossctl probe-status` would show. `None` when the state
        /// speaks for itself.
        #[serde(default)]
        detail: Option<String>,
    },
    /// Push: a mid-turn probe write could not be confirmed delivered.
    /// NOT proof of loss — left `Unconfirmed` (not auto-re-queued, to
    /// avoid duplicate delivery); the observer decides on redelivery.
    #[worker(passthrough)]
    ProbeDeliveryEscalated {
        run_id: String,
        probe_id: String,
        reason: String,
    },
    /// Engine **accepted** a probe for the given run, having first checked
    /// that it can actually be delivered. The engine-minted `probe_id` lets
    /// callers correlate the probe with the eventual
    /// [`FrontendEvent::ProbeReplied`] push (on the [`probe_topic`] for
    /// `run_id`) and query progress via [`FrontendRequest::ProbeStatus`].
    ///
    /// An undeliverable probe produces [`FrontendEvent::ProbeRefused`]
    /// instead, so receiving this event means the engine has named a specific
    /// delivery boundary rather than merely having stored the text. Naming a
    /// boundary is not the same as guaranteeing one arrives: check
    /// [`ProbeDeliveryExpectation::is_best_effort`] on `expected_delivery`
    /// and surface the caveat, because a caller told only "accepted" for a
    /// best-effort probe will assume the text landed.
    #[worker(passthrough)]
    ProbeQueued {
        run_id: String,
        probe_id: String,
        /// Echoes the `urgent` flag from the originating `ProbeRun`
        /// request. When `true`, the probe was pushed to the front of the
        /// run's queue. It does not select a delivery boundary — see
        /// `expected_delivery` for that.
        #[serde(default)]
        urgent: bool,
        /// Which boundary the engine expects to deliver at, evaluated against
        /// the worker's live activity and its driver at accept time. `None`
        /// only when decoding a payload from an engine predating this field —
        /// a live engine always states an expectation, since accepting
        /// without one is what made the old reporting dishonest.
        #[serde(default)]
        expected_delivery: Option<ProbeDeliveryExpectation>,
    },
    /// Engine **refused** a probe: it evaluated delivery and concluded the
    /// text would never reach the worker, so nothing was queued and no
    /// `probe_id` was minted. `reason` is operator-facing and names the
    /// blocking condition (no live pane, a terminal worker, …). A probe that
    /// merely has to wait — a driver that takes no mid-turn input, a worker
    /// still spawning — is accepted with the matching
    /// [`ProbeDeliveryExpectation`], not refused: there is a live worker and
    /// a boundary to aim at.
    ///
    /// Refusing the waiting case instead would remove the surface without
    /// fixing the capability, which is why it is reported through
    /// [`ProbeDeliveryExpectation::is_best_effort`] rather than as a failure.
    ///
    /// Clients must treat this as a failure — a non-zero exit for a CLI. An
    /// accepted-but-undeliverable probe is indistinguishable from one about
    /// to arrive, so a refusal must be reported as a refusal.
    #[worker(passthrough)]
    ProbeRefused { run_id: String, reason: String },
    /// Push: the worker for `run_id` has replied to a previously
    /// dispatched probe. Emitted on the Stop boundary that follows
    /// the dispatch (so callers can correlate "probe goes in" with
    /// "next assistant turn comes out"). `text` is the assistant
    /// turn the engine extracted from the worker's transcript;
    /// `probe_id` matches the value [`FrontendEvent::ProbeQueued`]
    /// returned for the originating [`FrontendRequest::ProbeRun`]
    /// call. Pushed on the [`probe_topic`] for `run_id`.
    #[worker(passthrough)]
    ProbeReplied {
        run_id: String,
        probe_id: String,
        text: String,
    },
    /// Current delivery state of the probe named by `probe_id`, answering
    /// [`FrontendRequest::ProbeStatus`].
    #[worker(passthrough)]
    ProbeStatusResult {
        run_id: String,
        probe_id: String,
        state: ProbeDeliveryState,
        /// Echoes whether the probe was queued as urgent.
        #[serde(default)]
        urgent: bool,
        /// Optional operator-facing note about how the probe reached `state`
        /// — e.g. why a write came back unconfirmed. `None` when the state
        /// speaks for itself.
        #[serde(default)]
        detail: Option<String>,
        /// Structured form of the interrupting-delivery evidence: whether the
        /// text was submitted into the pane. `None` for probes that did not
        /// go through the interrupting path.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        submitted: Option<bool>,
        /// Whether the worker was seen resuming on the submitted text. `None`
        /// when nothing was submitted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resumed: Option<ProbeResumeEvidence>,
    },

    /// Response to [`FrontendRequest::StartProjectPostmortem`].
    #[worker(passthrough)]
    ProjectPostmortemResult { task: Task, created: bool },

    /// Failure reply to any mediated worker submission —
    /// [`FrontendRequest::SubmitProposal`],
    /// [`FrontendRequest::ListProposals`],
    /// [`FrontendRequest::SubmitAttachment`], or
    /// [`FrontendRequest::ListAttachments`]. Sent instead of the generic
    /// [`FrontendEvent::WorkError`] so the caller can branch on
    /// `error.code` and, for a validation failure, point at the offending
    /// fields by name rather than re-printing prose.
    ///
    /// Shared across proposals and attachments deliberately: the refusal
    /// vocabulary is the same one (the attribution codes are literally
    /// identical, since both verbs resolve the caller from the socket peer),
    /// and a worker that has learned to read one has learned to read both.
    #[worker(passthrough)]
    ProposalRejected { error: ProposalSubmissionError },

    /// Success reply to [`FrontendRequest::SubmitProposal`]: the row is
    /// durable. `proposal` is the persisted `worker_proposals` row —
    /// engine-assigned `id` (`prp_…`), the canonicalised `payload_json`, and
    /// the `idempotency_key` that was used (the derived one when the caller
    /// omitted it, so a subsequent call can pass it back explicitly).
    ///
    /// `already_submitted` distinguishes "this call created the row" from
    /// "an identical submission already existed and this call was a no-op".
    /// It is a *successful* outcome either way — replay safety is the point —
    /// so a caller that treats it as an error is misreading the contract; the
    /// only sane use is to soften the message it prints.
    ///
    /// Every row lands in `state: proposed` today: the apply pipeline is a
    /// later task, so nothing observes these rows yet.
    #[worker(passthrough)]
    ProposalSubmitted {
        proposal: WorkerProposal,
        already_submitted: bool,
    },
    /// Response to [`FrontendRequest::KickPrReconcilers`]. `kicked`
    /// is `true` when the engine forwarded the signal to the merge
    /// poller; `false` when the kick was dropped because the engine
    /// has not yet started the poller (race at startup — treat as a
    /// no-op).
    #[worker(passthrough)]
    PrReconcilersKicked { kicked: bool },
    /// Reply for [`FrontendRequest::TriggerPrReview`]. Carries the
    /// freshly-enqueued (or reused, if one was already queued) `pr_review`
    /// execution, the work item it targets, and the PR URL under review.
    ///
    /// `execution` is always populated (one arbitrary leaf from the admitted
    /// batch, for backward compatibility with the single-reviewer wire shape).
    /// When batch admission ran, `batch_id` and `batch_generation` carry the
    /// admitted batch's identity, `batch_execution_ids` carries every member
    /// execution (not just the one leaf `execution` holds), and
    /// `already_active` is `true` when an active batch already covered this
    /// head and nothing new was started. All four remain absent/empty only for
    /// historical payloads created before batch admission was unconditional.
    #[worker(transform = pr_review_triggered)]
    PrReviewTriggered {
        execution: WorkExecution,
        work_item_id: String,
        pr_url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        batch_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        batch_generation: Option<i64>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        batch_execution_ids: Vec<String>,
        #[serde(default)]
        already_active: bool,
    },
    /// Reply for [`FrontendRequest::GetPrStatus`]: the caller's own PR's
    /// mergeability as Boss last observed it (or, with `refresh: true` and
    /// budget available, a fresh on-demand probe).
    #[worker(passthrough)]
    PrStatusResult { status: PrStatusView },

    /// Response to [`FrontendRequest::ReleaseProject`].
    #[worker(passthrough)]
    ReleaseProjectResult {
        project_id: String,
        run_id: String,
        released: usize,
    },
    /// Response to [`FrontendRequest::ResearchWorkspace`].
    #[worker(passthrough)]
    ResearchWorkspaceResult { outcome: crate::ResearchWorkspaceOutcome },

    /// Response to [`FrontendRequest::GenerateReviewGuide`] when the work
    /// item is not eligible for a review guide. A permanent, structured
    /// refusal — clients should not retry it and should hide the affordance
    /// from `Task::review_guide_eligible`. Distinct from
    /// [`Self::WorkError`], which covers operational/transient failures.
    #[worker(passthrough)]
    ReviewGuideGenerationRefused {
        /// Echoed from the request so the caller can clear its in-flight
        /// guard for the card it asked about.
        root_task_id: String,
        reason: ReviewGuideIneligibleReason,
        /// Final user-facing text; the engine owns the wording.
        message: String,
    },
    /// Response to [`FrontendRequest::RetryReviewGuide`]. `already_requested`
    /// is `true` when the supplied idempotency token matched an existing
    /// attempt rather than creating a new one — mirrors
    /// [`Self::ProposalSubmitted`]'s `already_submitted`.
    #[worker(passthrough)]
    ReviewGuideRetryQueued {
        /// Echoed from the request so the client can clear its own
        /// per-task "retry in flight" guard without having to resolve a
        /// series id back to a root task id itself.
        root_task_id: String,
        attempt: ReviewGuideAttempt,
        already_requested: bool,
    },

    /// Ordered intermediate response; does not complete the open request.
    #[worker(passthrough)]
    ReviewTerminalProgress {
        work_item_id: String,
        step: String,
        status: String,
        elapsed_ms: u64,
        error: Option<String>,
    },
    /// Response to [`FrontendRequest::OpenReviewTerminal`]: the engine
    /// has leased a workspace, fetched the PR branch, and created a new
    /// jj commit atop `<branch>@origin`. The app should open a Ghostty
    /// terminal window rooted at `workspace_path` and send
    /// [`FrontendRequest::ReleaseReviewTerminal`] with `lease_id` when
    /// the window closes to avoid leaking the lease.
    #[worker(passthrough)]
    ReviewTerminalReady {
        work_item_id: String,
        workspace_path: String,
        lease_id: String,
    },

    #[worker(transform = run_created)]
    RunCreated { run: WorkRun },
    /// Engine acknowledges a [`FrontendRequest::HoldRun`] — the run is
    /// now exempt from the idle-park and auto-reap sweeps. `reason`
    /// echoes back whatever the caller supplied, if any.
    #[worker(passthrough)]
    RunHeld {
        run_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },

    /// Engine acknowledges a [`FrontendRequest::ReleaseHoldRun`] — the
    /// idle-park/auto-reap sweeps' normal behavior is restored for the
    /// run.
    #[worker(passthrough)]
    RunHoldReleased { run_id: String },
    /// Engine confirms a manual orphan reap. The execution row is now
    /// in the terminal `orphaned` status; its cube workspace lease has
    /// intentionally been left intact so a fresh execution can resume
    /// against the same branch.
    #[worker(transform = run_reaped)]
    RunReaped { run_id: String, execution: WorkExecution },

    /// Engine acknowledges a stop request — the pane release has
    /// been kicked off and (if applicable) the cube workspace lease
    /// released. The reply does not wait for the tmux session
    /// teardown to finish; teardown is asynchronous.
    #[worker(passthrough)]
    RunStopped { run_id: String },

    /// Acknowledgement of [`FrontendRequest::ReportSelectedProduct`].
    /// `accepted` is `false` when the reporting session is not the
    /// registered app session, in which case the engine kept whatever
    /// selection it already had. The app ignores this event; it exists
    /// so the report is not silently swallowed and so tests can assert
    /// the rejection.
    #[worker(passthrough)]
    SelectedProductReported { accepted: bool },

    /// Response to [`FrontendRequest::SetSetting`]: the engine has
    /// persisted the new value. The macOS Settings window uses this as
    /// the "saved" signal to commit the toggle or selection state.
    #[worker(passthrough)]
    SettingSet {
        key: String,
        #[serde(default)]
        enabled: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        int_value: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        coordinators: Option<CoordinatorsConfigSnapshot>,
    },
    /// Response to [`FrontendRequest::Shutdown`] when the supplied
    /// token matched the engine's. The engine sends this immediately
    /// before starting graceful shutdown so the caller has a
    /// well-defined "accepted, you should now wait for the socket to
    /// close" signal.
    #[worker(passthrough)]
    ShutdownAccepted,
    /// Response to [`FrontendRequest::Shutdown`] when the supplied
    /// token did not match. The engine logs an audit record and keeps
    /// running. `reason` is a short stable label
    /// (`token_mismatch`, `token_missing`) so callers can distinguish
    /// auth failures from unrelated socket errors without parsing a
    /// human string.
    #[worker(passthrough)]
    ShutdownRejected { reason: String },

    /// Advisory push for automatic PR stacking: two
    /// *in-flight* PR branches are predicted to conflict with each other —
    /// their changed-file sets overlap on non-mechanical files — so the
    /// engine offers to restack the newer PR (`dependent`) on top of the
    /// older one (`base`), turning the would-be conflict into an ordered
    /// stack the `auto_rebase` machinery keeps in sync. Purely advisory:
    /// nothing is mutated and no PR is retargeted until the offer is
    /// accepted (the accept-and-convert step lands with the `auto_rebase`
    /// flow, which is designed but not yet shipped). `base` is the PR with
    /// the lower number (the older, likelier-to-merge-first branch);
    /// `dependent` is the higher-numbered one that would rebase onto it.
    #[worker(passthrough)]
    StackProposalOffered {
        product_id: String,
        base_pr_url: String,
        base_pr_number: i64,
        dependent_pr_url: String,
        dependent_pr_number: i64,
        overlapping_files: Vec<String>,
    },

    #[worker(passthrough)]
    Subscribed { topics: Vec<String>, current_revision: u64 },

    /// On-demand tmux evidence for the current live-worker snapshot. Kept
    /// separate from [`Self::WorkerLiveStatesList`] so hook broadcasts do not
    /// run external tmux probes.
    #[worker(passthrough)]
    TmuxWorkerStatusesList { statuses: Vec<TmuxWorkerStatus> },

    #[worker(passthrough)]
    TopicEvent {
        topic: String,
        revision: u64,
        origin_session_id: String,
        origin_request_id: Option<String>,
        event: TopicEventPayload,
    },

    /// Response to [`FrontendRequest::UnpopulateProject`]. `deleted`
    /// carries the ids of tasks soft-deleted; `preserved` carries the
    /// tasks that already had an execution (released and dispatched)
    /// and were left alone.
    #[worker(passthrough)]
    UnpopulateProjectResult {
        project_id: String,
        run_id: String,
        deleted: Vec<String>,
        preserved: Vec<UnpopulatePreservedTask>,
    },
    #[worker(passthrough)]
    Unsubscribed { topics: Vec<String> },

    /// Spoke-local receipt or revisioned cached read. Never implies hub acceptance.
    #[worker(passthrough)]
    WorkerGatewayResult { status: String, value: serde_json::Value },
    /// Engine acknowledges a `SendInputToWorker` request — the text
    /// has been written into the worker pane via the same surface a
    /// user-typed keystroke takes. Carries the resolved `slot_id` so
    /// the caller (e.g. `bossctl agents send`) can confirm which
    /// pane was targeted when the agent reference was a crew name
    /// or run id.
    #[worker(passthrough)]
    WorkerInputSent {
        run_id: String,
        slot_id: u8,
        /// Busy-worker nudge receipt, queryable with ProbeStatus.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        probe_id: Option<String>,
    },
    /// Changed workers since the preceding session-local sequence. Missing a
    /// base requires ListWorkerLiveStates before applying further deltas.
    #[worker(passthrough)]
    WorkerLiveStatesDelta {
        update: crate::worker_live_delta::WorkerLiveDelta,
    },
    /// Snapshot of every allocated worker slot's live state. Used as
    /// both the response to [`FrontendRequest::ListWorkerLiveStates`]
    /// and the body of pushes on the `worker.live_states` topic. The
    /// list is authoritative and establishes the base for subsequent deltas.
    #[worker(passthrough)]
    WorkerLiveStatesList {
        #[serde(default)]
        sequence: u64,
        states: Vec<LiveWorkerState>,
        /// Board payload keyed by owning work-item id. Replaces the entire
        /// prior map; absent keys mean Queued, independent of dispatch status.
        /// Computed by the engine, including comparison-to-card attribution.
        #[serde(default)]
        doing_sections: std::collections::BTreeMap<String, crate::DoingSection>,
        /// Dispatch order for queued cards, keyed like `doing_sections`. Only
        /// cards with a pending execution appear; absent keys have no position.
        #[serde(default)]
        queued_dispatch: std::collections::BTreeMap<String, crate::QueuedDispatch>,
    },
    /// Engine acknowledges a focus request — the worker pane has
    /// been raised in the macOS app. Carries the resolved `slot_id`
    /// so the caller (e.g. `bossctl agents focus`) can confirm which
    /// slot was raised when the agent reference was a crew name or
    /// run id.
    #[worker(passthrough)]
    WorkerPaneFocused { run_id: String, slot_id: u8 },
    /// Engine acknowledges an interrupt request — an Esc keystroke
    /// has been delivered to the worker pane's pty. Carries the
    /// resolved `slot_id` so the caller can confirm which slot was
    /// interrupted when the agent reference was a crew name or run
    /// id.
    #[worker(passthrough)]
    WorkerPaneInterrupted { run_id: String, slot_id: u8 },
    /// Snapshot of every engine worker pool's (main, automation, review)
    /// own claimed-slot bookkeeping — capacity, idle count, and each
    /// held slot's `worker_id → execution_id` mapping — cross-referenced
    /// against `LiveWorkerStateRegistry` so a claim with no backing live
    /// worker is flagged. Read-only. This is the diagnostic surface for
    /// "pool reports N/M busy but `bossctl agents list` shows fewer live
    /// workers": before this existed, diagnosing a leaked claim required
    /// manually diffing `agents list` against `pool_capacity` from
    /// `dispatch.jsonl` rejections.
    #[worker(passthrough)]
    WorkerPoolSummaryResult { pools: Vec<WorkerPoolEntry> },
    #[worker(passthrough)]
    WorkError { message: String },
    /// Refusal reply to *any* [`FrontendRequest`] that a worker-tier
    /// connection is not permitted to call. Sent instead of executing the
    /// verb, from a gate that runs before dispatch — so no handler ever sees
    /// the request.
    ///
    /// Distinct from the generic [`FrontendEvent::WorkError`] because the
    /// remediation is structured: [`WorkerTierDenial::use_instead`] names the
    /// verb to call instead (usually a `boss propose …`), which is the whole
    /// point of converting the mediation policy from prompt-enforced to
    /// engine-enforced.
    #[worker(passthrough)]
    WorkerTierDenied { denial: WorkerTierDenial },

    #[worker(passthrough)]
    WorkItemDeleted { id: String },
    /// Returned instead of `WorkError` when a create is rejected because
    /// a non-deleted task/chore in the same product has an identical name
    /// and was created within the last 60 seconds. Carries enough info for
    /// the CLI to display a helpful message and for `--json` consumers to
    /// act on the existing row. Pass `force_duplicate: true` in the input
    /// to bypass the guard and insert unconditionally.
    #[worker(passthrough)]
    WorkItemDuplicateBlocked {
        /// Primary id of the existing row that triggered the guard.
        existing_id: String,
        /// Friendly short id of the existing row (e.g. `439`).
        existing_short_id: i64,
        /// The name that triggered the match.
        name: String,
        /// Seconds elapsed since the existing row was created.
        age_secs: i64,
    },

    /// A board gesture (`MoveWorkItemOnBoard`) was refused or reverted by
    /// the engine. Sent instead of [`Self::WorkError`] so the app can show
    /// `message` on the card that was dragged (`id`) and offer
    /// `suggested_action`, rather than snapping the card back silently.
    /// `message` is final user-facing text; the engine owns the decision
    /// and the wording, the app only displays it.
    #[worker(passthrough)]
    WorkItemRefused {
        id: String,
        code: BoardRefusalCode,
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        suggested_action: Option<BoardRefusalAction>,
    },
    /// Reply to [`FrontendRequest::RestoreWorkItem`]. Carries the
    /// now-live work item so the CLI can echo its friendly id / name.
    #[worker(passthrough)]
    WorkItemRestored { item: WorkItem },

    /// Reply to [`FrontendRequest::RevealWorkItem`] when a short id still
    /// matches more than one row after chat resolution (globally unique or
    /// conversation product). `message` is user-facing; `candidates` are the
    /// picker actions (product + title, non-terminal first). CLI
    /// `resolve_work_item_ref` keeps the flag-oriented error.
    #[worker(passthrough)]
    WorkItemRevealAmbiguous {
        selector: String,
        message: String,
        candidates: Vec<crate::WorkItemRevealChoice>,
    },
    /// Engine acknowledges a reveal request — the macOS app has
    /// switched to the kanban, scrolled the target card into view, and
    /// started its transient highlight. Carries the resolved canonical
    /// `id` so `bossctl reveal` can confirm which item was highlighted.
    #[worker(passthrough)]
    WorkItemRevealed { id: String },

    /// Response to a batch create (`CreateManyTasks` /
    /// `CreateManyChores`). Carries every row inserted by the batch in
    /// the order the caller submitted them. Per-item subscribers can
    /// keep treating each entry as if it had arrived via a regular
    /// `WorkItemCreated` event — the engine also publishes the usual
    /// `work_invalidated` topic event covering the full id list, so
    /// kanban consumers reload once.
    #[worker(passthrough)]
    WorkItemsCreated { items: Vec<WorkItem> },

    /// Snapshot of the cube workspace pool. The engine proxies
    /// `cube --json workspace list`; each entry corresponds to one
    /// workspace cube knows about, annotated (when the engine has
    /// matching state) with the execution id currently leasing it.
    #[worker(passthrough)]
    WorkspacePoolSummaryResult { workspaces: Vec<WorkspacePoolEntry> },

}

impl FrontendEvent {
    /// Failed read replies must not replace a successful overlapping snapshot.
    pub fn is_failed_read_reply(&self) -> bool {
        matches!(
            self,
            FrontendEvent::OperatorQuestionError { .. }
                | FrontendEvent::Error { .. }
                | FrontendEvent::WorkError { .. }
                | FrontendEvent::DependencyCycleRejected { .. }
                | FrontendEvent::ExecutionTranscriptUnavailable { .. }
                | FrontendEvent::NonBlockingReviewFindingsRoutingRejected { .. }
                | FrontendEvent::ProductDesignDocContent {
                    content: crate::DesignDocContent::Failed { .. },
                    ..
                }
                | FrontendEvent::ProductDesignDocsList {
                    state: crate::DesignDocTreeState::Unreachable { .. }
                        | crate::DesignDocTreeState::RateLimited { .. },
                    ..
                }
        )
    }
}
