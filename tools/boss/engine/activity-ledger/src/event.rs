//! The one SQL shape every activity row is inserted with.

use boss_feature_flags::ACTIVITY_EVENTS_FLAG;

use crate::ACTIVITY_BASIS;

/// Current time in the ledger's format.
pub(crate) const NOW: &str = "strftime('%s','now')";

/// Whoever the writing transaction declared, else the engine.
pub(crate) const CONTEXT_ACTOR: &str = "COALESCE((SELECT actor FROM task_status_audit_context), 'engine')";

/// `answered_by` values that close a question without the owner.
pub(crate) const BACKGROUND_ANSWERERS: &str = "('dependency_edge', 'bg_coordinator')";

/// SQL that is true unless the kill switch was turned off.
pub(crate) fn enabled() -> String {
    format!("COALESCE((SELECT value FROM metadata WHERE key = '{ACTIVITY_EVENTS_FLAG}'), 'true') <> 'false'")
}

/// One event to insert. Every field except `property` and `reason` is a SQL
/// expression. Column references must be qualified, because `once` is also
/// evaluated inside a subquery over the ledger.
#[derive(bon::Builder)]
pub(crate) struct Event<'a> {
    pub property: &'a str,
    pub reason: &'a str,
    pub work_item_id: &'a str,
    pub new_value: &'a str,
    pub actor: &'a str,
    pub changed_at: &'a str,
    /// Uniquely names this event for all time.
    pub once: &'a str,
    /// Further `json_object` key/value pairs, starting with a comma.
    pub detail: &'a str,
    /// Optional `FROM` clause, then a mandatory `WHERE` clause.
    pub source: &'a str,
}

impl Event<'_> {
    /// `NOT EXISTS` keeps the statement free of conflicts, so a triggering
    /// statement's own `OR REPLACE` cannot rewrite an event; `OR IGNORE`
    /// covers two source rows naming the same event in one backfill pass.
    pub(crate) fn insert_sql(&self) -> String {
        let Event {
            property,
            reason,
            work_item_id,
            new_value,
            actor,
            changed_at,
            once,
            detail,
            source,
        } = self;
        format!(
            "INSERT OR IGNORE INTO task_status_audit
                 (work_item_id, property, new_value, actor, changed_at, basis, reason_code, detail)
             SELECT {work_item_id}, '{property}', {new_value}, {actor}, {changed_at},
                    '{ACTIVITY_BASIS}', '{reason}', json_object('once', {once}{detail})
             {source}
               AND NOT EXISTS (SELECT 1 FROM task_status_audit
                               WHERE basis = '{ACTIVITY_BASIS}'
                                 AND json_extract(detail, '$.once') = {once});"
        )
    }
}
