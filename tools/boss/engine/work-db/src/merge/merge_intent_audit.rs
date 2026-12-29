//! Merge lifecycle observations in the existing, unpruned task-field ledger.
//! Triggers observe writes; they never change merge decisions or card state.
use crate::*;
use boss_engine_storage_values::merge_ledger::MergeLedgerEvent;

#[cfg(test)]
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
