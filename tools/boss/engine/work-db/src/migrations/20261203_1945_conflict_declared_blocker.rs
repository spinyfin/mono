pub(super) const MIGRATION: super::MigrationSpec = super::MigrationSpec {
    id: crate::conflict_stop::DECLARED_BLOCKER_MIGRATION_ID,
    apply: crate::conflict_stop::migrate_declared_blocker,
};

#[cfg(test)]
mod tests {
    use crate::schema_init::table_has_column;

    #[test]
    fn conflict_declared_blocker_migration_adds_columns_on_upgrade() {
        let (dir, db) = crate::test_support::open_db();
        let path = db.path().to_path_buf();
        {
            let conn = db.connect().unwrap();
            assert!(table_has_column(&conn, "conflict_resolutions", "observed_base_sha").unwrap());
            assert!(table_has_column(&conn, "conflict_resolutions", "declared_blocker").unwrap());
            assert!(table_has_column(&conn, "work_executions", "last_failed_command").unwrap());
            conn.execute_batch(
                "ALTER TABLE conflict_resolutions DROP COLUMN observed_base_sha;
                 ALTER TABLE conflict_resolutions DROP COLUMN declared_blocker;
                 ALTER TABLE work_executions DROP COLUMN last_failed_command;
                 DELETE FROM schema_migrations WHERE id = '20261203_1945_conflict_declared_blocker';",
            )
            .unwrap();
            assert!(!table_has_column(&conn, "conflict_resolutions", "observed_base_sha").unwrap());
            assert!(!table_has_column(&conn, "conflict_resolutions", "declared_blocker").unwrap());
            assert!(!table_has_column(&conn, "work_executions", "last_failed_command").unwrap());
        }
        drop(db);
        let upgraded = crate::WorkDb::open(path).unwrap();
        let conn = upgraded.connect().unwrap();
        assert!(table_has_column(&conn, "conflict_resolutions", "observed_base_sha").unwrap());
        assert!(table_has_column(&conn, "conflict_resolutions", "declared_blocker").unwrap());
        assert!(table_has_column(&conn, "work_executions", "last_failed_command").unwrap());
        let applied: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM schema_migrations WHERE id = '20261203_1945_conflict_declared_blocker'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(applied, 1);
        drop(dir);
    }
}
