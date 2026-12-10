pub(super) const MIGRATION: super::MigrationSpec = super::MigrationSpec {
    id: crate::run_rows::RUN_TOOL_CLASSES_MIGRATION_ID,
    apply: crate::run_rows::migrate_run_tool_classes,
};

#[cfg(test)]
mod tests {
    use crate::schema_init::table_has_column;

    #[test]
    fn run_tool_classes_migration_adds_nullable_column_without_inventing_values() {
        let (dir, db) = crate::test_support::open_db();
        let path = db.path().to_path_buf();
        {
            let conn = db.connect().unwrap();
            assert!(
                table_has_column(&conn, "work_runs", "tool_calls_json").unwrap(),
                "the current fixture already includes tool_calls_json"
            );
            conn.execute_batch(
                "INSERT INTO products (id, name, slug, status, created_at, updated_at)
                    VALUES ('p', 'p', 'p', 'active', '1', '1');
                 INSERT INTO tasks (id, product_id, kind, name, status, created_at, updated_at)
                    VALUES ('t', 'p', 'chore', 't', 'done', '1', '1');
                 INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, created_at)
                    VALUES ('e', 't', 'chore_implementation', 'completed', 'r', '1');
                 INSERT INTO work_runs (id, execution_id, agent_id, status, created_at)
                    VALUES ('r', 'e', 'a', 'completed', '1');
                 ALTER TABLE work_runs DROP COLUMN tool_calls_json;
                 DELETE FROM schema_migrations WHERE id = '20261128_2019_run_tool_classes';",
            )
            .unwrap();
            assert!(
                !table_has_column(&conn, "work_runs", "tool_calls_json").unwrap(),
                "upgrade fixture must start without tool_calls_json"
            );
        }
        drop(db);
        let upgraded = crate::WorkDb::open(path).unwrap();
        let conn = upgraded.connect().unwrap();
        assert!(
            table_has_column(&conn, "work_runs", "tool_calls_json").unwrap(),
            "opening an older database must add tool_calls_json"
        );
        let value: Option<String> = conn
            .query_row("SELECT tool_calls_json FROM work_runs WHERE id = 'r'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(value, None, "existing rows must remain NULL, never backfilled");
        let applied: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM schema_migrations WHERE id = '20261128_2019_run_tool_classes'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(applied, 1, "the upgrade must record the named migration");
        drop(dir);
    }
}
