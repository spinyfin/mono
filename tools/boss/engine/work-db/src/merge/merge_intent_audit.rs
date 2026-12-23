//! Merge lifecycle observations in the existing, unpruned task-field ledger.
//! Triggers observe writes; they never change merge decisions or card state.
use crate::*;
use boss_engine_storage_values::merge_ledger::MergeLedgerEvent;

pub(crate) const MIGRATION_ID: &str = "20261203_1757_merge_intent_audit";

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS merge_intent_audit_cursor (
            singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
            audit_id INTEGER NOT NULL
         );
         INSERT OR IGNORE INTO merge_intent_audit_cursor VALUES (1, 0);
         CREATE INDEX IF NOT EXISTS merge_intent_audit_pending ON task_status_audit(id)
            WHERE property = 'merge_intent';",
    )?;
    for spec in LIFECYCLE_TRIGGER_SPECS {
        install_one_lifecycle_trigger(conn, spec, false)?;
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

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct LifecycleTriggerSpec {
    name: &'static str,
    table: &'static str,
    operation: &'static str,
    condition: &'static str,
    event: &'static str,
    reason: &'static str,
    head: &'static str,
    path: &'static str,
}

const LIFECYCLE_TRIGGER_SPECS: &[LifecycleTriggerSpec] = &[
    LifecycleTriggerSpec {
        name: "accepted",
        table: "merge_intents",
        operation: "INSERT",
        condition: "1",
        event: "'accepted'",
        reason: "NEW.status",
        head: "NEW.approved_head_sha",
        path: "'record_merge_intent_in_tx'",
    },
    LifecycleTriggerSpec {
        name: "ended",
        table: "merge_intents",
        operation: "UPDATE",
        condition: "NEW.status IS NOT OLD.status AND NEW.status != 'active'",
        event: "CASE WHEN NEW.status = 'merged' THEN 'merged' ELSE 'cleared' END",
        reason: "COALESCE(NEW.reason, NEW.status)",
        head: "COALESCE(NEW.decided_head_sha, (SELECT pr_head_sha FROM tasks WHERE id = NEW.work_item_id), NEW.approved_head_sha)",
        path: "CASE WHEN NEW.reason = 'new_request' THEN 'record_merge_intent_in_tx' WHEN NEW.reason = 'non_remediation_revision' THEN 'merge_intents_end_on_revision' WHEN NEW.reason IN ('task_deleted', 'pr_rebound', 'task_finished', 'moved_out_of_review', 'parked', 'changes_requested', 'blocked') THEN 'merge_intents_follow_task' ELSE 'end_merge_intent' END",
    },
    LifecycleTriggerSpec {
        name: "waiting",
        table: "merge_intents",
        operation: "UPDATE",
        condition: "NEW.status = 'active' AND NEW.reason = 'waiting_for_checks' AND NEW.reason IS NOT OLD.reason",
        event: "'deferred'",
        reason: "NEW.reason",
        head: "NEW.approved_head_sha",
        path: "'record_waiting_merge_intent'",
    },
    LifecycleTriggerSpec {
        name: "dequeued",
        table: "merge_intents",
        operation: "UPDATE",
        condition: "NEW.last_dequeue_at IS NOT OLD.last_dequeue_at",
        event: "'dequeued'",
        reason: "NEW.last_dequeue_reason",
        head: "(SELECT pr_head_sha FROM tasks WHERE id = NEW.work_item_id)",
        path: "'note_merge_intent_left_queue'",
    },
    LifecycleTriggerSpec {
        name: "github_submitted",
        table: "github_merge_intents",
        operation: "INSERT",
        condition: "1",
        event: "'enqueued'",
        reason: "'github_accepted'",
        head: "NEW.head_sha",
        path: "'record_github_merge_intent_in_tx'",
    },
    LifecycleTriggerSpec {
        name: "github_outcome",
        table: "github_merge_intents",
        operation: "UPDATE",
        condition: "NEW.status IS NOT OLD.status",
        event: "CASE WHEN NEW.status = 'merged' THEN 'merged' WHEN NEW.status = 'dequeued' THEN 'dequeued' ELSE 'attempt_ended' END",
        reason: "NEW.status",
        head: "COALESCE((SELECT pr_head_sha FROM tasks WHERE id = NEW.work_item_id), NEW.head_sha)",
        path: "'github_merge_intents.status'",
    },
    LifecycleTriggerSpec {
        name: "trunk_recorded",
        table: "trunk_merge_intents",
        operation: "INSERT",
        condition: "1",
        event: "'attempt_recorded'",
        reason: "COALESCE(NEW.last_trunk_state, 'trunk_submission_pending')",
        head: "(SELECT pr_head_sha FROM tasks WHERE id = NEW.work_item_id)",
        path: "'insert_trunk_merge_intent'",
    },
    LifecycleTriggerSpec {
        name: "trunk_resubmitted",
        table: "trunk_merge_intents",
        operation: "UPDATE",
        condition: "NEW.submit_count > OLD.submit_count",
        event: "'enqueued'",
        reason: "'trunk_resubmitted'",
        head: "(SELECT pr_head_sha FROM tasks WHERE id = NEW.work_item_id)",
        path: "'record_trunk_merge_intent_resubmit'",
    },
    LifecycleTriggerSpec {
        name: "trunk_state",
        table: "trunk_merge_intents",
        operation: "UPDATE",
        condition: "NEW.last_trunk_state IS NOT OLD.last_trunk_state",
        event: "'queue_state'",
        reason: "NEW.last_trunk_state",
        head: "(SELECT pr_head_sha FROM tasks WHERE id = NEW.work_item_id)",
        path: "'record_trunk_merge_intent_state'",
    },
    LifecycleTriggerSpec {
        name: "trunk_outcome",
        table: "trunk_merge_intents",
        operation: "UPDATE",
        condition: "NEW.status IS NOT OLD.status",
        event: "CASE WHEN NEW.status = 'merged' THEN 'merged' ELSE 'attempt_ended' END",
        reason: "NEW.status",
        head: "(SELECT pr_head_sha FROM tasks WHERE id = NEW.work_item_id)",
        path: "'retire_trunk_merge_intent'",
    },
];

fn install_one_lifecycle_trigger(conn: &Connection, spec: &LifecycleTriggerSpec, with_provenance: bool) -> Result<()> {
    let detail = if spec.table == "merge_intents" {
        "CASE WHEN NEW.reason = 'new_request' THEN 'A newer merge request replaced this request.' ELSE NEW.detail END"
    } else {
        "NULL"
    };
    let origin = if spec.table == "merge_intents" {
        "NEW.origin"
    } else {
        "(SELECT origin FROM merge_intents WHERE work_item_id = NEW.work_item_id AND pr_url = NEW.pr_url ORDER BY (status = 'active') DESC, CAST(created_at AS INTEGER) DESC, rowid DESC LIMIT 1)"
    };
    let decision_id = if spec.table == "merge_intents" {
        "NEW.decision_id"
    } else {
        "(SELECT decision_id FROM merge_intents WHERE work_item_id = NEW.work_item_id AND pr_url = NEW.pr_url ORDER BY (status = 'active') DESC, CAST(created_at AS INTEGER) DESC, rowid DESC LIMIT 1)"
    };
    let payload = if with_provenance {
        format!(
            "json_object('event', {event}, 'intent_id', NEW.id, 'pr_url', NEW.pr_url,
                        'head_sha', {head}, 'surface', 'engine_internal',
                        'origin', {origin}, 'decision_id', {decision_id},
                        'policy_digest', (SELECT policy_digest FROM auto_merge_decisions WHERE id = {decision_id}))",
            event = spec.event,
            head = spec.head,
        )
    } else {
        format!(
            "json_object('event', {event}, 'intent_id', NEW.id, 'pr_url', NEW.pr_url,
                        'head_sha', {head}, 'surface', 'engine_internal')",
            event = spec.event,
            head = spec.head,
        )
    };
    conn.execute_batch(&format!(
        "CREATE TRIGGER IF NOT EXISTS merge_lifecycle_{name} AFTER {operation} ON {table}
         WHEN {condition} BEGIN
         INSERT INTO task_status_audit
            (work_item_id, property, new_value, actor, changed_at, basis, reason_code, detail)
         VALUES (NEW.work_item_id, 'merge_intent', {payload},
            COALESCE((SELECT actor FROM task_status_audit_context), 'engine'),
            strftime('%s', 'now'),
            COALESCE((SELECT basis FROM task_status_audit_context), {path}), {reason}, {detail});
         END;",
        name = spec.name,
        operation = spec.operation,
        table = spec.table,
        condition = spec.condition,
        path = spec.path,
        reason = spec.reason,
    ))?;
    Ok(())
}

/// Recreate lifecycle observers after origin and decision columns exist.
pub(crate) fn install_lifecycle_triggers_with_provenance(conn: &Connection) -> Result<()> {
    drop_lifecycle_triggers(conn)?;
    for spec in LIFECYCLE_TRIGGER_SPECS {
        install_one_lifecycle_trigger(conn, spec, true)?;
    }
    Ok(())
}

pub(crate) fn drop_lifecycle_triggers(conn: &Connection) -> Result<()> {
    let names: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'trigger' AND name LIKE 'merge_lifecycle_%'")?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for name in names {
        conn.execute_batch(&format!("DROP TRIGGER {name}"))?;
    }
    Ok(())
}

/// Fixtures that reconstruct the pre-ledger schema must remove its observers too.
#[cfg(test)]
pub(crate) fn drop_for_upgrade_test(conn: &Connection) {
    drop_lifecycle_triggers(conn).unwrap();
    conn.execute_batch("DROP TABLE merge_intent_audit_cursor; DROP INDEX merge_intent_audit_pending;")
        .unwrap();
    conn.execute("DELETE FROM schema_migrations WHERE id = ?1", [MIGRATION_ID])
        .unwrap();
}

impl WorkDb {
    /// Best-effort observation: failures must not alter merge handling.
    #[track_caller]
    pub fn observe_merge_lifecycle(&self, work_item_id: &str, event: MergeLedgerEvent, reason: &str) {
        self.observe_merge_lifecycle_detail(work_item_id, event, reason, None);
    }

    #[track_caller]
    pub fn observe_merge_lifecycle_detail(
        &self,
        work_item_id: &str,
        event: MergeLedgerEvent,
        reason: &str,
        detail: Option<&str>,
    ) {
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
                event = event.as_str(),
                "could not record merge lifecycle observation"
            );
        }
    }

    /// Best-effort direct-merge attempt failure observation: writes the
    /// `attempt_failed` audit row and publishes
    /// [`boss_event_bus::Event::DirectMergeAttemptFailed`] after commit.
    #[track_caller]
    pub fn observe_direct_merge_attempt_failed(
        &self,
        work_item_id: &str,
        pr_url: &str,
        reason_code: &str,
        classification: &str,
        detail: Option<&str>,
        head_sha: Option<&str>,
    ) {
        let caller = std::panic::Location::caller();
        let path = format!("{}:{}", caller.file(), caller.line());
        if let Err(err) = self.record_direct_merge_attempt_failed(
            (work_item_id, pr_url),
            (reason_code, classification),
            ("engine", "engine_internal", &path),
            (detail, head_sha),
        ) {
            tracing::warn!(
                ?err,
                work_item_id,
                pr_url,
                classification,
                "could not record direct-merge attempt failure observation"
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
        event: MergeLedgerEvent,
        reason: &str,
        attribution: (&str, &str, &str),
    ) -> Result<()> {
        self.record_merge_observation_detail(work_item_id, event, reason, attribution, None, None)
    }

    pub fn record_merge_observation_detail(
        &self,
        work_item_id: &str,
        event: MergeLedgerEvent,
        reason: &str,
        attribution: (&str, &str, &str),
        detail: Option<&str>,
        head_sha: Option<&str>,
    ) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        insert_merge_observation(
            &tx,
            work_item_id,
            (event, reason),
            attribution,
            (detail, head_sha),
            (None, None),
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Record a direct-merge attempt failure in `task_status_audit` and
    /// publish [`boss_event_bus::Event::DirectMergeAttemptFailed`] only after
    /// the transaction commits.
    pub fn record_direct_merge_attempt_failed(
        &self,
        (work_item_id, pr_url): (&str, &str),
        (reason_code, classification): (&str, &str),
        (actor, surface, path): (&str, &str, &str),
        (detail, head_sha): (Option<&str>, Option<&str>),
    ) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let inserted = insert_merge_observation(
            &tx,
            work_item_id,
            (MergeLedgerEvent::AttemptFailed, reason_code),
            (actor, surface, path),
            (detail, head_sha),
            (Some(pr_url), Some(classification)),
        )?;
        let mut pending = PendingEvents::new();
        if inserted > 0 {
            pending.push(boss_event_bus::Event::DirectMergeAttemptFailed {
                work_item_id: work_item_id.to_owned(),
                pr_url: pr_url.to_owned(),
                classification: classification.to_owned(),
                head_sha: head_sha.map(str::to_owned),
            });
        }
        commit_and_publish(tx, pending, self.event_bus())?;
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
            .and_then(boss_engine_utils::iso8601::try_format_epoch_iso8601)
            .unwrap_or(value)
    })
}

#[cfg(test)]
mod event_name_tests {
    use super::*;

    /// Names written by SQL never pass through the typed writers, so every
    /// value a trigger's `event` expression can produce must parse.
    #[test]
    fn every_trigger_event_name_has_a_history_mapping() {
        for spec in LIFECYCLE_TRIGGER_SPECS {
            let results: Vec<&str> = if spec.event.starts_with('\'') {
                vec![spec.event]
            } else {
                spec.event
                    .split("THEN ")
                    .flat_map(|part| part.split("ELSE "))
                    .skip(1)
                    .filter_map(|part| part.split_whitespace().next())
                    .collect()
            };
            assert!(!results.is_empty(), "{}: no event names found", spec.name);
            for quoted in results {
                let name = quoted.trim_matches('\'');
                assert!(
                    MergeLedgerEvent::parse(name).is_some(),
                    "{}: unmapped {name}",
                    spec.name
                );
            }
        }
    }
}

#[cfg(test)]
#[path = "merge_intent_audit_tests.rs"]
mod tests;

/// One row shape for lifecycle observations, including classified direct failures.
fn insert_merge_observation(
    tx: &rusqlite::Transaction<'_>,
    work_item_id: &str,
    (event, reason): (MergeLedgerEvent, &str),
    (actor, surface, path): (&str, &str, &str),
    (detail, head_sha): (Option<&str>, Option<&str>),
    (pr_url, classification): (Option<&str>, Option<&str>),
) -> Result<usize> {
    Ok(tx.execute(
        "INSERT INTO task_status_audit
            (work_item_id, property, new_value, actor, changed_at, basis, reason_code, detail)
         SELECT id, 'merge_intent',
            json_patch(json_object('event', ?2, 'pr_url', COALESCE(NULLIF(pr_url, ''), ?9),
                        'head_sha', COALESCE(?8, pr_head_sha), 'surface', ?5),
                       CASE WHEN ?10 IS NULL THEN '{}' ELSE json_object('classification', ?10) END),
            ?4, strftime('%s', 'now'), ?6, ?3, ?7
         FROM tasks WHERE id = ?1 AND (?2 NOT IN ('deferred', 'dequeued', 'disarm_failed') OR NOT EXISTS (
            SELECT 1 FROM task_status_audit WHERE id = (
                SELECT MAX(id) FROM task_status_audit WHERE work_item_id = ?1 AND property = 'merge_intent')
            AND json_extract(new_value, '$.event') = ?2 AND reason_code = ?3
            AND json_extract(new_value, '$.head_sha') IS COALESCE(?8, tasks.pr_head_sha)
            AND (?2 != 'disarm_failed' OR IFNULL(detail, '') = IFNULL(?7, ''))))",
        params![
            work_item_id,
            event.as_str(),
            reason,
            actor,
            surface,
            path,
            detail,
            head_sha,
            pr_url,
            classification
        ],
    )?)
}
