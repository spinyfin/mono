use anyhow::Result;
use rusqlite::Connection;

pub(super) const MIGRATION: super::MigrationSpec = super::MigrationSpec {
    id: "20261118_0258_execution_launch_failed",
    apply: migrate,
};

fn migrate(conn: &Connection) -> Result<()> {
    if !crate::schema_init::table_has_column(conn, "work_executions", "launch_failed")? {
        conn.execute_batch("ALTER TABLE work_executions ADD COLUMN launch_failed INTEGER NOT NULL DEFAULT 0")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use crate::schema_init::migrations::{CREATE_LEDGER, apply};
    use crate::schema_init::registry;

    #[test]
    fn launch_failure_migration_preserves_started_runs_and_is_applied_once() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(CREATE_LEDGER).unwrap();
        conn.execute_batch(
            "CREATE TABLE work_executions (id TEXT PRIMARY KEY, status TEXT, started_at TEXT);
             INSERT INTO work_executions VALUES ('started', 'failed', '123');",
        )
        .unwrap();
        let migration = registry::all()
            .into_iter()
            .find(|m| m.id == super::MIGRATION.id)
            .unwrap();
        for _ in 0..2 {
            let tx = conn.transaction().unwrap();
            apply(&tx, std::slice::from_ref(&migration), None).unwrap();
            tx.commit().unwrap();
        }
        let row: (String, String, bool) = conn
            .query_row(
                "SELECT status, started_at, launch_failed FROM work_executions WHERE id = 'started'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(row, ("failed".into(), "123".into(), false));
    }
}
