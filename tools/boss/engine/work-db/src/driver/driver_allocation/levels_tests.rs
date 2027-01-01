//! Persistence tests for driver traffic levels.

use super::*;
use crate::test_support::open_db;
use boss_protocol::{
    DRIVER_SLUG_BEDROCK, DRIVER_SLUG_CLAUDE, DRIVER_SLUG_CODEX, DRIVER_SLUG_KIRO, DriverTrafficLevel,
    DriverTrafficLevels, DriverTrafficSplit,
};

fn example_levels() -> DriverTrafficLevels {
    DriverTrafficLevels {
        grok: DriverTrafficLevel::ALot,
        agy: DriverTrafficLevel::Normal,
        agy_3p: DriverTrafficLevel::Normal,
        codex: DriverTrafficLevel::ALittle,
        bedrock: DriverTrafficLevel::ALittle,
        claude: DriverTrafficLevel::Off,
        kiro: DriverTrafficLevel::Off,
        openrouter: DriverTrafficLevel::Off,
        openrouter_ergo: DriverTrafficLevel::Off,
    }
}

fn example_split() -> DriverTrafficSplit {
    DriverTrafficSplit {
        grok: 60,
        agy: 15,
        agy_3p: 15,
        codex: 5,
        bedrock: 5,
        claude: 0,
        kiro: 0,
        openrouter: 0,
        openrouter_ergo: 0,
    }
}

fn todays_custom_split() -> DriverTrafficSplit {
    DriverTrafficSplit {
        grok: 65,
        agy: 15,
        agy_3p: 15,
        codex: 5,
        claude: 0,
        kiro: 0,
        bedrock: 0,
        openrouter: 0,
        openrouter_ergo: 0,
    }
}

#[test]
fn custom_split_is_kept_until_the_first_level_click() {
    let (_dir, db) = open_db();
    let custom = todays_custom_split();
    db.set_driver_traffic_split(custom).unwrap();
    assert_eq!(db.get_driver_traffic_split().unwrap(), custom);
    let status = db.driver_traffic_levels_status().unwrap();
    assert!(status.custom);
    assert_eq!(status.levels, Some(DriverTrafficLevels::closest(custom)));
    assert!(
        load_driver_traffic_levels_conn(&db.connect().unwrap())
            .unwrap()
            .is_none()
    );

    let applied = db
        .set_driver_traffic_level(DRIVER_SLUG_BEDROCK, DriverTrafficLevel::ALittle)
        .unwrap();
    assert_eq!(applied, example_split());
    let status = db.driver_traffic_levels_status().unwrap();
    assert!(!status.custom);
    assert_eq!(status.levels, Some(example_levels()));
}

#[test]
fn set_exact_percentages_returns_to_a_custom_split() {
    let (_dir, db) = open_db();
    db.set_driver_traffic_level(DRIVER_SLUG_CLAUDE, DriverTrafficLevel::ALot)
        .unwrap();
    assert!(
        load_driver_traffic_levels_conn(&db.connect().unwrap())
            .unwrap()
            .is_some()
    );
    let custom = todays_custom_split();
    db.set_driver_traffic_split(custom).unwrap();
    assert_eq!(db.get_driver_traffic_split().unwrap(), custom);
    assert!(
        load_driver_traffic_levels_conn(&db.connect().unwrap())
            .unwrap()
            .is_none()
    );
    assert!(db.driver_traffic_levels_status().unwrap().custom);
}

#[test]
fn last_on_driver_cannot_be_set_off() {
    let (_dir, db) = open_db();
    db.set_driver_traffic_level(DRIVER_SLUG_CLAUDE, DriverTrafficLevel::ALot)
        .unwrap();
    let status = db.driver_traffic_levels_status().unwrap();
    assert_eq!(status.last_on.as_deref(), Some(DRIVER_SLUG_CLAUDE));
    let err = db
        .set_driver_traffic_level(DRIVER_SLUG_CLAUDE, DriverTrafficLevel::Off)
        .unwrap_err();
    assert!(err.to_string().contains("last driver that is on"), "{err}");
    assert_eq!(db.get_driver_traffic_split().unwrap().claude, 100);
}

#[test]
fn one_driver_change_does_not_rewrite_other_levels() {
    let (_dir, db) = open_db();
    db.set_driver_traffic_split(todays_custom_split()).unwrap();
    db.set_driver_traffic_level(DRIVER_SLUG_BEDROCK, DriverTrafficLevel::ALittle)
        .unwrap();
    db.set_driver_traffic_level(DRIVER_SLUG_CODEX, DriverTrafficLevel::Normal)
        .unwrap();
    let stored = load_driver_traffic_levels_conn(&db.connect().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(stored.codex, DriverTrafficLevel::Normal);
    assert_eq!(stored.grok, DriverTrafficLevel::ALot);
    assert_eq!(stored.agy, DriverTrafficLevel::Normal);
    assert_eq!(stored.agy_3p, DriverTrafficLevel::Normal);
    assert_eq!(stored.bedrock, DriverTrafficLevel::ALittle);
    assert_eq!(stored.claude, DriverTrafficLevel::Off);
    assert_eq!(stored.kiro, DriverTrafficLevel::Off);
}

#[test]
fn preview_does_not_write_split_or_levels() {
    let (_dir, db) = open_db();
    let custom = todays_custom_split();
    db.set_driver_traffic_split(custom).unwrap();
    let (previewed, status) = db
        .preview_driver_traffic_level(DRIVER_SLUG_BEDROCK, DriverTrafficLevel::ALittle)
        .unwrap();
    assert_eq!(previewed, example_split());
    assert!(status.preview);
    assert!(!status.custom);
    assert_eq!(db.get_driver_traffic_split().unwrap(), custom);
    assert!(
        load_driver_traffic_levels_conn(&db.connect().unwrap())
            .unwrap()
            .is_none()
    );
}

#[test]
fn concurrent_one_driver_updates_both_take_effect() {
    let (_dir, db) = open_db();
    db.set_driver_traffic_split(todays_custom_split()).unwrap();
    db.set_driver_traffic_level(DRIVER_SLUG_BEDROCK, DriverTrafficLevel::ALittle)
        .unwrap();
    let db_claude = db.clone();
    let db_kiro = db.clone();
    std::thread::scope(|scope| {
        scope.spawn(move || {
            db_claude
                .set_driver_traffic_level(DRIVER_SLUG_CLAUDE, DriverTrafficLevel::ALittle)
                .unwrap();
        });
        scope.spawn(move || {
            db_kiro
                .set_driver_traffic_level(DRIVER_SLUG_KIRO, DriverTrafficLevel::ALittle)
                .unwrap();
        });
    });
    let stored = load_driver_traffic_levels_conn(&db.connect().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(stored.claude, DriverTrafficLevel::ALittle);
    assert_eq!(stored.kiro, DriverTrafficLevel::ALittle);
    assert_eq!(stored.grok, DriverTrafficLevel::ALot);
    assert_eq!(stored.agy, DriverTrafficLevel::Normal);
    assert_eq!(stored.agy_3p, DriverTrafficLevel::Normal);
    assert_eq!(stored.codex, DriverTrafficLevel::ALittle);
    assert_eq!(stored.bedrock, DriverTrafficLevel::ALittle);
}
