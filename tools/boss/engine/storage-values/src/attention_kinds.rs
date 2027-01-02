//! Stable attention-kind names shared by storage and engine services.
//! Clearing policy lives in [`super::attention_lifecycle`]; filing stays with producers.
//! References to producer functions and policy types below refer to engine core.
//!
//! Every attention kind is declared exactly once as a row of
//! `declare_attention_kinds!` below, including its storage string, clearing
//! rule and rationale. The macro generates the constants, [`ALL_ATTENTION_KINDS`]
//! and the lifecycle registry from those rows. Display titles stay outside it.

use super::attention_lifecycle::{AttentionLifecycle, ClearedBy};
use boss_protocol::ExecutionKind;

macro_rules! declare_attention_kinds {
    ($($(#[$meta:meta])* $name:ident = $value:literal, $cleared_by:expr, $rationale:literal;)*) => {
        $($(#[$meta])* pub const $name: &str = $value;)*

        /// Every attention kind, generated from the same rows as its constants and lifecycles.
        pub const ALL_ATTENTION_KINDS: &[&str] = &[$($name),*];

        /// Every attention kind with its clearing rule and rationale.
        /// Write paths reject through `work::require_registered_attention_kind` when
        /// given a kind not declared here.
        pub const ATTENTION_LIFECYCLES: &[AttentionLifecycle] = &[
            $(AttentionLifecycle {
                kind: $name,
                cleared_by: $cleared_by,
                rationale: $rationale,
            }),*
        ];
    };
}

// Keep declarations alphabetically sorted by kind string; insert new kinds in position.
declare_attention_kinds! {
    /// `work_attention_items.kind` filed once a candidate's auto-create attempts
    /// have failed `ESCALATE_AFTER_CONSECUTIVE_FAILURES` times in a row.
    ATTENTION_KIND_ABANDONED_BRANCH_NO_PR = "abandoned_branch_no_pr",
        ClearedBy::WorkItemPrBound,
        "The sweep resolves this on recovery; reconciliation also clears it once the task has a \
         bound PR, including manual binding after the recovery window ends.";

    /// Work-item-scoped: the abandoned-branch sweep found a PR but could not
    /// read its base branch after repeated attempts. Distinct from
    /// [`ATTENTION_KIND_ABANDONED_BRANCH_NO_PR`] so a lookup failure does not
    /// overwrite a more accurate "PR exists but wrong base" diagnosis.
    ATTENTION_KIND_ABANDONED_BRANCH_PR_BASE_UNREADABLE = "abandoned_branch_pr_base_unreadable",
        ClearedBy::WorkItemPrBound,
        "The sweep resolves this when the lookup succeeds; reconciliation also clears it once \
         the task has a bound PR, including manual binding after the recovery window ends.";

    ABANDONED_EXECUTION_BOOKMARK_ATTENTION_KIND = "abandoned_execution_bookmark",
        ClearedBy::ProducerReconciles,
        "The bookmark sweep resolves this signal when the execution has no remaining unpublished work, and preserved-reference cleanup resolves it after a restaging successor publishes a changed PR head. An open item prevents age-based tip cleanup.";

    /// Attention-item kind filed when this sweep completes an execution. Its
    /// presence means the answer-agent turn boundary never reached the engine for
    /// that run — the slot was reclaimed, but the ingress that lost the signal is
    /// still broken and wants a human.
    ANSWER_AGENT_STRANDED_ATTENTION_KIND = "answer_agent_completion_signal_lost",
        ClearedBy::HumanDecision,
        "The doc comment the answer agent was dispatched for is still unanswered. An implementation \
         run starting on the same item does not answer it.";

    /// Work-item-scoped attention kind, filed against the question comment
    /// (a `work_comments` id, not the execution), for an answer agent waiting
    /// beyond `ANSWER_AGENT_READY_AGE_ALARM_THRESHOLD`. Filed against the
    /// comment rather than the execution because the execution the item is
    /// about is the one whose *next run start* must clear it, and
    /// `work_resumed_evidence()` excludes execution-scoped rows from that
    /// clearing path — see `work::WorkDb::list_attention_items_for_work_item`
    /// for the matching read-side comment-id fallback.
    ANSWER_AGENT_READY_AGE_ATTENTION_KIND = "answer_agent_ready_age",
        ClearedBy::WorkResumed,
        "Names a specific question that waited beyond the answer-agent queue-age threshold. A run start \
         for that question proves the queue wait ended; the scheduler also refreshes this signal while \
         the execution remains ready so an operator can distinguish an active wait from stale history.";

    /// Kind string for the single loud attention item raised when the breaker
    /// trips. Stable — external tooling and the app's attention pane pin it.
    SPAWN_CAPABILITY_ATTENTION_KIND = "app_spawn_capability_unhealthy",
        ClearedBy::HumanDecision,
        "Host-level spawn capability, not per-item state. One item starting elsewhere is not \
         evidence the unhealthy host recovered.";

    /// Filed on a candidate's origin once automatic background review has
    /// failed `MAX_REVIEW_ATTEMPTS` times in a row and retries have stopped.
    CANDIDATE_REVIEW_STALLED_ATTENTION_KIND = "candidate_review_stalled",
        ClearedBy::HumanDecision,
        "Automatic review retries for this stored candidate are exhausted, so only a person can \
         tell exhausted candidates from ones still waiting. The candidate stays unreviewed until then.";

    /// `work_attention_items.kind` filed when a `ready` execution has been
    /// repeatedly deferred behind the SAME `chain_serialized` live sibling for
    /// at least `CHAIN_SERIALIZED_STALL_THRESHOLD_SECS` — the 2026-07-09
    /// chain-serialization re-defer stall incident:
    /// the dispatcher re-evaluated and
    /// re-deferred every ~10s for ~20 minutes with zero durable, user-visible
    /// signal, so a human only noticed by grepping `engine-trace.jsonl`. Filed
    /// once per stall (idempotent via `WorkDb::upsert_work_item_attention`)
    /// and resolved via `WorkDb::resolve_external_tracker_attention` the
    /// moment the row is no longer chain-serialized (dispatched, or the sibling
    /// was reconciled dead — see `ExecutionCoordinator::live_chain_siblings`).
    CHAIN_SERIALIZED_STALL_ATTENTION_KIND = "chain_serialized_stall",
        ClearedBy::WorkResumed,
        "Asserts the item is queued behind a chain sibling. The drain loop resolves it on bypass \
         and on unblock; a run start is unambiguous evidence the serialization ended.";

    /// `work_attention_items.kind` filed when `pr_review_recovery`
    /// trips its churn guard and parks a work item instead of
    /// auto-redispatching it. `orphan_sweep` records
    /// `CHURN_GUARD_DISPATCH_FAILED_REASON` instead.
    ///
    /// Resolved automatically by a later call to
    /// `WorkDb::request_execution_with_live_check` for the work item, either
    /// when the sweep succeeds after the trailing window drains or when a
    /// deliberate `bossctl work start` bypasses the sweep's guard.
    /// A later run start also resolves it
    /// (`attention_lifecycle::ClearedBy::WorkResumed`).
    CHURN_GUARD_PARKED_ATTENTION_KIND = "churn_guard_parked",
        ClearedBy::WorkResumed,
        "The guard's whole claim is 'we stopped auto-redispatching this item'. A run starting is \
         the redispatch it said did not happen. `request_execution_in_tx_with_live_check` already \
         resolves it on the deliberate-retry path; this covers every other way the item starts.";

    /// Filed when a Merge click's rebase-then-merge sequence fails after the card
    /// has already left its CI block, so no card detail can carry the failure.
    /// Lowered when a later merge request is accepted (see
    /// `attention_lifecycle::ATTENTION_LIFECYCLES`).
    CI_MERGE_REBASE_FAILED_ATTENTION_KIND = "ci_merge_rebase_failed",
        ClearedBy::ProducerReconciles,
        "The Merge handler resolves it once a later merge request (GitHub auto-merge or Trunk submit) is accepted for the work item; the rebase failure it reports is then superseded.";

    /// Attention kind used when CI remediation exhausts its attempt budget.
    CI_REMEDIATION_EXHAUSTED_ATTENTION_KIND = "ci_remediation_exhausted",
        ClearedBy::HumanDecision,
        "The attempt budget is spent. Clearing it on a later run would silently hand the item a \
         fresh budget it was never granted.";

    /// `work_attention_items.kind` for a filed unobserved-command attention.
    /// Mirrors `deferred_scope::DEFERRED_SCOPE_ATTENTION_KIND`'s pattern
    /// of one constant per marker-class attention kind.
    UNOBSERVED_COMMAND_ATTENTION_KIND = "codex_unobserved_command",
        ClearedBy::HumanDecision,
        "An audit record of a command that already ran outside the observed surface. Auto-resolving \
         an audit trail on later success is exactly what an audit trail must not do.";

    /// `work_attention_items.kind` for the one-time "audit trail overflowed"
    /// attention — distinct from [`UNOBSERVED_COMMAND_ATTENTION_KIND`] because it
    /// reports a different fact (Boss stopped being able to name every abandoned
    /// command for this execution) rather than one more abandoned command.
    UNOBSERVED_COMMAND_OVERFLOW_ATTENTION_KIND = "codex_unobserved_command_overflow",
        ClearedBy::HumanDecision,
        "Same audit-record reasoning as `codex_unobserved_command`, and the overflow variant additionally \
         records that further unobserved commands went uncounted — a gap no later run fills in.";

    /// Filed when a comment asking for a revision has no revision created (a
    /// failed creation attempt, or a pre-existing stuck comment discovered on
    /// upgrade). Lowered once every uncreated revision comment on the target
    /// is claimed by a revision, dismissed, resolved, or reclassified.
    COMMENT_REVISION_UNCREATED_ATTENTION_KIND = "comment_revision_uncreated",
        ClearedBy::ProducerReconciles,
        "The comment lifecycle reconciles this attention item whenever a revision claims the comment, \
         or the comment is dismissed, resolved, or reclassified away from `revision`.";

    /// A no-op completion contradicted by a PR still owned by the work item.
    COMPLETION_WITH_BOUND_PR_ATTENTION_KIND = "completion_with_bound_pr",
        ClearedBy::HumanDecision,
        "Records a completion claim contradicted by an owned PR without merge evidence.
         A human must inspect the PR and decide whether the completion claim was justified.";

    /// Attention kind filed when a lockfile-only conflict could not be
    /// regenerated mechanically. Lowered by the work layer whenever the
    /// `merge_conflict` blocked signal is cleared or the attempt is retried.
    LOCKFILE_REGENERATION_FAILED_ATTENTION_KIND = "conflict_lockfile_regeneration_failed",
        ClearedBy::ProducerReconciles,
        "Claims that mechanical lockfile regeneration could not run. The producer lowers it when a \
         mechanical retry succeeds, when the conflict is cleared, or when a new attempt is re-armed \
         — none of those start a run on the parent PR task.";

    /// Conflict remediation stopped without a live fix vehicle.
    CONFLICT_REMEDIATION_STOPPED_ATTENTION_KIND = "conflict_remediation_stopped",
        ClearedBy::ProducerReconciles,
        "Conflict remediation clears the signal after workspace preparation succeeds, a retry resumes, or the PR becomes clean.";

    CUBE_CHANGE_CREATE_FAILED_ATTENTION_KIND = "cube_change_create_failed",
        ClearedBy::WorkResumed,
        "Creating the execution change failed before a worker could start. A later run starting for the item proves workspace preparation no longer blocks it.";

    CUBE_REPO_ENSURE_FAILED_ATTENTION_KIND = "cube_repo_ensure_failed",
        ClearedBy::WorkResumed,
        "Preparing the repository failed before a worker could start. A later run starting for the item proves repository preparation no longer blocks it.";

    CUBE_WORKSPACE_LEASE_FAILED_ATTENTION_KIND = "cube_workspace_lease_failed",
        ClearedBy::WorkResumed,
        "Dispatch exhausted workspace lease retries. A later run starting for the item proves workspace allocation no longer blocks it.";

    CUBE_WORKSPACE_OCCUPIED_ATTENTION_KIND = "cube_workspace_occupied",
        ClearedBy::WorkResumed,
        "The leased workspace was occupied by a live worker. A later run starting for the item proves it obtained usable workspace custody.";

    CUBE_WORKSPACE_POSITIONING_FAILED_ATTENTION_KIND = "cube_workspace_positioning_failed",
        ClearedBy::WorkResumed,
        "Preparing the execution workspace revision failed. A later run starting for the item proves workspace positioning no longer blocks it.";

    /// Engine-owned `work_attention_items.kind` for a filed `[deferred-scope]` signal.
    DEFERRED_SCOPE_ATTENTION_KIND = "deferred_scope",
        ClearedBy::HumanDecision,
        "The deferred remainder still exists after any number of successful runs. Closing it is a \
         decision (spin up a followup, or accept the gap) with its own verb, \
         `resolve_deferred_scope_attention`.";

    /// Later work stays visible on its origin while candidate acceptance is unavailable.
    DEFERRED_SCOPE_CANDIDATE_NOTICE = "deferred_scope_candidate_notice",
        ClearedBy::ProducerReconciles,
        "Candidate transitions refresh the origin notice; it clears when no pending deferral remains.";

    /// `work_attention_items.kind` filed once when a held deferred-scope item
    /// cannot be reviewed: retries are exhausted, the origin finished without
    /// a pull request, the originating PR stayed unreadable, or no review
    /// event was created after the coordinator queue bound. The item stays
    /// held in Backlog.
    DEFERRED_SCOPE_REVIEW_STALLED_ATTENTION_KIND = "deferred_scope_review_stalled",
        ClearedBy::HumanDecision,
        "Review of this held item has not started or has stopped retrying. A later successful \
         verdict or a new review start clears it. Evaluation failures and an unreadable originating \
         PR retry after a long cool-down; archive the item to stop. A person can also enable the \
         background coordinator or restore the originating PR reference.";

    DESIGN_DOC_POINTER_CONFLICT_ATTENTION_KIND = "design_doc_pointer_conflict",
        ClearedBy::HumanDecision,
        "The approved document pointer differs from the project pointer. A human must choose which document to use; a later run cannot settle that choice.";

    /// `work_attention_items.kind` filed when a `direct`-mechanism merge is
    /// rejected by a push restriction / rule violation rather than an ordinary
    /// merge failure. Named so it can be distinguished from other attention
    /// kinds in the notifications UI.
    DIRECT_MERGE_PUSH_RESTRICTION_ATTENTION_KIND = "direct_merge_push_restriction",
        ClearedBy::HumanDecision,
        "A repository permission the engine cannot change or observe changing. Nothing the engine \
         sees would constitute evidence.";

    /// `work_attention_items.kind` raised by `dispatch_stall_escalation`
    /// when a dispatch timeline sits stuck in one stage past
    /// `dispatch_stall_escalation::PERSISTENT_STALL_THRESHOLD`. The
    /// underlying `stage_stalled` dispatch event (`dispatch_events.rs`) is
    /// deliberately write-only telemetry with no alert behind it; this kind
    /// escalates a *persistent* stall (minutes, not the ~30-120s per-stage
    /// thresholds that drive `stage_stalled` itself) onto the operator-visible
    /// attention surface. Resolved the next time the execution successfully
    /// claims a worker slot (`Coordinator::dispatch_claimed_execution`) —
    /// mirrors how `CHURN_GUARD_PARKED_ATTENTION_KIND` resolves on the work
    /// item's next successful dispatch attempt rather than being proactively
    /// cleared by the sweep that raised it.
    DISPATCH_STAGE_STALLED_ATTENTION_KIND = "dispatch_stage_stalled",
        ClearedBy::WorkResumed,
        "Asserts an execution is wedged before dispatch. `dispatch_claimed_execution` resolves it \
         on slot claim; a run start is the same fact observed one step later, and covers the case \
         where the claim path resolved nothing because the engine restarted in between.";

    /// `work_attention_items.kind` filed when a work item is waiting and the
    /// engine cannot name why: a pending execution with no hold, gate or order
    /// behind it, a `ready` row scheduler passes neither claim nor hold, or a card
    /// queued on the board with no execution and nothing that withheld one. Every
    /// wait is supposed to map to a reason in `dispatch_wait`, so this is an
    /// invariant break in the engine's state model, not a queue state. The
    /// scheduler heartbeat files it once the wait has stayed unexplained past its
    /// grace period, and resolves it as soon as the item is running, gone, or
    /// waiting for a reason it can name.
    DISPATCH_WAIT_UNCLASSIFIED_ATTENTION_KIND = "dispatch_wait_unclassified",
        ClearedBy::ProducerReconciles,
        "Asserts the item is waiting for a reason the engine cannot name. The scheduler heartbeat \
         re-classifies every waiting item on each beat and resolves this the moment the item is \
         running, gone, or waiting for a named reason; it reads the stored open items rather than \
         its own memory, so a restart cannot strand one.";

    /// Filed against an execution whose driver allocation was refused at dispatch:
    /// no eligible driver holds a share of the traffic split (or the split is
    /// unreadable). The execution is failed and the item bounced to Backlog.
    /// See `attention_lifecycle::ATTENTION_LIFECYCLES` for its clearing rule:
    /// `ClearedBy::WorkResumed`, since a later run starting for the item proves it
    /// found a driver.
    DRIVER_ALLOCATION_REFUSED_ATTENTION_KIND = "driver_allocation_refused",
        ClearedBy::WorkResumed,
        "Asserts no eligible driver held a share when the execution was dispatched. A later run start \
         for the same item proves a driver was found for it.";

    /// A driver's host login is unavailable. Named explicitly because the
    /// producer lives in the work database crate (which re-exports this
    /// constant) rather than next to the other kinds' producers.
    DRIVER_CREDENTIAL_ATTENTION_KIND = "driver_credentials_unavailable",
        ClearedBy::ProducerReconciles,
        "A fresh authenticated provider probe clears the driver hold and resolves its execution attentions; another driver starting work is not evidence of recovery.";

    /// Attention-item kind filed when a worker's driver reports its own terminal
    /// turn boundary as an unrecoverable error (e.g. Codex's rollout
    /// `task_complete.error`, or a stdout `turn.failed` / fatal `error`
    /// envelope). Distinct kind so the coordinator/UI can tell "the provider
    /// itself failed the run" apart from the nudge-breaker and give-up cases
    /// above, which both imply the worker ran to some kind of conclusion.
    DRIVER_TERMINAL_ERROR_ATTENTION_KIND = "driver_terminal_error",
        ClearedBy::WorkResumed,
        "Asserts the provider itself failed a run. A later run start is the provider working again \
         for this item. Distinct from `worker_recovery_*` below, which are dispatch *gates* whose \
         resolution is the operator's re-enable gesture, not an observation.";

    /// Engine-owned `work_attention_items.kind` for a prominent coordinator/app notice
    /// when a worker proposes `requested_level = max` (human-reserved for planning).
    /// Distinct from [`WORKER_ESCALATION_ATTENTION_KIND`] so it surfaces without
    /// pausing auto-nudge or holding a worker slot. With
    /// `worker_effort_escalation_caps_at_large` on (default), the notice records a
    /// request that was not applied; with that kill switch off, it records that
    /// auto-apply honoured `max`.
    EFFORT_ESCALATION_MAX_NOTICE_ATTENTION_KIND = "effort_escalation_max_notice",
        ClearedBy::HumanDecision,
        "Records a worker request for the human-reserved `max` effort level. With the \
         default cap, effort is unchanged and the run continues; the notice exists so a \
         human can set `max`. It pauses nothing, so leaving it open until a human \
         dismisses it blocks no work.";

    /// Product-scoped engine-health notice: coordinator recovery hit repeated
    /// restart failures. Filed as at most one operational alert per active product
    /// and resolved automatically when the coordinator later observes a healthy
    /// pass.
    ENGINE_HEALTH_COORDINATOR_RESTART_ATTENTION_KIND = "engine_health_coordinator_restart",
        ClearedBy::ProducerReconciles,
        "The coordinator supervisor raises this product-level engine-health notice when restart failures hit \
         the ceiling, and resolves it automatically as soon as a later supervisor pass observes a healthy or \
         adopted coordinator.";

    /// Product-scoped engine-health notice: the coordinator keeps dying and being
    /// recreated in a tight loop. Filed as at most one operational alert per active
    /// product and resolved automatically when the coordinator stays healthy.
    ENGINE_HEALTH_COORDINATOR_RESTART_CHURN_ATTENTION_KIND = "engine_health_coordinator_restart_churn",
        ClearedBy::ProducerReconciles,
        "The coordinator supervisor raises this product-level engine-health notice when coordinator restart \
         churn trips, and resolves it automatically as soon as a later supervisor pass observes a healthy or \
         adopted coordinator.";

    /// Product-scoped engine-health notice: local dispatch is blocked because tmux
    /// preflight failed. Filed as at most one operational alert per active product
    /// and resolved automatically when tmux preflight or a later health probe
    /// succeeds.
    ENGINE_HEALTH_TMUX_ATTENTION_KIND = "engine_health_tmux",
        ClearedBy::ProducerReconciles,
        "Startup tmux preflight raises this product-level engine-health notice when tmux is unavailable, and \
         startup preflight or the tmux health monitor resolves it once tmux probes healthy.";

    /// `kind` of the attention item this sweep files on an overrun. One kind
    /// keeps the surface simple; the overrun specifics live in the title/body.
    ENVELOPE_OVERRUN_ATTENTION_KIND = "envelope_overrun",
        ClearedBy::HumanDecision,
        "A cost record. The overrun happened; a later cheap run does not un-spend it.";

    EXECUTION_BOOKMARK_CREATE_FAILED_ATTENTION_KIND = "execution_bookmark_create_failed",
        ClearedBy::WorkResumed,
        "Dispatch creates the execution recovery bookmark before starting a worker; a subsequent start proves creation succeeded.";

    EXECUTION_BOOKMARK_RECOVERY_FAILED_ATTENTION_KIND = "execution_bookmark_recovery_failed",
        ClearedBy::WorkResumed,
        "A successful recovery/start clears dispatch failures. The bookmark sweep also resolves this signal after inspecting the recorded reference successfully.";

    /// The engine retired a recovery record whose baseline was gone and whose
    /// heads nothing it recorded could vouch for, and started the item fresh.
    EXECUTION_BOOKMARK_RECOVERY_RETIRED_ATTENTION_KIND = "execution_bookmark_recovery_retired",
        ClearedBy::ProducerReconciles,
        "Archiving writes this informational note already resolved. Durable archive references retain the preserved commits independently of later pruning.";

    EXECUTION_RUN_START_FAILED_ATTENTION_KIND = "execution_run_start_failed",
        ClearedBy::WorkResumed,
        "Dispatch could not record a run start. A later run starting for the item proves that bookkeeping failure no longer blocks it.";

    /// Product-scoped external-tracker fetch failures, resolved by the
    /// reconcile loop on the next successful fetch. The reconcile loop
    /// (`external_tracker::reconcile::logic`) both raises and resolves against
    /// these constants — the kind string is defined once, here.
    EXTERNAL_TRACKER_AUTH_FAILED_ATTENTION_KIND = "external_tracker_auth_failed",
        ClearedBy::ProducerReconciles,
        "Product-scoped, not work-item-scoped: the reconcile loop resolves it on the next \
         successful fetch. The generic reconciler's evidence is work-item runs, which say nothing \
         about a product's tracker credentials.";

    /// Product-scoped: the tracker refused a write for permission reasons.
    EXTERNAL_TRACKER_PERMISSION_DENIED_ATTENTION_KIND = "external_tracker_permission_denied",
        ClearedBy::HumanDecision,
        "An upstream permission a human must grant.";

    /// Product-scoped: an upstream issue vanished from the tracker.
    EXTERNAL_TRACKER_REMOVED_UPSTREAM_ATTENTION_KIND = "external_tracker_removed_upstream",
        ClearedBy::HumanDecision,
        "The upstream issue is gone; whether the Boss row should follow it is a human call.";

    /// See [`EXTERNAL_TRACKER_AUTH_FAILED_ATTENTION_KIND`].
    EXTERNAL_TRACKER_TOKEN_REVOKED_ATTENTION_KIND = "external_tracker_token_revoked",
        ClearedBy::ProducerReconciles,
        "Same product-scoped fetch-success path as `external_tracker_auth_failed`; the reconcile loop \
         resolves all three kinds together on the next clean fetch.";

    /// See [`EXTERNAL_TRACKER_AUTH_FAILED_ATTENTION_KIND`].
    EXTERNAL_TRACKER_TRANSIENT_ERRORS_ATTENTION_KIND = "external_tracker_transient_errors",
        ClearedBy::ProducerReconciles,
        "Same product-scoped fetch-success path as `external_tracker_auth_failed`; a run of an \
         unrelated work item is not evidence the tracker stopped erroring.";

    /// Attention-group kind for proposed followup work awaiting explicit batch acceptance.
    FOLLOWUP_ATTENTION_KIND = "followup",
        ClearedBy::HumanDecision,
        "An operator work queue, not a failure signal: pending followup proposals wait for the \
         human batch-accept gesture and outlive their execution by design.";

    /// Completion refused a PR already bound to another work item.
    FOREIGN_PR_REFUSED_ATTENTION_KIND = "foreign_pr_binding_refused",
        ClearedBy::HumanDecision,
        "A PR belongs to another work item; a later run starting does not prove that the conflicting binding was repaired.";

    GITHUB_OAUTH_ORG_UNAPPROVED_ATTENTION_KIND = "github_oauth_org_unapproved",
        ClearedBy::ProducerReconciles,
        "The GitHub organization probe raises this while app approval is missing and resolves it once approval is granted or SSO becomes the remaining requirement.";

    GITHUB_OAUTH_SSO_REQUIRED_ATTENTION_KIND = "github_oauth_sso_required",
        ClearedBy::ProducerReconciles,
        "The GitHub organization probe raises this while token SSO authorization is missing and resolves it after authorization or when organization approval becomes the remaining requirement.";

    HOST_ADAPTER_UNAVAILABLE_ATTENTION_KIND = "host_adapter_unavailable",
        ClearedBy::WorkResumed,
        "Dispatch could not construct the host adapter. A later run start proves the item can be dispatched again.";

    HUNG_WORKER_ATTENTION_KIND = "hung_worker",
        ClearedBy::ProducerReconciles,
        "The live-worker sweep resolves warnings when progress resumes or the owning item has no hung or adopting execution.";

    /// Attention-item `kind` filed when the mass-retirement circuit breaker
    /// holds panes back. Distinct kind so the Notifications UI can surface
    /// "the pool is wedged and the engine is refusing to unwedge it" apart
    /// from the per-worker recovery escalations
    /// `transient_recovery` files, and so repeated passes dedupe
    /// against the already-open item instead of piling up one row a minute.
    HUSK_BREAKER_ATTENTION_KIND = "husk_retirement_breaker_tripped",
        ClearedBy::HumanDecision,
        "About pane retirement, not about this work item making progress — a new run starting says \
         nothing about whether husk retirement still fails.";

    /// Bounded in-place Kiro credit-rate retries stopped without releasing the worker.
    KIRO_CREDIT_RECOVERY_ATTENTION_KIND = "kiro_credit_recovery_unconfirmed",
        ClearedBy::OwningExecutionTerminal,
        "The recovery producer clears this on substantive progress in the same session; \
         settlement also clears it when the preserved execution ends.";

    /// Bounded in-place Kiro network retries stopped without releasing the worker.
    KIRO_NETWORK_RECOVERY_ATTENTION_KIND = "kiro_network_recovery_unconfirmed",
        ClearedBy::OwningExecutionTerminal,
        "The recovery producer clears this on substantive progress in the same session; \
         settlement also clears it when the preserved execution ends.";

    /// Repeated legacy store cleanup failure; background retries continue.
    LEGACY_STORE_CLEANUP_FAILED_ATTENTION_KIND = "legacy_store_cleanup_failed",
        ClearedBy::HumanDecision,
        "A store cleanup failed at least three times. Filed once per store against a recorded execution; retries continue while archive cleanup stays protected. Inspect the host, path and error before dismissing.";

    /// A merge-queue requeue submission failed before an automatic CI repair
    /// could take over. The repair is still minted; this records why the
    /// one-shot retry did not happen.
    MERGE_QUEUE_REQUEUE_FAILED_ATTENTION_KIND = "merge_queue_requeue_failed",
        ClearedBy::HumanDecision,
        "The engine already fell back to the ordinary CI repair, so the item is not stranded. The attention records the failed retry for an operator to inspect rather than hiding a lost queue submission.";

    /// `work_attention_items.kind` filed when the tripwire halts a task
    /// pending explicit sign-off. Shared by the worker-driven `pr_review`
    /// path (`completion.rs`) and the escalation ladder's mechanical-rung
    /// result-gate (`conflict_ladder.rs`) so both surfaces file the
    /// identical attention kind.
    MERGED_PARENT_DELETION_SIGNOFF_ATTENTION_KIND = "merged_parent_deletion_signoff",
        ClearedBy::HumanDecision,
        "It is a gate, not a report: the item is held in `blocked:deletion_signoff` until a human \
         signs off. Auto-resolving would release the hold the item exists to hold.";

    /// Attention-item kind filed when `WorkerCompletionHandler::finalize_pr_transition`
    /// observes the producing execution's live-state activity as `working`
    /// (mid-turn) rather than idle at the moment it decides to terminalize and
    /// tear the worker down — i.e. the worker had not reached its own Stop
    /// boundary. Fired from the one shared finalize/teardown funnel every
    /// completion path (`pr_recheck_staged`, the `pr_recheck` detector branch,
    /// `stop_satisfied_clean`, and any future source) routes through, so it is
    /// not scoped to any single reap path. Together with `MID_TURN_REAP_TOTAL`
    /// this is incident-004 AI-4: make a mid-turn reap countable and alertable
    /// in-system instead of requiring the offline trace reconstruction that
    /// postmortem needed. See
    /// tools/boss/docs/postmortems/incident-004-live-revision-workers-reaped-mid-turn.md.
    MID_TURN_REAP_ATTENTION_KIND = "mid_turn_reap",
        ClearedBy::HumanDecision,
        "Records that a revision implementation's worker was torn down while still mid-turn (activity=working) \
         instead of at its own Stop boundary — unpushed work or unrun post-push steps may be lost \
         (incident-004). The execution this happened to is already terminal by the time the item is \
         filed, so no later run of it can supply contradicting evidence; whether the lost work needs \
         redoing is the operator's call, same reasoning as `revision_no_changes_needed`.";

    NO_ELIGIBLE_HOST_ATTENTION_KIND = "no_eligible_host",
        ClearedBy::WorkResumed,
        "Dispatch found no eligible host. A later run starting for the same item proves host selection no longer blocks it.";

    /// Attention-item `kind` filed when the auto-nudge circuit breaker
    /// parks an execution. Distinct kind so the coordinator/UI can surface
    /// "worker parked: nudge loop bounded" separately from other attention
    /// flows, and so repeated Stops dedupe against an already-open item.
    NUDGE_BREAKER_ATTENTION_KIND = "nudge_breaker_tripped",
        ClearedBy::WorkResumed,
        "Asserts the auto-nudge loop was bounded for a parked run. A later run start means a fresh \
         run with a fresh breaker; the old park is no longer the item's state.";

    /// `work_attention_items.kind` filed by the now-deleted app-reattach
    /// pane-death reconcile (`dead_pid_sweep::reconcile_orphans_on_reattach`,
    /// removed with the app-hosted pane path). Nothing files this kind any
    /// more — kept only so an already-persisted "App relaunch killed a worker
    /// pane" row from a pre-upgrade engine still has a lifecycle entry and can
    /// auto-clear via [`super::attention_lifecycle::ClearedBy::WorkResumed`] instead of staying open
    /// forever.
    LEGACY_PANE_DEATH_RECONCILE_ATTENTION_KIND = "pane_death_reconcile",
        ClearedBy::WorkResumed,
        "Legacy: filed only by the deleted app-reattach reconcile, so nothing raises this any more. \
         Kept so a row an older engine already persisted still auto-clears on the item's next run \
         start instead of staying open forever after the upgrade.";

    /// Filed against a run when spawn or spawn confirmation failed (tmux creation
    /// failure, viewer rejection, prompt composition error, composer never ready,
    /// or no turn-start evidence). The pane may have come up and then been reaped.
    /// See `attention_lifecycle::ATTENTION_LIFECYCLES` for its clearing
    /// rule: `ClearedBy::WorkResumed`, since a later spawn completing for the item
    /// is direct evidence the pane-spawn problem is no longer blocking it.
    PANE_SPAWN_FAILED_ATTENTION_KIND = "pane_spawn_failed",
        ClearedBy::WorkResumed,
        "Asserts the worker pane for a run never came up. A later completed spawn run for the same \
         item proves the pane-spawn problem is no longer blocking it; inserting a run before a \
         spawn attempt does not.";

    POOL_CLAIM_TEARDOWN_ATTENTION_KIND = "pool_claim_teardown_pending",
        ClearedBy::ProducerReconciles,
        "The pool-claim sweep retries process and viewer teardown and resolves this signal when both are confirmed.";

    POSITIONED_COMMIT_CAPTURE_FAILED_ATTENTION_KIND = "positioned_commit_capture_failed",
        ClearedBy::WorkResumed,
        "Capturing the positioned workspace baseline failed before dispatch. A later run start proves the item passed workspace preparation.";

    /// A PR the engine will not bind or count as landed because it targets a
    /// branch other than the repository default branch.
    PR_BASE_REFUSED = "pr_base_refused",
        ClearedBy::OwningExecutionTerminal,
        "The completion guard parks a live execution until the PR is retargeted. Once that execution is cancelled, \
         failed, reaped, or completed (including via a closed-unmerged or already-bound bypass), the parked condition \
         is over and the retarget remedy no longer applies. A PR merged into a non-default base fails the execution \
         instead of parking and uses `pr_merged_unsupported_base`. Producers also resolve this kind on a successful \
         default-branch observation or a later bind.";

    /// `work_attention_items.kind` filed when a row's binding is still present
    /// and still wrong: GitHub retries for the repair sweep are exhausted, a
    /// foreign-PR holder was flagged, or a worker observed a merge of a PR that
    /// is not the bound one. The producer resolves it after confirming or
    /// replacing the binding; a non-empty `pr_url` is not enough, because that
    /// URL may be the suspect one.
    ATTENTION_KIND_PR_BINDING_REPAIR = "pr_binding_repair",
        ClearedBy::ProducerReconciles,
        "Filed while a non-empty binding is still present and still wrong (exhausted GitHub retries, a \
         foreign-PR holder, or a merge observed on a different PR). The producer resolves it after \
         confirming or replacing the binding; a bound `pr_url` is not evidence the warning is over.";

    /// `work_attention_items.kind` filed when the repair sweep clears a wrong
    /// binding and cannot adopt a replacement (no PR on the execution's branch,
    /// an open PR on a non-default base, or a PR already bound to another row).
    /// Distinct from [`ATTENTION_KIND_PR_BINDING_REPAIR`] so a still-wrong
    /// non-empty binding is not auto-cleared by the generic reconciler.
    ATTENTION_KIND_PR_BINDING_UNRESOLVED = "pr_binding_unresolved",
        ClearedBy::WorkItemPrBound,
        "The repair sweep files this when it clears a wrong binding and cannot adopt a replacement. \
         Reconciliation clears it once the work item has a bound PR, including a manual \
         `boss task update --pr-url` after the sweep has dropped the row.";

    /// A PR was delivered ahead of its CI and the checks have not settled in
    /// a long time, with no run working on it.
    PR_CI_CONTINUATION_STALLED = "pr_ci_continuation_stalled",
        ClearedBy::ProducerReconciles,
        "The CI continuation pass resolves it once the checks or the head change, a run is working on the PR, \
         or the hold is released or retired.";

    /// The engine owes this item's draft PR a publication and nothing that is
    /// running or queued will lead to one.
    PR_DRAFT_UNPUBLISHED = "pr_draft_unpublished",
        ClearedBy::ProducerReconciles,
        "The draft publication pass re-derives this from the PR's draft state, its executions and its checks, \
         and resolves it once the PR is published or closed, a run is working on it, or the item is finished.";

    /// A newly bound PR has already merged into a branch other than the
    /// repository default. It cannot be retargeted, so the execution fails
    /// visibly instead of parking for a retarget, and the work item stays
    /// unfinished. [`attention_lifecycle::ClearedBy::WorkItemPrBound`]: a later
    /// bind of a replacement PR is the evidence a human has taken over.
    PR_MERGED_UNSUPPORTED_BASE = "pr_merged_unsupported_base",
        ClearedBy::WorkItemPrBound,
        "The PR already merged into a branch other than the repository default, so it cannot be retargeted. Failing \
         the execution does not undo that merge. Binding a PR other than the one the work item held when the row \
         was raised is the evidence a human has taken over (reopened onto the default branch, or bound a \
         replacement), so reconciliation clears it then. A binding that already existed at raise time is not \
         corrective and never clears the row.";

    /// Filed when a post-merge follow-up's origin PR title/body baseline was
    /// never pinned before the first worker run, so the engine cannot verify
    /// the edit automatically. Keeps the follow-up visible (not parked) and
    /// suppresses re-nudging while open.
    PR_METADATA_BASELINE_MISSING_ATTENTION_KIND = "pr_metadata_baseline_missing",
        ClearedBy::HumanDecision,
        "The origin PR's reviewed title and body were not captured before the first worker run, \
         so the engine cannot verify an edit automatically. A human must inspect the merged PR \
         before closing or re-filing.";

    /// `work_attention_items.kind` filed when a pre-merge batch cannot be
    /// admitted because the review pool's weighted reservation accounting is
    /// at capacity. The deferred-admission sweep resolves it when a batch is
    /// actually created (or an existing live batch/legacy reviewer covers the
    /// target).
    PR_REVIEW_ADMISSION_DEFERRED_ATTENTION_KIND = "pr_review_admission_deferred",
        ClearedBy::ProducerReconciles,
        "Review admission resolves this item itself, for the cycle root and every revision held on \
         it, in the transaction that creates the batch, whichever path admitted it (a completion, \
         the deferred-admission sweep's retry, or an explicit review start, which is admitted \
         against the root while the item sits on the deferred revision). The sweep also resolves it \
         when an existing batch or legacy reviewer already covers the target, and releasing a held \
         revision at its review's verdict resolves that revision's. The PR merging or closing \
         resolves it for the whole chain in the transition that ends the row, since no review of \
         that PR is still to be admitted. A later unrelated run start does not mean a review slot \
         opened.";

    /// `work_attention_items.kind` filed when a non-terminal review batch is
    /// reaped because its cycle root is gone or its members have been inert
    /// past `REVIEW_BATCH_STALE_SECS`.
    PR_REVIEW_BATCH_STALE_ATTENTION_KIND = "pr_review_batch_stale",
        ClearedBy::HumanDecision,
        "Records that a review batch was reaped because its cycle root vanished or its members went \
         inert, releasing a global pool reservation. That abandonment already happened; a later \
         successful review of a different PR does not un-do it.";

    /// The automated reviewer exhausted its cycle limit with findings remaining.
    PR_REVIEW_CYCLE_BOUND_ATTENTION_KIND = "pr_review_cycle_bound",
        ClearedBy::HumanDecision,
        "The PR advances to human review with unresolved findings. A later run does not prove those findings were addressed; the human must inspect them.";

    /// Attention-item kind filed when a dead review is auto-refired — lets the
    /// kanban surface and `bossctl attentions` distinguish "review died, was
    /// auto-recovered" from a clean pass with no findings.
    PR_REVIEW_DIED_ATTENTION_KIND = "pr_review_died_without_findings",
        ClearedBy::ExecutionKindCompleted(ExecutionKind::PrReview),
        "Asserts a reviewer died before finalizing. `finalize_pr_review_pass` already resolves it \
         inline on every completed pass; this is the backstop for passes finalized while a prior \
         engine process was running, and the shape the rest of the table is modelled on.";

    /// Filed when a later review round re-raises standing rejections without a
    /// labelled `New evidence:` line, the engine holds them back, and nothing
    /// else mints a revision. The row is the visible trace of that disagreement
    /// (held-back ids and stored evidence) so it cannot vanish silently.
    REVIEW_HELD_BACK_REJECTIONS_ATTENTION_KIND = "pr_review_held_back_rejections",
        ClearedBy::HumanDecision,
        "A later review round re-raised standing rejections without new evidence and the engine \
         minted no revision. The disagreement is for the owner to adjudicate against the stored \
         evidence; a later successful review pass does not mean those rejections were confirmed.";

    /// `work_attention_items.kind` filed on a revision that is still held `active`
    /// for review after a review decision (a verdict, or a failed batch) settled
    /// on its PR, because its latest completed run recorded no contributed head
    /// and so no decision can match it. Released revisions resolve it.
    PR_REVIEW_HELD_REVISION_UNPLACEABLE_ATTENTION_KIND = "pr_review_held_revision_unplaceable",
        ClearedBy::ProducerReconciles,
        "Review decisions file this when a verdict or failed batch settles a PR while a revision is \
         still held `active` with no recorded contributed head, and reconcile it on subsequent \
         decisions. It is resolved whenever the condition ends: when a review head is recorded on \
         the revision's latest completed run (admission or hold settlement), when the revision is \
         released to `in_review`, when the revision leaves `active` (manual move, archive, or \
         delete), or when the PR merges or closes. A later unrelated run start proves nothing about \
         whether a review can find this revision.";

    PR_REVIEW_QUORUM_FAILED_ATTENTION_KIND = "pr_review_quorum_failed",
        ClearedBy::HumanDecision,
        "The review batch failed to produce a quorum. A human must inspect the failure or explicitly restore review; a later unrelated execution does not establish a valid review verdict.";

    /// `work_attention_items.kind` filed when an accepted review report still
    /// owns a live execution. Report acceptance must immediately terminalize the
    /// leaf, so this is an invariant violation rather than a recoverable idle
    /// state.
    PR_REVIEW_REPORTED_MEMBER_LIVE_ATTENTION_KIND = "pr_review_reported_member_live",
        ClearedBy::ProducerReconciles,
        "The producer (`file_reported_live_review_batch_member_attentions`) re-evaluates the exact \
         reported+live condition on every recovery-sweep pass and resolves the item itself once the \
         member it named is no longer in that set — teardown finally succeeded, or (for a \
         consolidating supervisor) the report turned out to be within its normal, brief \
         report-then-teardown grace window rather than a stuck pane. A generic run-started rule \
         cannot stand in for this: an unrelated later execution proves nothing about whether THIS \
         member's pane was released.";

    /// `work_attention_items.kind` filed when a staged `review_verdict` cannot
    /// apply because its batch is not (and could not be advanced to) `applying`.
    /// The producer (this applier) resolves it on a later pass that actually
    /// lands the verdict.
    REVIEW_VERDICT_BATCH_NOT_APPLYING_ATTENTION_KIND = "pr_review_verdict_batch_not_applying",
        ClearedBy::ProducerReconciles,
        "The review-verdict applier is both the producer and the only thing that can unstick the \
         batch: it files this when a staged verdict cannot apply because the batch is not \
         `applying`, and resolves it itself on the pass that actually lands the verdict.";

    /// Filed when restore restages the selected preserved tip and archives
    /// unpublished unselected variants under `preserved-archive/` names. A later
    /// restage of the selected tip does not lower this signal.
    PRESERVED_WORK_ARCHIVED_ATTENTION_KIND = "preserved_work_archived",
        ClearedBy::ProducerReconciles,
        "Restore restaged the selected tip and archived unpublished unselected variants. A later restage of that selected tip does not recover the archived work, so this signal stays open for inspection until a human resolves it or the preserved-reference cleanup forgets the archives of an item whose chain has been closed for the retention period.";

    /// Filed at teardown when it cannot safely preserve the workspace: the
    /// workspace work and the existing preserved bookmark (or recorded tip) cannot
    /// be combined; no lease boundary was confirmed for an inferred release; no tip
    /// was journaled at the boundary; unpublished registered work in a free
    /// workspace is absent from the boundary tip; the boundary change was
    /// rewritten afterwards; a lease-boundary journal walk exhausted its
    /// operation-view budget; snapshotting a free workspace hid the boundary
    /// commit; or the boundary commit is still a reassigned workspace's
    /// working-copy commit. The lease is still released; nothing is deleted. A
    /// human inspects the item, which can name both tips, one tip, or none. A
    /// change rejected as unsafe (including an otherwise-kept existing bookmark
    /// that contains one) is retained only under inspection-only
    /// `preserved-archive/<exec>/unsafe/<change>/<commit>` references, which are
    /// never restored automatically.
    PRESERVED_WORK_NEEDS_INSPECTION_ATTENTION_KIND = "preserved_work_needs_inspection",
        ClearedBy::HumanDecision,
        "Teardown released the lease and deleted nothing, but could not safely preserve the workspace: teardown could not run the preservation at all (the recovery record, workspace path, owning host or cube registry was unavailable, or jj failed), the tip and the existing work could not be combined (the existing bookmark is kept unless it contains a change rejected as unsafe, which is then kept only under the unsafe archive), no lease boundary or journaled tip at it was available, a lease-boundary journal walk exhausted its operation-view budget, unpublished registered work was absent from the boundary tip (the boundary tip is still bookmarked), the boundary change was rewritten afterwards, snapshotting a free workspace hid the boundary commit, or the boundary commit is still a reassigned workspace's working-copy commit. Depending on the trigger the item names both tips, one, or none. Work rejected as unsafe is retained only under inspection-only `preserved-archive/<exec>/unsafe/<change>/<commit>` references, which are never restored automatically. A later restage of the old tip does not recover work the item names.";

    /// Filed when a recorded preserved tip cannot be restaged into a new lease.
    /// Dispatch resolves it on a later successful restage of the selected tip.
    /// Starting fresh is not evidence the work was recovered. Archived unselected
    /// variants use [`PRESERVED_WORK_ARCHIVED_ATTENTION_KIND`]. Teardown inspect
    /// verdicts use [`PRESERVED_WORK_NEEDS_INSPECTION_ATTENTION_KIND`].
    PRESERVED_WORK_NOT_RESTAGED_ATTENTION_KIND = "preserved_work_not_restaged",
        ClearedBy::ProducerReconciles,
        "Dispatch files this when a recorded preserved tip cannot be restaged. A later successful restage of the selected tip resolves it; starting fresh is not evidence the work was recovered. Cleanup also resolves it after a restaging successor publishes a changed PR head; an open item prevents age-based tip cleanup. Unpublished unselected variants use preserved_work_archived.";

    /// `work_attention_items.kind` for a probe the engine accepted and then never
    /// delivered.
    ///
    /// Filed against the *execution* the probe targeted, so the abandonment is
    /// visible in that run's own history rather than only through a
    /// `bossctl probe-status <probe-id>` query the issuer has no reason to make.
    /// That asymmetry was the defect: the engine recorded the terminal state
    /// correctly and told nobody, so a coordinator whose instruction was dropped
    /// carried on as if it had landed.
    ///
    /// Registered in `attention_lifecycle::ATTENTION_LIFECYCLES` as
    /// `attention_lifecycle::ClearedBy::HumanDecision` — see there for
    /// why no automatic evidence lowers it.
    ///
    /// **Deliberately one row per abandoned probe, not deduped onto a single
    /// open row per `(execution, kind)`** the way `work/attention_filing.rs`'s
    /// module doc otherwise documents as the filing contract (see
    /// `reraise_open_execution_attention`). Each lost probe is a distinct
    /// instruction a coordinator issued and must individually decide what to do
    /// about — a run that lost three different probes needs three answers, and
    /// collapsing them onto one row would silently drop the second and third
    /// probe ids from view the moment the first row existed. If this ever proves
    /// noisy in practice (the same run repeatedly losing probes), the dedup
    /// should key on the *probe*, not the execution: fold a probe's own retries
    /// onto its own row, never a sibling probe's.
    PROBE_UNDELIVERED_ATTENTION_KIND = "probe_undelivered",
        ClearedBy::HumanDecision,
        "Records that a specific instruction never reached the worker. The run it targeted is over \
         by the time this is filed, so a later run of the same item cannot deliver that probe — it \
         is a different worker with a different prompt. Whether the instruction still needs to be \
         given, and through which channel, is the issuer's call.";

    /// Filed when a re-adopted worker's file progress ingress cannot be put back.
    ///
    /// The worker is live but unobservable: it holds a pane, a pool slot and a
    /// cube workspace lease, and nothing it does will produce a turn boundary. No
    /// sweep resolves that, because every sweep that could reads liveness — and
    /// the worker *is* alive. Only a human can.
    PROGRESS_INGRESS_UNRECOVERABLE_ATTENTION_KIND = "progress_ingress_unrecoverable",
        ClearedBy::WorkResumed,
        "Asserts progress for a specific run could not be ingested. A later run supersedes that \
         run entirely, and brings its own ingress.";

    PROGRESSION_SCRATCH_FAILED_ATTENTION_KIND = "progression_scratch_failed",
        ClearedBy::WorkResumed,
        "Creating the progression execution scratch directory failed. A later run starting for the item proves scratch preparation no longer blocks it.";

    /// A corrected implementation plan could not be applied to the tasks: it
    /// failed review after its PR merged, or no longer matches the applied plan.
    PROJECT_PLAN_CORRECTION_BLOCKED = "project_plan_correction_blocked",
        ClearedBy::ProducerReconciles,
        "Asserts a plan correction is waiting on the owner. The correction path resolves it once the plan is applied.";

    /// `work_attention_items.kind` for a filed proposal-channel-error
    /// attention. Mirrors `deferred_scope::DEFERRED_SCOPE_ATTENTION_KIND`'s
    /// pattern of one constant per marker-class attention kind.
    PROPOSAL_CHANNEL_ERROR_ATTENTION_KIND = "proposal_channel_error",
        ClearedBy::HumanDecision,
        "Records a worker proposal the engine could not accept — the proposal's content is lost and \
         needs a human to re-file it. A later run does not recover it.";

    /// Attention-group kind for an unanswered question.
    QUESTION_ATTENTION_KIND = "question",
        ClearedBy::HumanDecision,
        "A question posed to the operator, not a failure signal at all. It is lowered by being answered \
         — a later run does not supply the answer it is waiting for.";

    /// Retired: an answered question could not start its queued resume. No
    /// producer remains, but databases written by earlier builds may still hold
    /// open rows of this kind, so its lifecycle stays registered to clear them.
    LEGACY_QUESTION_RESUME_DISPATCH_FAILED_ATTENTION_KIND = "question_resume_dispatch_failed",
        ClearedBy::WorkResumed,
        "Retired kind (no producer): rows persisted by earlier builds clear once that same resume starts.";

    QUEUE_CI_CONTRACT_ERROR_ATTENTION_KIND = "queue_ci_contract_error",
        ClearedBy::HumanDecision,
        "Contract capture failed; an operator must inspect configuration or provider access and re-check the dequeued PR.";

    /// Attention-item kind filed when the engine could not pull a completed
    /// remote worker's structured-output artifact off its host (positive proof
    /// per `host_adapter::CollectOutcome::Failed` — an invalid
    /// descriptor, or an artifact whose copy into place failed). Distinct from
    /// [`DRIVER_TERMINAL_ERROR_ATTENTION_KIND`]: the worker's own driver
    /// reported nothing wrong here — the remote host has the result, the engine
    /// simply could not retrieve it — so this tells the true story instead of
    /// implying a provider-side failure that never happened.
    REMOTE_COLLECTION_FAILED_ATTENTION_KIND = "remote_collection_failed",
        ClearedBy::HumanDecision,
        "Remote completion artifacts could not be collected. A later run cannot prove those earlier artifacts were recovered.";

    /// `work_attention_items.kind` for a remote worker the reconciler found
    /// dead. Declared in `attention_lifecycle::ATTENTION_LIFECYCLES`.
    REMOTE_WORKER_DIED_ATTENTION_KIND = "remote_worker_died",
        ClearedBy::WorkResumed,
        "Records that the item's worker died on a remote host and was reaped, and carries the worker's last \
         output so the cause is readable after the workspace goes back to cube. A later run start is the \
         redispatch that reap made room for; if the underlying host problem persists the next death files a \
         fresh item, so nothing is lost by clearing this one.";

    REPO_COLD_POOL_ATTENTION_KIND = "repo_cold_pool",
        ClearedBy::HumanDecision,
        "An advisory that the repository used its initial worker pool. The operator decides whether to customize the pool; dispatch alone does not make that decision.";

    /// `work_attention_items.kind` for the sticky item raised when a work item
    /// has no repo resolution. Shared by storage, its producer and the lifecycle
    /// registry. `record_repo_unresolved_attention` binds *this* constant rather than
    /// re-spelling the string, so there is exactly one definition of the value
    /// the reconciler matches on.
    REPO_UNRESOLVED_ATTENTION_KIND = "repo_unresolved",
        ClearedBy::WorkResumed,
        "Asserts the item has no repo resolution. `ensure_dispatch_repo_resolvable` is a hard gate \
         on every dispatch path, so an execution that reached a run start necessarily resolved a \
         repo — the condition cannot still hold.";

    REQUESTED_HOST_DISPATCH_FAILED_ATTENTION_KIND = "requested_host_dispatch_failed",
        ClearedBy::HumanDecision,
        "Dispatch on the explicitly requested host failed and the execution was cancelled. A human must inspect the failure and decide how to retry without silently changing the host constraint.";

    /// Work-item-scoped: the review-brief assembler could not fetch or resolve
    /// the project's design doc. Filed and cleared by `runner::review_brief` on
    /// the review-cycle chain root, so a later successful fetch for any revision
    /// or the post-merge root review resolves it.
    REVIEW_DESIGN_DOC_UNRESOLVED_ATTENTION_KIND = "review_design_doc_unresolved",
        ClearedBy::ProducerReconciles,
        "Filed when assembling a review-brief packet cannot fetch or resolve the project's design \
         doc. Filed and cleared on the review-cycle chain root, not the reviewed revision, so an \
         attention filed while reviewing revision N is cleared by a later successful fetch for \
         revision N+1 or the post-merge review of the root, instead of staying open under N's own id \
         forever. The assembler resolves it on the next successful fetch for that root; a later \
         unrelated run start does not mean GitHub auth, the pointer, or the missing file recovered.";

    /// Filed when pre-start PR head freshness checks for a review execution
    /// exhaust retries (e.g., GitHub read failures, unknown PR heads, or
    /// repeated concurrent observation races).
    REVIEW_HEAD_CHECK_FAILED_ATTENTION_KIND = "review_head_check_failed",
        ClearedBy::WorkResumed,
        "Pre-start PR head freshness check failed before a review worker could start. A later run \
         starting for the item proves live PR head resolution no longer blocks launch.";

    /// Filed when a review-remediation execution reaches a terminal write without
    /// a complete structured outcome set. Distinct from a storage failure so
    /// Stop/finalize can record the incomplete remediation instead of retrying.
    REVIEW_OUTCOMES_NOT_SUBMITTED_ATTENTION_KIND = "review_outcomes_not_submitted",
        ClearedBy::HumanDecision,
        "Records that a review-remediation run ended without structured outcomes for its assigned \
         findings. A later run does not answer those findings; a human judges the incomplete set.";

    /// Attention-item kind filed when a reviewer worker exhausts its re-prompts
    /// without ever producing a readable `ReviewResult` (neither the
    /// structured-output artifact nor the transcript fallback validated). The
    /// producing task is advanced to `in_review` without a revision, so this item
    /// is the human-visible record that the PR proceeded *unreviewed* — replacing
    /// the old silent drop.
    REVIEW_RESULT_GIVEUP_ATTENTION_KIND = "review_result_missing",
        ClearedBy::HumanDecision,
        "Records that a PR advanced to Review with NO automated review — a fact a later pass does \
         not undo, same reasoning as `revision_no_changes_needed`. It cannot be \
         `ExecutionKindCompleted(PrReview)`: `finalize_pr_review_pass` files this item and then \
         falls straight through to `record_worker_pr_completion`, which stamps that very \
         `pr_review` execution `completed` in the same (or next) second — so the offending \
         execution would supply its own clearing evidence and the signal would self-resolve on the \
         first sweep, every time.";

    /// `work_attention_items.kind` for the item recording an engine
    /// auto-archival of a moot revision. Bound by
    /// `record_revision_archived_attention`.
    REVISION_ARCHIVED_ATTENTION_KIND = "revision_archived",
        ClearedBy::HumanDecision,
        "Records that the engine auto-archived a revision as moot — the point is that the operator \
         sees a state change they did not make. Auto-resolving it restores the silent-change \
         behaviour it was added to remove.";

    REVISION_CHAIN_RECOVERY_BLOCKED_ATTENTION_KIND = "revision_chain_recovery_blocked",
        ClearedBy::WorkResumed,
        "Legacy recovery blockers are rearmed by the fresh-start migration; a successful start clears the obsolete failure.";

    /// Attention-item kind filed when a `revision_implementation` worker ends
    /// on a `boss propose done --outcome no-changes-needed` declaration: it
    /// pushed nothing, and declared explicitly that the review finding it was
    /// dispatched for needs no code change.
    ///
    /// Distinct kind, and always filed, because that terminal closes a
    /// revision without the finding ever being addressed. Unlike a primary
    /// implementation's no-op — where "the work was already on `main`" is
    /// self-evidently complete — a revision exists because a reviewer pass
    /// asked for something, so a worker declining it is a judgement a human
    /// should see rather than a silent close.
    REVISION_NO_OP_ATTENTION_KIND = "revision_no_changes_needed",
        ClearedBy::HumanDecision,
        "Records that a worker declined a reviewer's finding. Whether that judgement stands is the \
         human's call; later runs do not answer it.";

    /// `kind` of the attention item filed once per execution when a live run
    /// passes the token or round budget (signal only, never a stop).
    RUN_BUDGET_OVERRUN_ATTENTION_KIND = "run_budget_overrun",
        ClearedBy::HumanDecision,
        "A cost record. The token or round budget overrun happened; a later cheap run does not un-spend it.";

    /// Attention-item kind filed when a `run_done` declaration's synchronous
    /// finalize (see `completion::run_done_declaration`) could not fully trust
    /// the claim: `delivered` with no PR the engine could resolve, or a
    /// post-hoc audit finding the bound PR's head did not move. The execution
    /// still terminalizes either way — a worker's declaration is the completion
    /// signal, never a gate the engine gets to block on — this only flags the
    /// mismatch for a human, exactly as the design's "post-hoc audit" intends.
    RUN_DONE_AUDIT_FLAGGED_ATTENTION_KIND = "run_done_audit_flagged",
        ClearedBy::HumanDecision,
        "Records a completion claim contradicted by the delivery audit; a later successful run does not undo that claim.";

    /// Attention-item kind filed when a `run_done --outcome blocked` declaration
    /// terminalizes its execution. Distinct from [`WORKER_BLOCKED_ATTENTION_KIND`],
    /// which the companion (still-live-run) `blocked` proposal files with the
    /// blocker's own reason — this one marks that the *run itself* has ended,
    /// not merely that it hit a blocker while continuing.
    RUN_DONE_BLOCKED_ATTENTION_KIND = "run_done_declared_blocked",
        ClearedBy::WorkResumed,
        "Asserts a run declared `run_done --outcome blocked`, asking a human to adjudicate. A later \
         run start for the same work item — a fresh execution minted by an explicit `bossctl work \
         start` — is the operator's un-park gesture; `work_item_is_deliberately_parked` \
         (`work/dispatch_admission.rs`) additionally scopes its own read of this kind to the \
         latest execution, so the gate itself doesn't wait on this sweep to stop refusing the \
         replacement.";

    /// A declared finalize has remained stuck despite retries.
    RUN_DONE_FINALIZE_STUCK_ATTENTION_KIND = "run_done_finalize_stuck",
        ClearedBy::HumanDecision,
        "Finalization stalled after an accepted declaration; a later run does not prove that the earlier execution released its slot and lease. Inspect that execution before resolving.";

    /// Attention kind filed when a run that holds no workspace lease ended by
    /// inferred death and processes carrying its run identity could not be
    /// stopped, or the cleanup that would stop them could not run.
    RUN_PROCESSES_SURVIVED_ATTENTION_KIND = "run_processes_survived_cleanup",
        ClearedBy::HumanDecision,
        "A run with no workspace lease was reaped as dead and processes carrying its run identity \
         survived SIGTERM and SIGKILL, or the cleanup could not run. No lease sweep revisits such a \
         run, so the item names the PIDs or the failure and a human stops what is left.";

    /// Attention-item kind filed when the run-done backstop parks a run that
    /// never declared itself finished.
    ///
    /// Distinct from [`NUDGE_BREAKER_ATTENTION_KIND`], which the park itself
    /// also files, because the two say different things to whoever reads the
    /// row: the breaker item says "we asked repeatedly and nothing changed",
    /// this one says "this run's outcome is unknown — the worker never told us
    /// it was finished, and the engine deliberately did not guess". That
    /// distinction is the whole point of the declaration, so it gets its own
    /// kind rather than being folded into a generic park.
    RUN_UNDECLARED_ATTENTION_KIND = "run_undeclared",
        ClearedBy::HumanDecision,
        "The run ended without declaring an outcome. A later run cannot establish what that earlier run delivered.";

    SCHEDULE_EXECUTION_ERROR_ATTENTION_KIND = "schedule_execution_error",
        ClearedBy::WorkResumed,
        "Scheduling failed after claiming an execution. A later run starting for the item proves dispatch no longer blocks it.";

    /// Filed against an execution whose spoke lease or spawn has gone unanswered
    /// past the bounded wait, or whose spawn settled as uncertain. The host may
    /// have granted the lease or started the worker, so the execution keeps its
    /// assignment, lease and persona and is neither failed nor re-dispatched. The
    /// dispatcher resolves it itself once the host's answer or an Adopt of the
    /// worker's session settles the question.
    SPOKE_ASSIGNMENT_IN_DOUBT_ATTENTION_KIND = "spoke_assignment_in_doubt",
        ClearedBy::ProducerReconciles,
        "Asserts a spoke lease or spawn could not be confirmed either way. Only the dispatcher sees the \
         host's eventual answer (a bound lease, a settled spawn, or an Adopt of the worker's session), so \
         it resolves the item itself; a run start for the item is not evidence, because the in-doubt \
         worker may be the run that started.";

    /// Engine-owned attention kind for a worker that is alive but has stopped
    /// making observable terminal progress.
    STALE_WORKER_ATTENTION_KIND = "stale_worker",
        ClearedBy::ProducerReconciles,
        "The stale-worker sweep rechecks tmux evidence every pass and resolves this attention when the \
         same worker resumes terminal activity or terminalizes.";

    /// `work_attention_items.kind` filed when `refuse_and_reap` reaps a
    /// version-skewed session. Registered in `attention_lifecycle` as
    /// `attention_lifecycle::ClearedBy::WorkResumed` — a later run
    /// starting on the same work item is direct evidence the item is moving
    /// again.
    TMUX_ADOPTION_SCHEMA_SKEW_ATTENTION_KIND = "tmux_adoption_schema_skew",
        ClearedBy::WorkResumed,
        "Records that boot-time adoption refused and reaped a version-skewed tmux session for \
         the item. A later run start is the redispatch that refusal deliberately made room for.";

    /// `work_attention_items.kind` filed when live sessions remain on the
    /// pre-move `tmux -L boss` server after the engine has switched to an
    /// explicit socket. Cleared when a later run starts on the same item.
    TMUX_LEGACY_LABEL_SERVER_ATTENTION_KIND = "tmux_legacy_label_server",
        ClearedBy::WorkResumed,
        "Records that a worker session is still on the pre-move tmux -L boss server. A later \
         run start means that session has finished and the next worker landed on the durable socket.";

    /// `work_attention_items.kind` for an entry that left the queue via
    /// cancellation rather than a merge or a test failure.
    TRUNK_QUEUE_ENTRY_CANCELLED_ATTENTION_KIND = "trunk_queue_entry_cancelled",
        ClearedBy::HumanDecision,
        "Records that a merge attempt was cancelled out of the queue — a decision to re-submit is \
         the operator's.";

    /// `work_attention_items.kind` for an entry Trunk evicted *before testing*,
    /// because it could not construct the merge at all. Distinct from a test
    /// failure, which never files an attention item because it has a fix
    /// revision to speak for it.
    TRUNK_QUEUE_MERGE_FAILURE_ATTENTION_KIND = "trunk_queue_merge_failure",
        ClearedBy::HumanDecision,
        "Records a failed merge. The PR is still unmerged until someone acts.";

    /// `work_attention_items.kind` for a queue that is not `RUNNING`.
    TRUNK_QUEUE_NOT_RUNNING_ATTENTION_KIND = "trunk_queue_not_running",
        ClearedBy::HumanDecision,
        "Queue-level infrastructure state; see `trunk_queue_unreachable`. A stopped merge queue is \
         restarted by an operator, not by anything this engine can watch happen.";

    /// `work_attention_items.kind` for an intent that has been sitting out of
    /// the queue in a terminal Trunk state, with nothing remediating it, for
    /// longer than `STALLED_RESUBMIT_ATTENTION_AFTER`.
    TRUNK_QUEUE_RESUBMIT_STALLED_ATTENTION_KIND = "trunk_queue_resubmit_stalled",
        ClearedBy::HumanDecision,
        "The PR is out of the merge queue with nothing left running that would put it back. \
         Re-submitting is a merge click, which is a human decision — and a later run of some \
         unrelated work item is not evidence that this PR re-entered the queue.";

    /// `work_attention_items.kind` for a queue Boss cannot reach.
    TRUNK_QUEUE_UNREACHABLE_ATTENTION_KIND = "trunk_queue_unreachable",
        ClearedBy::HumanDecision,
        "Queue-level infrastructure state. The poller does not currently resolve these, and a \
         work-item run start is not evidence about the queue — leaving them for the operator is \
         the honest answer until the poller grows a resolve path of its own.";

    /// `work_attention_items.kind` for a token Trunk rejected at poll time.
    TRUNK_TOKEN_REJECTED_ATTENTION_KIND = "trunk_token_rejected",
        ClearedBy::HumanDecision,
        "A rejected credential: nothing the engine can observe replaces a token, and a work item \
         starting a run says nothing about whether the Trunk token is valid again.";

    WORK_ITEM_UNRESOLVED_ATTENTION_KIND = "work_item_unresolved",
        ClearedBy::WorkResumed,
        "Dispatch could not resolve the execution work item. A later run starting for that item proves dispatch can proceed.";

    /// Default kind for an `attention` proposal that names none. Re-exported
    /// from the work database crate as `ATTENTION_PROPOSAL_DEFAULT_KIND`.
    ATTENTION_PROPOSAL_DEFAULT_KIND = "worker_attention",
        ClearedBy::HumanDecision,
        "A worker raised a free-form attention proposal without naming a kind; only a human can judge whether what it describes has been dealt with.";

    /// Engine-owned `work_attention_items.kind` for a filed `[blocked]` signal.
    WORKER_BLOCKED_ATTENTION_KIND = "worker_blocked",
        ClearedBy::ProducerReconciles,
        "Same coordinator-ack contract as `worker_escalation`: the marker pauses this run's auto-nudge \
         loop until the coordinator answers, so only the probe may lower it.";

    /// Kind string for the attention item raised when a spawn produced a
    /// pane but no driver. Stable — operator tooling pins it.
    DRIVER_START_ATTENTION_KIND = "worker_driver_never_started",
        ClearedBy::WorkResumed,
        "Asserts the worker's driver never started. A later run start is the direct contradiction.";

    /// Engine-owned `work_attention_items.kind` for a filed effort-escalation signal
    /// (used when a run cannot take a new effort level).
    WORKER_ESCALATION_ATTENTION_KIND = "worker_escalation",
        ClearedBy::ProducerReconciles,
        "The coordinator's probe IS the documented ack gesture; \
         `resolve_worker_signal_attentions_for_execution` fires there. An automatic clear would \
         un-pause the suppressed auto-nudge without the coordinator having answered.";

    /// Kind string for the attention item raised when the liveness veto's
    /// answer has stayed `transcript_liveness::TranscriptLiveness::Undeterminable`
    /// for `UNDETERMINABLE_LIVENESS_ATTENTION_THRESHOLD` consecutive passes.
    /// Stable — operator tooling pins it.
    LIVENESS_UNDETERMINABLE_ATTENTION_KIND = "worker_liveness_undeterminable",
        ClearedBy::ProducerReconciles,
        "The spawn-ack sweep files this when liveness stays undeterminable across consecutive passes. \
         A later Present probe, a driver-originated signal, or the execution leaving the candidate set \
         (terminal status or a committed reap) is the producer observing that liveness is no longer \
         unknown; the generic reconciler's run-start evidence would leave the warning up for the rest \
         of a recovered run.";

    /// Attention-item `kind` raised when the engine stops auto-resuming a
    /// worker because the transient-error retry cap was reached.
    ATTENTION_KIND_RECOVERY_EXHAUSTED = "worker_recovery_exhausted",
        ClearedBy::HumanDecision,
        "Same dispatch-gate contract as `worker_recovery_permanent_error`: `list_orphan_active_candidates` \
         excludes items with it open, so resolving it is the operator re-enabling redispatch.";

    /// Attention-item `kind` raised when the engine stops auto-resuming a
    /// worker because its Claude API error is non-retryable (permanent or
    /// unrecognised). See `transient_recovery`.
    ATTENTION_KIND_RECOVERY_PERMANENT = "worker_recovery_permanent_error",
        ClearedBy::HumanDecision,
        "This is a dispatch gate, not a report: `list_orphan_active_candidates` excludes items with \
         it open, and its own body tells the operator that resolving it re-enables redispatch. It \
         must stay open until the human says the underlying API problem is fixed.";

    /// Confirms that a release attempt passed the pane gate and was kept by occupancy.
    LEASE_OCCUPANCY_KEPT_ATTENTION_KIND = "workspace_lease_occupancy_kept",
        ClearedBy::ProducerReconciles,
        "A release passed the pane gate but occupancy kept the lease. The release path clears this evidence when the lease returns.";

    /// Host or cube-registry faults while recovering a finished run's lease.
    /// Separate from [`LEASE_UNRELEASED_ATTENTION_KIND`] so a transient error
    /// cannot rewrite occupancy-keep evidence titles of that kind.
    LEASE_RECOVERY_UNAVAILABLE_ATTENTION_KIND = "workspace_lease_recovery_unavailable",
        ClearedBy::ProducerReconciles,
        "The owning host or cube workspace registry could not be reached while recovering a finished \
         run's lease. Filed separately from occupancy-keep evidence so a transient fault cannot erase \
         retry authorization. The release path resolves it when the lease returns.";

    /// Attention kind filed when every gate passed but cube's own release call
    /// failed. Together with [`LEASE_OCCUPANCY_KEPT_ATTENTION_KIND`] it is durable
    /// evidence that the run had settled, which is what lets the leftover-lease
    /// sweep retry a row that recorded no pid.
    LEASE_RELEASE_FAILED_ATTENTION_KIND = "workspace_lease_release_failed",
        ClearedBy::ProducerReconciles,
        "Cube's release call failed after every gate passed. The leftover-lease sweep retries it and \
         the release path resolves the item once the lease is returned.";

    /// Attention kind filed when a lease is kept because a gate failed.
    LEASE_UNRELEASED_ATTENTION_KIND = "workspace_lease_unreleased",
        ClearedBy::ProducerReconciles,
        "A finished run's lease is held (worker death is unconfirmed, process cleanup failed or left \
         occupants, or a remote worker could not be confirmed gone). \
         The release path resolves it when the lease returns; a run starting elsewhere proves nothing \
         about this lease.";

    /// Cube refused to position a workspace because the repository state needs
    /// repair (closed or merged PR, missing head, missing branch). This one string
    /// is the `tasks.blocked_reason`, the attention kind and the dispatch-wait
    /// reason for the hold; the automatic recheck or an explicit launch lowers it.
    WORKSPACE_POSITIONING_REFUSED = "workspace_positioning_refused",
        ClearedBy::ProducerReconciles,
        "The positioning-refusal recheck sweep probes the live PR state each pass and clears the hold with its attention once cube would accept it; an explicit launch also clears both.";

    /// Filed when a workspace-content or provisioning failure (such as leftover
    /// `.kiro/agents` config rejected by the driver's integrity check) blocks
    /// worker spawn on a leased workspace and the engine retries the execution
    /// on a different workspace while excluding the defective one.
    WORKSPACE_STATE_DEFECT_ATTENTION_KIND = "workspace_state_defect",
        ClearedBy::HumanDecision,
        "Records a workspace-content or provisioning defect on a specific cube workspace so the \
         defect remains visible for operator or cube cleanup even after the work item proceeds on a \
         different workspace.";

    /// Attention kind filed when a lease is released although processes owned by
    /// no live run were still running in the workspace after the bounded wait.
    UNOWNED_OCCUPANTS_RELEASED_ATTENTION_KIND = "workspace_unowned_occupants_released",
        ClearedBy::HumanDecision,
        "The lease was returned although processes owned by no live run were still in the workspace after \
         the bounded wait. The item names the PIDs; a human decides whether they are stale.";
}

/// Legacy kept-lease title used as durable retry evidence.
pub const LEASE_PROCESS_CLEANUP_TITLE: &str = "Workspace recovery needs process cleanup";

/// Legacy kept-lease title used as durable retry evidence.
pub const LEASE_RELEASE_UNCONFIRMED_TITLE: &str = "Workspace recovery could not release its lease";

/// Legacy kept-lease title used as durable retry evidence.
pub const LEASE_REMOTE_PROCESS_CLEANUP_TITLE: &str = "Remote workspace recovery needs process cleanup";

/// Legacy kept-lease title used as durable retry evidence.
pub const LEASE_PRESERVATION_FAILED_TITLE: &str = "Workspace recovery could not preserve unpublished work";

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn declared_kinds_are_alphabetically_sorted() {
        if let Some(pair) = ALL_ATTENTION_KINDS.windows(2).find(|pair| pair[0] >= pair[1]) {
            panic!(
                "attention kind {:?} is declared after {:?}; declarations must be alphabetical by kind string, insert it in sorted position",
                pair[1], pair[0],
            );
        }
    }

    fn duplicates<'a>(kinds: impl IntoIterator<Item = &'a str>) -> Vec<&'a str> {
        let mut seen = BTreeSet::new();
        kinds.into_iter().filter(|kind| !seen.insert(*kind)).collect()
    }

    #[test]
    fn declared_kinds_are_unique() {
        assert_eq!(
            duplicates(ALL_ATTENTION_KINDS.iter().copied()),
            Vec::<&str>::new(),
            "two constants declare the same attention kind string",
        );
    }

    #[test]
    fn every_attention_kind_constant_in_the_crate_is_registered() {
        let mut unique = std::collections::HashSet::new();
        for kind in ALL_ATTENTION_KINDS {
            assert!(unique.insert(*kind), "attention kind {kind} is declared more than once");
            assert!(
                super::super::attention_lifecycle::lifecycle_for(kind).is_some(),
                "attention kind {kind} has no lifecycle"
            );
        }
    }
}
