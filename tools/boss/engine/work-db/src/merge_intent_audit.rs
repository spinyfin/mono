//! Merge lifecycle observations in the existing, unpruned task-field ledger.
//! Triggers observe writes; they never change merge decisions or card state.
use super::*;

pub(super) const MIGRATION_ID: &str = "20261203_1757_merge_intent_audit";

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS merge_intent_audit_cursor (
            singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
            audit_id INTEGER NOT NULL
         );
         INSERT OR IGNORE INTO merge_intent_audit_cursor VALUES (1, 0);
         CREATE INDEX IF NOT EXISTS merge_intent_audit_pending ON task_status_audit(id)
            WHERE property = 'merge_intent';",
    )?;
    for (name, table, operation, condition, event, reason, head, path) in [
        (
            "accepted",
            "merge_intents",
            "INSERT",
            "1",
            "'accepted'",
            "NEW.status",
            "NEW.approved_head_sha",
            "'record_merge_intent_in_tx'",
        ),
        (
            "ended",
            "merge_intents",
            "UPDATE",
            "NEW.status IS NOT OLD.status AND NEW.status != 'active'",
            "CASE WHEN NEW.status = 'merged' THEN 'merged' ELSE 'cleared' END",
            "COALESCE(NEW.reason, NEW.status)",
            "COALESCE(NEW.decided_head_sha, (SELECT pr_head_sha FROM tasks WHERE id = NEW.work_item_id), NEW.approved_head_sha)",
            "CASE WHEN NEW.reason = 'new_request' THEN 'record_merge_intent_in_tx' WHEN NEW.reason = 'non_remediation_revision' THEN 'merge_intents_end_on_revision' WHEN NEW.reason IN ('task_deleted', 'pr_rebound', 'task_finished', 'moved_out_of_review', 'parked', 'changes_requested', 'blocked') THEN 'merge_intents_follow_task' ELSE 'end_merge_intent' END",
        ),
        (
            "waiting",
            "merge_intents",
            "UPDATE",
            "NEW.status = 'active' AND NEW.reason = 'waiting_for_checks' AND NEW.reason IS NOT OLD.reason",
            "'deferred'",
            "NEW.reason",
            "NEW.approved_head_sha",
            "'record_waiting_merge_intent'",
        ),
        (
            "dequeued",
            "merge_intents",
            "UPDATE",
            "NEW.last_dequeue_at IS NOT OLD.last_dequeue_at",
            "'dequeued'",
            "NEW.last_dequeue_reason",
            "(SELECT pr_head_sha FROM tasks WHERE id = NEW.work_item_id)",
            "'note_merge_intent_left_queue'",
        ),
        (
            "github_submitted",
            "github_merge_intents",
            "INSERT",
            "1",
            "'enqueued'",
            "'github_accepted'",
            "NEW.head_sha",
            "'record_github_merge_intent_in_tx'",
        ),
        (
            "github_outcome",
            "github_merge_intents",
            "UPDATE",
            "NEW.status IS NOT OLD.status",
            "CASE WHEN NEW.status = 'merged' THEN 'merged' WHEN NEW.status = 'dequeued' THEN 'dequeued' ELSE 'attempt_ended' END",
            "NEW.status",
            "COALESCE((SELECT pr_head_sha FROM tasks WHERE id = NEW.work_item_id), NEW.head_sha)",
            "'github_merge_intents.status'",
        ),
        (
            "trunk_recorded",
            "trunk_merge_intents",
            "INSERT",
            "1",
            "'attempt_recorded'",
            "COALESCE(NEW.last_trunk_state, 'trunk_submission_pending')",
            "(SELECT pr_head_sha FROM tasks WHERE id = NEW.work_item_id)",
            "'insert_trunk_merge_intent'",
        ),
        (
            "trunk_resubmitted",
            "trunk_merge_intents",
            "UPDATE",
            "NEW.submit_count > OLD.submit_count",
            "'enqueued'",
            "'trunk_resubmitted'",
            "(SELECT pr_head_sha FROM tasks WHERE id = NEW.work_item_id)",
            "'record_trunk_merge_intent_resubmit'",
        ),
        (
            "trunk_state",
            "trunk_merge_intents",
            "UPDATE",
            "NEW.last_trunk_state IS NOT OLD.last_trunk_state",
            "'queue_state'",
            "NEW.last_trunk_state",
            "(SELECT pr_head_sha FROM tasks WHERE id = NEW.work_item_id)",
            "'record_trunk_merge_intent_state'",
        ),
        (
            "trunk_outcome",
            "trunk_merge_intents",
            "UPDATE",
            "NEW.status IS NOT OLD.status",
            "CASE WHEN NEW.status = 'merged' THEN 'merged' ELSE 'attempt_ended' END",
            "NEW.status",
            "(SELECT pr_head_sha FROM tasks WHERE id = NEW.work_item_id)",
            "'retire_trunk_merge_intent'",
        ),
    ] {
        let detail = if table == "merge_intents" {
            "CASE WHEN NEW.reason = 'new_request' THEN 'A newer merge request replaced this request.' ELSE NEW.detail END"
        } else {
            "NULL"
        };
        conn.execute_batch(&format!(
            "CREATE TRIGGER IF NOT EXISTS merge_lifecycle_{name} AFTER {operation} ON {table}
             WHEN {condition} BEGIN
             INSERT INTO task_status_audit
                (work_item_id, property, new_value, actor, changed_at, basis, reason_code, detail)
             VALUES (NEW.work_item_id, 'merge_intent',
                json_object('event', {event}, 'intent_id', NEW.id, 'pr_url', NEW.pr_url,
                            'head_sha', {head}, 'surface', 'engine_internal'),
                COALESCE((SELECT actor FROM task_status_audit_context), 'engine'),
                strftime('%s', 'now'),
                COALESCE((SELECT basis FROM task_status_audit_context), {path}), {reason}, {detail});
             END;"
        ))?;
    }
    // Older requests have no recoverable caller or intermediate history. Keep
    // their stored final state visible without inventing lifecycle events.
    conn.execute_batch(
        "INSERT INTO task_status_audit
            (work_item_id, property, new_value, actor, changed_at, basis, reason_code, detail, age_is_lower_bound)
         SELECT work_item_id, 'merge_intent',
            json_object('event', 'historical_state', 'intent_id', id, 'pr_url', pr_url,
                        'head_sha', COALESCE(decided_head_sha, approved_head_sha),
                        'surface', 'unknown', 'status', status),
            'unknown', CAST(CAST(COALESCE(ended_at, created_at) AS INTEGER) AS TEXT),
            'merge_intent_audit::migrate', reason, detail, 1
         FROM merge_intents mi WHERE NOT EXISTS (
            SELECT 1 FROM task_status_audit a WHERE a.work_item_id = mi.work_item_id
            AND a.property = 'merge_intent' AND json_extract(a.new_value, '$.intent_id') = mi.id)
         ORDER BY CAST(COALESCE(ended_at, created_at) AS INTEGER), id;",
    )?;
    Ok(())
}

/// Fixtures that reconstruct the pre-ledger schema must remove its observers too.
#[cfg(test)]
pub(crate) fn drop_for_upgrade_test(conn: &Connection) {
    let names: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'trigger' AND name LIKE 'merge_lifecycle_%'")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    for name in names {
        conn.execute_batch(&format!("DROP TRIGGER {name}")).unwrap();
    }
    conn.execute_batch("DROP TABLE merge_intent_audit_cursor; DROP INDEX merge_intent_audit_pending;")
        .unwrap();
    conn.execute("DELETE FROM schema_migrations WHERE id = ?1", [MIGRATION_ID])
        .unwrap();
}

impl WorkDb {
    /// Best-effort observation: failures must not alter merge handling.
    #[track_caller]
    pub fn observe_merge_lifecycle(&self, work_item_id: &str, event: &str, reason: &str) {
        self.observe_merge_lifecycle_detail(work_item_id, event, reason, None);
    }

    #[track_caller]
    pub fn observe_merge_lifecycle_detail(&self, work_item_id: &str, event: &str, reason: &str, detail: Option<&str>) {
        let caller = std::panic::Location::caller();
        let path = format!("{}:{}", caller.file(), caller.line());
        if let Err(err) = self.record_merge_observation_detail(
            work_item_id,
            event,
            reason,
            ("engine", "engine_internal", &path),
            detail,
            None,
        ) {
            tracing::warn!(
                ?err,
                work_item_id,
                event,
                "could not record merge lifecycle observation"
            );
        }
    }
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Record an observation without altering the request. Consecutive identical
    /// deferrals, dequeues, and disarm failures (same detail) are coalesced;
    /// separate clicks and attempts are always retained.
    pub fn record_merge_observation(
        &self,
        work_item_id: &str,
        event: &str,
        reason: &str,
        attribution: (&str, &str, &str),
    ) -> Result<()> {
        self.record_merge_observation_detail(work_item_id, event, reason, attribution, None, None)
    }

    pub fn record_merge_observation_detail(
        &self,
        work_item_id: &str,
        event: &str,
        reason: &str,
        attribution: (&str, &str, &str),
        detail: Option<&str>,
        head_sha: Option<&str>,
    ) -> Result<()> {
        let (actor, surface, path) = attribution;
        let conn = self.connect()?;
        conn.execute(
            "INSERT INTO task_status_audit
                (work_item_id, property, new_value, actor, changed_at, basis, reason_code, detail)
             SELECT id, 'merge_intent',
                json_object('event', ?2, 'pr_url', pr_url, 'head_sha', COALESCE(?8, pr_head_sha),
                            'surface', ?5), ?4, strftime('%s', 'now'), ?6, ?3, ?7
             FROM tasks WHERE id = ?1 AND (?2 NOT IN ('deferred', 'dequeued', 'disarm_failed') OR NOT EXISTS (
                SELECT 1 FROM task_status_audit WHERE id = (
                    SELECT MAX(id) FROM task_status_audit WHERE work_item_id = ?1 AND property = 'merge_intent')
                AND json_extract(new_value, '$.event') = ?2 AND reason_code = ?3
                AND json_extract(new_value, '$.head_sha') IS COALESCE(?8, tasks.pr_head_sha)
                AND (?2 != 'disarm_failed' OR IFNULL(detail, '') = IFNULL(?7, ''))))",
            params![work_item_id, event, reason, actor, surface, path, detail, head_sha],
        )?;
        Ok(())
    }

    /// Drain committed rows to the forensic log. The cursor survives restart.
    /// A crash after emission but before cursor commit can repeat an audit_id.
    pub fn emit_merge_intent_audit(&self, mut emit: impl FnMut(&serde_json::Value) -> Result<()>) -> Result<()> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT id, work_item_id, new_value, actor, changed_at, basis, reason_code, detail
             FROM task_status_audit WHERE property = 'merge_intent'
             AND id > (SELECT audit_id FROM merge_intent_audit_cursor WHERE singleton = 1)
             ORDER BY id LIMIT 100",
        )?;
        let mut rows = stmt.query([])?;
        let mut batch = Vec::new();
        while let Some(row) = rows.next()? {
            let id: i64 = row.get(0)?;
            let mut event: serde_json::Value = serde_json::from_str(&row.get::<_, String>(2)?)?;
            event["audit_id"] = id.into();
            for (name, index) in [
                ("work_item_id", 1),
                ("actor", 3),
                ("code_path", 5),
                ("reason", 6),
                ("detail", 7),
            ] {
                event[name] = serde_json::to_value(row.get::<_, Option<String>>(index)?)?;
            }
            event["timestamp"] = serde_json::to_value(format_audit_timestamp(row.get::<_, Option<String>>(4)?))?;
            batch.push((id, event));
        }
        drop(rows);
        drop(stmt);
        drop(conn);
        for (_, event) in &batch {
            emit(event)?;
        }
        if let Some((id, _)) = batch.last() {
            let conn = self.connect()?;
            conn.execute(
                "UPDATE merge_intent_audit_cursor SET audit_id = ?1 WHERE singleton = 1 AND audit_id < ?1",
                [id],
            )?;
        }
        Ok(())
    }
}

/// Convert the ledger's decimal Unix epoch-seconds `changed_at` to RFC 3339
/// UTC for emitted forensic-log events, passing through any non-numeric value.
fn format_audit_timestamp(raw: Option<String>) -> Option<String> {
    raw.map(|value| {
        value
            .parse::<i64>()
            .ok()
            .and_then(|secs| chrono::DateTime::<chrono::Utc>::from_timestamp(secs, 0))
            .map(|dt| dt.format("%Y-%m-%dT%H:%M:%SZ").to_string())
            .unwrap_or(value)
    })
}

#[cfg(test)]
#[path = "merge_intent_audit_tests.rs"]
mod tests;
