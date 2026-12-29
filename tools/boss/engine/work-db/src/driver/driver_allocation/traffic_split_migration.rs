#[cfg(test)]
mod tests {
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
                ["20261111_2350_four_way_driver_split"],
                |row| row.get(0),
            )
            .unwrap();
        assert!(applied);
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
                ["20261205_2230_five_way_driver_split"],
                |row| row.get(0),
            )
            .unwrap();
        assert!(applied);
    }
}
