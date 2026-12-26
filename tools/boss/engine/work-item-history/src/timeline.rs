//! Ordering, run-start folding and publication times for the plain timeline.

use boss_engine_storage_values::work_item_history::HistoryAuditRow;
use boss_protocol::{WorkItemHistoryEvent, WorkItemHistoryEventKind};
use serde_json::{Value, json};

use crate::kind_priority;

/// Sort ascending by time. Within a second, `audit:` ledger rows keep the order
/// they were recorded in (their numeric id). Everything else shares no order
/// with them, including park rows, whose ids count separately, so kind priority
/// decides where the two sequences interleave.
pub(crate) fn sort(events: &mut Vec<WorkItemHistoryEvent>) {
    let time = |event: &WorkItemHistoryEvent| {
        (
            event.occurred_at_epoch_s.is_none(),
            event.occurred_at_epoch_s.unwrap_or(i64::MAX),
        )
    };
    let audit_id = |event: &WorkItemHistoryEvent| event.metadata.get("audit_id").and_then(Value::as_i64);
    let (mut recorded, mut other): (Vec<_>, Vec<_>) = std::mem::take(events)
        .into_iter()
        .partition(|e| e.id.starts_with("audit:") && audit_id(e).is_some());
    recorded.sort_by_key(|e| (time(e), audit_id(e)));
    other.sort_by(|a, b| {
        (time(a), kind_priority(a.kind), audit_id(a), &a.id).cmp(&(time(b), kind_priority(b.kind), audit_id(b), &b.id))
    });
    let (mut recorded, mut other) = (recorded.into_iter().peekable(), other.into_iter().peekable());
    loop {
        let take_recorded = match (recorded.peek(), other.peek()) {
            (Some(a), Some(b)) => (time(a), kind_priority(a.kind)) < (time(b), kind_priority(b.kind)),
            (a, _) => a.is_some(),
        };
        match if take_recorded { recorded.next() } else { other.next() } {
            Some(event) => events.push(event),
            None => return,
        }
    }
}

/// Mark the run starts a client shows inside their finish entry: reviews, so
/// the list does not double. `every` restores pairing all of them.
pub(crate) fn mark_folded_run_starts(events: &mut [WorkItemHistoryEvent], every: bool) {
    for event in events {
        let review = matches!(
            event.metadata.get("execution_kind").and_then(Value::as_str),
            Some("pr_review" | "pr_review_guide")
        );
        if event.kind == WorkItemHistoryEventKind::RunStarted && (every || review) {
            event.metadata.insert("folds_into_finish".into(), json!(true));
        }
    }
}

/// The worker's publication of `head`, if one was recorded.
pub(crate) fn publication_of<'a>(rows: &'a [HistoryAuditRow], head: &str) -> Option<&'a HistoryAuditRow> {
    rows.iter().find(|row| {
        row.property == "pr_head_published"
            && row
                .new_value
                .as_deref()
                .is_some_and(|sha| sha.len() >= 7 && (head.starts_with(sha) || sha.starts_with(head)))
    })
}
