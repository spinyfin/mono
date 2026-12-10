pub(super) const MIGRATION: super::MigrationSpec = super::MigrationSpec {
    id: crate::ci_coordinator_judgement::MIGRATION_ID,
    apply: crate::ci_coordinator_judgement::migrate,
};

#[cfg(test)]
mod tests {
    #[test]
    fn ci_coordinator_judgement_migration_creates_table_and_enforces_one_grant_per_pr() {
        let (dir, db) = crate::test_support::open_db();
        let path = db.path().to_path_buf();
        {
            let conn = db.connect().unwrap();
            let exists: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'ci_coordinator_extra_attempts'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(exists, 1);
            conn.execute_batch(
                "DROP TABLE ci_coordinator_extra_attempts;
                 DELETE FROM schema_migrations WHERE id = '20261207_0045_ci_coordinator_judgement';",
            )
            .unwrap();
        }
        drop(db);
        let upgraded = crate::WorkDb::open(path).unwrap();
        let conn = upgraded.connect().unwrap();
        let exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'ci_coordinator_extra_attempts'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(exists, 1);
        conn.execute(
            "INSERT INTO ci_coordinator_extra_attempts (
                id, product_id, work_item_id, pr_url, head_sha, gatekeeper_event_id,
                granted, focus, reason, consumed_attempt_id, created_at
             ) VALUES ('1', 'prod', 'task', 'https://github.com/spinyfin/mono/pull/1', 'sha1', 'gk1', 1, 'focus', 'reason', NULL, '1')",
            [],
        )
        .unwrap();
        let dup = conn.execute(
            "INSERT INTO ci_coordinator_extra_attempts (
                id, product_id, work_item_id, pr_url, head_sha, gatekeeper_event_id,
                granted, focus, reason, consumed_attempt_id, created_at
             ) VALUES ('2', 'prod', 'task', 'https://github.com/spinyfin/mono/pull/1', 'sha2', 'gk2', 1, 'focus2', 'reason2', NULL, '2')",
            [],
        );
        assert!(
            dup.is_err(),
            "partial unique index must reject a second granted extra attempt on the same PR"
        );
        drop(dir);
    }
}
