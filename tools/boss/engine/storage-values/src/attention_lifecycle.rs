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
//! resolve call. A survey of the kinds declared in [`crate::attention_kinds`]
//! found only six with any automatic path at all — `churn_guard_parked`,
//! `dispatch_stage_stalled`,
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
//! that evidence can take, and every kind declared in
//! [`crate::attention_kinds`] declares one — including the kinds whose honest
//! answer is "a human has to decide this", which are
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
    /// This is not "we didn't get around to it": each entry in
    /// [`crate::attention_kinds`] carries the reason no automatic evidence
    /// is sufficient.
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

// Preserve the public registry path while its rows live with the kind declarations.
pub use crate::attention_kinds::ATTENTION_LIFECYCLES;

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
    use crate::attention_kinds::{ATTENTION_KIND_RECOVERY_EXHAUSTED, ATTENTION_KIND_RECOVERY_PERMANENT};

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
