pub(super) const MIGRATION: super::MigrationSpec = super::MigrationSpec {
    id: "20261130_1630_review_scope_decisions",
    apply: crate::review_scope_gate::migrate_review_scope_decisions,
};

#[cfg(test)]
mod tests {
    use crate::schema_init::table_exists;

    #[test]
    fn review_scope_decisions_migration_creates_table_on_upgrade() {
        let (dir, db) = crate::test_support::open_db();
        let path = db.path().to_path_buf();
        {
            let conn = db.connect().unwrap();
            assert!(
                table_exists(&conn, "pr_review_scope_decisions").unwrap(),
                "fresh DB must include pr_review_scope_decisions"
            );
            conn.execute_batch(
                "DROP TABLE pr_review_scope_decisions;
                 DELETE FROM schema_migrations WHERE id = '20261130_1630_review_scope_decisions';",
            )
            .unwrap();
            assert!(!table_exists(&conn, "pr_review_scope_decisions").unwrap());
        }
        drop(db);
        let upgraded = crate::WorkDb::open(path).unwrap();
        let conn = upgraded.connect().unwrap();
        assert!(
            table_exists(&conn, "pr_review_scope_decisions").unwrap(),
            "opening an older DB must create pr_review_scope_decisions"
        );
        let applied: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM schema_migrations WHERE id = '20261130_1630_review_scope_decisions'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(applied, 1, "the upgrade must record the named migration");
        drop(dir);
    }
}
