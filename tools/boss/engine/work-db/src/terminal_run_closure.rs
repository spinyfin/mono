//! Transactional run settlement and one-time repair of historical active rows.
use super::*;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub(crate) const REPAIR_REPORT_KEY: &str = "terminal_run_closure_repair_v1";

pub(crate) fn enabled(conn: &Connection) -> Result<bool> {
    let value: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            [boss_feature_flags::TERMINAL_RUN_CLOSURE_FLAG],
            |row| row.get(0),
        )
        .optional()?;
    Ok(value.as_deref() != Some("false"))
}

/// Shared with terminal-event staging. The caller owns the transaction and
/// supplies the execution after its terminal write, including its end time.
pub(crate) fn close_open_runs(conn: &Connection, execution: &WorkExecution) -> Result<()> {
    if execution.status.is_terminal() {
        conn.execute(
            "UPDATE work_runs SET status = ?2, finished_at = ?3
             WHERE execution_id = ?1 AND finished_at IS NULL",
            params![
                execution.id,
                execution.status.as_str(),
                execution.finished_at.as_deref().unwrap_or(&now_string())
            ],
        )?;
    }
    Ok(())
}

#[derive(Default, Debug, Serialize, Deserialize)]
struct RepairReport {
    repaired_per_driver: BTreeMap<String, usize>,
    missing_end_time_per_driver: BTreeMap<String, usize>,
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Run once during engine startup, after mirroring the runtime kill switch.
    /// The report doubles as the completion marker, committed with the repair.
    /// Missing historical end times are reported, never invented as startup time.
    pub fn repair_terminal_run_rows(&self) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if !enabled(&tx)?
            || tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM metadata WHERE key = ?1)",
                [REPAIR_REPORT_KEY],
                |row| row.get::<_, bool>(0),
            )?
        {
            return Ok(());
        }
        let rows = tx
            .prepare(
                "SELECT r.id, COALESCE(NULLIF(e.driver, ''), 'unknown'),
                    e.status, NULLIF(TRIM(e.finished_at), '')
             FROM work_runs r JOIN work_executions e ON e.id = r.execution_id
             WHERE r.status = 'active' AND r.finished_at IS NULL
               AND e.status IN ('completed', 'failed', 'cancelled', 'abandoned', 'orphaned')",
            )?
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut report = RepairReport::default();
        for (id, driver, status, finished_at) in rows {
            let Some(finished_at) = finished_at else {
                *report.missing_end_time_per_driver.entry(driver).or_default() += 1;
                continue;
            };
            let changed = tx.execute(
                "UPDATE work_runs SET status = ?2, finished_at = ?3
                 WHERE id = ?1 AND status = 'active' AND finished_at IS NULL",
                params![id, status, finished_at],
            )?;
            *report.repaired_per_driver.entry(driver).or_default() += changed;
        }
        tx.execute(
            "INSERT INTO metadata(key, value) VALUES (?1, ?2)",
            params![REPAIR_REPORT_KEY, serde_json::to_string(&report)?],
        )?;
        tx.commit()?;
        tracing::info!(?report, "repaired terminal execution run rows");
        Ok(())
    }
}

#[cfg(test)]
mod tests;
