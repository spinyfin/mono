//! Durable engine-verified push records tied to an execution and commit.
//!
//! Production records require an observed successful transport ref transition,
//! an exact match against the run's preceding head, fresh GitHub confirmation,
//! and presence in the local leased workspace ancestry.
//! Separating push provenance from run completion allows merge-intent repair
//! accounting to recognize a commit an automatic repair run proved it pushed
//! even if that run was later marked failed.

use crate::*;

pub(crate) const MIGRATION_ID: &str = "20270102_0400_execution_verified_pushes";

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS execution_verified_pushes (
            id             INTEGER PRIMARY KEY AUTOINCREMENT,
            execution_id   TEXT NOT NULL REFERENCES work_executions(id) ON DELETE CASCADE,
            pr_url         TEXT NOT NULL,
            head_before    TEXT,
            start_replaced INTEGER NOT NULL DEFAULT 0,
            head_after     TEXT NOT NULL,
            recorded_at    INTEGER NOT NULL,
            CHECK (
                TRIM(head_after) != ''
                AND (
                    head_before IS NULL
                    OR (TRIM(head_before) != '' AND TRIM(head_before) != TRIM(head_after))
                )
            ),
            UNIQUE (execution_id, pr_url, head_after)
        );
        CREATE INDEX IF NOT EXISTS execution_verified_pushes_pr_after_idx
            ON execution_verified_pushes (pr_url, head_after);",
    )?;
    Ok(())
}

/// One durable engine-verified push observed for an execution.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct ExecutionVerifiedPush {
    pub execution_id: String,
    pub pr_url: String,
    pub head_before: Option<String>,
    pub start_replaced: bool,
    pub head_after: String,
    pub recorded_at: i64,
}

fn map_verified_push(row: &rusqlite::Row<'_>) -> rusqlite::Result<ExecutionVerifiedPush> {
    Ok(ExecutionVerifiedPush {
        execution_id: row.get(0)?,
        pr_url: row.get(1)?,
        head_before: row.get(2)?,
        start_replaced: row.get::<_, i64>(3)? != 0,
        head_after: row.get(4)?,
        recorded_at: row.get(5)?,
    })
}

impl WorkDb {
    /// Record a durable engine-verified push of `head_after` to `pr_url` by
    /// `execution_id` at the current UTC epoch timestamp.
    pub fn record_verified_execution_push(
        &self,
        execution_id: &str,
        pr_url: &str,
        head_after: &str,
    ) -> Result<Option<ExecutionVerifiedPush>> {
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        self.record_verified_execution_push_at(execution_id, pr_url, head_after, now)
    }

    /// Record a durable engine-verified push at `recorded_at` (Unix epoch
    /// seconds).
    ///
    /// Chains multi-push runs from the execution's own latest prior verified
    /// push when one exists, falling back to `work_executions.pr_head_before`.
    /// Refuses (`Ok(None)`) when the execution is missing or `head_after` did
    /// not move from the preceding head. If an unrelated commit was already
    /// observed on the root PR task (`tasks.pr_head_sha`) or absorbed onto the
    /// execution baseline before any verified push covered it, marks
    /// `start_replaced = true` so repair-chain accounting rejects the gap.
    pub fn record_verified_execution_push_at(
        &self,
        execution_id: &str,
        pr_url: &str,
        head_after: &str,
        recorded_at: i64,
    ) -> Result<Option<ExecutionVerifiedPush>> {
        self.record_verified_push_in(execution_id, pr_url, head_after, recorded_at, None)
    }

    /// Record the exact ref transition reported by a successful transport.
    /// Refuse gaps even when the root task has not observed the outside push yet.
    pub fn record_verified_execution_ref_update(
        &self,
        execution_id: &str,
        pr_url: &str,
        before: &str,
        after: &str,
    ) -> Result<Option<ExecutionVerifiedPush>> {
        self.record_verified_push_in(
            execution_id,
            pr_url,
            after,
            boss_engine_utils::epoch_time::now_epoch_secs(),
            Some(before),
        )
    }

    fn record_verified_push_in(
        &self,
        execution_id: &str,
        pr_url: &str,
        head_after: &str,
        recorded_at: i64,
        replaced_head: Option<&str>,
    ) -> Result<Option<ExecutionVerifiedPush>> {
        let execution_id = execution_id.trim();
        let pr_url = pr_url.trim();
        let head_after = head_after.trim();
        if execution_id.is_empty() || pr_url.is_empty() || head_after.is_empty() {
            return Ok(None);
        }

        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if replaced_head.is_some() && !crate::flags::merge_intent_failed_repair_push_evidence_enabled(&tx)? {
            return Ok(None);
        }

        let Some((pr_head_before, baseline_absorbed)): Option<(Option<String>, bool)> = tx
            .query_row(
                "SELECT NULLIF(TRIM(pr_head_before), ''), pr_head_baseline_absorbed != 0
                   FROM work_executions
                  WHERE id = ?1",
                [execution_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?
        else {
            return Ok(None);
        };

        if let Some(existing) = tx
            .query_row(
                "SELECT execution_id, pr_url, head_before, start_replaced, head_after, recorded_at
                   FROM execution_verified_pushes
                  WHERE execution_id = ?1 AND pr_url = ?2 AND head_after = ?3",
                params![execution_id, pr_url, head_after],
                map_verified_push,
            )
            .optional()?
        {
            return Ok(Some(existing));
        }

        let prior_verified_after: Option<String> = tx
            .query_row(
                "SELECT head_after
                   FROM execution_verified_pushes
                  WHERE execution_id = ?1 AND pr_url = ?2
                  ORDER BY id DESC
                  LIMIT 1",
                params![execution_id, pr_url],
                |row| row.get(0),
            )
            .optional()?;

        if let Some(replaced) = replaced_head
            && prior_verified_after.as_deref().or(pr_head_before.as_deref()) != Some(replaced)
        {
            return Ok(None);
        }

        let (mut head_before, mut start_replaced) = match prior_verified_after {
            Some(prior) => (Some(prior), false),
            None => (pr_head_before.clone(), baseline_absorbed),
        };

        let observed_root_head: Option<String> = tx
            .query_row(
                "SELECT NULLIF(TRIM(pr_head_sha), '')
                   FROM tasks
                  WHERE pr_url = ?1 AND kind != 'revision' AND deleted_at IS NULL
                  ORDER BY updated_at DESC, id DESC
                  LIMIT 1",
                [pr_url],
                |row| row.get(0),
            )
            .optional()?
            .flatten();

        if let Some(observed) = observed_root_head
            && observed != head_after
            && pr_head_before.as_deref() != Some(observed.as_str())
        {
            let known_to_execution: bool = tx.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM execution_verified_pushes
                     WHERE execution_id = ?1 AND pr_url = ?2
                       AND (head_after = ?3 OR head_before = ?3)
                )",
                params![execution_id, pr_url, &observed],
                |row| row.get(0),
            )?;
            if !known_to_execution {
                // A transport receipt remains the source of the actual ref
                // transition even when the root observation invalidates its chain.
                if replaced_head.is_none() {
                    head_before = Some(observed);
                }
                start_replaced = true;
            }
        }

        if head_before.as_deref() == Some(head_after) {
            return Ok(None);
        }

        tx.execute(
            "INSERT INTO execution_verified_pushes (
                execution_id, pr_url, head_before, start_replaced, head_after, recorded_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                execution_id,
                pr_url,
                head_before.as_deref(),
                i64::from(start_replaced),
                head_after,
                recorded_at,
            ],
        )?;

        let inserted = tx.query_row(
            "SELECT execution_id, pr_url, head_before, start_replaced, head_after, recorded_at
               FROM execution_verified_pushes
              WHERE execution_id = ?1 AND pr_url = ?2 AND head_after = ?3",
            params![execution_id, pr_url, head_after],
            map_verified_push,
        )?;
        tx.commit()?;
        Ok(Some(inserted))
    }

    /// True when `execution_id` has at least one durable engine-verified push.
    pub fn execution_has_verified_push(&self, execution_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        Ok(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM execution_verified_pushes WHERE execution_id = ?1)",
            [execution_id],
            |row| row.get(0),
        )?)
    }

    /// Latest durable engine-verified push recorded for `execution_id`, if any.
    pub fn latest_verified_execution_push(&self, execution_id: &str) -> Result<Option<ExecutionVerifiedPush>> {
        let conn = self.connect()?;
        Ok(conn
            .query_row(
                "SELECT execution_id, pr_url, head_before, start_replaced, head_after, recorded_at
                   FROM execution_verified_pushes
                  WHERE execution_id = ?1
                  ORDER BY id DESC
                  LIMIT 1",
                [execution_id],
                map_verified_push,
            )
            .optional()?)
    }
}
