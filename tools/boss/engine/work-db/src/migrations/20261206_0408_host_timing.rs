pub(super) const MIGRATION: super::MigrationSpec = super::MigrationSpec {
    id: crate::host_timing::MIGRATION_ID,
    apply: crate::host_timing::migrate,
};

#[cfg(test)]
mod tests {
    use crate::WorkDb;
    use crate::schema_init::table_exists;

    #[test]
    fn host_timing_migration_upgrades_older_database_without_backfilling() {
        let (dir, db) = crate::test_support::open_db();
        let path = db.path().to_path_buf();
        {
            let conn = db.connect().unwrap();
            conn.execute_batch(
                "DROP TABLE engine_availability_intervals;
                 DROP TABLE host_suspension_brackets;
                 DROP TABLE host_clock_samples;
                 DROP TABLE engine_host_sessions;
                 DELETE FROM metadata WHERE key = 'host_timing_since';
                 DELETE FROM schema_migrations WHERE id = '20261206_0408_host_timing';",
            )
            .unwrap();
            assert!(!table_exists(&conn, "engine_host_sessions").unwrap());
            assert!(!table_exists(&conn, "host_clock_samples").unwrap());
            assert!(!table_exists(&conn, "host_suspension_brackets").unwrap());
            assert!(!table_exists(&conn, "engine_availability_intervals").unwrap());
        }
        drop(db);

        let upgraded = WorkDb::open(path.clone()).unwrap();
        let since_first = upgraded
            .host_timing_since()
            .unwrap()
            .expect("upgrade must stamp host_timing_since");
        assert!(since_first > 0);
        assert!(
            upgraded
                .list_host_clock_samples(
                    crate::HostTimingWindowQuery::builder()
                        .host_id("local")
                        .start_wall_unix_ms(0)
                        .end_wall_unix_ms(i64::MAX)
                        .build(),
                )
                .unwrap()
                .is_empty(),
            "upgrade must not backfill host-timing samples"
        );
        {
            let conn = upgraded.connect().unwrap();
            assert!(table_exists(&conn, "engine_host_sessions").unwrap());
            assert!(table_exists(&conn, "host_clock_samples").unwrap());
            assert!(table_exists(&conn, "host_suspension_brackets").unwrap());
            assert!(table_exists(&conn, "engine_availability_intervals").unwrap());
            let applied: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM schema_migrations WHERE id = '20261206_0408_host_timing'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(applied, 1);
        }
        drop(upgraded);

        let reopened = WorkDb::open(path).unwrap();
        assert_eq!(reopened.host_timing_since().unwrap(), Some(since_first));
        drop(dir);
    }
}
