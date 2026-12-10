//! Automation provenance outlives the automation that created a task.

use super::*;

pub(crate) const MIGRATION_ID: &str = "20261210_0454_automation_provenance_survives_deletion";

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    // Replace only this column, preserving the rest of tasks (including
    // columns introduced by independent migrations) and all provenance values.
    // Creation still validates the automation; historical provenance is not a
    // live foreign key. The enclosing migration transaction makes this atomic.
    conn.execute_batch(
        "CREATE TEMP TABLE automation_provenance_backup (id TEXT PRIMARY KEY, source_automation_id TEXT);
         INSERT INTO automation_provenance_backup
             SELECT id, source_automation_id FROM tasks WHERE source_automation_id IS NOT NULL;
         DROP INDEX tasks_source_automation_idx;
         ALTER TABLE tasks DROP COLUMN source_automation_id;
         ALTER TABLE tasks ADD COLUMN source_automation_id TEXT;
         UPDATE tasks SET source_automation_id = (
             SELECT source_automation_id FROM automation_provenance_backup WHERE id = tasks.id
         ) WHERE id IN (SELECT id FROM automation_provenance_backup);
         DROP TABLE automation_provenance_backup;
         CREATE INDEX tasks_source_automation_idx
             ON tasks(source_automation_id, status) WHERE source_automation_id IS NOT NULL;",
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn automation_provenance_migration_preserves_values_and_other_foreign_keys() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             CREATE TABLE automations (id TEXT PRIMARY KEY);
             CREATE TABLE products (id TEXT PRIMARY KEY);
             CREATE TABLE tasks (
                 id TEXT PRIMARY KEY, product_id TEXT REFERENCES products(id),
                 status TEXT, source_automation_id TEXT REFERENCES automations(id),
                 unrelated_column TEXT
             );
             CREATE INDEX tasks_source_automation_idx ON tasks(source_automation_id, status)
                 WHERE source_automation_id IS NOT NULL;
             INSERT INTO automations VALUES ('auto');
             INSERT INTO products VALUES ('product');
             INSERT INTO tasks VALUES ('created', 'product', 'todo', 'auto', 'keep me');
             INSERT INTO tasks VALUES ('human', 'product', 'done', NULL, 'also keep');
             BEGIN IMMEDIATE;",
        )
        .unwrap();
        migrate(&conn).unwrap();
        conn.execute_batch("COMMIT; DELETE FROM automations WHERE id = 'auto';")
            .unwrap();
        let values: (String, String, String) = conn
            .query_row(
                "SELECT source_automation_id, status, unrelated_column FROM tasks WHERE id = 'created'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(values, ("auto".into(), "todo".into(), "keep me".into()));
        let human_source: Option<String> = conn
            .query_row("SELECT source_automation_id FROM tasks WHERE id = 'human'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert!(human_source.is_none());
        assert!(conn.execute("DELETE FROM products", []).is_err());
        assert_eq!(
            conn.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        assert!(
            conn.prepare(
                "SELECT * FROM tasks INDEXED BY tasks_source_automation_idx WHERE source_automation_id = 'auto'"
            )
            .is_ok()
        );
    }
}
