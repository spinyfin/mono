//! Durable ownership of deliberate worker teardown, independent of inferred death.
use crate::*;

fn owner() -> &'static str {
    static OWNER: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| next_id("stop"));
    &OWNER
}

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS execution_worker_stops (
            execution_id TEXT PRIMARY KEY REFERENCES work_executions(id) ON DELETE CASCADE,
            reason TEXT NOT NULL,
            owner TEXT NOT NULL,
            completed INTEGER NOT NULL DEFAULT 0,
            retry_requested INTEGER NOT NULL DEFAULT 0
        );
        CREATE INDEX IF NOT EXISTS execution_worker_stops_pending ON execution_worker_stops(execution_id)
            WHERE completed = 0;",
    )?;
    Ok(())
}

pub(super) fn begin(tx: &Connection, execution_id: &str, reason: &str) -> Result<()> {
    tx.execute(
        "INSERT INTO execution_worker_stops (execution_id, reason, owner) VALUES (?1, ?2, ?3)",
        params![execution_id, reason, owner()],
    )?;
    Ok(())
}

pub(super) fn recorded_reason(conn: &Connection, execution_id: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT reason FROM execution_worker_stops WHERE execution_id = ?1",
            [execution_id],
            |row| row.get(0),
        )
        .optional()?)
}

impl WorkDb {
    /// A deliberate stop (pending or completed) must never be inferred away.
    pub fn worker_stop_recorded(&self, execution_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        Ok(recorded_reason(&conn, execution_id)?.is_some())
    }

    /// Complete a confirmed teardown, or withdraw an attempt for a positively live survivor.
    /// The original diagnostic remains on the execution and run on failure.
    pub fn finish_worker_stop(&self, execution_id: &str, stopped: bool) -> Result<()> {
        let conn = self.connect()?;
        if stopped {
            conn.execute(
                "UPDATE execution_worker_stops SET completed = 1 WHERE execution_id = ?1",
                [execution_id],
            )?;
        } else {
            conn.execute(
                "DELETE FROM execution_worker_stops WHERE execution_id = ?1 AND completed = 0",
                [execution_id],
            )?;
        }
        Ok(())
    }

    /// Preserve the reason when teardown is unconfirmed and no live survivor
    /// has been observed. A later convergence pass can retry without a restart.
    pub fn retry_worker_stop(&self, execution_id: &str) -> Result<()> {
        self.connect()?.execute(
            "UPDATE execution_worker_stops SET retry_requested = 1
             WHERE execution_id = ?1 AND completed = 0",
            [execution_id],
        )?;
        Ok(())
    }

    /// Claim an unfinished stop left by a previous engine process or explicitly queued for retry. A nonce,
    /// rather than a pid or timeout, separates engine incarnations.
    pub fn claim_worker_stop_retry(&self, execution_id: &str) -> Result<bool> {
        Ok(self.connect()?.execute(
            "UPDATE execution_worker_stops SET owner = ?2, retry_requested = 0
             WHERE execution_id = ?1 AND completed = 0 AND (owner != ?2 OR retry_requested = 1)",
            params![execution_id, owner()],
        )? > 0)
    }

    /// Include every interrupted or unconfirmed stop, even without a durable pid.
    pub fn worker_stops_to_retry(&self) -> Result<Vec<String>> {
        let conn = self.connect()?;
        let mut stmt =
            conn.prepare("SELECT execution_id FROM execution_worker_stops WHERE completed = 0 AND (owner != ?1 OR retry_requested = 1)")?;
        Ok(stmt
            .query_map([owner()], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }
}

#[cfg(test)]
mod tests;
