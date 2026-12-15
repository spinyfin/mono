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
//!   `driver`, has no structured engine-initiated `terminal_cause` (such as
//!   `provider_limit` requeues), and is not already classified as a
//!   host-environment failure ([`environment_failed_sql`], i.e. network/API
//!   unreachable). Excluded runs neither increment nor reset the streak.
//!   Host-suspend failure classification does not exist on executions yet, so
//!   non-unreachable failures remain included until it does.
//! - A `(driver, worker kind)` pair is in an active post-start failure streak
//!   when its trailing contiguous qualifying post-start runs (newest first,
//!   stopped by the first `completed` run) are at least
//!   [`POST_START_FAILURE_STREAK_THRESHOLD`] (5) failures spanning at least
//!   [`POST_START_FAILURE_STREAK_MIN_ITEMS`] (2) distinct work items among the newest five failures.
//! - The alert clears as soon as the pair's next qualifying post-start run ends
//!   `completed`, or a traffic split edit sets the driver's share to zero.
//! - For progression runs, [`progression_driver_streak_executions_view_sql`]
//!   identifies every failing run that belonged to such a cross-item streak
//!   (both active and historical) using the same incremental island
//!   partitioning, so those failures do not accrue per-item progression strikes
//!   while the alert is active and do not retroactively blame items once the
//!   alert clears; new failures after a clearing success resume counting
//!   normally.

use super::*;
use crate::progression_candidates::{environment_failed_sql, execution_error_sql, launch_failed_sql};
use boss_engine_storage_values::driver_failure_streak::{
    POST_START_FAILURE_STREAK_MIN_ITEMS, POST_START_FAILURE_STREAK_THRESHOLD,
};
use boss_protocol::{FailureStreakPhase, FailureStreakRun, SpawnFailureStreak};

/// Qualifying post-start filter over `work_executions` alias `x`: finished
/// non-cancelled, started, non-launch-failed, non-environment-unreachable, with
/// a recorded driver and (once migrated) no structured engine-initiated `terminal_cause`.
fn qualifying_post_start_where_sql(x: &str, has_terminal_cause: bool) -> String {
    let launch_failed = launch_failed_sql(x);
    let environment_failed = environment_failed_sql(x);
    let terminal_cause_filter = if has_terminal_cause {
        format!("\n         AND NULLIF(TRIM({x}.terminal_cause), '') IS NULL")
    } else {
        String::new()
    };
    format!(
        "{x}.status IN ('completed', 'failed', 'orphaned', 'abandoned')
         AND {x}.started_at IS NOT NULL
         AND NULLIF(TRIM({x}.driver), '') IS NOT NULL{terminal_cause_filter}
         AND NOT ({launch_failed})
         AND NOT ({environment_failed})"
    )
}

fn format_execution_error(status: &str, raw_error: &str) -> String {
    if raw_error.trim().is_empty() {
        format!("execution ended {status} (no error recorded)")
    } else {
        raw_error.to_owned()
    }
}

#[path = "post_start_streak_schema.rs"]
mod schema;
pub(crate) use schema::{migrate, migrate_exclude_terminal_cause, refresh_triggers};

/// Indexed membership lookup; historical islands keep their final verdict
/// after recovery, while the current island uses its newest five failures.
pub(crate) fn progression_driver_streak_executions_view_sql() -> String {
    format!(
        "CREATE VIEW progression_driver_streak_executions AS
     SELECT m.execution_id FROM post_start_members m
     JOIN post_start_islands i ON i.id = m.island
     WHERE i.worker_kind = 'progression'
       AND i.failures >= {POST_START_FAILURE_STREAK_THRESHOLD}
       AND i.recent_items >= {POST_START_FAILURE_STREAK_MIN_ITEMS}"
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
    let latest_error = execution_error_sql("lx");
    let sql = format!(
        "SELECT i.id, i.driver, i.worker_kind, i.failures, i.distinct_items,
                first.finish_epoch, latest.finish_epoch,
                lx.id, lx.status, {latest_error}, i.recent_items
         FROM post_start_pairs p
         CROSS JOIN post_start_islands i ON i.id = p.island
         CROSS JOIN post_start_members first ON first.sequence = (
             SELECT sequence FROM post_start_members WHERE island = i.id ORDER BY sequence LIMIT 1)
         CROSS JOIN post_start_members latest ON latest.sequence = (
             SELECT sequence FROM post_start_members WHERE island = i.id ORDER BY sequence DESC LIMIT 1)
         CROSS JOIN work_executions lx ON lx.id = latest.execution_id
         ORDER BY i.driver, i.worker_kind"
    );
    let mut stmt = conn.prepare(&sql)?;
    let candidates = stmt
        .query_map([], |row| {
            let island_id: i64 = row.get(0)?;
            let driver: String = row.get(1)?;
            let worker_kind: String = row.get(2)?;
            let consecutive_failures: u32 = row.get(3)?;
            let distinct_work_items: u32 = row.get(4)?;
            if consecutive_failures < POST_START_FAILURE_STREAK_THRESHOLD
                || row.get::<_, u32>(10)? < POST_START_FAILURE_STREAK_MIN_ITEMS as u32
            {
                return Ok(None);
            }
            let first_failure_epoch_s: i64 = row.get(5)?;
            let latest_failure_epoch_s: i64 = row.get(6)?;
            let latest_execution_id: String = row.get(7)?;
            let latest_status: String = row.get(8)?;
            let raw_error: String = row.get(9)?;
            let latest_error = format_execution_error(&latest_status, &raw_error);
            Ok(Some((
                island_id,
                SpawnFailureStreak::builder()
                    .driver(driver)
                    .worker_kind(worker_kind)
                    .consecutive_failures(consecutive_failures)
                    .first_failure_epoch_s(first_failure_epoch_s)
                    .latest_failure_epoch_s(latest_failure_epoch_s)
                    .latest_error(latest_error)
                    .latest_execution_id(latest_execution_id)
                    .phase(FailureStreakPhase::PostStart)
                    .distinct_work_items(distinct_work_items)
                    .build(),
            )))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();

    if candidates.is_empty() {
        return Ok(Vec::new());
    }

    let member_error = execution_error_sql("x");
    let mut member_stmt = conn.prepare(&format!(
        "SELECT m.execution_id, m.work_item_id, x.status, m.finish_epoch, {member_error}
         FROM post_start_members m
         JOIN work_executions x ON x.id = m.execution_id
         WHERE m.island = ?1
         ORDER BY m.sequence DESC"
    ))?;

    let mut out = Vec::with_capacity(candidates.len());
    for (island_id, mut streak) in candidates {
        let runs = member_stmt
            .query_map([island_id], |row| {
                let execution_id: String = row.get(0)?;
                let work_item_id: String = row.get(1)?;
                let status: String = row.get(2)?;
                let finish_epoch_s: i64 = row.get(3)?;
                let raw_error: String = row.get(4)?;
                let reason = format_execution_error(&status, &raw_error);
                Ok(FailureStreakRun::builder()
                    .execution_id(execution_id)
                    .work_item_id(work_item_id)
                    .status(status)
                    .finish_epoch_s(finish_epoch_s)
                    .reason(reason)
                    .build())
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        streak.counted_runs = runs;
        out.push(streak);
    }
    Ok(out)
}

#[cfg(test)]
#[path = "post_start_streak_tests.rs"]
mod tests;
