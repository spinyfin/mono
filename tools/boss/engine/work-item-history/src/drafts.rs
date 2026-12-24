//! Wording for a PR's draft lifecycle.

use boss_engine_storage_values::work_item_history::HistoryAuditRow;
use boss_protocol::WorkItemHistoryEventKind;

/// Audit properties and basis written by the engine's work database.
pub(crate) const CREATED: &str = "pr_draft_created";
pub(crate) const PUBLISHED: &str = "pr_draft_published";
pub(crate) const RETURNED: &str = "pr_draft_returned";
const OBSERVED_BASIS: &str = "draft_publication_observed";

pub(crate) fn was_drafted(rows: &[HistoryAuditRow], pr_url: &str) -> bool {
    rows.iter()
        .any(|row| row.property == CREATED && row.new_value.as_deref() == Some(pr_url))
}

/// Whether `row` is the first binding of a PR that was opened as a draft.
pub(crate) fn is_drafted_binding(row: &HistoryAuditRow, rows: &[HistoryAuditRow]) -> bool {
    row.property == "pr_url"
        && row.old_value.is_none()
        && row.new_value.as_deref().is_some_and(|url| was_drafted(rows, url))
}

/// The kind and title for a draft lifecycle row about the PR named `label`.
pub(crate) fn describe(row: &HistoryAuditRow, label: &str) -> (WorkItemHistoryEventKind, String) {
    let (kind, verb) = match row.property.as_str() {
        CREATED => (WorkItemHistoryEventKind::PrDrafted, "drafted"),
        PUBLISHED => (WorkItemHistoryEventKind::PrPublished, "published"),
        _ => (WorkItemHistoryEventKind::PrReturnedToDraft, "returned to draft"),
    };
    let place = if on_github(row) { " on GitHub" } else { "" };
    (kind, format!("Pull request {verb}{place}: {label}"))
}

/// Whether someone other than the engine made the change.
pub(crate) fn on_github(row: &HistoryAuditRow) -> bool {
    row.basis == OBSERVED_BASIS
}
