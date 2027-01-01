//! One durable requeue allowance per PR head after a GitHub merge-queue CI
//! failure. The first failed queue construction is recorded here before the
//! same head is submitted again; a later failure of that head is repaired
//! normally and keeps both failures' evidence.

use crate::*;

pub const MIGRATION_ID: &str = "20270101_0000_merge_queue_requeues";

pub fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS merge_queue_requeues (
             id                 TEXT PRIMARY KEY,
             work_item_id       TEXT NOT NULL,
             pr_url             TEXT NOT NULL,
             pr_head_sha        TEXT NOT NULL,
             queue_commit_sha   TEXT,
             queue_base_sha     TEXT,
             failed_checks      TEXT NOT NULL,
             event_key          TEXT NOT NULL,
             status             TEXT NOT NULL,
             result_detail      TEXT,
             requeued_at        INTEGER,
             created_at         TEXT NOT NULL,
             updated_at         TEXT NOT NULL,
             UNIQUE (work_item_id, pr_head_sha)
         );
         CREATE INDEX IF NOT EXISTS idx_merge_queue_requeues_work_item
             ON merge_queue_requeues(work_item_id);",
    )?;
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct MergeQueueRequeue {
    pub id: String,
    pub work_item_id: String,
    pub pr_url: String,
    pub pr_head_sha: String,
    pub queue_commit_sha: Option<String>,
    pub queue_base_sha: Option<String>,
    pub failed_checks: String,
    pub event_key: String,
    pub status: String,
    pub result_detail: Option<String>,
    pub requeued_at: Option<i64>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct MergeQueueRequeueInsertInput {
    pub work_item_id: String,
    pub pr_url: String,
    pub pr_head_sha: String,
    pub queue_commit_sha: Option<String>,
    pub queue_base_sha: Option<String>,
    pub failed_checks: String,
    /// Identity of the dequeue observation. Repeated observations of the
    /// same event share this key and never enqueue twice.
    pub event_key: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeQueueRequeueClaim {
    Claimed(MergeQueueRequeue),
    Existing(MergeQueueRequeue),
}

const COLUMNS: &str = "id, work_item_id, pr_url, pr_head_sha, queue_commit_sha, queue_base_sha,
     failed_checks, event_key, status, result_detail, requeued_at, created_at, updated_at";

fn query_requeue(
    conn: &Connection,
    where_sql: &str,
    params: &[&dyn rusqlite::ToSql],
) -> Result<Option<MergeQueueRequeue>> {
    conn.query_row(
        &format!("SELECT {COLUMNS} FROM merge_queue_requeues WHERE {where_sql}"),
        params,
        |row| {
            Ok(MergeQueueRequeue {
                id: row.get(0)?,
                work_item_id: row.get(1)?,
                pr_url: row.get(2)?,
                pr_head_sha: row.get(3)?,
                queue_commit_sha: row.get(4)?,
                queue_base_sha: row.get(5)?,
                failed_checks: row.get(6)?,
                event_key: row.get(7)?,
                status: row.get(8)?,
                result_detail: row.get(9)?,
                requeued_at: row.get(10)?,
                created_at: row.get(11)?,
                updated_at: row.get(12)?,
            })
        },
    )
    .optional()
    .map_err(Into::into)
}

impl WorkDb {
    /// Atomically claim the one requeue allowance for this PR head. The row is
    /// durable before GitHub is called, so a restart or repeated observation
    /// cannot enqueue the same head a second time.
    pub fn claim_merge_queue_requeue(&self, input: MergeQueueRequeueInsertInput) -> Result<MergeQueueRequeueClaim> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = now_string();
        let id = next_id("mqr");
        let inserted = tx.execute(
            "INSERT OR IGNORE INTO merge_queue_requeues
                (id, work_item_id, pr_url, pr_head_sha, queue_commit_sha, queue_base_sha,
                 failed_checks, event_key, status, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'pending', ?9, ?9)",
            params![
                id,
                input.work_item_id,
                input.pr_url,
                input.pr_head_sha,
                input.queue_commit_sha,
                input.queue_base_sha,
                input.failed_checks,
                input.event_key,
                now,
            ],
        )?;
        let row = query_requeue(
            &tx,
            "work_item_id = ?1 AND pr_head_sha = ?2",
            &[&input.work_item_id, &input.pr_head_sha],
        )?
        .context("merge queue requeue row missing after claim")?;
        tx.commit()?;
        Ok(if inserted == 1 {
            MergeQueueRequeueClaim::Claimed(row)
        } else {
            MergeQueueRequeueClaim::Existing(row)
        })
    }

    pub fn merge_queue_requeue_for_head(
        &self,
        work_item_id: &str,
        pr_head_sha: &str,
    ) -> Result<Option<MergeQueueRequeue>> {
        let conn = self.connect()?;
        query_requeue(
            &conn,
            "work_item_id = ?1 AND pr_head_sha = ?2",
            &[&work_item_id, &pr_head_sha],
        )
    }

    /// The one requeue row still relevant to a live card.
    pub fn merge_queue_requeue_card(&self, work_item_id: &str, pr_head_sha: &str) -> Result<Option<MergeQueueRequeue>> {
        let conn = self.connect()?;
        query_requeue(
            &conn,
            "work_item_id = ?1 AND pr_head_sha = ?2 AND status IN ('requeued', 'failed_again')",
            &[&work_item_id, &pr_head_sha],
        )
    }

    pub fn mark_merge_queue_requeue_requeued(&self, id: &str, requeued_at: i64) -> Result<Option<MergeQueueRequeue>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE merge_queue_requeues
                SET status = 'requeued', requeued_at = ?2, updated_at = ?3
              WHERE id = ?1 AND status = 'pending'",
            params![id, requeued_at, now_string()],
        )?;
        let row = query_requeue(&tx, "id = ?1", &[&id])?;
        tx.commit()?;
        Ok(row)
    }

    pub fn mark_merge_queue_requeue_failed(&self, id: &str, error: &str) -> Result<Option<MergeQueueRequeue>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let detail = serde_json::json!({ "requeue_error": error }).to_string();
        tx.execute(
            "UPDATE merge_queue_requeues
                SET status = 'requeue_failed', result_detail = ?2, updated_at = ?3
              WHERE id = ?1 AND status = 'pending'",
            params![id, detail, now_string()],
        )?;
        let row = query_requeue(&tx, "id = ?1", &[&id])?;
        tx.commit()?;
        Ok(row)
    }

    /// Record that the requeue was held because the request's base is being
    /// updated first. The standing request will submit after the update, so
    /// this is not a failure and must not attract a repair or an attention.
    /// The failed-checks fix obligation is answered by the deferred requeue,
    /// so it is cleared in the same transaction.
    pub fn mark_merge_queue_requeue_held(&self, id: &str, reason: &str) -> Result<Option<MergeQueueRequeue>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let detail = serde_json::json!({ "held": reason }).to_string();
        tx.execute(
            "UPDATE merge_queue_requeues
                SET status = 'held_for_base_update', result_detail = ?2, updated_at = ?3
              WHERE id = ?1 AND status = 'pending'",
            params![id, detail, now_string()],
        )?;
        tx.execute(
            "UPDATE merge_intents SET fix_owed_since = NULL
              WHERE status = 'active'
                AND work_item_id = (SELECT work_item_id FROM merge_queue_requeues WHERE id = ?1)
                AND pr_url = (SELECT pr_url FROM merge_queue_requeues WHERE id = ?1)",
            params![id],
        )?;
        let row = query_requeue(&tx, "id = ?1", &[&id])?;
        tx.commit()?;
        Ok(row)
    }

    /// Record that GitHub accepted the requeue but the standing request ended
    /// while the call was in flight. The merge was disarmed; the row exists so
    /// a replayed dequeue cannot start a repair or mark a live queue entry.
    pub fn mark_merge_queue_requeue_request_ended(&self, id: &str) -> Result<Option<MergeQueueRequeue>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let detail = serde_json::json!({ "request_ended": true }).to_string();
        tx.execute(
            "UPDATE merge_queue_requeues
                SET status = 'request_ended', result_detail = ?2, updated_at = ?3
              WHERE id = ?1 AND status = 'pending'",
            params![id, detail, now_string()],
        )?;
        let row = query_requeue(&tx, "id = ?1", &[&id])?;
        tx.commit()?;
        Ok(row)
    }

    pub fn mark_merge_queue_requeue_failed_again(
        &self,
        id: &str,
        queue_commit_sha: Option<&str>,
        failed_checks: &str,
        event_key: &str,
    ) -> Result<Option<MergeQueueRequeue>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let checks: serde_json::Value = serde_json::from_str(failed_checks).unwrap_or(serde_json::Value::Null);
        let detail = serde_json::json!({
            "later_result": "failed_again",
            "queue_commit_sha": queue_commit_sha,
            "failed_checks": checks,
            "event_key": event_key,
        })
        .to_string();
        tx.execute(
            "UPDATE merge_queue_requeues
                SET status = 'failed_again', result_detail = ?2, updated_at = ?3
              WHERE id = ?1 AND status IN ('pending', 'requeued', 'requeue_failed', 'held_for_base_update')",
            params![id, detail, now_string()],
        )?;
        let row = query_requeue(&tx, "id = ?1", &[&id])?;
        tx.commit()?;
        Ok(row)
    }

    /// Record what became of a requeued head when the PR is observed merged.
    /// The original failure stays on the row; this is the pass half of the
    /// flaky-test evidence.
    pub fn mark_merge_queue_requeue_merged(&self, work_item_id: &str, pr_head_sha: &str) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = now_string();
        let detail = serde_json::json!({ "merged_at": now }).to_string();
        let changed = tx.execute(
            "UPDATE merge_queue_requeues
                SET status = CASE status
                        WHEN 'requeued' THEN 'merged'
                        WHEN 'failed_again' THEN 'merged_after_repair'
                        ELSE status
                    END,
                    result_detail = json_patch(COALESCE(result_detail, '{}'), ?3),
                    updated_at = ?4
              WHERE work_item_id = ?1 AND pr_head_sha = ?2
                AND status IN ('requeued', 'failed_again')",
            params![work_item_id, pr_head_sha, detail, now],
        )?;
        if changed == 0 {
            tx.rollback()?;
            return Ok(false);
        }
        tx.commit()?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(work_item_id: &str, head: &str, event: &str) -> MergeQueueRequeueInsertInput {
        MergeQueueRequeueInsertInput {
            work_item_id: work_item_id.into(),
            pr_url: "https://github.com/foo/bar/pull/1".into(),
            pr_head_sha: head.into(),
            queue_commit_sha: Some(format!("queue-{event}")),
            queue_base_sha: Some("base".into()),
            failed_checks: r#"[{"name":"ci/test","conclusion":"FAILURE"}]"#.into(),
            event_key: event.into(),
        }
    }

    #[test]
    fn one_claim_per_head_and_result_survives() {
        let (_dir, db) = crate::test_support::open_db();
        let claimed = db.claim_merge_queue_requeue(input("w", "h", "one")).unwrap();
        assert!(matches!(claimed, MergeQueueRequeueClaim::Claimed(_)));
        let existing = db.claim_merge_queue_requeue(input("w", "h", "two")).unwrap();
        assert!(matches!(existing, MergeQueueRequeueClaim::Existing(_)));
        assert!(matches!(
            db.claim_merge_queue_requeue(input("w", "other", "two")).unwrap(),
            MergeQueueRequeueClaim::Claimed(_)
        ));
        let row = db
            .mark_merge_queue_requeue_requeued(
                match &claimed {
                    MergeQueueRequeueClaim::Claimed(row) => &row.id,
                    _ => unreachable!(),
                },
                123,
            )
            .unwrap()
            .unwrap();
        assert_eq!(row.status, "requeued");
        assert_eq!(row.requeued_at, Some(123));
        assert!(db.mark_merge_queue_requeue_merged("w", "h").unwrap());
        let row = db.merge_queue_requeue_for_head("w", "h").unwrap().unwrap();
        assert_eq!(row.status, "merged");
        assert!(row.failed_checks.contains("ci/test"));
        assert_eq!(row.queue_commit_sha.as_deref(), Some("queue-one"));
    }
}
