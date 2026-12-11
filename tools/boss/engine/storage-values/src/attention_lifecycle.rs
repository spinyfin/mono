//! Declarative lifecycle for every operator-visible failure signal the
//! engine can raise: what raises it, and — the part that was missing —
//! what specifically lowers it again.
//!
//! ## Why this exists
//!
//! Attention items and the kanban card's dispatch-failure banner are both
//! *signals*: the engine raises them when something goes wrong so an
//! operator can see it. Raising was implemented once, centrally
//! (`crate::work::WorkDb::upsert_work_item_attention` and friends).
//! Resolution was not: each kind's producer was left to invent its own
//! clearing path, so whether a signal could ever come down depended
//! entirely on whether whoever added that kind happened to also write a
//! resolve call. A survey of the 40 kinds below found only six with any
//! automatic path at all — `churn_guard_parked`, `dispatch_stage_stalled`,
//! `chain_serialized_stall`, `abandoned_branch_no_pr`,
//! `pr_review_died_without_findings`, and the external-tracker fetch
//! family. Everything else could be raised but never lowered, which is how
//! a work item ends up in Merging with a bound PR, four completed revisions,
//! and seven still-`open` attentions describing failures that a later
//! successful pass had already superseded.
//!
//! The same defect shape hit `tasks.dispatch_failed_reason` /
//! `dispatch_failed_error` — the columns behind the card's red
//! "Failed to start — …" banner (`WorkDispatchFailureBanner` in the
//! macOS app). Those are stamped by
//! `crate::work::WorkDb::bounce_dispatch_failed_to_backlog` and were
//! cleared in exactly one place: `request_execution_in_tx_with_live_check`,
//! i.e. only when a *deliberate re-dispatch of that work item* went through
//! that specific function. Every other way an item can start moving again —
//! the reconciler minting an execution, a `pr_review` / `revision` /
//! `ci_remediation` execution dispatched by the review pipeline — left the
//! stamp in place forever.
//!
//! ## The rule
//!
//! A signal comes down when, and only when, there is positive evidence that
//! the condition it describes is over. Not on a timer, not on a lane change,
//! not on operator hand-dismissal. [`ClearedBy`] enumerates the six shapes
//! that evidence can take, and every kind below declares one — including
//! the kinds whose honest answer is "a human has to decide this", which are
//! marked [`ClearedBy::HumanDecision`] rather than left silently blank.
//!
//! The engine applies the automatic variants; see
//! `crate::work::WorkDb::reconcile_stale_attention_signals` for the query
//! and `crate::attention_reconcile_sweep` for the periodic pass. The app
//! is a thin client throughout: it renders whatever is `open` and whatever
//! the columns say, and gained no new state interpretation.
//!
//! ## Where the boundary is
//!
//! Every automatic rule requires the evidence to *postdate the signal*. A
//! run that started before the attention was filed proves nothing about it;
//! only a run that started at or after it does. That is what keeps a
//! genuinely-broken item loud: if dispatch keeps failing, nothing ever
//! starts, no evidence ever accrues, and the banner and the attentions stay
//! exactly where they are. Nothing is deleted either — resolution stamps
//! `status = 'resolved'` and `resolved_at`, so the history stays
//! inspectable via `bossctl` and the attention surface's resolved view.

use crate::attention_kinds::*;
use boss_protocol::ExecutionKind;

/// What lowers a raised signal.
///
/// The variants are ordered from "the engine can prove this itself" to "only
/// a human can". The generic reconciler acts on [`Self::WorkResumed`],
/// [`Self::ExecutionKindCompleted`], [`Self::OwningExecutionTerminal`] and
/// [`Self::WorkItemPrBound`]; the other two explain why no generic rule applies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClearedBy {
    /// The signal asserts that the engine could not get work moving on this
    /// item — it failed to start, stalled before dispatch, lost its pane,
    /// or was parked by a guard. Any run for the same work item that starts
    /// at or after the signal was raised is a direct contradiction of that
    /// assertion, so the signal is resolved.
    ///
    /// Deliberately keyed on a *run start*, not on the work item's kanban
    /// status: a card dragged between lanes proves nothing about whether
    /// dispatch works, whereas a worker actually starting does.
    WorkResumed,
    /// The signal asserts that a particular kind of pass failed to produce
    /// its output for this item (a reviewer that died mid-run, a reviewer
    /// that gave up without a readable result). A later execution of that
    /// same kind reaching `completed` supersedes it — the output the signal
    /// said was missing now exists.
    ///
    /// Scoped to the kind on purpose: a churned `chore_implementation`
    /// retry must never mask a still-dead `pr_review`.
    ExecutionKindCompleted(ExecutionKind),
    /// The signal describes a condition of one specific execution (it is
    /// execution-scoped). That execution reaching a terminal status — cancelled,
    /// failed, abandoned, completed, or orphaned — ends the condition, even
    /// when no later run of the same work item starts.
    OwningExecutionTerminal,
    /// The work item now has a bound PR, ending missing-binding recovery.
    WorkItemPrBound,
    /// The kind's own producer re-evaluates the live condition on every one
    /// of its passes and resolves the item itself when the condition clears
    /// (the external-tracker reconcile loop on a successful fetch, the
    /// abandoned-branch sweep when a PR appears, the coordinator's probe
    /// acking a worker signal). The generic reconciler stays out of the way:
    /// it has no view of the condition, and the producer's answer is better
    /// than any evidence proxy this module could invent.
    ProducerReconciles,
    /// The signal records something a later success does not undo — a cost
    /// envelope that was already overrun, a command that already ran
    /// unobserved, a PR that already merged without review, a gate the
    /// operator is meant to open — or it is an operator work queue rather
    /// than a failure at all. Auto-resolving these would destroy the record
    /// the item exists to keep.
    ///
    /// This is not "we didn't get around to it": each entry below carries
    /// the reason no automatic evidence is sufficient.
    HumanDecision,
}

impl ClearedBy {
    /// Whether the engine's `WorkDb::reconcile_stale_attention_signals`
    /// acts on this variant. `false` means the kind is deliberately outside
    /// the generic reconciler (its producer owns resolution, or a human
    /// does).
    pub fn is_automatic(&self) -> bool {
        matches!(
            self,
            Self::WorkResumed | Self::ExecutionKindCompleted(_) | Self::OwningExecutionTerminal | Self::WorkItemPrBound
        )
    }
}

/// One kind's declared lifecycle.
#[derive(Debug, Clone)]
pub struct AttentionLifecycle {
    /// The `work_attention_items.kind` value.
    pub kind: &'static str,
    /// What lowers it.
    pub cleared_by: ClearedBy,
    /// Why that rule is the right one for this kind — the justification a
    /// future reader needs in order to change it safely. Kept on the data
    /// rather than in a doc comment so it can be dumped alongside the kind.
    pub rationale: &'static str,
}

const fn entry(kind: &'static str, cleared_by: ClearedBy, rationale: &'static str) -> AttentionLifecycle {
    AttentionLifecycle {
        kind,
        cleared_by,
        rationale,
    }
}

/// Every `work_attention_items.kind` the engine writes, with its clearing
/// rule. Adding a kind without adding it here means the generic reconciler
/// cannot see it, so filing runs a guard:
/// `work::warn_if_lifecycle_undeclared` in engine core logs a warning for an
/// unregistered kind and is called from *every* filing path — the
/// work-item upsert, the execution-scoped `create_attention_item` /
/// `insert_attention_item_row`, and the two bespoke raw-INSERT helpers.
/// `every_registered_kind_is_declared_once` below pins the table itself.
// Keep registrations alphabetically sorted by kind string, matching the declarations.
pub const ATTENTION_LIFECYCLES: &[AttentionLifecycle] = &[
    entry(
        ATTENTION_KIND_ABANDONED_BRANCH_NO_PR,
        ClearedBy::WorkItemPrBound,
        "The sweep resolves this on recovery; reconciliation also clears it once the task has a \
         bound PR, including manual binding after the recovery window ends.",
    ),
    entry(
        ATTENTION_KIND_ABANDONED_BRANCH_PR_BASE_UNREADABLE,
        ClearedBy::WorkItemPrBound,
        "The sweep resolves this when the lookup succeeds; reconciliation also clears it once \
         the task has a bound PR, including manual binding after the recovery window ends.",
    ),
    entry(
        ABANDONED_EXECUTION_BOOKMARK_ATTENTION_KIND,
        ClearedBy::ProducerReconciles,
        "The bookmark sweep resolves this signal when the execution has no remaining unpublished work, and preserved-reference cleanup resolves it after a restaging successor publishes a changed PR head. An open item prevents age-based tip cleanup.",
    ),
    entry(
        ANSWER_AGENT_STRANDED_ATTENTION_KIND,
        ClearedBy::HumanDecision,
        "The doc comment the answer agent was dispatched for is still unanswered. An implementation \
         run starting on the same item does not answer it.",
    ),
    entry(
        ANSWER_AGENT_READY_AGE_ATTENTION_KIND,
        ClearedBy::WorkResumed,
        "Names a specific question that waited beyond the answer-agent queue-age threshold. A run start \
         for that question proves the queue wait ended; the scheduler also refreshes this signal while \
         the execution remains ready so an operator can distinguish an active wait from stale history.",
    ),
    entry(
        SPAWN_CAPABILITY_ATTENTION_KIND,
        ClearedBy::HumanDecision,
        "Host-level spawn capability, not per-item state. One item starting elsewhere is not \
         evidence the unhealthy host recovered.",
    ),
    entry(
        CHAIN_SERIALIZED_STALL_ATTENTION_KIND,
        ClearedBy::WorkResumed,
        "Asserts the item is queued behind a chain sibling. The drain loop resolves it on bypass \
         and on unblock; a run start is unambiguous evidence the serialization ended.",
    ),
    entry(
        CHURN_GUARD_PARKED_ATTENTION_KIND,
        ClearedBy::WorkResumed,
        "The guard's whole claim is 'we stopped auto-redispatching this item'. A run starting is \
         the redispatch it said did not happen. `request_execution_in_tx_with_live_check` already \
         resolves it on the deliberate-retry path; this covers every other way the item starts.",
    ),
    entry(
        CI_MERGE_REBASE_FAILED_ATTENTION_KIND,
        ClearedBy::ProducerReconciles,
        "The Merge handler resolves it once a later merge request (GitHub auto-merge or Trunk submit) is accepted for the work item; the rebase failure it reports is then superseded.",
    ),
    entry(
        CI_REMEDIATION_EXHAUSTED_ATTENTION_KIND,
        ClearedBy::HumanDecision,
        "The attempt budget is spent. Clearing it on a later run would silently hand the item a \
         fresh budget it was never granted.",
    ),
    entry(
        UNOBSERVED_COMMAND_ATTENTION_KIND,
        ClearedBy::HumanDecision,
        "An audit record of a command that already ran outside the observed surface. Auto-resolving \
         an audit trail on later success is exactly what an audit trail must not do.",
    ),
    entry(
        UNOBSERVED_COMMAND_OVERFLOW_ATTENTION_KIND,
        ClearedBy::HumanDecision,
        "Same audit-record reasoning as `codex_unobserved_command`, and the overflow variant additionally \
         records that further unobserved commands went uncounted — a gap no later run fills in.",
    ),
    entry(
        COMPLETION_WITH_BOUND_PR_ATTENTION_KIND,
        ClearedBy::HumanDecision,
        "Records a completion claim contradicted by an owned PR without merge evidence.
         A human must inspect the PR and decide whether the completion claim was justified.",
    ),
    // ── Cleared by work resuming ────────────────────────────────────────
    entry(
        LOCKFILE_REGENERATION_FAILED_ATTENTION_KIND,
        ClearedBy::ProducerReconciles,
        "Claims that mechanical lockfile regeneration could not run. The producer lowers it when a \
         mechanical retry succeeds, when the conflict is cleared, or when a new attempt is re-armed \
         — none of those start a run on the parent PR task.",
    ),
    entry(
        CONFLICT_REMEDIATION_STOPPED_ATTENTION_KIND,
        ClearedBy::ProducerReconciles,
        "Conflict remediation clears the signal after workspace preparation succeeds, a retry resumes, or the PR becomes clean.",
    ),
    entry(
        DEFERRED_SCOPE_ATTENTION_KIND,
        ClearedBy::HumanDecision,
        "The deferred remainder still exists after any number of successful runs. Closing it is a \
         decision (spin up a followup, or accept the gap) with its own verb, \
         `resolve_deferred_scope_attention`.",
    ),
    entry(
        DIRECT_MERGE_PUSH_RESTRICTION_ATTENTION_KIND,
        ClearedBy::HumanDecision,
        "A repository permission the engine cannot change or observe changing. Nothing the engine \
         sees would constitute evidence.",
    ),
    entry(
        DISPATCH_STAGE_STALLED_ATTENTION_KIND,
        ClearedBy::WorkResumed,
        "Asserts an execution is wedged before dispatch. `dispatch_claimed_execution` resolves it \
         on slot claim; a run start is the same fact observed one step later, and covers the case \
         where the claim path resolved nothing because the engine restarted in between.",
    ),
    entry(
        DISPATCH_WAIT_UNCLASSIFIED_ATTENTION_KIND,
        ClearedBy::ProducerReconciles,
        "Asserts the item is waiting for a reason the engine cannot name. The scheduler heartbeat \
         re-classifies every waiting item on each beat and resolves this the moment the item is \
         running, gone, or waiting for a named reason; it reads the stored open items rather than \
         its own memory, so a restart cannot strand one.",
    ),
    entry(
        DRIVER_ALLOCATION_REFUSED_ATTENTION_KIND,
        ClearedBy::WorkResumed,
        "Asserts no eligible driver held a share when the execution was dispatched. A later run start \
         for the same item proves a driver was found for it.",
    ),
    entry(
        DRIVER_CREDENTIAL_ATTENTION_KIND,
        ClearedBy::ProducerReconciles,
        "A fresh authenticated provider probe clears the driver hold and resolves its execution attentions; another driver starting work is not evidence of recovery.",
    ),
    entry(
        DRIVER_TERMINAL_ERROR_ATTENTION_KIND,
        ClearedBy::WorkResumed,
        "Asserts the provider itself failed a run. A later run start is the provider working again \
         for this item. Distinct from `worker_recovery_*` below, which are dispatch *gates* whose \
         resolution is the operator's re-enable gesture, not an observation.",
    ),
    entry(
        EFFORT_ESCALATION_MAX_NOTICE_ATTENTION_KIND,
        ClearedBy::HumanDecision,
        "Records that an auto-applied escalation to the human-reserved `max` level was already honoured; \
         no later run undoes that level change, and the notice exists so a human sees it. It pauses \
         nothing, so leaving it open until a human dismisses it blocks no work.",
    ),
    entry(
        ENGINE_HEALTH_COORDINATOR_RESTART_ATTENTION_KIND,
        ClearedBy::ProducerReconciles,
        "The coordinator supervisor raises this product-level engine-health notice when restart failures hit \
         the ceiling, and resolves it automatically as soon as a later supervisor pass observes a healthy or \
         adopted coordinator.",
    ),
    entry(
        ENGINE_HEALTH_COORDINATOR_RESTART_CHURN_ATTENTION_KIND,
        ClearedBy::ProducerReconciles,
        "The coordinator supervisor raises this product-level engine-health notice when coordinator restart \
         churn trips, and resolves it automatically as soon as a later supervisor pass observes a healthy or \
         adopted coordinator.",
    ),
    entry(
        ENGINE_HEALTH_TMUX_ATTENTION_KIND,
        ClearedBy::ProducerReconciles,
        "Startup tmux preflight raises this product-level engine-health notice when tmux is unavailable, and \
         startup preflight or the tmux health monitor resolves it once tmux probes healthy.",
    ),
    entry(
        ENVELOPE_OVERRUN_ATTENTION_KIND,
        ClearedBy::HumanDecision,
        "A cost record. The overrun happened; a later cheap run does not un-spend it.",
    ),
    entry(
        EXECUTION_BOOKMARK_CREATE_FAILED_ATTENTION_KIND,
        ClearedBy::WorkResumed,
        "Dispatch creates the execution recovery bookmark before starting a worker; a subsequent start proves creation succeeded.",
    ),
    entry(
        EXECUTION_BOOKMARK_RECOVERY_FAILED_ATTENTION_KIND,
        ClearedBy::WorkResumed,
        "A successful recovery/start clears dispatch failures. The bookmark sweep also resolves this signal after inspecting the recorded reference successfully.",
    ),
    entry(
        EXECUTION_BOOKMARK_RECOVERY_RETIRED_ATTENTION_KIND,
        ClearedBy::ProducerReconciles,
        "Archiving writes this informational note already resolved. Durable archive references retain the preserved commits independently of later pruning.",
    ),
    entry(
        EXTERNAL_TRACKER_AUTH_FAILED_ATTENTION_KIND,
        ClearedBy::ProducerReconciles,
        "Product-scoped, not work-item-scoped: the reconcile loop resolves it on the next \
         successful fetch. The generic reconciler's evidence is work-item runs, which say nothing \
         about a product's tracker credentials.",
    ),
    entry(
        EXTERNAL_TRACKER_PERMISSION_DENIED_ATTENTION_KIND,
        ClearedBy::HumanDecision,
        "An upstream permission a human must grant.",
    ),
    entry(
        EXTERNAL_TRACKER_REMOVED_UPSTREAM_ATTENTION_KIND,
        ClearedBy::HumanDecision,
        "The upstream issue is gone; whether the Boss row should follow it is a human call.",
    ),
    entry(
        EXTERNAL_TRACKER_TOKEN_REVOKED_ATTENTION_KIND,
        ClearedBy::ProducerReconciles,
        "Same product-scoped fetch-success path as `external_tracker_auth_failed`; the reconcile loop \
         resolves all three kinds together on the next clean fetch.",
    ),
    entry(
        EXTERNAL_TRACKER_TRANSIENT_ERRORS_ATTENTION_KIND,
        ClearedBy::ProducerReconciles,
        "Same product-scoped fetch-success path as `external_tracker_auth_failed`; a run of an \
         unrelated work item is not evidence the tracker stopped erroring.",
    ),
    entry(
        FOLLOWUP_ATTENTION_KIND,
        ClearedBy::HumanDecision,
        "An operator work queue, not a failure signal: pending followup proposals wait for the \
         human batch-accept gesture and outlive their execution by design.",
    ),
    entry(
        FOREIGN_PR_REFUSED_ATTENTION_KIND,
        ClearedBy::HumanDecision,
        "A PR belongs to another work item; a later run starting does not prove that the conflicting binding was repaired.",
    ),
    entry(
        HUNG_WORKER_ATTENTION_KIND,
        ClearedBy::ProducerReconciles,
        "The live-worker sweep resolves warnings when progress resumes or the owning item has no hung or adopting execution.",
    ),
    entry(
        HUSK_BREAKER_ATTENTION_KIND,
        ClearedBy::HumanDecision,
        "About pane retirement, not about this work item making progress — a new run starting says \
         nothing about whether husk retirement still fails.",
    ),
    entry(
        LEGACY_STORE_CLEANUP_FAILED_ATTENTION_KIND,
        ClearedBy::HumanDecision,
        "A store cleanup failed at least three times. Filed once per store against a recorded execution; retries continue while archive cleanup stays protected. Inspect the host, path and error before dismissing.",
    ),
    entry(
        MERGED_PARENT_DELETION_SIGNOFF_ATTENTION_KIND,
        ClearedBy::HumanDecision,
        "It is a gate, not a report: the item is held in `blocked:deletion_signoff` until a human \
         signs off. Auto-resolving would release the hold the item exists to hold.",
    ),
    entry(
        MID_TURN_REAP_ATTENTION_KIND,
        ClearedBy::HumanDecision,
        "Records that a revision implementation's worker was torn down while still mid-turn (activity=working) \
         instead of at its own Stop boundary — unpushed work or unrun post-push steps may be lost \
         (incident-004). The execution this happened to is already terminal by the time the item is \
         filed, so no later run of it can supply contradicting evidence; whether the lost work needs \
         redoing is the operator's call, same reasoning as `revision_no_changes_needed`.",
    ),
    entry(
        NUDGE_BREAKER_ATTENTION_KIND,
        ClearedBy::WorkResumed,
        "Asserts the auto-nudge loop was bounded for a parked run. A later run start means a fresh \
         run with a fresh breaker; the old park is no longer the item's state.",
    ),
    entry(
        LEGACY_PANE_DEATH_RECONCILE_ATTENTION_KIND,
        ClearedBy::WorkResumed,
        "Legacy: filed only by the deleted app-reattach reconcile, so nothing raises this any more. \
         Kept so a row an older engine already persisted still auto-clears on the item's next run \
         start instead of staying open forever after the upgrade.",
    ),
    entry(
        PANE_SPAWN_FAILED_ATTENTION_KIND,
        ClearedBy::WorkResumed,
        "Asserts the worker pane for a run never came up. A later completed spawn run for the same \
         item proves the pane-spawn problem is no longer blocking it; inserting a run before a \
         spawn attempt does not.",
    ),
    entry(
        POOL_CLAIM_TEARDOWN_ATTENTION_KIND,
        ClearedBy::ProducerReconciles,
        "The pool-claim sweep retries process and viewer teardown and resolves this signal when both are confirmed.",
    ),
    entry(
        PR_BASE_REFUSED,
        ClearedBy::OwningExecutionTerminal,
        "The completion guard parks a live execution until the PR is retargeted. Once that execution is cancelled, \
         failed, reaped, or completed (including via a closed-unmerged or already-bound bypass), the parked condition \
         is over and the retarget remedy no longer applies. A PR merged into a non-default base fails the execution \
         instead of parking and uses `pr_merged_unsupported_base`. Producers also resolve this kind on a successful \
         default-branch observation or a later bind.",
    ),
    entry(
        ATTENTION_KIND_PR_BINDING_REPAIR,
        ClearedBy::ProducerReconciles,
        "Filed while a non-empty binding is still present and still wrong (exhausted GitHub retries, a \
         foreign-PR holder, or a merge observed on a different PR). The producer resolves it after \
         confirming or replacing the binding; a bound `pr_url` is not evidence the warning is over.",
    ),
    entry(
        ATTENTION_KIND_PR_BINDING_UNRESOLVED,
        ClearedBy::WorkItemPrBound,
        "The repair sweep files this when it clears a wrong binding and cannot adopt a replacement. \
         Reconciliation clears it once the work item has a bound PR, including a manual \
         `boss task update --pr-url` after the sweep has dropped the row.",
    ),
    entry(
        PR_MERGED_UNSUPPORTED_BASE,
        ClearedBy::WorkItemPrBound,
        "The PR already merged into a branch other than the repository default, so it cannot be retargeted. Failing \
         the execution does not undo that merge. Binding a PR other than the one the work item held when the row \
         was raised is the evidence a human has taken over (reopened onto the default branch, or bound a \
         replacement), so reconciliation clears it then. A binding that already existed at raise time is not \
         corrective and never clears the row.",
    ),
    entry(
        PR_REVIEW_ADMISSION_DEFERRED_ATTENTION_KIND,
        ClearedBy::ProducerReconciles,
        "Review admission resolves this item itself, for the cycle root and every revision held on \
         it, in the transaction that creates the batch, whichever path admitted it (a completion, \
         the deferred-admission sweep's retry, or an explicit review start, which is admitted \
         against the root while the item sits on the deferred revision). The sweep also resolves it \
         when an existing batch or legacy reviewer already covers the target, and releasing a held \
         revision at its review's verdict resolves that revision's. The PR merging or closing \
         resolves it for the whole chain in the transition that ends the row, since no review of \
         that PR is still to be admitted. A later unrelated run start does not mean a review slot \
         opened.",
    ),
    entry(
        PR_REVIEW_BATCH_STALE_ATTENTION_KIND,
        ClearedBy::HumanDecision,
        "Records that a review batch was reaped because its cycle root vanished or its members went \
         inert, releasing a global pool reservation. That abandonment already happened; a later \
         successful review of a different PR does not un-do it.",
    ),
    // ── Cleared by a later completed pass of the same kind ──────────────
    entry(
        PR_REVIEW_DIED_ATTENTION_KIND,
        ClearedBy::ExecutionKindCompleted(ExecutionKind::PrReview),
        "Asserts a reviewer died before finalizing. `finalize_pr_review_pass` already resolves it \
         inline on every completed pass; this is the backstop for passes finalized while a prior \
         engine process was running, and the shape the rest of the table is modelled on.",
    ),
    entry(
        REVIEW_HELD_BACK_REJECTIONS_ATTENTION_KIND,
        ClearedBy::HumanDecision,
        "A later review round re-raised standing rejections without new evidence and the engine \
         minted no revision. The disagreement is for the owner to adjudicate against the stored \
         evidence; a later successful review pass does not mean those rejections were confirmed.",
    ),
    entry(
        PR_REVIEW_HELD_REVISION_UNPLACEABLE_ATTENTION_KIND,
        ClearedBy::ProducerReconciles,
        "Review decisions file this when a verdict or failed batch settles a PR while a revision is \
         still held `active` with no recorded contributed head, and reconcile it on subsequent \
         decisions. It is resolved whenever the condition ends: when a review head is recorded on \
         the revision's latest completed run (admission or hold settlement), when the revision is \
         released to `in_review`, when the revision leaves `active` (manual move, archive, or \
         delete), or when the PR merges or closes. A later unrelated run start proves nothing about \
         whether a review can find this revision.",
    ),
    entry(
        PR_REVIEW_REPORTED_MEMBER_LIVE_ATTENTION_KIND,
        ClearedBy::ProducerReconciles,
        "The producer (`file_reported_live_review_batch_member_attentions`) re-evaluates the exact \
         reported+live condition on every recovery-sweep pass and resolves the item itself once the \
         member it named is no longer in that set — teardown finally succeeded, or (for a \
         consolidating supervisor) the report turned out to be within its normal, brief \
         report-then-teardown grace window rather than a stuck pane. A generic run-started rule \
         cannot stand in for this: an unrelated later execution proves nothing about whether THIS \
         member's pane was released.",
    ),
    entry(
        REVIEW_VERDICT_BATCH_NOT_APPLYING_ATTENTION_KIND,
        ClearedBy::ProducerReconciles,
        "The review-verdict applier is both the producer and the only thing that can unstick the \
         batch: it files this when a staged verdict cannot apply because the batch is not \
         `applying`, and resolves it itself on the pass that actually lands the verdict.",
    ),
    entry(
        PRESERVED_WORK_ARCHIVED_ATTENTION_KIND,
        ClearedBy::ProducerReconciles,
        "Restore restaged the selected tip and archived unpublished unselected variants. A later restage of that selected tip does not recover the archived work, so this signal stays open for inspection until a human resolves it or the preserved-reference cleanup forgets the archives of an item whose chain has been closed for the retention period.",
    ),
    entry(
        PRESERVED_WORK_NEEDS_INSPECTION_ATTENTION_KIND,
        ClearedBy::HumanDecision,
        "Teardown released the lease and deleted nothing, but could not safely preserve the workspace: teardown could not run the preservation at all (the recovery record, workspace path, owning host or cube registry was unavailable, or jj failed), the tip and the existing work could not be combined (the existing bookmark is kept unless it contains a change rejected as unsafe, which is then kept only under the unsafe archive), no lease boundary or journaled tip at it was available, a lease-boundary journal walk exhausted its operation-view budget, unpublished registered work was absent from the boundary tip (the boundary tip is still bookmarked), the boundary change was rewritten afterwards, snapshotting a free workspace hid the boundary commit, or the boundary commit is still a reassigned workspace's working-copy commit. Depending on the trigger the item names both tips, one, or none. Work rejected as unsafe is retained only under inspection-only `preserved-archive/<exec>/unsafe/<change>/<commit>` references, which are never restored automatically. A later restage of the old tip does not recover work the item names.",
    ),
    entry(
        PRESERVED_WORK_NOT_RESTAGED_ATTENTION_KIND,
        ClearedBy::ProducerReconciles,
        "Dispatch files this when a recorded preserved tip cannot be restaged. A later successful restage of the selected tip resolves it; starting fresh is not evidence the work was recovered. Cleanup also resolves it after a restaging successor publishes a changed PR head; an open item prevents age-based tip cleanup. Unpublished unselected variants use preserved_work_archived.",
    ),
    // ── Only a human can lower these ────────────────────────────────────
    entry(
        PROBE_UNDELIVERED_ATTENTION_KIND,
        ClearedBy::HumanDecision,
        "Records that a specific instruction never reached the worker. The run it targeted is over \
         by the time this is filed, so a later run of the same item cannot deliver that probe — it \
         is a different worker with a different prompt. Whether the instruction still needs to be \
         given, and through which channel, is the issuer's call.",
    ),
    entry(
        PROGRESS_INGRESS_UNRECOVERABLE_ATTENTION_KIND,
        ClearedBy::WorkResumed,
        "Asserts progress for a specific run could not be ingested. A later run supersedes that \
         run entirely, and brings its own ingress.",
    ),
    entry(
        PROPOSAL_CHANNEL_ERROR_ATTENTION_KIND,
        ClearedBy::HumanDecision,
        "Records a worker proposal the engine could not accept — the proposal's content is lost and \
         needs a human to re-file it. A later run does not recover it.",
    ),
    entry(
        QUESTION_ATTENTION_KIND,
        ClearedBy::HumanDecision,
        "A question posed to the operator, not a failure signal at all. It is lowered by being answered \
         — a later run does not supply the answer it is waiting for.",
    ),
    entry(
        LEGACY_QUESTION_RESUME_DISPATCH_FAILED_ATTENTION_KIND,
        ClearedBy::WorkResumed,
        "Retired kind (no producer): rows persisted by earlier builds clear once that same resume starts.",
    ),
    entry(
        QUEUE_CI_CONTRACT_ERROR_ATTENTION_KIND,
        ClearedBy::HumanDecision,
        "Contract capture failed; an operator must inspect configuration or provider access and re-check the dequeued PR.",
    ),
    entry(
        REMOTE_COLLECTION_FAILED_ATTENTION_KIND,
        ClearedBy::HumanDecision,
        "Remote completion artifacts could not be collected. A later run cannot prove those earlier artifacts were recovered.",
    ),
    entry(
        REMOTE_WORKER_DIED_ATTENTION_KIND,
        ClearedBy::WorkResumed,
        "Records that the item's worker died on a remote host and was reaped, and carries the worker's last \
         output so the cause is readable after the workspace goes back to cube. A later run start is the \
         redispatch that reap made room for; if the underlying host problem persists the next death files a \
         fresh item, so nothing is lost by clearing this one.",
    ),
    entry(
        REPO_UNRESOLVED_ATTENTION_KIND,
        ClearedBy::WorkResumed,
        "Asserts the item has no repo resolution. `ensure_dispatch_repo_resolvable` is a hard gate \
         on every dispatch path, so an execution that reached a run start necessarily resolved a \
         repo — the condition cannot still hold.",
    ),
    entry(
        REVIEW_DESIGN_DOC_UNRESOLVED_ATTENTION_KIND,
        ClearedBy::ProducerReconciles,
        "Filed when assembling a review-brief packet cannot fetch or resolve the project's design \
         doc. Filed and cleared on the review-cycle chain root, not the reviewed revision, so an \
         attention filed while reviewing revision N is cleared by a later successful fetch for \
         revision N+1 or the post-merge review of the root, instead of staying open under N's own id \
         forever. The assembler resolves it on the next successful fetch for that root; a later \
         unrelated run start does not mean GitHub auth, the pointer, or the missing file recovered.",
    ),
    entry(
        REVIEW_OUTCOMES_NOT_SUBMITTED_ATTENTION_KIND,
        ClearedBy::HumanDecision,
        "Records that a review-remediation run ended without structured outcomes for its assigned \
         findings. A later run does not answer those findings; a human judges the incomplete set.",
    ),
    entry(
        REVIEW_RESULT_GIVEUP_ATTENTION_KIND,
        ClearedBy::HumanDecision,
        "Records that a PR advanced to Review with NO automated review — a fact a later pass does \
         not undo, same reasoning as `revision_no_changes_needed`. It cannot be \
         `ExecutionKindCompleted(PrReview)`: `finalize_pr_review_pass` files this item and then \
         falls straight through to `record_worker_pr_completion`, which stamps that very \
         `pr_review` execution `completed` in the same (or next) second — so the offending \
         execution would supply its own clearing evidence and the signal would self-resolve on the \
         first sweep, every time.",
    ),
    entry(
        REVISION_ARCHIVED_ATTENTION_KIND,
        ClearedBy::HumanDecision,
        "Records that the engine auto-archived a revision as moot — the point is that the operator \
         sees a state change they did not make. Auto-resolving it restores the silent-change \
         behaviour it was added to remove.",
    ),
    entry(
        REVISION_CHAIN_RECOVERY_BLOCKED_ATTENTION_KIND,
        ClearedBy::WorkResumed,
        "Legacy recovery blockers are rearmed by the fresh-start migration; a successful start clears the obsolete failure.",
    ),
    entry(
        REVISION_NO_OP_ATTENTION_KIND,
        ClearedBy::HumanDecision,
        "Records that a worker declined a reviewer's finding. Whether that judgement stands is the \
         human's call; later runs do not answer it.",
    ),
    entry(
        RUN_BUDGET_OVERRUN_ATTENTION_KIND,
        ClearedBy::HumanDecision,
        "A cost record. The token or round budget overrun happened; a later cheap run does not un-spend it.",
    ),
    entry(
        RUN_DONE_AUDIT_FLAGGED_ATTENTION_KIND,
        ClearedBy::HumanDecision,
        "Records a completion claim contradicted by the delivery audit; a later successful run does not undo that claim.",
    ),
    entry(
        RUN_DONE_BLOCKED_ATTENTION_KIND,
        ClearedBy::WorkResumed,
        "Asserts a run declared `run_done --outcome blocked`, asking a human to adjudicate. A later \
         run start for the same work item — a fresh execution minted by an explicit `bossctl work \
         start` — is the operator's un-park gesture; `work_item_is_deliberately_parked` \
         (`work/dispatch_admission.rs`) additionally scopes its own read of this kind to the \
         latest execution, so the gate itself doesn't wait on this sweep to stop refusing the \
         replacement.",
    ),
    entry(
        RUN_DONE_FINALIZE_STUCK_ATTENTION_KIND,
        ClearedBy::HumanDecision,
        "Finalization stalled after an accepted declaration; a later run does not prove that the earlier execution released its slot and lease. Inspect that execution before resolving.",
    ),
    entry(
        RUN_UNDECLARED_ATTENTION_KIND,
        ClearedBy::HumanDecision,
        "The run ended without declaring an outcome. A later run cannot establish what that earlier run delivered.",
    ),
    // ── The producer owns resolution ────────────────────────────────────
    entry(
        SPOKE_ASSIGNMENT_IN_DOUBT_ATTENTION_KIND,
        ClearedBy::ProducerReconciles,
        "Asserts a spoke lease or spawn could not be confirmed either way. Only the dispatcher sees the \
         host's eventual answer (a bound lease, a settled spawn, or an Adopt of the worker's session), so \
         it resolves the item itself; a run start for the item is not evidence, because the in-doubt \
         worker may be the run that started.",
    ),
    entry(
        STALE_WORKER_ATTENTION_KIND,
        ClearedBy::ProducerReconciles,
        "The stale-worker sweep rechecks tmux evidence every pass and resolves this attention when the \
         same worker resumes terminal activity or terminalizes.",
    ),
    entry(
        TMUX_ADOPTION_SCHEMA_SKEW_ATTENTION_KIND,
        ClearedBy::WorkResumed,
        "Records that boot-time adoption refused and reaped a version-skewed tmux session for \
         the item. A later run start is the redispatch that refusal deliberately made room for.",
    ),
    entry(
        TMUX_LEGACY_LABEL_SERVER_ATTENTION_KIND,
        ClearedBy::WorkResumed,
        "Records that a worker session is still on the pre-move tmux -L boss server. A later \
         run start means that session has finished and the next worker landed on the durable socket.",
    ),
    entry(
        TRUNK_QUEUE_ENTRY_CANCELLED_ATTENTION_KIND,
        ClearedBy::HumanDecision,
        "Records that a merge attempt was cancelled out of the queue — a decision to re-submit is \
         the operator's.",
    ),
    entry(
        TRUNK_QUEUE_MERGE_FAILURE_ATTENTION_KIND,
        ClearedBy::HumanDecision,
        "Records a failed merge. The PR is still unmerged until someone acts.",
    ),
    entry(
        TRUNK_QUEUE_NOT_RUNNING_ATTENTION_KIND,
        ClearedBy::HumanDecision,
        "Queue-level infrastructure state; see `trunk_queue_unreachable`. A stopped merge queue is \
         restarted by an operator, not by anything this engine can watch happen.",
    ),
    entry(
        TRUNK_QUEUE_RESUBMIT_STALLED_ATTENTION_KIND,
        ClearedBy::HumanDecision,
        "The PR is out of the merge queue with nothing left running that would put it back. \
         Re-submitting is a merge click, which is a human decision — and a later run of some \
         unrelated work item is not evidence that this PR re-entered the queue.",
    ),
    entry(
        TRUNK_QUEUE_UNREACHABLE_ATTENTION_KIND,
        ClearedBy::HumanDecision,
        "Queue-level infrastructure state. The poller does not currently resolve these, and a \
         work-item run start is not evidence about the queue — leaving them for the operator is \
         the honest answer until the poller grows a resolve path of its own.",
    ),
    entry(
        TRUNK_TOKEN_REJECTED_ATTENTION_KIND,
        ClearedBy::HumanDecision,
        "A rejected credential: nothing the engine can observe replaces a token, and a work item \
         starting a run says nothing about whether the Trunk token is valid again.",
    ),
    entry(
        ATTENTION_PROPOSAL_DEFAULT_KIND,
        ClearedBy::HumanDecision,
        "A worker raised a free-form attention proposal without naming a kind; only a human can judge whether what it describes has been dealt with.",
    ),
    entry(
        WORKER_BLOCKED_ATTENTION_KIND,
        ClearedBy::ProducerReconciles,
        "Same coordinator-ack contract as `worker_escalation`: the marker pauses this run's auto-nudge \
         loop until the coordinator answers, so only the probe may lower it.",
    ),
    entry(
        DRIVER_START_ATTENTION_KIND,
        ClearedBy::WorkResumed,
        "Asserts the worker's driver never started. A later run start is the direct contradiction.",
    ),
    entry(
        WORKER_ESCALATION_ATTENTION_KIND,
        ClearedBy::ProducerReconciles,
        "The coordinator's probe IS the documented ack gesture; \
         `resolve_worker_signal_attentions_for_execution` fires there. An automatic clear would \
         un-pause the suppressed auto-nudge without the coordinator having answered.",
    ),
    entry(
        LIVENESS_UNDETERMINABLE_ATTENTION_KIND,
        ClearedBy::ProducerReconciles,
        "The spawn-ack sweep files this when liveness stays undeterminable across consecutive passes. \
         A later Present probe, a driver-originated signal, or the execution leaving the candidate set \
         (terminal status or a committed reap) is the producer observing that liveness is no longer \
         unknown; the generic reconciler's run-start evidence would leave the warning up for the rest \
         of a recovered run.",
    ),
    entry(
        ATTENTION_KIND_RECOVERY_EXHAUSTED,
        ClearedBy::HumanDecision,
        "Same dispatch-gate contract as `worker_recovery_permanent_error`: `list_orphan_active_candidates` \
         excludes items with it open, so resolving it is the operator re-enabling redispatch.",
    ),
    entry(
        ATTENTION_KIND_RECOVERY_PERMANENT,
        ClearedBy::HumanDecision,
        "This is a dispatch gate, not a report: `list_orphan_active_candidates` excludes items with \
         it open, and its own body tells the operator that resolving it re-enables redispatch. It \
         must stay open until the human says the underlying API problem is fixed.",
    ),
    entry(
        LEASE_OCCUPANCY_KEPT_ATTENTION_KIND,
        ClearedBy::ProducerReconciles,
        "A release passed the pane gate but occupancy kept the lease. The release path clears this evidence when the lease returns.",
    ),
    entry(
        LEASE_RECOVERY_UNAVAILABLE_ATTENTION_KIND,
        ClearedBy::ProducerReconciles,
        "The owning host or cube workspace registry could not be reached while recovering a finished \
         run's lease. Filed separately from occupancy-keep evidence so a transient fault cannot erase \
         retry authorization. The release path resolves it when the lease returns.",
    ),
    entry(
        LEASE_RELEASE_FAILED_ATTENTION_KIND,
        ClearedBy::ProducerReconciles,
        "Cube's release call failed after every gate passed. The leftover-lease sweep retries it and \
         the release path resolves the item once the lease is returned.",
    ),
    entry(
        LEASE_UNRELEASED_ATTENTION_KIND,
        ClearedBy::ProducerReconciles,
        "A finished run's lease is held (worker death is unconfirmed, process cleanup failed or left \
         occupants, or a remote worker could not be confirmed gone). \
         The release path resolves it when the lease returns; a run starting elsewhere proves nothing \
         about this lease.",
    ),
    entry(
        WORKSPACE_POSITIONING_REFUSED,
        ClearedBy::ProducerReconciles,
        "The positioning-refusal recheck sweep probes the live PR state each pass and clears the hold with its attention once cube would accept it; an explicit launch also clears both.",
    ),
    entry(
        UNOWNED_OCCUPANTS_RELEASED_ATTENTION_KIND,
        ClearedBy::HumanDecision,
        "The lease was returned although processes owned by no live run were still in the workspace after \
         the bounded wait. The item names the PIDs; a human decides whether they are stale.",
    ),
];

/// The declared lifecycle for `kind`, or `None` when the kind is not
/// registered. Callers treat `None` as "no automatic rule applies" — the
/// reconciler never touches an unregistered kind, so a missing entry can
/// only ever fail closed (the signal stays visible), never open.
pub fn lifecycle_for(kind: &str) -> Option<&'static AttentionLifecycle> {
    ATTENTION_LIFECYCLES.iter().find(|entry| entry.kind == kind)
}

/// Every kind the generic reconciler acts on, paired with its rule. The
/// reconciler iterates this rather than `ATTENTION_LIFECYCLES` so
/// producer-owned and human-owned kinds are never even queried.
pub fn automatically_cleared() -> impl Iterator<Item = &'static AttentionLifecycle> {
    ATTENTION_LIFECYCLES
        .iter()
        .filter(|entry| entry.cleared_by.is_automatic())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn registered_kinds_are_alphabetically_sorted() {
        let kinds: Vec<_> = ATTENTION_LIFECYCLES.iter().map(|entry| entry.kind).collect();
        let mut expected = kinds.clone();
        expected.sort_unstable();
        assert_eq!(
            kinds, expected,
            "Attention lifecycle registrations must be alphabetical by kind string. \
             Insert new registrations in sorted position (do not append to the end).",
        );
    }

    #[test]
    fn every_registered_kind_is_declared_once() {
        let mut seen = HashSet::new();
        for entry in ATTENTION_LIFECYCLES {
            assert!(
                seen.insert(entry.kind),
                "attention kind {} is declared more than once",
                entry.kind,
            );
        }
    }

    #[test]
    fn every_entry_carries_a_rationale() {
        for entry in ATTENTION_LIFECYCLES {
            assert!(
                entry.rationale.len() > 40,
                "attention kind {} needs a real rationale, not `{}` — the whole point of the table \
                 is that a future reader can tell a deliberate 'human only' from a forgotten one",
                entry.kind,
                entry.rationale,
            );
        }
    }

    #[test]
    fn only_the_evidence_variants_are_automatic() {
        assert!(ClearedBy::WorkResumed.is_automatic());
        assert!(ClearedBy::ExecutionKindCompleted(ExecutionKind::PrReview).is_automatic());
        assert!(ClearedBy::OwningExecutionTerminal.is_automatic());
        assert!(ClearedBy::WorkItemPrBound.is_automatic());
        assert!(!ClearedBy::ProducerReconciles.is_automatic());
        assert!(!ClearedBy::HumanDecision.is_automatic());
    }

    #[test]
    fn the_dispatch_gate_kinds_are_never_auto_resolved() {
        // These two are consulted by `list_orphan_active_candidates` as an
        // exclusion. Auto-resolving them would silently re-open automatic
        // redispatch for a work item a human was asked to look at.
        for kind in [ATTENTION_KIND_RECOVERY_PERMANENT, ATTENTION_KIND_RECOVERY_EXHAUSTED] {
            let lifecycle = lifecycle_for(kind).expect("registered");
            assert!(
                !lifecycle.cleared_by.is_automatic(),
                "{kind} gates redispatch and must not be auto-resolved",
            );
        }
    }

    #[test]
    fn unregistered_kinds_have_no_lifecycle() {
        assert!(lifecycle_for("something_nobody_declared").is_none());
    }
}
