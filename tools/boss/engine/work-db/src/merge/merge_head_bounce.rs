//! Recover a stale approval only from a continuous chain of engine publications.
use crate::*;
use boss_protocol::{MergeHeadBounce, MergeIntent};

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    if !crate::schema_init::table_has_column(conn, "merge_intents", "head_bounce")? {
        conn.execute_batch("ALTER TABLE merge_intents ADD COLUMN head_bounce TEXT")?;
    }
    crate::merge_intent::migrate_retry_display(conn)
}

fn automatic_chain(conn: &Connection, intent: &MergeIntent, head: &str) -> Result<bool> {
    let Some(approved) = intent.approved_head_sha.as_deref() else {
        return Ok(false);
    };
    let automatic_origin: bool = conn.query_row(
        "SELECT origin = 'automatic' FROM merge_intents WHERE id = ?1",
        [&intent.id],
        |row| row.get(0),
    )?;
    if automatic_origin || approved == head || head.is_empty() {
        return Ok(false);
    }
    crate::merge_intent_repair_evidence::run_pushed_head(conn, intent, head)
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Require exact before/after publications connecting the approved head to
    /// this head. A matching author or a repair attempt alone is insufficient.
    pub fn merge_bounce_has_automatic_chain(&self, intent: &MergeIntent, head: &str) -> Result<bool> {
        automatic_chain(&*self.connect()?, intent, head)
    }

    /// Legacy receipts retain their existing scope assessment, rather than
    /// treating a missing historical baseline as evidence of a human edit.
    pub fn merge_bounce_has_legacy_receipt(&self, intent: &MergeIntent, head: &str) -> Result<bool> {
        crate::merge_intent_repair_evidence::legacy_receipt_without_run_baseline(&*self.connect()?, intent, head)
    }

    /// When durable run evidence is off, attempt receipts keep the older
    /// continuation path instead of classifying the head as a human edit.
    pub fn merge_bounce_falls_back_to_attempt_receipt(&self, intent: &MergeIntent, head: &str) -> Result<bool> {
        let conn = self.connect()?;
        if crate::merge_intent_repair_evidence::durable_repair_evidence_enabled(&conn)? {
            return Ok(false);
        }
        crate::merge_intent_continuation::attempt_recorded_head(&conn, intent, head)
    }

    /// Save the cause only while both the request and the observed head still
    /// match. Recheck provenance inside the write transaction after network I/O.
    pub fn record_merge_head_bounce(&self, intent_id: &str, bounce: &MergeHeadBounce) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(intent) = crate::merge_intent::query_intent(&tx, "id = ?1 AND status = 'active'", [intent_id])? else {
            return Ok(false);
        };
        if intent.approved_head_sha.as_deref() != Some(&bounce.approved_head) {
            return Ok(false);
        }
        if bounce.reason != boss_protocol::MergeHeadBounceReason::HumanOrUnknownChanges
            && !automatic_chain(&tx, &intent, &bounce.current_head)?
        {
            return Ok(false);
        }
        if intent.head_bounce.as_ref() == Some(bounce) {
            return Ok(false);
        }
        let encoded = serde_json::to_string(bounce)?;
        let changed = tx.execute(
            "UPDATE merge_intents SET head_bounce = ?2 WHERE id = ?1
                AND (head_bounce IS NULL OR head_bounce != ?2)
                AND EXISTS (
                SELECT 1 FROM tasks t WHERE t.id = merge_intents.work_item_id
                  AND t.pr_url = merge_intents.pr_url AND t.pr_head_sha = ?3
                  AND t.deleted_at IS NULL AND t.parked_at IS NULL)",
            params![intent_id, encoded, bounce.current_head],
        )?;
        let mut pending = PendingEvents::new();
        if changed > 0 {
            crate::board_notifications::stage_task_board_change(&mut pending, &tx, &intent.work_item_id)?;
        }
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(changed > 0)
    }

    /// GitHub ancestry comparison is due now: not in backoff and not exhausted.
    pub fn merge_bounce_classify_due(&self, intent_id: &str, head: &str) -> Result<bool> {
        Ok(self.connect()?.query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM merge_intent_review_attempts
             WHERE intent_id = ?1 AND head_sha = ?2 AND error_class = 'head_bounce_classify'
               AND (attempts >= 4 OR last_attempt > unixepoch() - 60 * min(attempts, 15)))",
            params![intent_id, head],
            |row| row.get(0),
        )?)
    }

    /// Four failed pinned-ancestry comparisons on this head.
    pub fn merge_bounce_classify_exhausted(&self, intent_id: &str, head: &str) -> Result<bool> {
        Ok(self.connect()?.query_row(
            "SELECT EXISTS(SELECT 1 FROM merge_intent_review_attempts
             WHERE intent_id = ?1 AND head_sha = ?2 AND error_class = 'head_bounce_classify'
               AND attempts >= 4)",
            params![intent_id, head],
            |row| row.get(0),
        )?)
    }

    /// Count a failed GitHub ancestry comparison and start backoff.
    pub fn record_merge_bounce_classify_failure(&self, intent_id: &str, head: &str, detail: &str) -> Result<i64> {
        Ok(self.connect()?.query_row(
            "INSERT INTO merge_intent_review_attempts(intent_id, head_sha, attempts, last_attempt, error_class, detail)
             VALUES (?1, ?2, 1, unixepoch(), 'head_bounce_classify', ?3)
             ON CONFLICT(intent_id, head_sha) DO UPDATE
             SET attempts = CASE WHEN error_class = 'head_bounce_classify' THEN attempts + 1 ELSE 1 END,
                 last_attempt = unixepoch(),
                 error_class = 'head_bounce_classify',
                 detail = ?3
             RETURNING attempts",
            params![intent_id, head, detail],
            |row| row.get(0),
        )?)
    }

    /// Drop a classify-failure row so later semantic review starts a fresh allowance.
    pub fn clear_merge_bounce_classify(&self, intent_id: &str, head: &str) -> Result<()> {
        self.connect()?.execute(
            "DELETE FROM merge_intent_review_attempts
             WHERE intent_id = ?1 AND head_sha = ?2 AND error_class = 'head_bounce_classify'",
            params![intent_id, head],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn merge_head_bounce_upgrade_restores_projection_and_is_idempotent() {
        let (_dir, db) = crate::test_support::open_db();
        let path = db.path().to_path_buf();
        {
            let conn = db.connect().unwrap();
            conn.execute_batch(
                "DROP VIEW card_merge_intents;
                ALTER TABLE merge_intents DROP COLUMN head_bounce;
                DELETE FROM schema_migrations WHERE id = '20261218_1800_merge_head_bounce';",
            )
            .unwrap();
            crate::merge_intent::migrate_retry_display(&conn).unwrap();
        }
        drop(db);
        for _ in 0..2 {
            let upgraded = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
            let conn = upgraded.connect().unwrap();
            assert!(crate::schema_init::table_has_column(&conn, "merge_intents", "head_bounce").unwrap());
            conn.prepare("SELECT json_extract(view_json, '$.head_bounce') FROM card_merge_intents")
                .unwrap();
        }
    }
}
