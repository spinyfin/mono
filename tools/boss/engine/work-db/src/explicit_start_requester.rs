//! Who asked for an explicit start, so the Activity feed can credit them.
//!
//! An explicit start records its requester on the execution. The run it causes
//! takes the value over, so a later automatic run of the same execution is not
//! credited to that requester.

use super::*;
use crate::schema_init::table_has_column;

pub(crate) const MIGRATION_ID: &str = "20270101_2037_explicit_start_requester";

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    if !table_has_column(conn, "work_executions", "explicit_start_actor")? {
        conn.execute_batch("ALTER TABLE work_executions ADD COLUMN explicit_start_actor TEXT;")?;
    }
    if !table_has_column(conn, "work_runs", "start_requester")? {
        conn.execute_batch("ALTER TABLE work_runs ADD COLUMN start_requester TEXT;")?;
    }
    Ok(())
}

/// Record `actor` as the requester of the start `execution` is waiting for.
/// The engine acting on its own is not a requester, and an execution already
/// running is not started again by the request.
pub(crate) fn record(conn: &Connection, execution: &WorkExecution, actor: &str) -> Result<()> {
    let automatic = [
        boss_protocol::LAST_STATUS_ACTOR_ENGINE,
        boss_protocol::LAST_STATUS_ACTOR_PROGRESSION,
    ];
    if automatic.contains(&actor) || !execution.status.is_pre_run() {
        return Ok(());
    }
    conn.execute(
        "UPDATE work_executions SET explicit_start_actor = ?2 WHERE id = ?1",
        params![execution.id, actor],
    )?;
    Ok(())
}

/// Forget a pending request whose start was rolled back.
pub(crate) fn clear(conn: &Connection, execution_id: &str) -> Result<()> {
    conn.execute(
        "UPDATE work_executions SET explicit_start_actor = NULL WHERE id = ?1",
        [execution_id],
    )?;
    Ok(())
}

/// Move the pending requester onto the run that is starting.
pub(crate) fn hand_to_run(conn: &Connection, execution_id: &str, run_id: &str) -> Result<()> {
    conn.execute(
        "UPDATE work_runs
            SET start_requester = (SELECT explicit_start_actor FROM work_executions WHERE id = ?2)
          WHERE id = ?1",
        params![run_id, execution_id],
    )?;
    clear(conn, execution_id)
}

/// Give the requester back to an execution whose unfinished run is about to be
/// cancelled before launch, so the run that replaces it is still credited.
pub(crate) fn take_back_from_unfinished_run(conn: &Connection, execution_id: &str) -> Result<()> {
    conn.execute(
        "UPDATE work_executions
            SET explicit_start_actor = COALESCE(explicit_start_actor,
                (SELECT start_requester FROM work_runs
                  WHERE execution_id = ?1 AND finished_at IS NULL
                  ORDER BY rowid DESC LIMIT 1))
          WHERE id = ?1",
        [execution_id],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upgrade_adds_the_columns_and_records_the_migration() {
        let (dir, db) = crate::test_support::open_db();
        let path = db.path().to_path_buf();
        db.connect()
            .unwrap()
            .execute_batch(&format!(
                "ALTER TABLE work_executions DROP COLUMN explicit_start_actor;
                 ALTER TABLE work_runs DROP COLUMN start_requester;
                 DELETE FROM schema_migrations WHERE id = '{MIGRATION_ID}';"
            ))
            .unwrap();
        drop(db);
        let upgraded = crate::test_support::open_with_cached_schema(path).unwrap();
        let conn = upgraded.connect().unwrap();
        assert!(table_has_column(&conn, "work_executions", "explicit_start_actor").unwrap());
        assert!(table_has_column(&conn, "work_runs", "start_requester").unwrap());
        let applied: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM schema_migrations WHERE id = ?1",
                [MIGRATION_ID],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(applied, 1);
        drop(dir);
    }
}
