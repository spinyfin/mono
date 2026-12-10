pub(super) const MIGRATION: super::MigrationSpec = super::MigrationSpec {
    id: crate::execution_guardrails::MIGRATION_ID,
    apply: crate::execution_guardrails::migrate,
};

#[cfg(test)]
mod tests {
    use crate::WorkDb;
    use crate::schema_init::table_exists;

    #[test]
    fn execution_guardrails_migration_upgrades_older_database_without_backfilling_events() {
        let (dir, db) = crate::test_support::open_db();
        let path = db.path().to_path_buf();
        let product = crate::test_support::create_test_product(&db);
        let task = crate::test_support::create_test_chore_manual(&db, product.id, "Pre-migration chore");
        let pre_existing_exec = crate::test_support::create_ready_chore_execution(&db, &task.id);
        db.mark_execution_orphaned(&pre_existing_exec.id, "historical orphan")
            .unwrap();
        {
            let conn = db.connect().unwrap();
            conn.execute_batch(
                "DROP TABLE execution_guardrail_events;
                 DROP TABLE execution_declared_waits;
                 DELETE FROM metadata WHERE key = 'execution_guardrails_since';
                 DELETE FROM schema_migrations WHERE id = '20261204_1729_execution_guardrails';",
            )
            .unwrap();
            assert!(!table_exists(&conn, "execution_declared_waits").unwrap());
            assert!(!table_exists(&conn, "execution_guardrail_events").unwrap());
        }
        drop(db);

        let upgraded = WorkDb::open(path.clone()).unwrap();
        let since_first = upgraded
            .execution_guardrails_since()
            .unwrap()
            .expect("upgrade must stamp execution_guardrails_since");
        assert!(since_first > 0);
        assert!(
            upgraded
                .list_execution_guardrail_events(&pre_existing_exec.id)
                .unwrap()
                .is_empty(),
            "upgrade must not backfill guardrail events for historical executions"
        );
        assert!(
            upgraded
                .list_durable_waits_for_execution(&pre_existing_exec.id)
                .unwrap()
                .is_empty()
        );
        {
            let conn = upgraded.connect().unwrap();
            assert!(table_exists(&conn, "execution_declared_waits").unwrap());
            assert!(table_exists(&conn, "execution_guardrail_events").unwrap());
            let applied: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM schema_migrations WHERE id = '20261204_1729_execution_guardrails'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(applied, 1);
        }
        drop(upgraded);

        // Re-opening must preserve the original coverage-start timestamp and apply nothing again.
        let reopened = WorkDb::open(path).unwrap();
        assert_eq!(reopened.execution_guardrails_since().unwrap(), Some(since_first));
        drop(dir);
    }
}
