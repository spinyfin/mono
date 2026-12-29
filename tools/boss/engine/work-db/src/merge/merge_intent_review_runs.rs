//! Durable state for merge-intent reviews that run off the merge poller loop.
//!
//! The poller starts a review by inserting a row, a bounded background task
//! fills in the result, and a later reconcile reads it. Rows are keyed by the
//! exact review request so a result can never be applied to another head or
//! comparison, and `run_token` keeps a superseded task from overwriting a
//! newer run.

use anyhow::Result;
use rusqlite::{OptionalExtension, params};

use super::super::WorkDb;

pub(crate) fn migrate(conn: &rusqlite::Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS merge_intent_review_runs (
            pr_url         TEXT NOT NULL,
            approved_head  TEXT NOT NULL,
            repaired_head  TEXT NOT NULL,
            kind           TEXT NOT NULL,
            request_digest TEXT NOT NULL,
            request_json   TEXT NOT NULL,
            state          TEXT NOT NULL,
            result_json    TEXT,
            owner_pid      INTEGER NOT NULL,
            run_token      TEXT NOT NULL,
            queued_at      INTEGER NOT NULL,
            started_at     INTEGER,
            completed_at   INTEGER,
            PRIMARY KEY (pr_url, approved_head, repaired_head, kind)
        )",
    )?;
    Ok(())
}

/// The exact review a background run answers. `kind` is the
/// `merge-intent-review` crate's assessment kind (`repair`, `ready`, or
/// `review_fix`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeIntentReviewRunKey {
    pub pr_url: String,
    pub approved_head: String,
    pub repaired_head: String,
    pub kind: String,
}

#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct MergeIntentReviewRun {
    pub key: MergeIntentReviewRunKey,
    pub request_digest: String,
    pub request_json: String,
    pub state: String,
    pub result_json: Option<String>,
    pub owner_pid: i64,
    pub run_token: String,
    pub queued_at: i64,
    pub started_at: Option<i64>,
    pub completed_at: Option<i64>,
}

impl WorkDb {
    pub fn merge_intent_review_run(&self, key: &MergeIntentReviewRunKey) -> Result<Option<MergeIntentReviewRun>> {
        let conn = self.connect()?;
        conn.query_row(
            "SELECT pr_url, approved_head, repaired_head, kind, request_digest, request_json,
                    state, result_json, owner_pid, run_token, queued_at, started_at, completed_at
             FROM merge_intent_review_runs
             WHERE pr_url = ?1 AND approved_head = ?2 AND repaired_head = ?3 AND kind = ?4",
            params![key.pr_url, key.approved_head, key.repaired_head, key.kind],
            |row| {
                Ok(MergeIntentReviewRun {
                    key: MergeIntentReviewRunKey {
                        pr_url: row.get(0)?,
                        approved_head: row.get(1)?,
                        repaired_head: row.get(2)?,
                        kind: row.get(3)?,
                    },
                    request_digest: row.get(4)?,
                    request_json: row.get(5)?,
                    state: row.get(6)?,
                    result_json: row.get(7)?,
                    owner_pid: row.get(8)?,
                    run_token: row.get(9)?,
                    queued_at: row.get(10)?,
                    started_at: row.get(11)?,
                    completed_at: row.get(12)?,
                })
            },
        )
        .optional()
        .map_err(Into::into)
    }

    /// Claim the right to run this review. Returns true exactly when the
    /// caller should enqueue the background task.
    ///
    /// A completed row is reusable for the same request digest. A different
    /// digest, a dead process, or a stale run replaces it, guarded by the
    /// caller's new `run_token`.
    pub fn start_merge_intent_review_run(
        &self,
        run: &MergeIntentReviewRun,
        queued_stale_before: i64,
        started_stale_before: i64,
    ) -> Result<bool> {
        let conn = self.connect()?;
        let replaced = conn.execute(
            "INSERT INTO merge_intent_review_runs (
                pr_url, approved_head, repaired_head, kind, request_digest, request_json,
                state, result_json, owner_pid, run_token, queued_at, started_at, completed_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'queued', NULL, ?7, ?8, ?9, NULL, NULL)
             ON CONFLICT(pr_url, approved_head, repaired_head, kind) DO UPDATE SET
                request_digest = excluded.request_digest,
                request_json = excluded.request_json,
                state = 'queued',
                result_json = NULL,
                owner_pid = excluded.owner_pid,
                run_token = excluded.run_token,
                queued_at = excluded.queued_at,
                started_at = NULL,
                completed_at = NULL
             WHERE merge_intent_review_runs.request_digest != excluded.request_digest
                OR merge_intent_review_runs.state = 'complete'
                OR merge_intent_review_runs.owner_pid != excluded.owner_pid
                OR (merge_intent_review_runs.state = 'queued'
                    AND merge_intent_review_runs.queued_at < ?10)
                OR (merge_intent_review_runs.state = 'running'
                    AND merge_intent_review_runs.started_at < ?11)",
            params![
                run.key.pr_url,
                run.key.approved_head,
                run.key.repaired_head,
                run.key.kind,
                run.request_digest,
                run.request_json,
                run.owner_pid,
                run.run_token,
                run.queued_at,
                queued_stale_before,
                started_stale_before,
            ],
        )?;
        Ok(replaced > 0)
    }

    pub fn mark_merge_intent_review_run_started(
        &self,
        key: &MergeIntentReviewRunKey,
        run_token: &str,
        started_at: i64,
    ) -> Result<()> {
        let conn = self.connect()?;
        conn.execute(
            "UPDATE merge_intent_review_runs
             SET state = 'running', started_at = ?5
             WHERE pr_url = ?1 AND approved_head = ?2 AND repaired_head = ?3 AND kind = ?4
               AND run_token = ?6 AND state = 'queued'",
            params![
                key.pr_url,
                key.approved_head,
                key.repaired_head,
                key.kind,
                started_at,
                run_token,
            ],
        )?;
        Ok(())
    }

    pub fn finish_merge_intent_review_run(
        &self,
        key: &MergeIntentReviewRunKey,
        run_token: &str,
        result_json: &str,
        completed_at: i64,
    ) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let updated = tx.execute(
            "UPDATE merge_intent_review_runs
             SET state = 'complete', result_json = ?5, completed_at = ?6
             WHERE pr_url = ?1 AND approved_head = ?2 AND repaired_head = ?3 AND kind = ?4
               AND run_token = ?7 AND state IN ('queued', 'running')",
            params![
                key.pr_url,
                key.approved_head,
                key.repaired_head,
                key.kind,
                result_json,
                completed_at,
                run_token,
            ],
        )?;
        if updated > 0 {
            // The result is ready now; let the next reconcile claim it
            // immediately instead of waiting out the ordinary retry backoff.
            tx.execute(
                "UPDATE merge_intent_review_attempts
                 SET last_attempt = 0
                 WHERE head_sha = ?1
                   AND intent_id IN (
                       SELECT id FROM merge_intents WHERE pr_url = ?2 AND status = 'active'
                   )",
                params![key.repaired_head, key.pr_url],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn delete_merge_intent_review_run(&self, key: &MergeIntentReviewRunKey, run_token: &str) -> Result<()> {
        let conn = self.connect()?;
        conn.execute(
            "DELETE FROM merge_intent_review_runs
             WHERE pr_url = ?1 AND approved_head = ?2 AND repaired_head = ?3 AND kind = ?4
               AND run_token = ?5",
            params![key.pr_url, key.approved_head, key.repaired_head, key.kind, run_token,],
        )?;
        Ok(())
    }
}
