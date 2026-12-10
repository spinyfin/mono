pub(super) const MIGRATION: super::MigrationSpec = super::MigrationSpec {
    id: crate::review_batch_quota::MIGRATION_ID,
    apply: crate::review_batch_quota::migrate,
};

#[cfg(test)]
mod tests {
    use crate::schema_init::table_has_column;

    #[test]
    fn review_batch_driver_park_migration_adds_nullable_columns_on_upgrade() {
        let (dir, db) = crate::test_support::open_db();
        let path = db.path().to_path_buf();
        {
            let conn = db.connect().unwrap();
            assert!(
                table_has_column(&conn, "pr_review_batches", "quota_parked_reason").unwrap(),
                "fresh schema must include pr_review_batches.quota_parked_reason"
            );
            assert!(
                table_has_column(&conn, "pr_review_batches", "quota_parked_until").unwrap(),
                "fresh schema must include pr_review_batches.quota_parked_until"
            );
            conn.execute_batch(
                "ALTER TABLE pr_review_batches DROP COLUMN quota_parked_reason;
                 ALTER TABLE pr_review_batches DROP COLUMN quota_parked_until;
                 DELETE FROM schema_migrations WHERE id = '20261204_2230_review_batch_driver_park';",
            )
            .unwrap();
            assert!(!table_has_column(&conn, "pr_review_batches", "quota_parked_reason").unwrap());
            assert!(!table_has_column(&conn, "pr_review_batches", "quota_parked_until").unwrap());
        }
        drop(db);
        let upgraded = crate::WorkDb::open(path).unwrap();
        let conn = upgraded.connect().unwrap();
        assert!(table_has_column(&conn, "pr_review_batches", "quota_parked_reason").unwrap());
        assert!(table_has_column(&conn, "pr_review_batches", "quota_parked_until").unwrap());
        let applied: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM schema_migrations WHERE id = '20261204_2230_review_batch_driver_park'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(applied, 1, "the upgrade must record the named migration");
        drop(dir);
    }
}
