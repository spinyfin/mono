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
    /// Snapshot of an `automation_runs` row. Used to surface individual
    /// run records over the wire (e.g. for future CLI `boss automation runs`).
    #[worker(passthrough)]
    AutomationRunResult { run: AutomationRun },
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
    /// Typed capture refusal. Fleet secrets are never included.
    #[worker(passthrough)]
    CaptureRefused { refusal: crate::CaptureRefusal },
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
    /// A dependency was refused because it closes a dispatch-gating cycle.
    #[worker(passthrough)]
    DependencyCycleRejected { error: crate::DependencyCycleError },
    /// Engine asks the registered app session to perform a pane
    /// operation. The app must reply with a
    /// [`FrontendRequest::EngineResponse`] carrying the same
    /// `request_id`.
    #[worker(passthrough)]
    EngineRequest {
        request_id: String,
        request: EngineToAppRequest,
    },
    #[worker(passthrough)]
    Error { message: String },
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
    /// Full open-decision snapshot on the global `work.decisions` topic.
    /// Sent at subscription and whenever the set or its display text changes.
    #[worker(passthrough)]
    OperatorDecisionSnapshot {
        questions: Vec<super::OperatorDecisionNotification>,
    },
    #[worker(passthrough)]
    OperatorQuestionError { error: crate::OperatorQuestionError },
    /// Push: a mid-turn probe write could not be confirmed delivered.
    /// NOT proof of loss — left `Unconfirmed` (not auto-re-queued, to
    /// avoid duplicate delivery); the observer decides on redelivery.
    #[worker(passthrough)]
    ProbeDeliveryEscalated {
        run_id: String,
        probe_id: String,
        reason: String,
    },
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
    /// Ordered intermediate response; does not complete the open request.
    #[worker(passthrough)]
    ReviewTerminalProgress {
        work_item_id: String,
        step: String,
        status: String,
        elapsed_ms: u64,
        error: Option<String>,
    },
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
    TopicEvent {
        topic: String,
        revision: u64,
        origin_session_id: String,
        origin_request_id: Option<String>,
        event: TopicEventPayload,
    },
    /// Spoke-local receipt or revisioned cached read. Never implies hub acceptance.
    #[worker(passthrough)]
    WorkerGatewayResult { status: String, value: serde_json::Value },
    /// Changed workers since the preceding session-local sequence. Missing a
    /// base requires ListWorkerLiveStates before applying further deltas.
    #[worker(passthrough)]
    WorkerLiveStatesDelta {
        update: crate::worker_live_delta::WorkerLiveDelta,
    },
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
