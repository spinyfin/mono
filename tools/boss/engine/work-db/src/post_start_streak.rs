//! Post-start driver failure streaks derived from durable `work_executions`.
//!
//! Pre-start spawn failures are tracked in memory (`PreStartStreakTracker`,
//! threshold 2). A driver that launches fine and then fails every run after
//! starting never trips that tracker. This module extends the same
//! `(driver, worker kind)` streak alert to post-start runs:
//!
//! - A qualifying post-start run is a finished execution in `completed`,
//!   `failed`, `orphaned`, or `abandoned` whose agent actually started
//!   (`started_at IS NOT NULL`, not [`launch_failed_sql`]), has a recorded
//!   `driver`, and is not already classified as a host-environment failure
//!   ([`environment_failed_sql`], i.e. network/API unreachable). Host-suspend
//!   failure classification does not exist on executions yet, so non-unreachable
//!   failures remain included until it does.
//! - A `(driver, worker kind)` pair is in an active post-start failure streak
//!   when its trailing contiguous qualifying post-start runs (newest first,
//!   stopped by the first `completed` run) are at least
//!   [`POST_START_FAILURE_STREAK_THRESHOLD`] (5) failures spanning at least
//!   [`POST_START_FAILURE_STREAK_MIN_ITEMS`] (2) distinct work items.
//! - The alert clears as soon as the pair's next qualifying post-start run ends
//!   `completed`.
//! - For progression runs, [`progression_driver_streak_executions_view_sql`]
//!   identifies every failing run that belonged to such a cross-item streak
//!   (both active and historical) using the exact same predicate and island
//!   partitioning, so those failures do not accrue per-item progression strikes
//!   while the alert is active and do not retroactively blame items once the
//!   alert clears; new failures after a clearing success resume counting
//!   normally.

use super::*;
use crate::progression_candidates::{environment_failed_sql, execution_error_sql, launch_failed_sql};
use boss_engine_storage_values::driver_failure_streak::{
    POST_START_FAILURE_STREAK_MIN_ITEMS, POST_START_FAILURE_STREAK_THRESHOLD, worker_kind_label_sql,
};
use boss_protocol::{FailureStreakPhase, SpawnFailureStreak};

/// Qualifying post-start filter over `work_executions` alias `x`: finished
/// non-cancelled, started, non-launch-failed, non-environment-unreachable, with
/// a recorded driver.
fn qualifying_post_start_where_sql(x: &str) -> String {
    let launch_failed = launch_failed_sql(x);
    let environment_failed = environment_failed_sql(x);
    format!(
        "{x}.status IN ('completed', 'failed', 'orphaned', 'abandoned')
         AND {x}.started_at IS NOT NULL
         AND NULLIF(TRIM({x}.driver), '') IS NOT NULL
         AND NOT ({launch_failed})
         AND NOT ({environment_failed})"
    )
}

/// `CREATE VIEW progression_driver_streak_executions` SQL embedded by
/// `progression_candidates::views_sql`. Emits the `execution_id` of every
/// post-start failing `progression` execution that belongs to a cross-item
/// driver failure streak (at least [`POST_START_FAILURE_STREAK_THRESHOLD`]
/// consecutive failures across at least [`POST_START_FAILURE_STREAK_MIN_ITEMS`]
/// distinct work items for the same driver with no qualifying `completed` run
/// in between).
pub(crate) fn progression_driver_streak_executions_view_sql() -> String {
    let qualifying = qualifying_post_start_where_sql("x");
    format!(
        "CREATE VIEW progression_driver_streak_executions AS
         WITH post_start AS (
             SELECT x.id AS execution_id,
                    x.work_item_id AS work_item_id,
                    TRIM(x.driver) AS driver,
                    x.status AS status,
                    COALESCE(CAST(x.finished_at AS INTEGER), CAST(x.created_at AS INTEGER)) AS finish_epoch,
                    x.rowid AS exec_rowid
             FROM work_executions x
             WHERE x.kind = 'progression'
               AND {qualifying}
         ),
         islands AS (
             SELECT execution_id,
                    work_item_id,
                    driver,
                    status,
                    SUM(CASE WHEN status = 'completed' THEN 1 ELSE 0 END) OVER (
                        PARTITION BY driver
                        ORDER BY finish_epoch DESC, exec_rowid DESC
                        ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW
                    ) AS completed_after
             FROM post_start
         ),
         streak_groups AS (
             SELECT driver, completed_after
             FROM islands
             WHERE status <> 'completed'
             GROUP BY driver, completed_after
             HAVING COUNT(*) >= {POST_START_FAILURE_STREAK_THRESHOLD}
                AND COUNT(DISTINCT work_item_id) >= {POST_START_FAILURE_STREAK_MIN_ITEMS}
         )
         SELECT i.execution_id AS execution_id
         FROM islands i
         JOIN streak_groups g
           ON g.driver = i.driver
          AND g.completed_after = i.completed_after
         WHERE i.status <> 'completed'"
    )
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Every `(driver, worker kind)` combination currently in a post-start
    /// failure streak, ordered by `(driver, worker_kind)`.
    pub fn active_post_start_failure_streaks(&self) -> Result<Vec<SpawnFailureStreak>> {
        let conn = self.connect()?;
        active_post_start_failure_streaks_on(&conn)
    }
}

pub(crate) fn active_post_start_failure_streaks_on(conn: &Connection) -> Result<Vec<SpawnFailureStreak>> {
    let qualifying = qualifying_post_start_where_sql("x");
    let worker_kind = worker_kind_label_sql("x.kind");
    let latest_error = execution_error_sql("lx");
    let sql = format!(
        "WITH post_start AS (
             SELECT x.id AS execution_id,
                    x.work_item_id AS work_item_id,
                    TRIM(x.driver) AS driver,
                    {worker_kind} AS worker_kind,
                    x.status AS status,
                    COALESCE(CAST(x.finished_at AS INTEGER), CAST(x.created_at AS INTEGER)) AS finish_epoch,
                    x.rowid AS exec_rowid
             FROM work_executions x
             WHERE {qualifying}
         ),
         ordered AS (
             SELECT execution_id,
                    work_item_id,
                    driver,
                    worker_kind,
                    status,
                    finish_epoch,
                    ROW_NUMBER() OVER (
                        PARTITION BY driver, worker_kind
                        ORDER BY finish_epoch DESC, exec_rowid DESC
                    ) AS rn,
                    SUM(CASE WHEN status = 'completed' THEN 1 ELSE 0 END) OVER (
                        PARTITION BY driver, worker_kind
                        ORDER BY finish_epoch DESC, exec_rowid DESC
                        ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW
                    ) AS completed_after
             FROM post_start
         ),
         trailing AS (
             SELECT execution_id,
                    work_item_id,
                    driver,
                    worker_kind,
                    status,
                    finish_epoch,
                    rn
             FROM ordered
             WHERE completed_after = 0
               AND status <> 'completed'
         ),
         grouped AS (
             SELECT driver,
                    worker_kind,
                    COUNT(*) AS consecutive_failures,
                    COUNT(DISTINCT work_item_id) AS distinct_work_items,
                    MIN(finish_epoch) AS first_failure_epoch_s,
                    MAX(finish_epoch) AS latest_failure_epoch_s
             FROM trailing
             GROUP BY driver, worker_kind
             HAVING COUNT(*) >= {POST_START_FAILURE_STREAK_THRESHOLD}
                AND COUNT(DISTINCT work_item_id) >= {POST_START_FAILURE_STREAK_MIN_ITEMS}
         )
         SELECT g.driver,
                g.worker_kind,
                g.consecutive_failures,
                g.distinct_work_items,
                g.first_failure_epoch_s,
                g.latest_failure_epoch_s,
                latest.execution_id,
                latest.status,
                {latest_error}
         FROM grouped g
         JOIN trailing latest
           ON latest.driver = g.driver
          AND latest.worker_kind = g.worker_kind
          AND latest.rn = 1
         JOIN work_executions lx ON lx.id = latest.execution_id
         ORDER BY g.driver ASC, g.worker_kind ASC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], |row| {
        let driver: String = row.get(0)?;
        let worker_kind: String = row.get(1)?;
        let consecutive_failures: u32 = row.get(2)?;
        let distinct_work_items: u32 = row.get(3)?;
        let first_failure_epoch_s: i64 = row.get(4)?;
        let latest_failure_epoch_s: i64 = row.get(5)?;
        let latest_execution_id: String = row.get(6)?;
        let latest_status: String = row.get(7)?;
        let raw_error: String = row.get(8)?;
        let latest_error = if raw_error.trim().is_empty() {
            format!("execution ended {latest_status} (no error recorded)")
        } else {
            raw_error
        };
        Ok(SpawnFailureStreak::builder()
            .driver(driver)
            .worker_kind(worker_kind)
            .consecutive_failures(consecutive_failures)
            .first_failure_epoch_s(first_failure_epoch_s)
            .latest_failure_epoch_s(latest_failure_epoch_s)
            .latest_error(latest_error)
            .latest_execution_id(latest_execution_id)
            .phase(FailureStreakPhase::PostStart)
            .distinct_work_items(distinct_work_items)
            .build())
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

#[cfg(test)]
#[path = "post_start_streak_tests.rs"]
mod tests;
