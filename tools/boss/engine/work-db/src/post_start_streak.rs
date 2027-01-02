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
//!   failures remain included until it does. Structured intentional outcomes
//!   (`terminal_cause` or a prerequisite hold) are neutral: neither failures
//!   nor success boundaries.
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
use boss_protocol::{FailureStreakPhase, SpawnFailureStreak};

/// Qualifying post-start filter over `work_executions` alias `x`: finished
/// non-cancelled, started, non-launch-failed, non-environment-unreachable, with
/// a recorded driver.
fn qualifying_post_start_where_sql(x: &str) -> String {
    let launch_failed = launch_failed_sql(x);
    let environment_failed = environment_failed_sql(x);
    let participates = streak_participation_sql(x);
    format!(
        "{x}.status IN ('completed', 'failed', 'orphaned', 'abandoned')
         AND {x}.started_at IS NOT NULL
         AND NULLIF(TRIM({x}.driver), '') IS NOT NULL
         AND NOT ({launch_failed})
         AND NOT ({environment_failed})
         AND ({participates})"
    )
}

/// Metadata key backing the `owner_question_neutral_run` kill switch.
pub(crate) const OWNER_QUESTION_NEUTRAL_RUN_METADATA_KEY: &str = crate::flags::OWNER_QUESTION_NEUTRAL_RUN.name;

/// Whether runs ending on a worker-submitted owner question are treated as
/// neutral (`terminal_cause = 'awaiting_owner_answer'`). Defaults to `true`.
pub(crate) fn owner_question_neutral_run_enabled(conn: &Connection) -> Result<bool> {
    let raw: String = conn.query_row(
        "SELECT COALESCE((SELECT value FROM metadata WHERE key = ?1), 'true')",
        [OWNER_QUESTION_NEUTRAL_RUN_METADATA_KEY],
        |row| row.get(0),
    )?;
    Ok(raw != "false")
}

/// SQL predicate matching executions with no structured terminal cause, or with
/// `awaiting_owner_answer` while the `owner_question_neutral_run` kill switch is off.
/// `prefix` is either `""` (unqualified) or `"alias."` (e.g. `"x."`, `"we."`).
pub(crate) fn unclassified_terminal_cause_sql(prefix: &str) -> String {
    let awaiting = boss_protocol::TERMINAL_CAUSE_AWAITING_OWNER_ANSWER;
    format!(
        "({prefix}terminal_cause IS NULL OR ({prefix}terminal_cause = '{awaiting}' AND COALESCE((SELECT value FROM metadata WHERE key = '{OWNER_QUESTION_NEUTRAL_RUN_METADATA_KEY}'), 'true') = 'false'))"
    )
}

/// Engine-classified intentional outcomes are neutral, including completed holds.
fn streak_participation_sql(x: &str) -> String {
    let unclassified = unclassified_terminal_cause_sql(&format!("{x}."));
    format!(
        "COALESCE((SELECT value FROM metadata WHERE key = 'post_start_streak_intentional_outcomes'), 'true') = 'false'
              OR ({unclassified} AND COALESCE({x}.run_done_outcome, '') <> 'waiting_prerequisites')"
    )
}

#[path = "post_start_streak_schema.rs"]
mod schema;
pub(crate) use schema::preserve_reset_boundaries;
pub(crate) use schema::refresh_triggers;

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
    /// Mirror the runtime kill switch and rebuild membership only on a toggle.
    pub fn set_post_start_streak_intentional_outcomes(&self, enabled: bool) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let previous: String = tx.query_row(
            "SELECT COALESCE((SELECT value FROM metadata WHERE key = 'post_start_streak_intentional_outcomes'), 'true')",
            [], |row| row.get(0))?;
        let value = if enabled { "true" } else { "false" };
        if previous != value {
            schema::preserve_reset_boundaries(&tx)?;
            tx.execute(
                "INSERT INTO metadata(key, value) VALUES ('post_start_streak_intentional_outcomes', ?1)
                ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                [value],
            )?;
            schema::rebuild_intentional_outcomes(&tx)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Mirror the `owner_question_neutral_run` kill switch and rebuild streak
    /// membership only on a toggle.
    pub fn set_owner_question_neutral_run(&self, enabled: bool) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let previous: String = tx.query_row(
            "SELECT COALESCE((SELECT value FROM metadata WHERE key = ?1), 'true')",
            [OWNER_QUESTION_NEUTRAL_RUN_METADATA_KEY],
            |row| row.get(0),
        )?;
        let value = if enabled { "true" } else { "false" };
        if previous != value {
            schema::preserve_reset_boundaries(&tx)?;
            tx.execute(
                "INSERT INTO metadata(key, value) VALUES (?1, ?2)
                ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![OWNER_QUESTION_NEUTRAL_RUN_METADATA_KEY, value],
            )?;
            schema::rebuild_intentional_outcomes(&tx)?;
        }
        tx.commit()?;
        Ok(())
    }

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
        "SELECT i.driver, i.worker_kind, i.failures, i.distinct_items,
                first.finish_epoch, latest.finish_epoch,
                lx.id, lx.status, {latest_error}, i.recent_items, i.id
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
    let rows = stmt.query_map([], |row| {
        let driver: String = row.get(0)?;
        let worker_kind: String = row.get(1)?;
        let consecutive_failures: u32 = row.get(2)?;
        let distinct_work_items: u32 = row.get(3)?;
        if consecutive_failures < POST_START_FAILURE_STREAK_THRESHOLD
            || row.get::<_, u32>(9)? < POST_START_FAILURE_STREAK_MIN_ITEMS as u32
        {
            return Ok(None);
        }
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
        let island: i64 = row.get(10)?;
        let mut members = conn.prepare(&format!(
            "SELECT x.id, x.status, x.terminal_cause, {} FROM post_start_members m
             JOIN work_executions x ON x.id = m.execution_id
             WHERE m.island = ?1 ORDER BY m.sequence DESC LIMIT 10",
            execution_error_sql("x")
        ))?;
        let mut counted_runs = members
            .query_map([island], |member| {
                let id: String = member.get(0)?;
                let status: String = member.get(1)?;
                let cause: Option<String> = member.get(2)?;
                let error: String = member.get(3)?;
                let excerpt = error.split_whitespace().collect::<Vec<_>>().join(" ");
                let error = if excerpt.is_empty() {
                    "(no error recorded)".to_owned()
                } else {
                    let mut clipped: String = excerpt.chars().take(240).collect();
                    if excerpt.chars().count() > 240 {
                        clipped.push('…');
                    }
                    clipped
                };
                let cause = cause.as_deref().unwrap_or("unclassified failure");
                Ok(format!("{id}: started, ended {status}; cause: {cause}; {error}"))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        counted_runs.reverse();
        let omitted = consecutive_failures as usize - counted_runs.len();
        if omitted > 0 {
            counted_runs.insert(0, format!("{omitted} earlier runs omitted"));
        }
        Ok(Some(
            SpawnFailureStreak::builder()
                .driver(driver)
                .worker_kind(worker_kind)
                .consecutive_failures(consecutive_failures)
                .first_failure_epoch_s(first_failure_epoch_s)
                .latest_failure_epoch_s(latest_failure_epoch_s)
                .latest_error(latest_error)
                .latest_execution_id(latest_execution_id)
                .counted_runs(counted_runs)
                .phase(FailureStreakPhase::PostStart)
                .distinct_work_items(distinct_work_items)
                .build(),
        ))
    })?;
    Ok(rows
        .collect::<rusqlite::Result<Vec<_>>>()?
        .into_iter()
        .flatten()
        .collect())
}

#[cfg(test)]
#[path = "post_start_streak_tests.rs"]
mod tests;
