//! Extend persisted splits without changing any existing driver's share.
use crate::*;

pub(crate) const MIGRATION_ID: &str = "20261111_2350_four_way_driver_split";

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    // Only missing fields are added. Explicit fourth shares (including an
    // invalid null) are preserved, and malformed JSON still reaches the
    // existing read-time error handling. CASE guards SQLite's JSON parser.
    conn.execute_batch(
        "UPDATE metadata SET value = json_set(value, '$.agy', 0)
         WHERE key = 'driver_traffic_split' AND CASE WHEN json_valid(value)
             THEN json_type(value) = 'object' AND json_type(value, '$.agy') IS NULL
             ELSE 0 END;
         UPDATE execution_driver_decisions
         SET split_at_decision = json_set(split_at_decision, '$.agy', 0)
         WHERE CASE WHEN json_valid(split_at_decision)
             THEN json_type(split_at_decision) = 'object'
                 AND json_type(split_at_decision, '$.agy') IS NULL
             ELSE 0 END;",
    )?;
    Ok(())
}

pub(crate) const FIVE_WAY_MIGRATION_ID: &str = "20261205_2230_five_way_driver_split";

pub(crate) fn migrate_five_way(conn: &Connection) -> Result<()> {
    // Hyphenated JSON keys must be quoted in the SQLite path. Only missing
    // fields are added; an explicit fifth share (including an invalid null)
    // is preserved, and malformed JSON still reaches read-time handling.
    conn.execute_batch(
        r#"UPDATE metadata SET value = json_set(value, '$."agy-3p"', 0)
         WHERE key = 'driver_traffic_split' AND CASE WHEN json_valid(value)
             THEN json_type(value) = 'object' AND json_type(value, '$."agy-3p"') IS NULL
             ELSE 0 END;
         UPDATE execution_driver_decisions
         SET split_at_decision = json_set(split_at_decision, '$."agy-3p"', 0)
         WHERE CASE WHEN json_valid(split_at_decision)
             THEN json_type(split_at_decision) = 'object'
                 AND json_type(split_at_decision, '$."agy-3p"') IS NULL
             ELSE 0 END;"#,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::open_db;
    use boss_protocol::DriverTrafficSplit;

    #[test]
    fn fresh_database_keeps_the_zero_share_default_without_storing_a_setting() {
        let (_dir, db) = open_db();
        assert_eq!(db.get_metadata("driver_traffic_split").unwrap(), None);
        assert_eq!(db.get_driver_traffic_split().unwrap(), DriverTrafficSplit::default());
        assert_eq!(db.get_driver_traffic_split().unwrap().agy, 0);
        let applied: bool = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM schema_migrations WHERE id = ?1)",
                [MIGRATION_ID],
                |row| row.get(0),
            )
            .unwrap();
        assert!(applied);
    }

    #[test]
    fn migration_is_idempotent_and_preserves_absent_audit_splits() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE metadata (key TEXT PRIMARY KEY, value TEXT);
             CREATE TABLE execution_driver_decisions (split_at_decision TEXT);
             INSERT INTO execution_driver_decisions VALUES (NULL), ('not json'),
                 ('{\"grok\":10,\"claude\":20,\"codex\":30,\"agy\":40}'),
                 ('{\"grok\":10,\"claude\":60,\"codex\":30}');",
        )
        .unwrap();
        let tx = conn.transaction().unwrap();
        migrate(&tx).unwrap();
        migrate(&tx).unwrap();
        let values: Vec<Option<String>> = tx
            .prepare("SELECT split_at_decision FROM execution_driver_decisions ORDER BY rowid")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(values[0], None);
        assert_eq!(values[1].as_deref(), Some("not json"));
        assert_eq!(
            serde_json::from_str::<DriverTrafficSplit>(values[2].as_ref().unwrap()).unwrap(),
            DriverTrafficSplit::new(10, 20, 30, 40)
        );
        assert_eq!(
            serde_json::from_str::<DriverTrafficSplit>(values[3].as_ref().unwrap()).unwrap(),
            DriverTrafficSplit::new(10, 60, 30, 0)
        );
        tx.rollback().unwrap();
        let legacy: String = conn
            .query_row(
                "SELECT split_at_decision FROM execution_driver_decisions WHERE rowid = 4",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!legacy.contains("agy"));
    }

    #[test]
    fn fresh_database_keeps_the_zero_agy_3p_share_without_storing_a_setting() {
        let (_dir, db) = open_db();
        assert_eq!(db.get_metadata("driver_traffic_split").unwrap(), None);
        let split = db.get_driver_traffic_split().unwrap();
        assert_eq!(split, DriverTrafficSplit::default());
        assert_eq!(split.agy_3p, 0);
        let applied: bool = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM schema_migrations WHERE id = ?1)",
                [FIVE_WAY_MIGRATION_ID],
                |row| row.get(0),
            )
            .unwrap();
        assert!(applied);
    }

    #[test]
    fn five_way_migration_is_idempotent_and_preserves_absent_audit_splits() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            r#"CREATE TABLE metadata (key TEXT PRIMARY KEY, value TEXT);
             CREATE TABLE execution_driver_decisions (split_at_decision TEXT);
             INSERT INTO execution_driver_decisions VALUES (NULL), ('not json'),
                 ('{"grok":10,"claude":20,"codex":30,"agy":35,"agy-3p":5}'),
                 ('{"grok":10,"claude":60,"codex":30,"agy":0}');"#,
        )
        .unwrap();
        let tx = conn.transaction().unwrap();
        migrate_five_way(&tx).unwrap();
        migrate_five_way(&tx).unwrap();
        tx.commit().unwrap();
        let values: Vec<Option<String>> = conn
            .prepare("SELECT split_at_decision FROM execution_driver_decisions ORDER BY rowid")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(values[0], None);
        assert_eq!(values[1].as_deref(), Some("not json"));
        let existing_raw = values[2].as_deref().unwrap();
        assert_eq!(existing_raw.matches("\"agy-3p\"").count(), 1);
        assert_eq!(
            serde_json::from_str::<DriverTrafficSplit>(existing_raw).unwrap(),
            DriverTrafficSplit::with_agy_3p(10, 20, 30, 35, 5)
        );
        let migrated_raw = values[3].as_deref().unwrap();
        assert_eq!(migrated_raw.matches("\"agy-3p\"").count(), 1);
        let migrated_json: serde_json::Value = serde_json::from_str(migrated_raw).unwrap();
        assert_eq!(migrated_json["agy-3p"], 0);
        assert_eq!(
            serde_json::from_str::<DriverTrafficSplit>(migrated_raw).unwrap(),
            DriverTrafficSplit::new(10, 60, 30, 0)
        );
    }
}
