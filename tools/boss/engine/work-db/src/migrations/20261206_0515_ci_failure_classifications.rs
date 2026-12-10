pub(super) const MIGRATION: super::MigrationSpec = super::MigrationSpec {
    id: crate::ci_failure_classifications::MIGRATION_ID,
    apply: crate::ci_failure_classifications::migrate,
};

#[cfg(test)]
mod tests {
    #[test]
    fn ci_failure_classifications_migration_creates_table_on_upgrade() {
        let (dir, db) = crate::test_support::open_db();
        let path = db.path().to_path_buf();
        {
            let conn = db.connect().unwrap();
            let exists: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'ci_failure_classifications'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(exists, 1);
            conn.execute_batch(
                "DROP TABLE ci_failure_classifications;
                 DELETE FROM schema_migrations WHERE id = '20261206_0515_ci_failure_classifications';",
            )
            .unwrap();
        }
        drop(db);
        let upgraded = crate::WorkDb::open(path).unwrap();
        let conn = upgraded.connect().unwrap();
        let exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'ci_failure_classifications'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(exists, 1);
        let applied: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM schema_migrations WHERE id = '20261206_0515_ci_failure_classifications'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(applied, 1);
        drop(dir);
    }
}
