use boss_protocol::DriverTrafficSplit;

use super::*;

fn split(claude: u8, kiro: u8, bedrock: u8, agy_3p: u8) -> DriverTrafficSplit {
    let codex = 100_u8
        .saturating_sub(claude)
        .saturating_sub(kiro)
        .saturating_sub(bedrock)
        .saturating_sub(agy_3p);
    DriverTrafficSplit {
        claude,
        codex,
        grok: 0,
        agy: 0,
        agy_3p,
        kiro,
        bedrock,
        openrouter: 0,
    }
}

#[test]
fn derivation_uses_the_current_split_shape() {
    let current = split(40, 20, 10, 0);
    let switches = effective_route_driver_switches(&current, true, &BTreeMap::new());
    assert!(switches["route_driver_claude"]);
    assert!(switches["route_driver_kiro"]);
    assert!(switches["route_driver_bedrock"]);
    assert!(!switches["route_driver_agy_3p"], "zero share stays off");
    assert!(!switches["route_driver_grok"]);

    let without_bedrock = effective_route_driver_switches(&current, false, &BTreeMap::new());
    assert!(
        !without_bedrock["route_driver_bedrock"],
        "bedrock_traffic_allocation off stays off"
    );

    let kiro_off = BTreeMap::from([("route_driver_kiro".to_owned(), false)]);
    let explicit_off = effective_route_driver_switches(&current, true, &kiro_off);
    assert!(!explicit_off["route_driver_kiro"]);
    assert!(explicit_off["route_driver_claude"]);

    let bedrock_on = BTreeMap::from([("route_driver_bedrock".to_owned(), true)]);
    let gated = effective_route_driver_switches(&current, false, &bedrock_on);
    assert!(!gated["route_driver_bedrock"], "allocation off excludes an explicit on");
}

#[test]
fn fresh_installations_derive_from_the_shipped_default_split() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("state.db");
    let db = WorkDb::open(path).unwrap();
    let switches = db.route_driver_switches().unwrap();
    assert!(switches["route_driver_claude"]);
    assert!(!switches["route_driver_codex"]);
    assert!(!switches["route_driver_agy_3p"]);
    assert!(!switches["route_driver_kiro"]);
    assert!(!switches["route_driver_bedrock"]);
}

#[test]
fn unset_switches_follow_later_split_edits_without_flag_persistence() {
    let db = WorkDb::open_in_memory().unwrap();
    db.set_driver_traffic_split(split(60, 20, 10, 0)).unwrap();
    db.set_router_flags([]).unwrap();
    assert!(db.route_driver_switches().unwrap()["route_driver_kiro"]);

    db.set_driver_traffic_split(split(100, 0, 0, 0)).unwrap();
    let switches = db.route_driver_switches().unwrap();
    assert!(
        !switches["route_driver_kiro"],
        "a later split edit must stay visible for an unset switch"
    );
    assert!(switches["route_driver_claude"]);
}

#[test]
fn explicit_off_survives_restart_and_a_positive_share() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("state.db");
    {
        let db = WorkDb::open(path.clone()).unwrap();
        db.set_driver_traffic_split(split(60, 20, 10, 0)).unwrap();
        db.set_router_flags([("route_driver_kiro", false)]).unwrap();
        assert!(!db.route_driver_switches().unwrap()["route_driver_kiro"]);
        // A later split edit does not resurrect an explicitly off switch.
        db.set_driver_traffic_split(split(40, 50, 10, 0)).unwrap();
    }
    let reopened = WorkDb::open_existing(path).unwrap();
    let switches = reopened.route_driver_switches().unwrap();
    assert!(!switches["route_driver_kiro"]);
    assert!(switches["route_driver_claude"]);
}

#[test]
fn snapshot_entries_are_explicit_settings() {
    let db = WorkDb::open_in_memory().unwrap();
    db.set_driver_traffic_split(split(60, 20, 10, 0)).unwrap();
    db.set_router_flags([("route_driver_kiro", false)]).unwrap();
    assert!(!db.route_driver_switches().unwrap()["route_driver_kiro"]);
    assert!(db.route_driver_switches().unwrap()["route_driver_claude"]);
}

#[test]
fn reading_router_state_does_not_persist_derived_switches() {
    let db = WorkDb::open_in_memory().unwrap();
    db.set_driver_traffic_split(split(60, 20, 10, 0)).unwrap();
    db.set_router_flags([]).unwrap();
    let flags_before = db.get_metadata(ROUTER_FLAGS_METADATA_KEY).unwrap();

    db.load_router_fleet_inputs(1_700_000_000).unwrap();

    assert_eq!(db.get_metadata(ROUTER_FLAGS_METADATA_KEY).unwrap(), flags_before);
}

#[test]
fn a_failed_publish_leaves_the_previous_switches_in_force() {
    let db = WorkDb::open_in_memory().unwrap();
    db.set_driver_traffic_split(split(60, 20, 10, 0)).unwrap();
    db.set_router_flags([("route_driver_kiro", false)]).unwrap();
    let flags_before = db.get_metadata(ROUTER_FLAGS_METADATA_KEY).unwrap();
    let switches_before = db.route_driver_switches().unwrap();
    db.connect()
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER fail_publish BEFORE UPDATE ON metadata WHEN NEW.key = 'router_flags' \
             BEGIN SELECT RAISE(ABORT, 'forced publish failure'); END",
        )
        .unwrap();

    db.set_router_flags([("route_driver_claude", false)]).unwrap_err();

    assert_eq!(db.get_metadata(ROUTER_FLAGS_METADATA_KEY).unwrap(), flags_before);
    assert_eq!(db.route_driver_switches().unwrap(), switches_before);
}

#[test]
fn flag_names_round_trip_for_every_routed_driver() {
    for &(driver, flag) in ROUTE_DRIVER_SWITCHES {
        assert_eq!(route_driver_flag_name(driver), Some(flag));
        assert!(is_route_driver_flag(flag), "{flag}");
        assert!(is_router_flag(flag), "{flag} reaches the adapter");
    }
    assert_eq!(route_driver_flag_name("openrouter"), None);
    assert!(!is_route_driver_flag("route_driver_unknown"));
}
