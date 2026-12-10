pub(super) const MIGRATION: super::MigrationSpec = super::MigrationSpec {
    id: "20261204_1815_launch_evidence_instructions_and_options",
    apply: crate::launch_evidence::migrate_instructions_and_options,
};

#[cfg(test)]
mod tests {
    use crate::schema_init::table_has_column;

    #[test]
    fn launch_evidence_instructions_and_options_migration_adds_columns_on_upgrade() {
        let (dir, db) = crate::test_support::open_db();
        let path = db.path().to_path_buf();
        {
            let conn = db.connect().unwrap();
            assert!(table_has_column(&conn, "worker_launch_evidence", "instruction_payload").unwrap());
            assert!(table_has_column(&conn, "worker_launch_evidence", "launch_options").unwrap());
            conn.execute_batch(
                "ALTER TABLE worker_launch_evidence DROP COLUMN instruction_payload;
                 ALTER TABLE worker_launch_evidence DROP COLUMN launch_options;
                 DELETE FROM schema_migrations WHERE id = '20261204_1815_launch_evidence_instructions_and_options';",
            )
            .unwrap();
            assert!(!table_has_column(&conn, "worker_launch_evidence", "instruction_payload").unwrap());
            assert!(!table_has_column(&conn, "worker_launch_evidence", "launch_options").unwrap());
        }
        drop(db);
        let upgraded = crate::WorkDb::open(path).unwrap();
        let conn = upgraded.connect().unwrap();
        assert!(table_has_column(&conn, "worker_launch_evidence", "instruction_payload").unwrap());
        assert!(table_has_column(&conn, "worker_launch_evidence", "launch_options").unwrap());
        let applied: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM schema_migrations WHERE id = '20261204_1815_launch_evidence_instructions_and_options'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(applied, 1);
        drop(dir);
    }
}
