use boss_protocol::{DRIVER_SLUG_AGY_3P, DriverTrafficSplit};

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

fn push_derived(db: &WorkDb, explicit: &[(&str, bool)]) {
    let switches = db.route_driver_switches().unwrap();
    let derived = switches.iter().map(|(name, enabled)| (name.as_str(), *enabled));
    db.set_router_flags_with_explicit(
        derived.chain(explicit.iter().copied()),
        explicit.iter().map(|(name, _)| *name),
    )
    .unwrap();
}

#[test]
fn derivation_uses_the_current_split_shape() {
    let current = split(40, 20, 10, 0);
    let switches = propose_route_driver_switches(&current, true, |_| None);
    assert!(switches["route_driver_claude"]);
    assert!(switches["route_driver_kiro"]);
    assert!(switches["route_driver_bedrock"]);
    assert!(!switches["route_driver_agy_3p"], "zero share stays off");
    assert!(!switches["route_driver_grok"]);

    let without_bedrock = propose_route_driver_switches(&current, false, |_| None);
    assert!(
        !without_bedrock["route_driver_bedrock"],
        "bedrock_traffic_allocation off stays off"
    );

    let explicit_off =
        propose_route_driver_switches(&current, true, |flag| (flag == "route_driver_kiro").then_some(false));
    assert!(!explicit_off["route_driver_kiro"]);
    assert!(explicit_off["route_driver_claude"]);

    let explicit_on =
        propose_route_driver_switches(&current, false, |flag| (flag == "route_driver_bedrock").then_some(true));
    assert!(explicit_on["route_driver_bedrock"], "explicit settings win");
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
    push_derived(&db, &[]);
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
        push_derived(&db, &[("route_driver_kiro", false)]);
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
fn direct_snapshot_writes_are_explicit_settings() {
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
    push_derived(&db, &[]);
    let flags_before = db.get_metadata(ROUTER_FLAGS_METADATA_KEY).unwrap();
    let explicit_before = db.get_metadata(ROUTER_FLAGS_EXPLICIT_METADATA_KEY).unwrap();

    db.load_router_fleet_inputs(1_700_000_000).unwrap();

    assert_eq!(db.get_metadata(ROUTER_FLAGS_METADATA_KEY).unwrap(), flags_before);
    assert_eq!(
        db.get_metadata(ROUTER_FLAGS_EXPLICIT_METADATA_KEY).unwrap(),
        explicit_before
    );
}

#[test]
fn flag_names_cover_the_seven_routed_drivers() {
    assert_eq!(ROUTE_DRIVER_SWITCH_DRIVERS.len(), 7);
    for driver in ROUTE_DRIVER_SWITCH_DRIVERS {
        let flag = route_driver_flag_name(driver).unwrap();
        assert!(is_route_driver_flag(flag), "{flag}");
        assert_eq!(route_driver_flag_driver(flag), Some(driver));
        assert!(is_router_flag(flag), "{flag} reaches the adapter");
    }
    assert_eq!(
        route_driver_flag_driver("route_driver_agy_3p"),
        Some(DRIVER_SLUG_AGY_3P)
    );
    assert_eq!(route_driver_flag_name("openrouter"), None);
    assert_eq!(route_driver_flag_driver("route_driver_unknown"), None);
}
