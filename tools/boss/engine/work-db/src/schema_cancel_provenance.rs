//! Additive storage for cancellation attribution; existing writers remain valid.

use super::{Connection, Result, table_has_column};

pub(super) const MIGRATION_ID: &str = "20261120_1032_cancel_provenance_columns";
const COLUMNS: [&str; 3] = ["cancel_source", "cancel_actor", "cancel_reason"];

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    for column in COLUMNS {
        if !table_has_column(conn, "work_executions", column)? {
            conn.execute_batch(&format!("ALTER TABLE work_executions ADD COLUMN {column} TEXT"))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_schema_and_replay_preserve_data_and_allow_unattributed_writes() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE work_executions (id TEXT PRIMARY KEY, status TEXT, cancel_source TEXT);
             INSERT INTO work_executions VALUES ('old', 'cancelled', 'app');",
        )
        .unwrap();
        migrate(&conn).unwrap();
        conn.execute_batch(
            "UPDATE work_executions SET cancel_actor = 'operator', cancel_reason = 'stop' WHERE id = 'old';
             INSERT INTO work_executions (id, status) VALUES ('new', 'running');
             UPDATE work_executions SET status = 'abandoned' WHERE id = 'new';",
        )
        .unwrap();
        migrate(&conn).unwrap();
        let stored: (String, String, String) = conn
            .query_row(
                "SELECT cancel_source, cancel_actor, cancel_reason FROM work_executions WHERE id = 'old'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(stored, ("app".into(), "operator".into(), "stop".into()));
        let absent: bool = conn
            .query_row(
                "SELECT cancel_source IS NULL AND cancel_actor IS NULL AND cancel_reason IS NULL
                 FROM work_executions WHERE id = 'new'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(absent);
    }
}
