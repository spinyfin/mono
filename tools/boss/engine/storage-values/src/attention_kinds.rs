//! Stable attention-kind names shared by storage and engine services.
//! Clearing policy lives in [`super::attention_lifecycle`]; filing stays with producers.
//! References to producer functions and policy types below refer to engine core.
//!
//! Every attention kind is declared exactly once, as a row of
//! `declare_attention_kinds!` below. The macro emits both the
//! `pub const ..._ATTENTION_KIND` items and [`ALL_ATTENTION_KINDS`], so the
//! list of kinds is never maintained by hand. A test in this module requires
//! [`ALL_ATTENTION_KINDS`] and `attention_lifecycle::ATTENTION_LIFECYCLES` to
//! name the same set of kinds with no duplicates: declaring a kind without
//! registering its lifecycle, or registering a lifecycle for an undeclared
//! kind, fails that test. Constants that are not attention kinds (display
//! titles, for example) are declared outside the macro.

macro_rules! declare_attention_kinds {
    ($($(#[$meta:meta])* $name:ident = $value:literal;)*) => {
        $($(#[$meta])* pub const $name: &str = $value;)*

        /// Every attention kind this crate declares, generated from the same
        /// `declare_attention_kinds!` rows as the constants above so the two
        /// cannot drift. `attention_lifecycle::ATTENTION_LIFECYCLES` must
        /// register exactly this set (pinned by a test in this module).
        pub const ALL_ATTENTION_KINDS: &[&str] = &[$($name),*];
    };
}

// Keep declarations alphabetically sorted by kind string; insert new kinds in position.
declare_attention_kinds! {
    /// `work_attention_items.kind` filed once a candidate's auto-create attempts
    /// have failed `ESCALATE_AFTER_CONSECUTIVE_FAILURES` times in a row.
    ATTENTION_KIND_ABANDONED_BRANCH_NO_PR = "abandoned_branch_no_pr";

    /// Work-item-scoped: the abandoned-branch sweep found a PR but could not
    /// read its base branch after repeated attempts. Distinct from
    /// [`ATTENTION_KIND_ABANDONED_BRANCH_NO_PR`] so a lookup failure does not
    /// overwrite a more accurate "PR exists but wrong base" diagnosis.
    ATTENTION_KIND_ABANDONED_BRANCH_PR_BASE_UNREADABLE = "abandoned_branch_pr_base_unreadable";

    ABANDONED_EXECUTION_BOOKMARK_ATTENTION_KIND = "abandoned_execution_bookmark";

    /// Attention-item kind filed when this sweep completes an execution. Its
    /// presence means the answer-agent turn boundary never reached the engine for
    /// that run — the slot was reclaimed, but the ingress that lost the signal is
    /// still broken and wants a human.
    ANSWER_AGENT_STRANDED_ATTENTION_KIND = "answer_agent_completion_signal_lost";

    /// Work-item-scoped attention kind, filed against the question comment
    /// (a `work_comments` id, not the execution), for an answer agent waiting
    /// beyond `ANSWER_AGENT_READY_AGE_ALARM_THRESHOLD`. Filed against the
    /// comment rather than the execution because the execution the item is
    /// about is the one whose *next run start* must clear it, and
    /// `work_resumed_evidence()` excludes execution-scoped rows from that
    /// clearing path — see `work::WorkDb::list_attention_items_for_work_item`
    /// for the matching read-side comment-id fallback.
    ANSWER_AGENT_READY_AGE_ATTENTION_KIND = "answer_agent_ready_age";

    /// Kind string for the single loud attention item raised when the breaker
    /// trips. Stable — external tooling and the app's attention pane pin it.
    SPAWN_CAPABILITY_ATTENTION_KIND = "app_spawn_capability_unhealthy";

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
    CHAIN_SERIALIZED_STALL_ATTENTION_KIND = "chain_serialized_stall";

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
    CHURN_GUARD_PARKED_ATTENTION_KIND = "churn_guard_parked";

    /// Filed when a Merge click's rebase-then-merge sequence fails after the card
    /// has already left its CI block, so no card detail can carry the failure.
    /// Lowered when a later merge request is accepted (see
    /// `attention_lifecycle::ATTENTION_LIFECYCLES`).
    CI_MERGE_REBASE_FAILED_ATTENTION_KIND = "ci_merge_rebase_failed";

    /// Attention kind used when CI remediation exhausts its attempt budget.
    CI_REMEDIATION_EXHAUSTED_ATTENTION_KIND = "ci_remediation_exhausted";

    /// `work_attention_items.kind` for a filed unobserved-command attention.
    /// Mirrors `deferred_scope::DEFERRED_SCOPE_ATTENTION_KIND`'s pattern
    /// of one constant per marker-class attention kind.
    UNOBSERVED_COMMAND_ATTENTION_KIND = "codex_unobserved_command";

    /// `work_attention_items.kind` for the one-time "audit trail overflowed"
    /// attention — distinct from [`UNOBSERVED_COMMAND_ATTENTION_KIND`] because it
    /// reports a different fact (Boss stopped being able to name every abandoned
    /// command for this execution) rather than one more abandoned command.
    UNOBSERVED_COMMAND_OVERFLOW_ATTENTION_KIND = "codex_unobserved_command_overflow";

    /// A no-op completion contradicted by a PR still owned by the work item.
    COMPLETION_WITH_BOUND_PR_ATTENTION_KIND = "completion_with_bound_pr";

    /// Attention kind filed when a lockfile-only conflict could not be
    /// regenerated mechanically. Lowered by the work layer whenever the
    /// `merge_conflict` blocked signal is cleared or the attempt is retried.
    LOCKFILE_REGENERATION_FAILED_ATTENTION_KIND = "conflict_lockfile_regeneration_failed";

    /// Conflict remediation stopped without a live fix vehicle.
    CONFLICT_REMEDIATION_STOPPED_ATTENTION_KIND = "conflict_remediation_stopped";

    /// Engine-owned `work_attention_items.kind` for a filed `[deferred-scope]` signal.
    DEFERRED_SCOPE_ATTENTION_KIND = "deferred_scope";

    /// `work_attention_items.kind` filed when a `direct`-mechanism merge is
    /// rejected by a push restriction / rule violation rather than an ordinary
    /// merge failure. Named so it can be distinguished from other attention
    /// kinds in the notifications UI.
    DIRECT_MERGE_PUSH_RESTRICTION_ATTENTION_KIND = "direct_merge_push_restriction";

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
    DISPATCH_STAGE_STALLED_ATTENTION_KIND = "dispatch_stage_stalled";

    /// `work_attention_items.kind` filed when a work item is waiting and the
    /// engine cannot name why: a pending execution with no hold, gate or order
    /// behind it, a `ready` row scheduler passes neither claim nor hold, or a card
    /// queued on the board with no execution and nothing that withheld one. Every
    /// wait is supposed to map to a reason in `dispatch_wait`, so this is an
    /// invariant break in the engine's state model, not a queue state. The
    /// scheduler heartbeat files it once the wait has stayed unexplained past its
    /// grace period, and resolves it as soon as the item is running, gone, or
    /// waiting for a reason it can name.
    DISPATCH_WAIT_UNCLASSIFIED_ATTENTION_KIND = "dispatch_wait_unclassified";

    /// Filed against an execution whose driver allocation was refused at dispatch:
    /// no eligible driver holds a share of the traffic split (or the split is
    /// unreadable). The execution is failed and the item bounced to Backlog.
    /// See `attention_lifecycle::ATTENTION_LIFECYCLES` for its clearing rule:
    /// `ClearedBy::WorkResumed`, since a later run starting for the item proves it
    /// found a driver.
    DRIVER_ALLOCATION_REFUSED_ATTENTION_KIND = "driver_allocation_refused";

    /// A driver's host login is unavailable. Named explicitly because the
    /// producer lives in the work database crate (which re-exports this
    /// constant) rather than next to the other kinds' producers.
    DRIVER_CREDENTIAL_ATTENTION_KIND = "driver_credentials_unavailable";

    /// Attention-item kind filed when a worker's driver reports its own terminal
    /// turn boundary as an unrecoverable error (e.g. Codex's rollout
    /// `task_complete.error`, or a stdout `turn.failed` / fatal `error`
    /// envelope). Distinct kind so the coordinator/UI can tell "the provider
    /// itself failed the run" apart from the nudge-breaker and give-up cases
    /// above, which both imply the worker ran to some kind of conclusion.
    DRIVER_TERMINAL_ERROR_ATTENTION_KIND = "driver_terminal_error";

    /// Engine-owned `work_attention_items.kind` for a prominent coordinator/app notice
    /// when an auto-applied effort escalation honours `requested_level = max`
    /// (human-reserved for planning). Distinct from [`WORKER_ESCALATION_ATTENTION_KIND`]
    /// so it surfaces prominently without pausing auto-nudge or holding a worker slot.
    EFFORT_ESCALATION_MAX_NOTICE_ATTENTION_KIND = "effort_escalation_max_notice";

    /// Product-scoped engine-health notice: coordinator recovery hit repeated
    /// restart failures. Filed as at most one operational alert per active product
    /// and resolved automatically when the coordinator later observes a healthy
    /// pass.
    ENGINE_HEALTH_COORDINATOR_RESTART_ATTENTION_KIND = "engine_health_coordinator_restart";

    /// Product-scoped engine-health notice: the coordinator keeps dying and being
    /// recreated in a tight loop. Filed as at most one operational alert per active
    /// product and resolved automatically when the coordinator stays healthy.
    ENGINE_HEALTH_COORDINATOR_RESTART_CHURN_ATTENTION_KIND = "engine_health_coordinator_restart_churn";

    /// Product-scoped engine-health notice: local dispatch is blocked because tmux
    /// preflight failed. Filed as at most one operational alert per active product
    /// and resolved automatically when tmux preflight or a later health probe
    /// succeeds.
    ENGINE_HEALTH_TMUX_ATTENTION_KIND = "engine_health_tmux";

    /// `kind` of the attention item this sweep files on an overrun. One kind
    /// keeps the surface simple; the overrun specifics live in the title/body.
    ENVELOPE_OVERRUN_ATTENTION_KIND = "envelope_overrun";

    EXECUTION_BOOKMARK_CREATE_FAILED_ATTENTION_KIND = "execution_bookmark_create_failed";

    EXECUTION_BOOKMARK_RECOVERY_FAILED_ATTENTION_KIND = "execution_bookmark_recovery_failed";

    /// The engine retired a recovery record whose baseline was gone and whose
    /// heads nothing it recorded could vouch for, and started the item fresh.
    EXECUTION_BOOKMARK_RECOVERY_RETIRED_ATTENTION_KIND = "execution_bookmark_recovery_retired";

    /// Product-scoped external-tracker fetch failures, resolved by the
    /// reconcile loop on the next successful fetch. The reconcile loop
    /// (`external_tracker::reconcile::logic`) both raises and resolves against
    /// these constants — the kind string is defined once, here.
    EXTERNAL_TRACKER_AUTH_FAILED_ATTENTION_KIND = "external_tracker_auth_failed";

    /// Product-scoped: the tracker refused a write for permission reasons.
    EXTERNAL_TRACKER_PERMISSION_DENIED_ATTENTION_KIND = "external_tracker_permission_denied";

    /// Product-scoped: an upstream issue vanished from the tracker.
    EXTERNAL_TRACKER_REMOVED_UPSTREAM_ATTENTION_KIND = "external_tracker_removed_upstream";

    /// See [`EXTERNAL_TRACKER_AUTH_FAILED_ATTENTION_KIND`].
    EXTERNAL_TRACKER_TOKEN_REVOKED_ATTENTION_KIND = "external_tracker_token_revoked";

    /// See [`EXTERNAL_TRACKER_AUTH_FAILED_ATTENTION_KIND`].
    EXTERNAL_TRACKER_TRANSIENT_ERRORS_ATTENTION_KIND = "external_tracker_transient_errors";

    /// Attention-group kind for proposed followup work awaiting explicit batch acceptance.
    FOLLOWUP_ATTENTION_KIND = "followup";

    /// Completion refused a PR already bound to another work item.
    FOREIGN_PR_REFUSED_ATTENTION_KIND = "foreign_pr_binding_refused";

    HUNG_WORKER_ATTENTION_KIND = "hung_worker";

    /// Attention-item `kind` filed when the mass-retirement circuit breaker
    /// holds panes back. Distinct kind so the Notifications UI can surface
    /// "the pool is wedged and the engine is refusing to unwedge it" apart
    /// from the per-worker recovery escalations
    /// `transient_recovery` files, and so repeated passes dedupe
    /// against the already-open item instead of piling up one row a minute.
    HUSK_BREAKER_ATTENTION_KIND = "husk_retirement_breaker_tripped";

    /// Repeated legacy store cleanup failure; background retries continue.
    LEGACY_STORE_CLEANUP_FAILED_ATTENTION_KIND = "legacy_store_cleanup_failed";

    /// `work_attention_items.kind` filed when the tripwire halts a task
    /// pending explicit sign-off. Shared by the worker-driven `pr_review`
    /// path (`completion.rs`) and the escalation ladder's mechanical-rung
    /// result-gate (`conflict_ladder.rs`) so both surfaces file the
    /// identical attention kind.
    MERGED_PARENT_DELETION_SIGNOFF_ATTENTION_KIND = "merged_parent_deletion_signoff";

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
    MID_TURN_REAP_ATTENTION_KIND = "mid_turn_reap";

    /// Attention-item `kind` filed when the auto-nudge circuit breaker
    /// parks an execution. Distinct kind so the coordinator/UI can surface
    /// "worker parked: nudge loop bounded" separately from other attention
    /// flows, and so repeated Stops dedupe against an already-open item.
    NUDGE_BREAKER_ATTENTION_KIND = "nudge_breaker_tripped";

    /// `work_attention_items.kind` filed by the now-deleted app-reattach
    /// pane-death reconcile (`dead_pid_sweep::reconcile_orphans_on_reattach`,
    /// removed with the app-hosted pane path). Nothing files this kind any
    /// more — kept only so an already-persisted "App relaunch killed a worker
    /// pane" row from a pre-upgrade engine still has a lifecycle entry and can
    /// auto-clear via [`super::attention_lifecycle::ClearedBy::WorkResumed`] instead of staying open
    /// forever.
    LEGACY_PANE_DEATH_RECONCILE_ATTENTION_KIND = "pane_death_reconcile";

    /// Filed against a run when spawn or spawn confirmation failed (tmux creation
    /// failure, viewer rejection, prompt composition error, composer never ready,
    /// or no turn-start evidence). The pane may have come up and then been reaped.
    /// See `attention_lifecycle::ATTENTION_LIFECYCLES` for its clearing
    /// rule: `ClearedBy::WorkResumed`, since a later spawn completing for the item
    /// is direct evidence the pane-spawn problem is no longer blocking it.
    PANE_SPAWN_FAILED_ATTENTION_KIND = "pane_spawn_failed";

    POOL_CLAIM_TEARDOWN_ATTENTION_KIND = "pool_claim_teardown_pending";

    /// A PR the engine will not bind or count as landed because it targets a
    /// branch other than the repository default branch.
    PR_BASE_REFUSED = "pr_base_refused";

    /// `work_attention_items.kind` filed when a row's binding is still present
    /// and still wrong: GitHub retries for the repair sweep are exhausted, a
    /// foreign-PR holder was flagged, or a worker observed a merge of a PR that
    /// is not the bound one. The producer resolves it after confirming or
    /// replacing the binding; a non-empty `pr_url` is not enough, because that
    /// URL may be the suspect one.
    ATTENTION_KIND_PR_BINDING_REPAIR = "pr_binding_repair";

    /// `work_attention_items.kind` filed when the repair sweep clears a wrong
    /// binding and cannot adopt a replacement (no PR on the execution's branch,
    /// an open PR on a non-default base, or a PR already bound to another row).
    /// Distinct from [`ATTENTION_KIND_PR_BINDING_REPAIR`] so a still-wrong
    /// non-empty binding is not auto-cleared by the generic reconciler.
    ATTENTION_KIND_PR_BINDING_UNRESOLVED = "pr_binding_unresolved";

    /// A newly bound PR has already merged into a branch other than the
    /// repository default. It cannot be retargeted, so the execution fails
    /// visibly instead of parking for a retarget, and the work item stays
    /// unfinished. [`attention_lifecycle::ClearedBy::WorkItemPrBound`]: a later
    /// bind of a replacement PR is the evidence a human has taken over.
    PR_MERGED_UNSUPPORTED_BASE = "pr_merged_unsupported_base";

    /// `work_attention_items.kind` filed when a pre-merge batch cannot be
    /// admitted because the review pool's weighted reservation accounting is
    /// at capacity. The deferred-admission sweep resolves it when a batch is
    /// actually created (or an existing live batch/legacy reviewer covers the
    /// target).
    PR_REVIEW_ADMISSION_DEFERRED_ATTENTION_KIND = "pr_review_admission_deferred";

    /// `work_attention_items.kind` filed when a non-terminal review batch is
    /// reaped because its cycle root is gone or its members have been inert
    /// past `REVIEW_BATCH_STALE_SECS`.
    PR_REVIEW_BATCH_STALE_ATTENTION_KIND = "pr_review_batch_stale";

    /// Attention-item kind filed when a dead review is auto-refired — lets the
    /// kanban surface and `bossctl attentions` distinguish "review died, was
    /// auto-recovered" from a clean pass with no findings.
    PR_REVIEW_DIED_ATTENTION_KIND = "pr_review_died_without_findings";

    /// Filed when a later review round re-raises standing rejections without a
    /// labelled `New evidence:` line, the engine holds them back, and nothing
    /// else mints a revision. The row is the visible trace of that disagreement
    /// (held-back ids and stored evidence) so it cannot vanish silently.
    REVIEW_HELD_BACK_REJECTIONS_ATTENTION_KIND = "pr_review_held_back_rejections";

    /// `work_attention_items.kind` filed on a revision that is still held `active`
    /// for review after a review decision (a verdict, or a failed batch) settled
    /// on its PR, because its latest completed run recorded no contributed head
    /// and so no decision can match it. Released revisions resolve it.
    PR_REVIEW_HELD_REVISION_UNPLACEABLE_ATTENTION_KIND = "pr_review_held_revision_unplaceable";

    /// `work_attention_items.kind` filed when an accepted review report still
    /// owns a live execution. Report acceptance must immediately terminalize the
    /// leaf, so this is an invariant violation rather than a recoverable idle
    /// state.
    PR_REVIEW_REPORTED_MEMBER_LIVE_ATTENTION_KIND = "pr_review_reported_member_live";

    /// `work_attention_items.kind` filed when a staged `review_verdict` cannot
    /// apply because its batch is not (and could not be advanced to) `applying`.
    /// The producer (this applier) resolves it on a later pass that actually
    /// lands the verdict.
    REVIEW_VERDICT_BATCH_NOT_APPLYING_ATTENTION_KIND = "pr_review_verdict_batch_not_applying";

    /// Filed when restore restages the selected preserved tip and archives
    /// unpublished unselected variants under `preserved-archive/` names. A later
    /// restage of the selected tip does not lower this signal.
    PRESERVED_WORK_ARCHIVED_ATTENTION_KIND = "preserved_work_archived";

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
    PRESERVED_WORK_NEEDS_INSPECTION_ATTENTION_KIND = "preserved_work_needs_inspection";

    /// Filed when a recorded preserved tip cannot be restaged into a new lease.
    /// Dispatch resolves it on a later successful restage of the selected tip.
    /// Starting fresh is not evidence the work was recovered. Archived unselected
    /// variants use [`PRESERVED_WORK_ARCHIVED_ATTENTION_KIND`]. Teardown inspect
    /// verdicts use [`PRESERVED_WORK_NEEDS_INSPECTION_ATTENTION_KIND`].
    PRESERVED_WORK_NOT_RESTAGED_ATTENTION_KIND = "preserved_work_not_restaged";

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
    PROBE_UNDELIVERED_ATTENTION_KIND = "probe_undelivered";

    /// Filed when a re-adopted worker's file progress ingress cannot be put back.
    ///
    /// The worker is live but unobservable: it holds a pane, a pool slot and a
    /// cube workspace lease, and nothing it does will produce a turn boundary. No
    /// sweep resolves that, because every sweep that could reads liveness — and
    /// the worker *is* alive. Only a human can.
    PROGRESS_INGRESS_UNRECOVERABLE_ATTENTION_KIND = "progress_ingress_unrecoverable";

    /// `work_attention_items.kind` for a filed proposal-channel-error
    /// attention. Mirrors `deferred_scope::DEFERRED_SCOPE_ATTENTION_KIND`'s
    /// pattern of one constant per marker-class attention kind.
    PROPOSAL_CHANNEL_ERROR_ATTENTION_KIND = "proposal_channel_error";

    /// Attention-group kind for an unanswered question.
    QUESTION_ATTENTION_KIND = "question";

    /// Retired: an answered question could not start its queued resume. No
    /// producer remains, but databases written by earlier builds may still hold
    /// open rows of this kind, so its lifecycle stays registered to clear them.
    LEGACY_QUESTION_RESUME_DISPATCH_FAILED_ATTENTION_KIND = "question_resume_dispatch_failed";

    QUEUE_CI_CONTRACT_ERROR_ATTENTION_KIND = "queue_ci_contract_error";

    /// Attention-item kind filed when the engine could not pull a completed
    /// remote worker's structured-output artifact off its host (positive proof
    /// per `host_adapter::CollectOutcome::Failed` — an invalid
    /// descriptor, or an artifact whose copy into place failed). Distinct from
    /// [`DRIVER_TERMINAL_ERROR_ATTENTION_KIND`]: the worker's own driver
    /// reported nothing wrong here — the remote host has the result, the engine
    /// simply could not retrieve it — so this tells the true story instead of
    /// implying a provider-side failure that never happened.
    REMOTE_COLLECTION_FAILED_ATTENTION_KIND = "remote_collection_failed";

    /// `work_attention_items.kind` for a remote worker the reconciler found
    /// dead. Declared in `attention_lifecycle::ATTENTION_LIFECYCLES`.
    REMOTE_WORKER_DIED_ATTENTION_KIND = "remote_worker_died";

    /// `work_attention_items.kind` for the sticky item raised when a work item
    /// has no repo resolution. Shared by storage, its producer and the lifecycle
    /// registry. `record_repo_unresolved_attention` binds *this* constant rather than
    /// re-spelling the string, so there is exactly one definition of the value
    /// the reconciler matches on.
    REPO_UNRESOLVED_ATTENTION_KIND = "repo_unresolved";

    /// Work-item-scoped: the review-brief assembler could not fetch or resolve
    /// the project's design doc. Filed and cleared by `runner::review_brief` on
    /// the review-cycle chain root, so a later successful fetch for any revision
    /// or the post-merge root review resolves it.
    REVIEW_DESIGN_DOC_UNRESOLVED_ATTENTION_KIND = "review_design_doc_unresolved";

    /// Filed when a review-remediation execution reaches a terminal write without
    /// a complete structured outcome set. Distinct from a storage failure so
    /// Stop/finalize can record the incomplete remediation instead of retrying.
    REVIEW_OUTCOMES_NOT_SUBMITTED_ATTENTION_KIND = "review_outcomes_not_submitted";

    /// Attention-item kind filed when a reviewer worker exhausts its re-prompts
    /// without ever producing a readable `ReviewResult` (neither the
    /// structured-output artifact nor the transcript fallback validated). The
    /// producing task is advanced to `in_review` without a revision, so this item
    /// is the human-visible record that the PR proceeded *unreviewed* — replacing
    /// the old silent drop.
    REVIEW_RESULT_GIVEUP_ATTENTION_KIND = "review_result_missing";

    /// `work_attention_items.kind` for the item recording an engine
    /// auto-archival of a moot revision. Bound by
    /// `record_revision_archived_attention`.
    REVISION_ARCHIVED_ATTENTION_KIND = "revision_archived";

    REVISION_CHAIN_RECOVERY_BLOCKED_ATTENTION_KIND = "revision_chain_recovery_blocked";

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
    REVISION_NO_OP_ATTENTION_KIND = "revision_no_changes_needed";

    /// `kind` of the attention item filed once per execution when a live run
    /// passes the token or round budget (signal only, never a stop).
    RUN_BUDGET_OVERRUN_ATTENTION_KIND = "run_budget_overrun";

    /// Attention-item kind filed when a `run_done` declaration's synchronous
    /// finalize (see `completion::run_done_declaration`) could not fully trust
    /// the claim: `delivered` with no PR the engine could resolve, or a
    /// post-hoc audit finding the bound PR's head did not move. The execution
    /// still terminalizes either way — a worker's declaration is the completion
    /// signal, never a gate the engine gets to block on — this only flags the
    /// mismatch for a human, exactly as the design's "post-hoc audit" intends.
    RUN_DONE_AUDIT_FLAGGED_ATTENTION_KIND = "run_done_audit_flagged";

    /// Attention-item kind filed when a `run_done --outcome blocked` declaration
    /// terminalizes its execution. Distinct from [`WORKER_BLOCKED_ATTENTION_KIND`],
    /// which the companion (still-live-run) `blocked` proposal files with the
    /// blocker's own reason — this one marks that the *run itself* has ended,
    /// not merely that it hit a blocker while continuing.
    RUN_DONE_BLOCKED_ATTENTION_KIND = "run_done_declared_blocked";

    /// A declared finalize has remained stuck despite retries.
    RUN_DONE_FINALIZE_STUCK_ATTENTION_KIND = "run_done_finalize_stuck";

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
    RUN_UNDECLARED_ATTENTION_KIND = "run_undeclared";

    /// Filed against an execution whose spoke lease or spawn has gone unanswered
    /// past the bounded wait, or whose spawn settled as uncertain. The host may
    /// have granted the lease or started the worker, so the execution keeps its
    /// assignment, lease and persona and is neither failed nor re-dispatched. The
    /// dispatcher resolves it itself once the host's answer or an Adopt of the
    /// worker's session settles the question.
    SPOKE_ASSIGNMENT_IN_DOUBT_ATTENTION_KIND = "spoke_assignment_in_doubt";

    /// Engine-owned attention kind for a worker that is alive but has stopped
    /// making observable terminal progress.
    STALE_WORKER_ATTENTION_KIND = "stale_worker";

    /// `work_attention_items.kind` filed when `refuse_and_reap` reaps a
    /// version-skewed session. Registered in `attention_lifecycle` as
    /// `attention_lifecycle::ClearedBy::WorkResumed` — a later run
    /// starting on the same work item is direct evidence the item is moving
    /// again.
    TMUX_ADOPTION_SCHEMA_SKEW_ATTENTION_KIND = "tmux_adoption_schema_skew";

    /// `work_attention_items.kind` filed when live sessions remain on the
    /// pre-move `tmux -L boss` server after the engine has switched to an
    /// explicit socket. Cleared when a later run starts on the same item.
    TMUX_LEGACY_LABEL_SERVER_ATTENTION_KIND = "tmux_legacy_label_server";

    /// `work_attention_items.kind` for an entry that left the queue via
    /// cancellation rather than a merge or a test failure.
    TRUNK_QUEUE_ENTRY_CANCELLED_ATTENTION_KIND = "trunk_queue_entry_cancelled";

    /// `work_attention_items.kind` for an entry Trunk evicted *before testing*,
    /// because it could not construct the merge at all. Distinct from a test
    /// failure, which never files an attention item because it has a fix
    /// revision to speak for it.
    TRUNK_QUEUE_MERGE_FAILURE_ATTENTION_KIND = "trunk_queue_merge_failure";

    /// `work_attention_items.kind` for a queue that is not `RUNNING`.
    TRUNK_QUEUE_NOT_RUNNING_ATTENTION_KIND = "trunk_queue_not_running";

    /// `work_attention_items.kind` for an intent that has been sitting out of
    /// the queue in a terminal Trunk state, with nothing remediating it, for
    /// longer than `STALLED_RESUBMIT_ATTENTION_AFTER`.
    TRUNK_QUEUE_RESUBMIT_STALLED_ATTENTION_KIND = "trunk_queue_resubmit_stalled";

    /// `work_attention_items.kind` for a queue Boss cannot reach.
    TRUNK_QUEUE_UNREACHABLE_ATTENTION_KIND = "trunk_queue_unreachable";

    /// `work_attention_items.kind` for a token Trunk rejected at poll time.
    TRUNK_TOKEN_REJECTED_ATTENTION_KIND = "trunk_token_rejected";

    /// Default kind for an `attention` proposal that names none. Re-exported
    /// from the work database crate as `ATTENTION_PROPOSAL_DEFAULT_KIND`.
    ATTENTION_PROPOSAL_DEFAULT_KIND = "worker_attention";

    /// Engine-owned `work_attention_items.kind` for a filed `[blocked]` signal.
    WORKER_BLOCKED_ATTENTION_KIND = "worker_blocked";

    /// Kind string for the attention item raised when a spawn produced a
    /// pane but no driver. Stable — operator tooling pins it.
    DRIVER_START_ATTENTION_KIND = "worker_driver_never_started";

    /// Engine-owned `work_attention_items.kind` for a filed effort-escalation signal
    /// (used when `auto_apply_effort_escalation` is turned off).
    WORKER_ESCALATION_ATTENTION_KIND = "worker_escalation";

    /// Kind string for the attention item raised when the liveness veto's
    /// answer has stayed `transcript_liveness::TranscriptLiveness::Undeterminable`
    /// for `UNDETERMINABLE_LIVENESS_ATTENTION_THRESHOLD` consecutive passes.
    /// Stable — operator tooling pins it.
    LIVENESS_UNDETERMINABLE_ATTENTION_KIND = "worker_liveness_undeterminable";

    /// Attention-item `kind` raised when the engine stops auto-resuming a
    /// worker because the transient-error retry cap was reached.
    ATTENTION_KIND_RECOVERY_EXHAUSTED = "worker_recovery_exhausted";

    /// Attention-item `kind` raised when the engine stops auto-resuming a
    /// worker because its Claude API error is non-retryable (permanent or
    /// unrecognised). See `transient_recovery`.
    ATTENTION_KIND_RECOVERY_PERMANENT = "worker_recovery_permanent_error";

    /// Confirms that a release attempt passed the pane gate and was kept by occupancy.
    LEASE_OCCUPANCY_KEPT_ATTENTION_KIND = "workspace_lease_occupancy_kept";

    /// Host or cube-registry faults while recovering a finished run's lease.
    /// Separate from [`LEASE_UNRELEASED_ATTENTION_KIND`] so a transient error
    /// cannot rewrite occupancy-keep evidence titles of that kind.
    LEASE_RECOVERY_UNAVAILABLE_ATTENTION_KIND = "workspace_lease_recovery_unavailable";

    /// Attention kind filed when every gate passed but cube's own release call
    /// failed. Together with [`LEASE_OCCUPANCY_KEPT_ATTENTION_KIND`] it is durable
    /// evidence that the run had settled, which is what lets the leftover-lease
    /// sweep retry a row that recorded no pid.
    LEASE_RELEASE_FAILED_ATTENTION_KIND = "workspace_lease_release_failed";

    /// Attention kind filed when a lease is kept because a gate failed.
    LEASE_UNRELEASED_ATTENTION_KIND = "workspace_lease_unreleased";

    /// Cube refused to position a workspace because the repository state needs
    /// repair (closed or merged PR, missing head, missing branch). This one string
    /// is the `tasks.blocked_reason`, the attention kind and the dispatch-wait
    /// reason for the hold; the automatic recheck or an explicit launch lowers it.
    WORKSPACE_POSITIONING_REFUSED = "workspace_positioning_refused";

    /// Attention kind filed when a lease is released although processes owned by
    /// no live run were still running in the workspace after the bounded wait.
    UNOWNED_OCCUPANTS_RELEASED_ATTENTION_KIND = "workspace_unowned_occupants_released";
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
    use crate::attention_lifecycle::ATTENTION_LIFECYCLES;
    use std::collections::BTreeSet;

    #[test]
    fn declared_kinds_are_alphabetically_sorted() {
        let mut expected = ALL_ATTENTION_KINDS.to_vec();
        expected.sort_unstable();
        assert_eq!(
            ALL_ATTENTION_KINDS, expected,
            "Attention kind declarations must be alphabetical by kind string. \
             Insert new kinds in sorted position (do not append to the end).",
        );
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

    /// Every declared kind has a lifecycle, and every lifecycle names a
    /// declared kind. Neither side is listed by hand: the declared set is
    /// generated by `declare_attention_kinds!` and the registered set is the
    /// lifecycle table itself.
    #[test]
    fn declared_and_registered_attention_kinds_are_the_same_set() {
        let declared: BTreeSet<&str> = ALL_ATTENTION_KINDS.iter().copied().collect();
        let registered: BTreeSet<&str> = ATTENTION_LIFECYCLES.iter().map(|entry| entry.kind).collect();
        let unregistered: Vec<_> = declared.difference(&registered).collect();
        let undeclared: Vec<_> = registered.difference(&declared).collect();
        assert!(
            unregistered.is_empty() && undeclared.is_empty(),
            "attention kinds declared but missing from ATTENTION_LIFECYCLES: {unregistered:?}; \
             registered in ATTENTION_LIFECYCLES but not declared in declare_attention_kinds!: {undeclared:?}",
        );
    }
}
