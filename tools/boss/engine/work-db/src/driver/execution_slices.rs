//! Shared indexed execution history readers for pacing and fleet snapshots.
use crate::*;

pub(crate) struct LiveExecutionRow {
    pub(crate) id: String,
    pub(crate) driver: String,
    pub(crate) model: Option<String>,
    pub(crate) started_at: Option<i64>,
}

/// Pacing seeks active rows through the ready index.
const ACTIVE_EXECUTIONS_SQL: &str = "SELECT we.id,
                COALESCE(we.driver, edd.driver),
                COALESCE(we.model, edd.model, (SELECT t.model_override FROM tasks t WHERE t.id = +we.work_item_id)),
                CAST(we.started_at AS INTEGER)
           FROM work_executions we INDEXED BY work_executions_ready_idx
           LEFT JOIN execution_driver_decisions edd ON edd.execution_id = we.id
          WHERE we.status IN ('claimed', 'running')";

/// Fleet snapshots also include waiting-human launches, which are outside that
/// partial index.
const LIVE_EXECUTIONS_SQL: &str = "SELECT we.id,
                COALESCE(we.driver, edd.driver),
                COALESCE(we.model, edd.model, (SELECT t.model_override FROM tasks t WHERE t.id = +we.work_item_id)),
                CAST(we.started_at AS INTEGER)
           FROM work_executions we
           LEFT JOIN execution_driver_decisions edd ON edd.execution_id = we.id
          WHERE we.status IN ('claimed', 'running', 'waiting_human')";

pub(crate) fn query_live_executions(conn: &Connection, include_waiting: bool) -> Result<Vec<LiveExecutionRow>> {
    let sql = if include_waiting {
        LIVE_EXECUTIONS_SQL
    } else {
        ACTIVE_EXECUTIONS_SQL
    };
    let mut stmt = conn.prepare_cached(sql)?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, Option<i64>>(3)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (id, Some(driver), model, started_at) = row? else {
            continue;
        };
        if !driver.is_empty() {
            out.push(LiveExecutionRow {
                id,
                driver,
                model,
                started_at,
            });
        }
    }
    Ok(out)
}

pub(crate) struct FinishedSliceRow {
    pub(crate) driver: String,
    pub(crate) model: Option<String>,
    pub(crate) started_at: i64,
    pub(crate) finished_at: i64,
}

/// Seek finished executions in `(since_epoch_s, until_epoch_s]` via `work_executions_finished_at_idx`.
pub(crate) fn query_finished_since(
    conn: &Connection,
    since_epoch_s: i64,
    until_epoch_s: i64,
) -> Result<Vec<FinishedSliceRow>> {
    if since_epoch_s >= until_epoch_s {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare_cached(
        "SELECT COALESCE(we.driver, edd.driver),
                COALESCE(we.model, edd.model),
                CAST(we.started_at AS INTEGER),
                CAST(we.finished_at AS INTEGER)
           FROM work_executions we INDEXED BY work_executions_finished_at_idx
           LEFT JOIN execution_driver_decisions edd ON edd.execution_id = we.id
          WHERE CAST(we.finished_at AS INTEGER) > ?1
            AND CAST(we.finished_at AS INTEGER) <= ?2
            AND we.started_at IS NOT NULL",
    )?;
    let rows = stmt.query_map(params![since_epoch_s, until_epoch_s], |row| {
        Ok((
            row.get::<_, Option<String>>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, Option<i64>>(2)?,
            row.get::<_, Option<i64>>(3)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (Some(driver), model, Some(started_at), Some(finished_at)) = row? else {
            continue;
        };
        if !driver.is_empty() && finished_at > started_at {
            out.push(FinishedSliceRow {
                driver,
                model,
                started_at,
                finished_at,
            });
        }
    }
    crate::history_load_counts::record_finished_runs_read(out.len());
    Ok(out)
}
