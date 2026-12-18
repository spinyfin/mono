//! Durable wake ownership, separate from expiry and from observed resumption.
use crate::*;

pub(crate) const MIGRATION_ID: &str = "20261218_0700_execution_wait_resume";

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS execution_wait_resumes (
            wait_id TEXT PRIMARY KEY REFERENCES execution_declared_waits(id) ON DELETE CASCADE,
            probe_id TEXT,
            state TEXT NOT NULL CHECK (state IN ('queued', 'writing', 'written', 'resumed', 'failed')),
            observed_at INTEGER NOT NULL,
            detail TEXT NOT NULL
        );",
    )?;
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitResumeRecord {
    pub probe_id: Option<String>,
    pub state: String,
    pub detail: String,
}

impl WorkDb {
    /// Indexed lookup of the latest declaration only; a renewal supersedes any
    /// older expired generation even when the new declaration is cancelled.
    pub fn latest_declared_wait(&self, execution_id: &str) -> Result<Option<DurableWaitRow>> {
        let conn = self.connect()?;
        conn.query_row(
            &format!(
                "SELECT {} FROM execution_declared_waits WHERE execution_id = ?1 ORDER BY generation DESC LIMIT 1",
                super::execution_guardrails::WAIT_ROW_COLUMNS
            ),
            params![execution_id],
            super::execution_guardrails::map_wait_row,
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn wait_resume_record(&self, wait_id: &str) -> Result<Option<WaitResumeRecord>> {
        self.connect()?
            .query_row(
                "SELECT probe_id, state, detail FROM execution_wait_resumes WHERE wait_id = ?1",
                params![wait_id],
                |row| {
                    Ok(WaitResumeRecord {
                        probe_id: row.get(0)?,
                        state: row.get(1)?,
                        detail: row.get(2)?,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }

    /// Called under the wait submission lock. Only unwritten attempts may be
    /// replaced after restart; an ambiguous write is never blindly repeated.
    pub fn queue_wait_resume(&self, wait_id: &str, probe_id: &str, now: i64) -> Result<bool> {
        let count = self.connect()?.execute(
            "INSERT INTO execution_wait_resumes (wait_id, probe_id, state, observed_at, detail)
             SELECT w.id, ?2, 'queued', ?3, 'eligible idle worker after wait expiry'
             FROM execution_declared_waits w JOIN work_executions e ON e.id = w.execution_id
             WHERE w.id = ?1 AND w.state IN ('active', 'expired') AND w.expires_at <= ?3
               AND e.status IN ('running', 'waiting_human')
               AND NOT EXISTS (SELECT 1 FROM execution_declared_waits newer
                   WHERE newer.execution_id = w.execution_id AND newer.generation > w.generation)
             ON CONFLICT(wait_id) DO UPDATE SET probe_id = excluded.probe_id, state = 'queued',
                 observed_at = excluded.observed_at, detail = excluded.detail
             WHERE execution_wait_resumes.state IN ('queued', 'failed')",
            params![wait_id, probe_id, now],
        )?;
        Ok(count > 0)
    }

    /// Compare the probe identity so a late callback cannot overwrite a retry.
    pub fn record_wait_resume_delivery(
        &self,
        wait_id: &str,
        probe_id: &str,
        state: &str,
        now: i64,
        detail: &str,
    ) -> Result<bool> {
        let count = self.connect()?.execute(
            "UPDATE execution_wait_resumes SET state = ?3, observed_at = ?4, detail = ?5
             WHERE wait_id = ?1 AND probe_id = ?2 AND state != 'resumed'
               AND (?3 != 'writing' OR (state = 'queued' AND EXISTS (
                   SELECT 1 FROM execution_declared_waits w JOIN work_executions e ON e.id = w.execution_id
                   WHERE w.id = ?1 AND w.expires_at <= ?4 AND w.state IN ('active', 'expired')
                     AND e.status IN ('running', 'waiting_human')
                     AND NOT EXISTS (SELECT 1 FROM execution_declared_waits newer
                         WHERE newer.execution_id = w.execution_id AND newer.generation > w.generation))))",
            params![wait_id, probe_id, state, now, detail],
        )?;
        Ok(count > 0)
    }

    /// Actual main-session activity after an idle boundary consumes an expired
    /// wait, including when human input wins the race before a probe is queued.
    pub fn record_expired_wait_resumed(&self, execution_id: &str, now: i64) -> Result<bool> {
        let count = self.connect()?.execute(
            "INSERT INTO execution_wait_resumes (wait_id, state, observed_at, detail)
             SELECT w.id, 'resumed', ?2, 'main-session activity observed after the idle boundary'
             FROM execution_declared_waits w WHERE w.execution_id = ?1
               AND w.state IN ('active', 'expired') AND w.expires_at <= ?2
               AND NOT EXISTS (SELECT 1 FROM execution_declared_waits newer
                   WHERE newer.execution_id = w.execution_id AND newer.generation > w.generation)
             ON CONFLICT(wait_id) DO UPDATE SET state = 'resumed', observed_at = excluded.observed_at,
                 detail = excluded.detail WHERE execution_wait_resumes.state != 'resumed'",
            params![execution_id, now],
        )?;
        Ok(count > 0)
    }
}
