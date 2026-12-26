//! Reason codes carried in `Task::dispatch_failed_reason` and the one-line
//! headline clients print for them.

/// `tasks.dispatch_failed_reason` value stamped when the orphan sweep trips
/// the churn guard on an `active` work item and bounces it to Backlog.
/// Distinct from the `churn_guard_parked` attention kind: that kind remains
/// in use by the PR review recovery sweep (whose target task stays
/// `in_review`, so it cannot bounce to Backlog), but the `active`-task case
/// goes through the same `dispatch_failed_reason` representation a pre-spawn
/// dispatch failure uses, so the kanban board reflects the park without ever
/// reading `work_attention_items` — see
/// `docs/designs/dispatch-halt-state-vs-attention-items.md`.
pub const CHURN_GUARD_DISPATCH_FAILED_REASON: &str = "churn_guard";

/// `tasks.dispatch_failed_reason` value stamped when the orphan sweep finds
/// an `active` work item whose run ended in a deliberate engine park
/// (`run_done_declared_blocked` / `nudge_breaker_tripped`) with its attention
/// item still open. The board reads the typed halt fields independently of
/// the attention item, so a parked row visibly waits in Backlog (see
/// `docs/designs/dispatch-halt-state-vs-attention-items.md`). This reuses the
/// exact `dispatch_failed_reason` / `dispatch_failed_error` /
/// `dispatch_failed_at` / Backlog-status representation
/// [`CHURN_GUARD_DISPATCH_FAILED_REASON`] established, under its own reason,
/// for one deliberate purpose: a park is a human decision, not a transient
/// dispatch failure, so the dispatch failure recovery sweep must NEVER treat a
/// row carrying this reason as eligible for its own automatic retry the way it
/// does for [`CHURN_GUARD_DISPATCH_FAILED_REASON`] — only an explicit
/// `bossctl work start` (or kanban drag-to-Doing) may clear a deliberate park.
///
/// A row can be *both* deliberately parked and churn-tripped at once (the
/// worker declared itself blocked after several unproductive runs). This
/// reason wins over [`CHURN_GUARD_DISPATCH_FAILED_REASON`] in that case since
/// the park is the stronger, human-only-clearable condition; the churn detail
/// is folded into the body text instead so the card names both.
pub const DELIBERATE_PARK_DISPATCH_FAILED_REASON: &str = "deliberate_park";

/// One-line CLI headline for a `tasks.dispatch_failed_reason` value.
/// A deliberate park is a wait, not a failure, so it must not share the
/// "Dispatch failed" prefix every other reason uses. `boss task show`
/// and `bossctl agents status` both print this, so a third reason added later
/// cannot regress the same "failed" mislabel. Mirrors
/// `WorkDispatchFailureBanner.headline` on the kanban card (colon here, em
/// dash there).
pub fn dispatch_halt_headline(reason: &str) -> String {
    if reason == DELIBERATE_PARK_DISPATCH_FAILED_REASON {
        "Waiting on you: deliberate park".to_owned()
    } else {
        format!("Dispatch failed: {reason}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn does_not_label_a_park_as_failed() {
        assert_eq!(
            dispatch_halt_headline(DELIBERATE_PARK_DISPATCH_FAILED_REASON),
            "Waiting on you: deliberate park",
        );
        assert_eq!(
            dispatch_halt_headline(CHURN_GUARD_DISPATCH_FAILED_REASON),
            "Dispatch failed: churn_guard",
        );
        assert_eq!(
            dispatch_halt_headline("spawn_timeout"),
            "Dispatch failed: spawn_timeout"
        );
    }
}
