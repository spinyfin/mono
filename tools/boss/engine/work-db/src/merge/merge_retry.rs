//! Durable, bounded GitHub merge retries, owned by the standing request.
use crate::WorkDb;
use anyhow::Result;
use boss_backoff::exponential_delay;
use rusqlite::{Connection, OptionalExtension, params};
use std::time::Duration;

pub(crate) const MIGRATION_ID: &str = "20261213_2200_merge_github_retries";

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS merge_github_retries (
        intent_id TEXT PRIMARY KEY REFERENCES merge_intents(id) ON DELETE CASCADE,
        failures INTEGER NOT NULL, next_retry_at INTEGER NOT NULL
    )",
    )?;
    Ok(())
}

impl WorkDb {
    /// The caller's ordinary merge sweep resumes only once this deadline passes.
    pub fn merge_retry_due(&self, intent_id: &str, now: i64) -> Result<bool> {
        let next: Option<i64> = self
            .connect()?
            .query_row(
                "SELECT next_retry_at FROM merge_github_retries WHERE intent_id = ?1",
                [intent_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(next.is_none_or(|next| now >= next))
    }

    /// Six failed attempts total; 60s exponential delay capped at 15 minutes.
    /// A server deadline is a minimum, never shortened by the backoff cap.
    /// Returns false when exhausted, leaving the caller to pause the request.
    pub fn schedule_github_merge_retry(
        &self,
        intent_id: &str,
        now: i64,
        not_before: i64,
        reason: &str,
    ) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let kept = schedule_github_merge_retry_in_tx(&tx, intent_id, now, not_before, reason)?;
        tx.commit()?;
        Ok(kept)
    }

    /// Drop the "Boss will retry at HH:MM" sentence once that time has passed
    /// and the request is held for another reason (CI, mergeability). Keeps
    /// the failure count so a later GitHub attempt continues the same bound.
    pub fn clear_due_merge_retry_detail(&self, intent_id: &str, now: i64) -> Result<bool> {
        if !self.merge_retry_due(intent_id, now)? {
            return Ok(false);
        }
        let changed = self.connect()?.execute(
            "UPDATE merge_intents SET detail = NULL
             WHERE id = ?1 AND status = 'active'
               AND (detail LIKE '%; Boss will retry at %' OR detail LIKE '%; Boss will retry automatically')",
            [intent_id],
        )?;
        Ok(changed > 0)
    }
}

pub(crate) fn schedule_github_merge_retry_in_tx(
    tx: &Connection,
    intent_id: &str,
    now: i64,
    not_before: i64,
    reason: &str,
) -> Result<bool> {
    let failures: u32 = tx
        .query_row(
            "SELECT failures FROM merge_github_retries WHERE intent_id = ?1",
            [intent_id],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(0)
        + 1;
    let delay = exponential_delay(
        Duration::from_secs(60),
        Duration::from_secs(900),
        failures.saturating_sub(1),
    )
    .as_secs() as i64;
    let next = now.saturating_add(delay).max(not_before);
    tx.execute(
        "INSERT INTO merge_github_retries (intent_id, failures, next_retry_at) VALUES (?1, ?2, ?3)
            ON CONFLICT(intent_id) DO UPDATE SET failures = excluded.failures, next_retry_at = excluded.next_retry_at",
        params![intent_id, failures, next],
    )?;
    if failures >= 6 {
        return Ok(false);
    }
    tx.execute(
        "UPDATE merge_intents SET detail = ?2 WHERE id = ?1 AND status = 'active'",
        params![intent_id, format!("{reason}; Boss will retry automatically")],
    )?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upgrade_localises_existing_retry_details_without_changing_the_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
        let product = crate::test_support::create_test_product_named(&db, "Retry display upgrade");
        let task = crate::test_support::create_test_chore_manual(&db, product.id, "Merge");
        let url = "https://github.com/example/repo/pull/1";
        db.update_work_item(
            &task.id,
            boss_protocol::WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some(url.into()),
                ..Default::default()
            },
        )
        .unwrap();
        let intent = db.record_waiting_merge_intent(&task.id, url, "head").unwrap();
        db.schedule_github_merge_retry(&intent.id, 100, 400, "GitHub rate limit")
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE merge_intents SET detail = 'GitHub rate limit; Boss will retry at 00:06 UTC' WHERE id = ?1",
                [&intent.id],
            )
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "DELETE FROM schema_migrations WHERE id = '20261215_0200_friendly_merge_retry'",
                [],
            )
            .unwrap();
        drop(db);

        let upgraded = crate::test_support::open_with_cached_schema(path).unwrap();
        let intent = upgraded.active_merge_intent(&task.id, url).unwrap().unwrap();
        assert_eq!(
            intent.detail.as_deref(),
            Some("GitHub rate limit; Boss will retry automatically")
        );
        assert_eq!(intent.retry_at, Some(400));
        assert!(!upgraded.merge_retry_due(&intent.id, 399).unwrap());
        assert!(upgraded.merge_retry_due(&intent.id, 400).unwrap());
        let card: String = upgraded
            .connect()
            .unwrap()
            .query_row(
                "SELECT view_json FROM card_merge_intents WHERE work_item_id = ?1",
                [&task.id],
                |row| row.get(0),
            )
            .unwrap();
        let card: serde_json::Value = serde_json::from_str(&card).unwrap();
        assert_eq!(card["retry_at"], 400);
        assert!(!card["detail"].as_str().unwrap().contains("UTC"));
    }

    #[test]
    fn upgrade_installs_retry_storage_without_losing_existing_requests() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
        let product = crate::test_support::create_test_product_named(&db, "Upgrade");
        let task = crate::test_support::create_test_chore_manual(&db, product.id, "Merge");
        let url = "https://github.com/example/repo/pull/1";
        db.update_work_item(
            &task.id,
            boss_protocol::WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some(url.into()),
                ..Default::default()
            },
        )
        .unwrap();
        let intent = db.record_waiting_merge_intent(&task.id, url, "approved-head").unwrap();
        {
            let conn = db.connect().unwrap();
            conn.execute_batch(
                "DROP TABLE merge_github_retries;
                DELETE FROM schema_migrations WHERE id = '20261213_2200_merge_github_retries'",
            )
            .unwrap();
        }
        drop(db);
        let upgraded = crate::test_support::open_with_cached_schema(path).unwrap();
        assert_eq!(
            upgraded.active_merge_intent(&task.id, url).unwrap().unwrap().id,
            intent.id
        );
        assert!(
            upgraded
                .schedule_github_merge_retry(&intent.id, 100, 300, "GitHub rate limit")
                .unwrap()
        );
        assert!(!upgraded.merge_retry_due(&intent.id, 299).unwrap());
        assert!(upgraded.merge_retry_due(&intent.id, 300).unwrap());
        // Legacy upgrades can encounter a named table that already exists.
        // Reapplying the schema must preserve its standing request's deadline.
        migrate(&upgraded.connect().unwrap()).unwrap();
        assert!(!upgraded.merge_retry_due(&intent.id, 299).unwrap());
        assert!(upgraded.merge_retry_due(&intent.id, 300).unwrap());
    }

    #[test]
    fn successful_submission_clears_retry_detail_and_restarts_backoff() {
        for rearm in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let db = crate::test_support::open_with_cached_schema(dir.path().join("state.db")).unwrap();
            let product = crate::test_support::create_test_product_named(&db, "Retry");
            let task = crate::test_support::create_test_chore_manual(&db, product.id, "Merge");
            let url = "https://github.com/example/repo/pull/1";
            db.update_work_item(
                &task.id,
                boss_protocol::WorkItemPatch {
                    status: Some("in_review".into()),
                    pr_url: Some(url.into()),
                    ..Default::default()
                },
            )
            .unwrap();
            let intent = db.record_waiting_merge_intent(&task.id, url, "head").unwrap();
            for _ in 0..5 {
                assert!(
                    db.schedule_github_merge_retry(&intent.id, 100, 5000, "GitHub rate limit")
                        .unwrap()
                );
            }
            if rearm {
                db.record_merge_intent_rearm(&intent.id, "repaired-head").unwrap();
            } else {
                db.record_github_merge_intent(
                    crate::GithubMergeIntentInsertInput::builder()
                        .work_item_id(&task.id)
                        .pr_url(url)
                        .head_sha("head")
                        .build(),
                    "{}",
                )
                .unwrap();
            }
            let submitted = db.active_merge_intent(&task.id, url).unwrap().unwrap();
            assert_eq!(submitted.detail, None);
            assert_eq!(submitted.reason, None);
            assert!(db.merge_retry_due(&intent.id, 100).unwrap());
            assert!(
                db.schedule_github_merge_retry(&intent.id, 100, 0, "GitHub rate limit")
                    .unwrap()
            );
            assert!(!db.merge_retry_due(&intent.id, 159).unwrap());
            assert!(db.merge_retry_due(&intent.id, 160).unwrap());
        }
    }

    #[test]
    fn confirmed_retry_is_recorded_in_one_write() {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::test_support::open_with_cached_schema(dir.path().join("state.db")).unwrap();
        let product = crate::test_support::create_test_product_named(&db, "Retry");
        let task = crate::test_support::create_test_chore_manual(&db, product.id, "Merge");
        let url = "https://github.com/example/repo/pull/1";
        db.update_work_item(
            &task.id,
            boss_protocol::WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some(url.into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            db.record_confirmed_waiting_merge_retry(&task.id, url, "head", "conf-1", (100, 400, "GitHub rate limit"))
                .unwrap()
        );
        let intent = db.active_merge_intent(&task.id, url).unwrap().unwrap();
        assert!(
            intent
                .detail
                .as_deref()
                .unwrap()
                .starts_with("GitHub rate limit; Boss will retry automatically")
        );
        assert_eq!(intent.retry_at, Some(400));
        assert!(!db.merge_retry_due(&intent.id, 399).unwrap());
        assert!(db.merge_retry_due(&intent.id, 400).unwrap());
    }

    #[test]
    fn due_retry_clears_the_retry_sentence_and_keeps_the_failure_count() {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::test_support::open_with_cached_schema(dir.path().join("state.db")).unwrap();
        let product = crate::test_support::create_test_product_named(&db, "Retry");
        let task = crate::test_support::create_test_chore_manual(&db, product.id, "Merge");
        let url = "https://github.com/example/repo/pull/1";
        db.update_work_item(
            &task.id,
            boss_protocol::WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some(url.into()),
                ..Default::default()
            },
        )
        .unwrap();
        let intent = db.record_waiting_merge_intent(&task.id, url, "head").unwrap();
        assert!(
            db.schedule_github_merge_retry(&intent.id, 100, 200, "GitHub rate limit")
                .unwrap()
        );
        assert!(
            !db.clear_due_merge_retry_detail(&intent.id, 199).unwrap(),
            "must not clear while the retry is still in the future"
        );
        assert!(
            db.active_merge_intent(&task.id, url)
                .unwrap()
                .unwrap()
                .detail
                .as_deref()
                .unwrap()
                .contains("Boss will retry automatically")
        );
        assert!(db.clear_due_merge_retry_detail(&intent.id, 200).unwrap());
        let standing = db.active_merge_intent(&task.id, url).unwrap().unwrap();
        assert_eq!(standing.detail, None);
        assert_eq!(standing.retry_at, None);
        assert!(db.merge_retry_due(&intent.id, 200).unwrap());
        assert!(
            db.schedule_github_merge_retry(&intent.id, 200, 0, "GitHub rate limit")
                .unwrap()
        );
        assert!(!db.merge_retry_due(&intent.id, 319).unwrap());
        assert!(db.merge_retry_due(&intent.id, 320).unwrap());
    }
}
