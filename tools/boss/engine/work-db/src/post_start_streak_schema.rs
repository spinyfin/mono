//! Incremental success-delimited streak islands.
//!
//! Terminal events receive a monotonic SQLite sequence in the same transaction
//! as the status transition. Recurring reads visit current pairs or seek one
//! execution's island; they never sort execution history. Corrections to failure
//! classification update membership without changing terminal order.

use super::*;
use boss_engine_storage_values::driver_failure_streak::worker_kind_label_sql;

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS post_start_islands (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             driver TEXT NOT NULL, worker_kind TEXT NOT NULL,
             failures INTEGER NOT NULL DEFAULT 0, recent_items INTEGER NOT NULL DEFAULT 0,
             distinct_items INTEGER NOT NULL DEFAULT 0
         );
         CREATE TABLE IF NOT EXISTS post_start_items (
             island INTEGER NOT NULL REFERENCES post_start_islands(id),
             work_item_id TEXT NOT NULL, failures INTEGER NOT NULL,
             PRIMARY KEY(island, work_item_id)
         );
         CREATE TABLE IF NOT EXISTS post_start_pairs (
             driver TEXT NOT NULL, worker_kind TEXT NOT NULL,
             island INTEGER NOT NULL REFERENCES post_start_islands(id),
             PRIMARY KEY(driver, worker_kind)
         );
         CREATE TABLE IF NOT EXISTS post_start_terminals (
             sequence INTEGER PRIMARY KEY AUTOINCREMENT,
             execution_id TEXT NOT NULL UNIQUE REFERENCES work_executions(id) ON DELETE CASCADE,
             island INTEGER REFERENCES post_start_islands(id)
         );
         CREATE TABLE IF NOT EXISTS post_start_members (
             execution_id TEXT PRIMARY KEY REFERENCES work_executions(id) ON DELETE CASCADE,
             sequence INTEGER NOT NULL UNIQUE,
             island INTEGER NOT NULL REFERENCES post_start_islands(id),
             work_item_id TEXT NOT NULL, finish_epoch INTEGER NOT NULL
         );
         CREATE INDEX IF NOT EXISTS post_start_members_island ON post_start_members(island, sequence);",
    )?;
    refresh_triggers(conn)?;
    // One-time upgrade replay. Older rows have only second-resolution finish
    // times; new transitions use the sequence above, including same-second ones.
    conn.execute_batch(
        "INSERT OR IGNORE INTO post_start_terminals(execution_id)
         SELECT id FROM work_executions
         WHERE status IN ('completed', 'failed', 'orphaned', 'abandoned')
         ORDER BY COALESCE(CAST(finished_at AS INTEGER), CAST(created_at AS INTEGER)), rowid;",
    )?;
    Ok(())
}

/// Refresh generated worker-kind cases on upgrade, including newly added
/// execution kinds, without replaying or scanning terminal history.
pub(crate) fn refresh_triggers(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS post_start_resets (
             sequence INTEGER NOT NULL, driver TEXT NOT NULL, worker_kind TEXT NOT NULL,
             PRIMARY KEY(sequence, driver, worker_kind)
         );",
    )?;
    let mut qualifying = qualifying_post_start_where_sql("x");
    // The original streak migration predates the structured cause column.
    // Later migrations and runtime refreshes install the full predicate.
    if !crate::schema_init::table_has_column(conn, "work_executions", "terminal_cause")? {
        qualifying = qualifying.replace("x.terminal_cause IS NULL", "1");
    }
    // Keep an island position for unreachable failures too, so later error
    // corrections can change membership without inventing a new finish order.
    let eligible = qualifying_post_start_where_sql("x")
        .replace(&format!("AND NOT ({})", environment_failed_sql("x")), "")
        .replace(&format!("AND ({})", streak_participation_sql("x")), "");
    let worker = worker_kind_label_sql("x.kind");
    for trigger in [
        "post_start_member_insert",
        "post_start_member_delete",
        "post_start_terminal_insert",
        "post_start_execution_insert",
        "post_start_execution_terminal",
        "post_start_execution_classification",
        "post_start_run_insert",
        "post_start_run_update",
    ] {
        conn.execute_batch(&format!("DROP TRIGGER IF EXISTS {trigger}"))?;
    }

    conn.execute_batch(&format!(
        "CREATE TRIGGER post_start_member_insert AFTER INSERT ON post_start_members BEGIN
             INSERT INTO post_start_items(island, work_item_id, failures)
             VALUES (NEW.island, NEW.work_item_id, 1)
             ON CONFLICT(island, work_item_id) DO UPDATE SET failures = failures + 1;
             UPDATE post_start_islands SET failures = failures + 1,
                 distinct_items = distinct_items + (
                     SELECT failures = 1 FROM post_start_items
                     WHERE island = NEW.island AND work_item_id = NEW.work_item_id),
                 recent_items = (SELECT COUNT(DISTINCT work_item_id) FROM (
                     SELECT work_item_id FROM post_start_members WHERE island = NEW.island
                     ORDER BY sequence DESC LIMIT {POST_START_FAILURE_STREAK_THRESHOLD}))
             WHERE id = NEW.island;
         END;
         CREATE TRIGGER post_start_member_delete AFTER DELETE ON post_start_members BEGIN
             UPDATE post_start_islands SET failures = failures - 1,
                 distinct_items = distinct_items - (
                     SELECT failures = 1 FROM post_start_items
                     WHERE island = OLD.island AND work_item_id = OLD.work_item_id),
                 recent_items = (SELECT COUNT(DISTINCT work_item_id) FROM (
                     SELECT work_item_id FROM post_start_members WHERE island = OLD.island
                     ORDER BY sequence DESC LIMIT {POST_START_FAILURE_STREAK_THRESHOLD}))
             WHERE id = OLD.island;
             UPDATE post_start_items SET failures = failures - 1
             WHERE island = OLD.island AND work_item_id = OLD.work_item_id;
             DELETE FROM post_start_items WHERE island = OLD.island
                 AND work_item_id = OLD.work_item_id AND failures = 0;
         END;
         CREATE TRIGGER post_start_terminal_insert AFTER INSERT ON post_start_terminals BEGIN
             INSERT INTO post_start_islands(driver, worker_kind)
             SELECT TRIM(x.driver), {worker} FROM work_executions x
             WHERE x.id = NEW.execution_id AND {eligible} AND x.status <> 'completed'
               AND NOT EXISTS (SELECT 1 FROM post_start_pairs p
                               WHERE p.driver = TRIM(x.driver) AND p.worker_kind = {worker});
             INSERT OR IGNORE INTO post_start_pairs(driver, worker_kind, island)
             SELECT TRIM(x.driver), {worker}, last_insert_rowid() FROM work_executions x
             WHERE x.id = NEW.execution_id AND {eligible} AND x.status <> 'completed';
             UPDATE post_start_terminals SET island = (
                 SELECT p.island FROM work_executions x JOIN post_start_pairs p
                 ON p.driver = TRIM(x.driver) AND p.worker_kind = {worker}
                 WHERE x.id = NEW.execution_id AND {eligible} AND x.status <> 'completed')
             WHERE sequence = NEW.sequence;
             INSERT INTO post_start_members(execution_id, sequence, island, work_item_id, finish_epoch)
             SELECT x.id, NEW.sequence, t.island, x.work_item_id,
                    COALESCE(CAST(x.finished_at AS INTEGER), CAST(x.created_at AS INTEGER))
             FROM work_executions x CROSS JOIN post_start_terminals t ON t.execution_id = x.id
             WHERE x.id = NEW.execution_id AND t.island IS NOT NULL AND {qualifying};
             DELETE FROM post_start_pairs WHERE (driver, worker_kind) IN (
                 SELECT TRIM(x.driver), {worker} FROM work_executions x
                 WHERE x.id = NEW.execution_id AND {qualifying} AND x.status = 'completed');
             DELETE FROM post_start_pairs WHERE (driver, worker_kind) IN (
                 SELECT driver, worker_kind FROM post_start_resets WHERE sequence = NEW.sequence);
         END;"
    ))?;
    conn.execute_batch(&format!(
        "CREATE TRIGGER post_start_execution_insert AFTER INSERT ON work_executions
         WHEN NEW.status IN ('completed', 'failed', 'orphaned', 'abandoned') BEGIN
             INSERT INTO post_start_terminals(execution_id) VALUES (NEW.id);
         END;
         CREATE TRIGGER post_start_execution_terminal AFTER UPDATE OF status ON work_executions
         WHEN NEW.status <> OLD.status BEGIN
             DELETE FROM post_start_members WHERE execution_id = NEW.id;
             DELETE FROM post_start_terminals WHERE execution_id = NEW.id;
             INSERT INTO post_start_terminals(execution_id)
             SELECT NEW.id WHERE NEW.status IN ('completed', 'failed', 'orphaned', 'abandoned');
         END;
         CREATE TRIGGER post_start_execution_classification
         AFTER UPDATE OF last_error, launch_failed, started_at, terminal_cause, run_done_outcome ON work_executions
         WHEN NEW.status = OLD.status BEGIN
             DELETE FROM post_start_members WHERE execution_id = NEW.id
               AND NOT EXISTS (SELECT 1 FROM work_executions x WHERE x.id = NEW.id AND {qualifying});
             INSERT OR IGNORE INTO post_start_members(execution_id, sequence, island, work_item_id, finish_epoch)
             SELECT x.id, t.sequence, t.island, x.work_item_id,
                    COALESCE(CAST(x.finished_at AS INTEGER), CAST(x.created_at AS INTEGER))
             FROM work_executions x CROSS JOIN post_start_terminals t ON t.execution_id = x.id
             WHERE x.id = NEW.id AND t.island IS NOT NULL AND {qualifying};
         END;"
    ))?;
    // Run-level errors can arrive after the execution's terminal write.
    for (name, event) in [("insert", "INSERT"), ("update", "UPDATE OF error_text")] {
        conn.execute_batch(&format!(
            "CREATE TRIGGER post_start_run_{name} AFTER {event} ON work_runs BEGIN
                 UPDATE work_executions SET last_error = last_error
                 WHERE id = NEW.execution_id AND status IN ('failed', 'orphaned', 'abandoned')
                   AND NULLIF(TRIM(last_error), '') IS NULL;
             END;"
        ))?;
    }
    Ok(())
}

/// Replay durable terminal order once on upgrade (or an explicit runtime toggle),
/// removing stale failures and success boundaries from intentional outcomes.
pub(crate) fn rebuild_intentional_outcomes(conn: &Connection) -> Result<()> {
    add_reset_boundaries(conn)?;
    conn.execute_batch(
        "CREATE TEMP TABLE streak_replay AS SELECT sequence, execution_id FROM post_start_terminals;
         DELETE FROM post_start_members;
         DELETE FROM post_start_pairs;
         DELETE FROM post_start_items;
         DELETE FROM post_start_terminals;
         DELETE FROM post_start_islands;
         INSERT INTO post_start_terminals(sequence, execution_id)
         SELECT sequence, execution_id FROM streak_replay ORDER BY sequence;
         DROP TABLE streak_replay;",
    )?;
    Ok(())
}

/// Record legacy reset boundaries and classify verified main-CI holds, without
/// replaying terminal history. This is all a database needs once it has been
/// replayed: a recovered boundary belongs to an island that has already ended,
/// and the classification trigger drops a newly classified hold from its island.
pub(crate) fn add_reset_boundaries(conn: &Connection) -> Result<()> {
    preserve_reset_boundaries(conn)?;
    refresh_triggers(conn)?;
    conn.execute_batch(
        "UPDATE work_executions SET terminal_cause = 'waiting_main_ci'
         WHERE terminal_cause IS NULL AND status = 'failed' AND EXISTS (
             SELECT 1 FROM ci_main_red_waits w
             WHERE w.work_item_id = work_executions.work_item_id
               AND w.created_at = work_executions.finished_at)
           AND EXISTS (SELECT 1 FROM worker_proposals p
               WHERE p.execution_id = work_executions.id AND p.kind = 'run_done' AND p.state = 'applied'
                 AND json_valid(p.payload_json)
                 AND json_type(p.payload_json, '$.main_red') = 'object');",
    )?;
    Ok(())
}

/// Older zero-share resets only removed the current pair. Recover those
/// boundaries from islands that ended without a successful run. Thereafter
/// traffic edits record their boundaries explicitly, independently of outcomes.
pub(crate) fn preserve_reset_boundaries(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS post_start_resets (
             sequence INTEGER NOT NULL, driver TEXT NOT NULL, worker_kind TEXT NOT NULL,
             PRIMARY KEY(sequence, driver, worker_kind)
         );",
    )?;
    let initialized: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM metadata WHERE key = 'post_start_reset_boundaries')",
        [],
        |row| row.get(0),
    )?;
    if !initialized {
        conn.execute_batch(&reset_boundaries_sql())?;
        conn.execute_batch("INSERT INTO metadata(key, value) VALUES ('post_start_reset_boundaries', 'true');")?;
    }
    Ok(())
}

/// This runs during `WorkDb::init` before the planner has statistics for the
/// streak tables. `CROSS JOIN` keeps `t` as the outer loop, bounded by its
/// sequence range; without it SQLite can drive from every completed execution
/// once per island, which is quadratic in history.
pub(crate) fn reset_boundaries_sql() -> String {
    let worker = worker_kind_label_sql("x.kind");
    let eligible =
        qualifying_post_start_where_sql("x").replace(&format!("AND ({})", streak_participation_sql("x")), "");
    format!(
        "WITH bounds AS (
            SELECT island, MIN(sequence) AS first_sequence, MAX(sequence) AS last_sequence
            FROM post_start_terminals WHERE island IS NOT NULL GROUP BY island
        ), ordered AS (
            SELECT i.*, b.last_sequence,
                LEAD(b.first_sequence) OVER (
                    PARTITION BY i.driver, i.worker_kind ORDER BY b.first_sequence) AS next_sequence
            FROM post_start_islands i JOIN bounds b ON b.island = i.id
        )
        INSERT OR IGNORE INTO post_start_resets(sequence, driver, worker_kind)
        SELECT i.last_sequence, i.driver, i.worker_kind FROM ordered i
        WHERE NOT EXISTS (SELECT 1 FROM post_start_pairs WHERE island = i.id)
          AND NOT EXISTS (
              SELECT 1 FROM post_start_terminals t CROSS JOIN work_executions x ON x.id = t.execution_id
              WHERE TRIM(x.driver) = i.driver AND {worker} = i.worker_kind
                AND x.status = 'completed' AND {eligible}
                AND t.sequence > i.last_sequence
                AND t.sequence < COALESCE(i.next_sequence, 9223372036854775807));"
    )
}
