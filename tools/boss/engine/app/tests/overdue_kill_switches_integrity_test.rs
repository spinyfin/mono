//! mono-integrity backstop: a default-on typed kill switch may not remain in
//! git for more than 45 days after `added_on`. Legacy switches have no
//! `added_on` and are covered by the engine's 7-day sweep instead.

use boss_engine_app::flags::ENGINE_TYPED_KILL_SWITCHES;
use boss_feature_flags::{FlagDate, KillSwitch, flag_date_from_epoch_s, typed_kill_switch_is_overdue};

fn overdue(now_epoch_s: i64, switches: &[KillSwitch]) -> Vec<&'static str> {
    switches
        .iter()
        .filter(|kill_switch| {
            typed_kill_switch_is_overdue(now_epoch_s, kill_switch.default_enabled, kill_switch.added_on)
        })
        .map(|kill_switch| kill_switch.name)
        .collect()
}

#[test]
fn no_default_on_typed_kill_switch_is_over_45_days_past_added_on() {
    let now = evaluation_epoch(
        &std::env::var("FLAG_CLEANUP_EVALUATION_EPOCH")
            .expect("integrity job must supply FLAG_CLEANUP_EVALUATION_EPOCH via target-scoped --test_env"),
    );
    let overdue = overdue(now, &ENGINE_TYPED_KILL_SWITCHES);
    assert!(
        overdue.is_empty(),
        "typed kill switch(es) {overdue:?} have been default-on for more than 45 days. \
         Choose one: keep it as a LastingOption with a keep_reason, remove it as `off` \
         (delete the flag and guarded behavior), or fix it and turn it back on with a \
         new `added_on` date."
    );
}

#[test]
fn backstop_ignores_young_default_off_and_legacy_switches() {
    let now = 1_800_000_000;
    let today = flag_date_from_epoch_s(now);
    let switch = |name: &'static str, default_enabled: bool, added_on: FlagDate| KillSwitch {
        name,
        category: "test",
        description: "fixture",
        default_enabled,
        capability_id: None,
        added_on,
    };
    let old_default_off = switch("old_off", false, FlagDate::new(2020, 1, 1));
    let young_default_on = switch("young_on", true, today);
    let old_default_on = switch("old_on", true, FlagDate::new(2020, 1, 1));
    assert!(overdue(now, &[old_default_off, young_default_on]).is_empty());
    assert_eq!(overdue(now, &[old_default_on]), vec!["old_on"]);
}

fn evaluation_epoch(input: &str) -> i64 {
    input
        .parse::<i64>()
        .expect("evaluation epoch must be integer UTC seconds")
}

#[test]
fn explicit_evaluation_input_covers_the_expiry_boundary() {
    let switch = KillSwitch {
        name: "boundary",
        category: "test",
        description: "fixture",
        default_enabled: true,
        capability_id: None,
        added_on: FlagDate::new(2027, 1, 1),
    };
    let threshold = 1802649600; // 2027-01-01 plus 45 days.
    assert!(overdue(evaluation_epoch(&threshold.to_string()), &[switch]).is_empty());
    assert_eq!(
        overdue(evaluation_epoch(&(threshold + 86_400).to_string()), &[switch]),
        vec!["boundary"]
    );
}
