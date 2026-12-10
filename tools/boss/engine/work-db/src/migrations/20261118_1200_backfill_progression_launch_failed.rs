use anyhow::Result;
use rusqlite::Connection;

pub(super) const MIGRATION: super::MigrationSpec = super::MigrationSpec {
    id: "20261118_1200_backfill_progression_launch_failed",
    apply: migrate,
};

fn migrate(conn: &Connection) -> Result<()> {
    // Runs that failed before the marker existed were classified by
    // their pre-start count or missing start time; record that
    // classification so the predicate no longer needs the count.
    conn.execute_batch(
        "UPDATE work_executions SET launch_failed = 1
         WHERE kind = 'progression' AND status = 'failed' AND launch_failed = 0
           AND (pre_start_failure_count > 0 OR started_at IS NULL)",
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use crate::schema_init::migrations::{CREATE_LEDGER, apply};
    use crate::schema_init::registry;

    #[test]
    fn launch_failed_backfill_marks_old_unstarted_progression_failures() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(CREATE_LEDGER).unwrap();
        conn.execute_batch(
            "CREATE TABLE work_executions (
                 id TEXT PRIMARY KEY, kind TEXT, status TEXT, started_at TEXT,
                 pre_start_failure_count INTEGER NOT NULL DEFAULT 0,
                 launch_failed INTEGER NOT NULL DEFAULT 0);
             INSERT INTO work_executions (id, kind, status, started_at, pre_start_failure_count) VALUES
                 ('counted', 'progression', 'failed', '5', 1),
                 ('unstarted', 'progression', 'failed', NULL, 0),
                 ('died', 'progression', 'failed', '5', 0),
                 ('other_kind', 'work', 'failed', NULL, 1);",
        )
        .unwrap();
        let migration = registry::all()
            .into_iter()
            .find(|m| m.id == super::MIGRATION.id)
            .unwrap();
        let tx = conn.transaction().unwrap();
        apply(&tx, std::slice::from_ref(&migration), None).unwrap();
        tx.commit().unwrap();
        let marked: Vec<String> = conn
            .prepare("SELECT id FROM work_executions WHERE launch_failed = 1 ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(marked, vec!["counted", "unstarted"]);
    }
}
