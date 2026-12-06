use super::*;
use crate::REGISTRY;
use crate::ROUTE_TRIAL_REGISTRY;
use crate::assign_trial_arm;
use crate::test_support::{experiment, trial};
use crate::tests::store;
use crate::trial_state;

const ALPHA: ExperimentSpec = ExperimentSpec {
    key: "alpha",
    lane: Some(ExperimentLane::WorkerPrompt),
    requires: &[],
    splits: true,
    focus: ExperimentFocus {
        guardrail: None,
        qualification_source: QualificationSource::PrimaryStage,
        primary_stage: "filed_work",
        applicable_drivers: ApplicableDrivers::All,
        run_predicate: None,
    },
};
const BETA: ExperimentSpec = ExperimentSpec {
    key: "beta",
    lane: Some(ExperimentLane::WorkerPrompt),
    requires: &[],
    splits: true,
    focus: ExperimentFocus {
        guardrail: None,
        qualification_source: QualificationSource::PrimaryStage,
        primary_stage: "filed_work",
        applicable_drivers: ApplicableDrivers::All,
        run_predicate: None,
    },
};
const GAMMA: ExperimentSpec = ExperimentSpec {
    key: "gamma",
    lane: Some(ExperimentLane::PreMergeReview),
    requires: &["prereq_flag"],
    splits: true,
    focus: ExperimentFocus {
        guardrail: None,
        qualification_source: QualificationSource::PrimaryStage,
        primary_stage: "filed_work",
        applicable_drivers: ApplicableDrivers::All,
        run_predicate: None,
    },
};
const DELTA: ExperimentSpec = ExperimentSpec {
    key: "delta",
    lane: None,
    requires: &[],
    splits: false,
    focus: ExperimentFocus {
        guardrail: None,
        qualification_source: QualificationSource::PrimaryStage,
        primary_stage: "filed_work",
        applicable_drivers: ApplicableDrivers::All,
        run_predicate: None,
    },
};
const SPECS: &[ExperimentSpec] = &[ALPHA, BETA, GAMMA, DELTA];

fn state(on: &[&str], key: &str) -> ExperimentState {
    experiment_state(SPECS, key, &|name| on.contains(&name))
}

fn arms(on: &[&str], bucket: u8) -> ExperimentArmSet {
    resolve_arms(SPECS, &|name| on.contains(&name), &|_| bucket)
}

const COORDINATOR_SPEC: ExperimentSpec = ExperimentSpec {
    key: "coord_compact",
    lane: Some(ExperimentLane::CoordinatorContext),
    requires: &[],
    splits: false,
    focus: ExperimentFocus {
        guardrail: None,
        qualification_source: QualificationSource::PrimaryStage,
        primary_stage: "filed_work",
        applicable_drivers: ApplicableDrivers::All,
        run_predicate: None,
    },
};

#[test]
fn a_coordinator_session_records_only_the_coordinator_lane_experiments() {
    let specs = [ALPHA, DELTA, COORDINATOR_SPEC];
    let on = [TOKEN_EXPERIMENTS_FLAG, "alpha", "delta", "coord_compact"];
    let flag = |name: &str| on.contains(&name);
    let resolved = resolve_coordinator_arms(&specs, &flag);
    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved.get("coord_compact"), Some(ExperimentArm::Treatment));
    // The same registry resolves the worker-side experiments for a family,
    // and leaves the coordinator-lane experiment out of it.
    let family = resolve_arms(&specs, &flag, &|_| 0);
    assert_eq!(family.len(), 2);
    assert_eq!(family.get("coord_compact"), None);
    // With nothing running in the lane the recorded set is empty, not absent.
    let none = resolve_coordinator_arms(&specs, &|name| name == TOKEN_EXPERIMENTS_FLAG);
    assert!(none.is_empty());
    assert_eq!(none.encode(), "{}");
}

#[test]
fn coordinator_lane_experiments_are_always_all_or_nothing_never_split() {
    let split_coord = ExperimentSpec {
        key: "coord_split",
        lane: Some(ExperimentLane::CoordinatorContext),
        requires: &[],
        splits: true,
        focus: ExperimentFocus {
            guardrail: None,
            qualification_source: QualificationSource::PrimaryStage,
            primary_stage: "filed_work",
            applicable_drivers: ApplicableDrivers::All,
            run_predicate: None,
        },
    };
    let specs = [split_coord];
    let on = [TOKEN_EXPERIMENTS_FLAG, "coord_split", "coord_split_ab_split"];
    let flag = |name: &str| on.contains(&name);
    assert_eq!(
        experiment_state(&specs, "coord_split", &flag),
        ExperimentState::All,
        "coordinator experiments cannot A/B split because there is no concurrent control"
    );
    let resolved = resolve_coordinator_arms(&specs, &flag);
    assert_eq!(resolved.get("coord_split"), Some(ExperimentArm::Treatment));
}

#[test]
fn nothing_runs_until_an_experiment_is_switched_on() {
    // Even with the master switch and every split flag on, as their defaults are.
    let defaults = [
        TOKEN_EXPERIMENTS_FLAG,
        "alpha_ab_split",
        "beta_ab_split",
        "gamma_ab_split",
    ];
    for key in ["alpha", "beta", "gamma", "delta"] {
        assert_eq!(state(&defaults, key), ExperimentState::Off, "{key}");
    }
    assert!(arms(&defaults, 0).is_empty());
    assert_eq!(arms(&defaults, 0).encode(), "{}");
}

#[test]
fn a_key_on_with_the_split_on_runs_on_half_of_families() {
    let on = [TOKEN_EXPERIMENTS_FLAG, "alpha", "alpha_ab_split"];
    assert_eq!(state(&on, "alpha"), ExperimentState::Split);
    for bucket in 0..TREATMENT_BUCKET_LIMIT {
        assert_eq!(
            arms(&on, bucket).get("alpha"),
            Some(ExperimentArm::Treatment),
            "{bucket}"
        );
    }
    for bucket in TREATMENT_BUCKET_LIMIT..100 {
        assert_eq!(arms(&on, bucket).get("alpha"), Some(ExperimentArm::Control), "{bucket}");
    }
}

#[test]
fn the_split_is_exactly_half_of_the_bucket_space() {
    let treated = (0..100u8)
        .filter(|bucket| assign_arm(ExperimentState::Split, *bucket) == Some(ExperimentArm::Treatment))
        .count();
    assert_eq!(treated, 50);
}

#[test]
fn with_the_split_off_every_family_is_treated() {
    let on = [TOKEN_EXPERIMENTS_FLAG, "alpha"];
    assert_eq!(state(&on, "alpha"), ExperimentState::All);
    for bucket in [0, 49, 50, 99] {
        assert_eq!(
            arms(&on, bucket).get("alpha"),
            Some(ExperimentArm::Treatment),
            "{bucket}"
        );
    }
}

#[test]
fn an_experiment_that_does_not_split_treats_every_family_even_with_a_split_flag_on() {
    let on = [TOKEN_EXPERIMENTS_FLAG, "delta", "delta_ab_split"];
    assert_eq!(state(&on, "delta"), ExperimentState::All);
    assert_eq!(arms(&on, 99).get("delta"), Some(ExperimentArm::Treatment));
}

#[test]
fn the_split_flag_alone_changes_nothing() {
    let on = [TOKEN_EXPERIMENTS_FLAG, "alpha_ab_split"];
    assert_eq!(state(&on, "alpha"), ExperimentState::Off);
    assert!(arms(&on, 0).is_empty());
}

#[test]
fn the_master_switch_stops_every_experiment_at_once() {
    let on = ["alpha", "alpha_ab_split", "delta", "prereq_flag", "gamma"];
    for key in ["alpha", "gamma", "delta"] {
        assert_eq!(state(&on, key), ExperimentState::Off, "{key}");
    }
    assert!(arms(&on, 0).is_empty());
    let mut with_master = on.to_vec();
    with_master.push(TOKEN_EXPERIMENTS_FLAG);
    assert_eq!(arms(&with_master, 0).len(), 3);
}

#[test]
fn an_experiment_whose_required_flag_is_off_resolves_to_off_and_records_nothing() {
    let without = [TOKEN_EXPERIMENTS_FLAG, "gamma", "gamma_ab_split"];
    assert_eq!(state(&without, "gamma"), ExperimentState::Off);
    assert!(arms(&without, 0).is_empty());
    let with = [TOKEN_EXPERIMENTS_FLAG, "gamma", "gamma_ab_split", "prereq_flag"];
    assert_eq!(state(&with, "gamma"), ExperimentState::Split);
    assert_eq!(arms(&with, 0).get("gamma"), Some(ExperimentArm::Treatment));
}

#[test]
fn an_all_experiment_does_not_hold_its_lane_against_a_later_split() {
    let on = [TOKEN_EXPERIMENTS_FLAG, "alpha", "beta", "beta_ab_split"];
    assert_eq!(state(&on, "alpha"), ExperimentState::All);
    assert_eq!(state(&on, "beta"), ExperimentState::Split);
    let resolved = arms(&on, 0);
    assert_eq!(resolved.get("alpha"), Some(ExperimentArm::Treatment));
    assert_eq!(resolved.get("beta"), Some(ExperimentArm::Treatment));
    let control = arms(&on, 90);
    assert_eq!(control.get("alpha"), Some(ExperimentArm::Treatment));
    assert_eq!(control.get("beta"), Some(ExperimentArm::Control));
}

#[test]
fn two_splitting_experiments_in_one_lane_hold_the_later() {
    let on = [
        TOKEN_EXPERIMENTS_FLAG,
        "alpha",
        "alpha_ab_split",
        "beta",
        "beta_ab_split",
    ];
    assert_eq!(state(&on, "alpha"), ExperimentState::Split);
    assert_eq!(state(&on, "beta"), ExperimentState::Held { holder: "alpha" });
    assert!(!state(&on, "beta").is_running());
    let resolved = arms(&on, 0);
    assert_eq!(resolved.get("alpha"), Some(ExperimentArm::Treatment));
    assert_eq!(resolved.get("beta"), None, "a held experiment records nothing");
}

#[test]
fn a_lane_frees_up_when_its_holder_is_switched_off() {
    assert_eq!(state(&[TOKEN_EXPERIMENTS_FLAG, "beta"], "beta"), ExperimentState::All);
}

#[test]
fn an_experiment_held_back_by_a_required_flag_does_not_hold_its_lane() {
    // ALPHA and GAMMA are in different lanes, so give BETA a requirement
    // to stand in for "registered first but cannot run".
    const NEEDS_FLAG: ExperimentSpec = ExperimentSpec {
        key: "needs_flag",
        lane: Some(ExperimentLane::WorkerPrompt),
        requires: &["other_flag"],
        splits: false,
        focus: ExperimentFocus {
            guardrail: None,
            qualification_source: QualificationSource::PrimaryStage,
            primary_stage: "filed_work",
            applicable_drivers: ApplicableDrivers::All,
            run_predicate: None,
        },
    };
    const LATER: ExperimentSpec = ExperimentSpec {
        key: "later",
        lane: Some(ExperimentLane::WorkerPrompt),
        requires: &[],
        splits: false,
        focus: ExperimentFocus {
            guardrail: None,
            qualification_source: QualificationSource::PrimaryStage,
            primary_stage: "filed_work",
            applicable_drivers: ApplicableDrivers::All,
            run_predicate: None,
        },
    };
    let specs = [NEEDS_FLAG, LATER];
    let on = [TOKEN_EXPERIMENTS_FLAG, "needs_flag", "later"];
    let flag = |name: &str| on.contains(&name);
    assert_eq!(experiment_state(&specs, "later", &flag), ExperimentState::All);
    let with_requirement = |name: &str| on.contains(&name) || name == "other_flag";
    assert_eq!(
        experiment_state(&specs, "later", &with_requirement),
        ExperimentState::Held { holder: "needs_flag" }
    );
}

#[test]
fn experiments_in_different_lanes_and_laneless_ones_overlap() {
    let on = [TOKEN_EXPERIMENTS_FLAG, "alpha", "gamma", "prereq_flag", "delta"];
    let resolved = arms(&on, 0);
    assert_eq!(resolved.len(), 3);
    for key in ["alpha", "gamma", "delta"] {
        assert!(resolved.get(key).is_some(), "{key} runs alongside the others");
    }
}

fn listed(on: &[&str], key: &str) -> ExperimentListState {
    list_experiments(SPECS, &|name| on.contains(&name))
        .into_iter()
        .find(|listing| listing.spec.key == key)
        .unwrap_or_else(|| panic!("{key} is listed"))
        .state
}

#[test]
fn the_listing_names_every_experiment_in_registration_order() {
    let listings = list_experiments(SPECS, &|_| false);
    let keys: Vec<_> = listings.iter().map(|listing| listing.spec.key).collect();
    assert_eq!(keys, ["alpha", "beta", "gamma", "delta"]);
    assert_eq!(listings[0].spec.lane, Some(ExperimentLane::WorkerPrompt));
    assert_eq!(listings[2].spec.requires, ["prereq_flag"]);
    assert!(!listings[3].spec.splits);
    assert!(listings.iter().all(|listing| listing.state == ExperimentListState::Off));
}

#[test]
fn the_listing_tells_off_split_and_all_apart() {
    let on = [TOKEN_EXPERIMENTS_FLAG, "alpha", "alpha_ab_split", "delta"];
    assert_eq!(listed(&on, "alpha"), ExperimentListState::Split);
    assert_eq!(listed(&on, "delta"), ExperimentListState::All);
    assert_eq!(listed(&on, "beta"), ExperimentListState::Off);
    // Without the master switch everything is off, whatever its own flag says.
    assert_eq!(listed(&["alpha", "delta"], "alpha"), ExperimentListState::Off);
}

#[test]
fn the_listing_names_the_experiment_holding_a_lane() {
    let on = [
        TOKEN_EXPERIMENTS_FLAG,
        "alpha",
        "alpha_ab_split",
        "beta",
        "beta_ab_split",
    ];
    assert_eq!(listed(&on, "alpha"), ExperimentListState::Split);
    assert_eq!(listed(&on, "beta"), ExperimentListState::Held { holder: "alpha" });
    let all_then_split = [TOKEN_EXPERIMENTS_FLAG, "alpha", "beta", "beta_ab_split"];
    assert_eq!(listed(&all_then_split, "alpha"), ExperimentListState::All);
    assert_eq!(listed(&all_then_split, "beta"), ExperimentListState::Split);
}

#[test]
fn the_listing_names_the_required_flags_an_experiment_is_waiting_on() {
    let on = [TOKEN_EXPERIMENTS_FLAG, "gamma", "gamma_ab_split"];
    assert_eq!(
        listed(&on, "gamma"),
        ExperimentListState::WaitingOn(vec!["prereq_flag"])
    );
    let satisfied = [TOKEN_EXPERIMENTS_FLAG, "gamma", "gamma_ab_split", "prereq_flag"];
    assert_eq!(listed(&satisfied, "gamma"), ExperimentListState::Split);
    // Switched off, it is not waiting for anything: off is the answer.
    assert_eq!(listed(&[TOKEN_EXPERIMENTS_FLAG], "gamma"), ExperimentListState::Off);
    assert_eq!(listed(&["gamma"], "gamma"), ExperimentListState::Off);
}

#[test]
fn an_unregistered_key_is_off() {
    assert_eq!(
        state(&[TOKEN_EXPERIMENTS_FLAG, "nonsense"], "nonsense"),
        ExperimentState::Off
    );
}

#[test]
fn assignment_is_a_pure_function_of_state_and_bucket() {
    let on = [TOKEN_EXPERIMENTS_FLAG, "alpha", "alpha_ab_split"];
    for bucket in 0..100 {
        assert_eq!(arms(&on, bucket), arms(&on, bucket));
    }
    // Each key is asked for its own bucket, so assignments are independent.
    let both = [
        TOKEN_EXPERIMENTS_FLAG,
        "alpha",
        "alpha_ab_split",
        "delta",
        "gamma",
        "gamma_ab_split",
        "prereq_flag",
    ];
    let resolved = resolve_arms(SPECS, &|name| both.contains(&name), &|key| {
        if key == "alpha" { 10 } else { 90 }
    });
    assert_eq!(resolved.get("alpha"), Some(ExperimentArm::Treatment));
    assert_eq!(resolved.get("gamma"), Some(ExperimentArm::Control));
}

#[test]
fn the_arm_set_encodes_canonically_and_round_trips() {
    let set: ExperimentArmSet = [
        ("zeta", ExperimentArm::Stopped),
        ("alpha", ExperimentArm::Treatment),
        ("beta", ExperimentArm::Control),
    ]
    .into_iter()
    .collect();
    assert_eq!(
        set.encode(),
        r#"{"alpha":"treatment","beta":"control","zeta":"stopped"}"#
    );
    assert_eq!(ExperimentArmSet::decode(&set.encode()).unwrap(), set);
    assert_eq!(ExperimentArmSet::new().encode(), "{}");
    assert_eq!(ExperimentArmSet::decode("{}").unwrap(), ExperimentArmSet::new());
}

#[test]
fn decoding_accepts_whitespace_and_any_key_order() {
    let decoded = ExperimentArmSet::decode(" { \"b\" : \"control\" , \"a\" : \"treatment\" } ").unwrap();
    assert_eq!(decoded.encode(), r#"{"a":"treatment","b":"control"}"#);
}

#[test]
fn decoding_rejects_text_that_is_not_an_arm_set() {
    for bad in [
        "",
        "null",
        "[]",
        r#"["alpha"]"#,
        r#"{"alpha":1}"#,
        r#"{"alpha":"Treatment"}"#,
        r#"{"alpha":"half"}"#,
        r#"{"alpha":"treatment""#,
        r#"{"alpha":"treatment",}"#,
        r#"{"alpha":"treatment" "beta":"control"}"#,
        r#"{"alpha" "treatment"}"#,
        r#"{"alpha":"treatment","alpha":"control"}"#,
        r#"{"Alpha":"treatment"}"#,
        r#"{"":"treatment"}"#,
        r#"{"al\"pha":"treatment"}"#,
        r#"{} {}"#,
        r#"{"alpha":"treatment"} x"#,
        r#"{alpha:"treatment"}"#,
    ] {
        assert!(ExperimentArmSet::decode(bad).is_err(), "{bad:?} must not decode");
    }
}

#[test]
fn keys_are_lowercase_snake_case() {
    for valid in ["batched_search", "a", "r7_step_2"] {
        assert!(is_valid_key(valid), "{valid}");
    }
    for invalid in ["", "Batched", "batched-search", "batched search", "a\"b", "a\\b", "é"] {
        assert!(!is_valid_key(invalid), "{invalid:?}");
    }
    for spec in EXPERIMENT_REGISTRY.iter() {
        assert!(is_valid_key(spec.key), "{}", spec.key);
    }
}

#[test]
#[should_panic(expected = "invalid experiment key")]
fn inserting_a_key_that_would_need_escaping_is_a_programming_error() {
    ExperimentArmSet::new().insert("needs\"escaping", ExperimentArm::Control);
}

#[test]
fn every_arm_round_trips_through_its_stored_value() {
    let mut seen = std::collections::BTreeSet::new();
    for &arm in ExperimentArm::ALL {
        assert!(
            seen.insert(arm.as_str()),
            "stored value {} is used by more than one arm",
            arm.as_str()
        );
        assert_eq!(ExperimentArm::parse(arm.as_str()), Some(arm));
    }
    assert_eq!(ExperimentArm::parse(""), None);
}

#[test]
fn stopping_rewrites_control_and_treatment_alike_and_keeps_stopped() {
    let mut set: ExperimentArmSet = [
        ("alpha", ExperimentArm::Treatment),
        ("beta", ExperimentArm::Control),
        ("gamma", ExperimentArm::Stopped),
        ("delta", ExperimentArm::Treatment),
    ]
    .into_iter()
    .collect();
    // gamma is running again, but it already stopped for this execution.
    set.stop_where_not_running(|key| matches!(key, "gamma" | "delta"));
    assert_eq!(set.get("alpha"), Some(ExperimentArm::Stopped));
    assert_eq!(set.get("beta"), Some(ExperimentArm::Stopped));
    assert_eq!(set.get("gamma"), Some(ExperimentArm::Stopped));
    assert_eq!(set.get("delta"), Some(ExperimentArm::Treatment));
    assert!(!set.is_treated("alpha"), "a stopped experiment is not treated");
}

#[test]
fn a_stored_key_that_is_no_longer_registered_is_stopped() {
    let mut set: ExperimentArmSet = [("retired_experiment", ExperimentArm::Treatment)].into_iter().collect();
    let tmp = tempfile::TempDir::new().unwrap();
    let store = FeatureFlagsStore::new(tmp.path().join("feature-flags.toml"));
    store.stop_experiments_not_running(&mut set);
    assert_eq!(set.get("retired_experiment"), Some(ExperimentArm::Stopped));
}

#[test]
fn registry_experiments_have_their_flags_registered_with_the_documented_defaults() {
    let flag = |name: &str| {
        REGISTRY
            .iter()
            .find(|spec| spec.name == name)
            .unwrap_or_else(|| panic!("flag {name} must be registered"))
    };
    let master = flag(TOKEN_EXPERIMENTS_FLAG);
    assert!(master.default_enabled, "the master switch defaults on");
    assert_eq!(master.category, EXPERIMENT_FLAG_CATEGORY);

    let mut expected = vec![TOKEN_EXPERIMENTS_FLAG.to_owned()];
    for spec in EXPERIMENT_REGISTRY.iter() {
        let own = flag(spec.key);
        assert!(!own.default_enabled, "{} ships inert", spec.key);
        assert_eq!(own.category, EXPERIMENT_FLAG_CATEGORY, "{}", spec.key);
        expected.push(spec.key.to_owned());
        if spec.lane == Some(ExperimentLane::CoordinatorContext) {
            assert!(
                !spec.splits,
                "coordinator experiment {} must not declare splits: true",
                spec.key
            );
        }
        if spec.splits {
            let split_name = ab_split_flag_name(spec.key);
            let split = flag(&split_name);
            assert!(split.default_enabled, "{split_name} defaults on");
            assert_eq!(split.category, EXPERIMENT_FLAG_CATEGORY, "{split_name}");
            expected.push(split_name);
        }
        for required in spec.requires {
            flag(required);
        }
    }
    for spec in ROUTE_TRIAL_REGISTRY.iter() {
        let own = flag(spec.key);
        assert!(!own.default_enabled, "{} ships inert", spec.key);
        assert_eq!(own.category, EXPERIMENT_FLAG_CATEGORY, "{}", spec.key);
        expected.push(spec.key.to_owned());
    }
    let mut registered: Vec<String> = REGISTRY
        .iter()
        .filter(|spec| spec.category == EXPERIMENT_FLAG_CATEGORY)
        .map(|spec| spec.name.to_owned())
        .collect();
    registered.sort();
    expected.sort();
    assert_eq!(
        registered, expected,
        "every flag in the experiments category belongs to a registered experiment or trial, and the reverse"
    );
}

#[test]
fn registry_experiment_keys_are_unique() {
    let mut keys: Vec<_> = EXPERIMENT_REGISTRY.iter().map(|spec| spec.key).collect();
    keys.sort();
    let before = keys.len();
    keys.dedup();
    assert_eq!(keys.len(), before);
    let mut retired_keys: Vec<_> = RETIRED_EXPERIMENTS.iter().map(|entry| entry.key).collect();
    retired_keys.sort();
    let retired_before = retired_keys.len();
    retired_keys.dedup();
    assert_eq!(retired_keys.len(), retired_before);
    for retired in RETIRED_EXPERIMENTS {
        assert!(
            EXPERIMENT_REGISTRY.iter().all(|spec| spec.key != retired.key),
            "retired key {} must not remain registered",
            retired.key
        );
    }
}

#[test]
fn trial_keys_are_unique_against_experiments_and_retired_keys() {
    let mut trial_keys: Vec<_> = ROUTE_TRIAL_REGISTRY.iter().map(|spec| spec.key).collect();
    trial_keys.sort();
    let before = trial_keys.len();
    trial_keys.dedup();
    assert_eq!(trial_keys.len(), before);
    for spec in ROUTE_TRIAL_REGISTRY.iter() {
        assert!(is_valid_key(spec.key), "{}", spec.key);
        assert!(
            (1..100).contains(&spec.treatment_buckets),
            "{} share must be in 1..=99 so changing it is a new key, not off or all",
            spec.key
        );
        assert!(
            !spec.eligibility.classes.is_empty(),
            "{} must name at least one class",
            spec.key
        );
        assert!(
            EXPERIMENT_REGISTRY.iter().all(|experiment| experiment.key != spec.key),
            "trial key {} must not collide with a registered experiment",
            spec.key
        );
        assert!(
            RETIRED_EXPERIMENTS.iter().all(|retired| retired.key != spec.key),
            "trial key {} must not collide with a retired experiment",
            spec.key
        );
        let flag = REGISTRY
            .iter()
            .find(|flag| flag.name == spec.key)
            .unwrap_or_else(|| panic!("trial {} must have a flag", spec.key));
        assert!(!flag.default_enabled, "{} ships inert", spec.key);
        assert_eq!(flag.category, EXPERIMENT_FLAG_CATEGORY, "{}", spec.key);
        assert!(
            REGISTRY.iter().all(|flag| flag.name != ab_split_flag_name(spec.key)),
            "trial {} must not have an _ab_split companion; the share is compiled into the key",
            spec.key
        );
    }
}

#[test]
fn two_trials_in_the_routing_lane_hold_the_later() {
    let first = trial("route_first");
    let second = trial("route_second");
    let specs = [first, second];
    let on = |name: &str| name == "route_first" || name == "route_second";
    assert_eq!(trial_state(&specs, "route_first", &on), ExperimentState::Split);
    assert_eq!(
        trial_state(&specs, "route_second", &on),
        ExperimentState::Held { holder: "route_first" }
    );
    assert!(!trial_state(&specs, "route_second", &on).is_running());
    assert_eq!(
        assign_trial_arm(trial_state(&specs, "route_first", &on), 9, first.treatment_buckets),
        Some(ExperimentArm::Treatment)
    );
    assert_eq!(
        assign_trial_arm(trial_state(&specs, "route_second", &on), 0, second.treatment_buckets),
        None,
        "a held trial records nothing"
    );
}

#[test]
fn a_routing_lane_frees_when_its_holder_is_switched_off() {
    let first = trial("route_first");
    let second = trial("route_second");
    let specs = [first, second];
    let only_second = |name: &str| name == "route_second";
    assert_eq!(trial_state(&specs, "route_first", &only_second), ExperimentState::Off);
    assert_eq!(
        trial_state(&specs, "route_second", &only_second),
        ExperimentState::Split
    );
}

#[test]
fn two_splitting_experiments_in_the_routing_lane_hold_the_later() {
    const FIRST: ExperimentSpec = ExperimentSpec {
        key: "route_first",
        lane: Some(ExperimentLane::Routing),
        requires: &[],
        splits: true,
        focus: ExperimentFocus {
            guardrail: None,
            qualification_source: QualificationSource::PrimaryStage,
            primary_stage: "filed_work",
            applicable_drivers: ApplicableDrivers::All,
            run_predicate: None,
        },
    };
    const SECOND: ExperimentSpec = ExperimentSpec {
        key: "route_second",
        lane: Some(ExperimentLane::Routing),
        requires: &[],
        splits: true,
        focus: ExperimentFocus {
            guardrail: None,
            qualification_source: QualificationSource::PrimaryStage,
            primary_stage: "filed_work",
            applicable_drivers: ApplicableDrivers::All,
            run_predicate: None,
        },
    };
    let specs = [FIRST, SECOND];
    let on = [
        TOKEN_EXPERIMENTS_FLAG,
        "route_first",
        "route_first_ab_split",
        "route_second",
        "route_second_ab_split",
    ];
    let flag = |name: &str| on.contains(&name);
    assert_eq!(experiment_state(&specs, "route_first", &flag), ExperimentState::Split);
    assert_eq!(
        experiment_state(&specs, "route_second", &flag),
        ExperimentState::Held { holder: "route_first" }
    );
    assert_eq!(ExperimentLane::Routing.as_str(), "routing");
}

#[test]
fn trial_assignment_uses_the_compiled_in_share_not_half() {
    let spec = trial("route_share");
    assert_eq!(spec.treatment_buckets, 10);
    let treated = (0..100u8)
        .filter(|bucket| {
            assign_trial_arm(ExperimentState::Split, *bucket, spec.treatment_buckets) == Some(ExperimentArm::Treatment)
        })
        .count();
    assert_eq!(treated, 10);
    assert_eq!(assign_trial_arm(ExperimentState::Off, 0, spec.treatment_buckets), None);
}

#[test]
fn verdict_metric_uses_finished_family_totals_except_for_post_merge_stages() {
    assert_eq!(
        primary_metric_for_stage("review_finding_revision"),
        ExperimentPrimaryMetric::TokensPerFinishedFamily
    );
    assert_eq!(
        primary_metric_for_stage("pre_merge_review"),
        ExperimentPrimaryMetric::TokensPerFinishedFamily
    );
    assert_eq!(
        primary_metric_for_stage("post_merge_review"),
        ExperimentPrimaryMetric::TokensPerRun
    );
    assert_eq!(
        primary_metric_for_stage("post_merge_follow_up"),
        ExperimentPrimaryMetric::TokensPerRun
    );

    // Metric selection depends on the stage, not a registered experiment.
    let revision_focus = ExperimentFocus {
        primary_stage: "review_finding_revision",
        ..COORD_ALPHA.focus
    };
    assert_eq!(
        revision_focus.primary_metric(),
        ExperimentPrimaryMetric::TokensPerFinishedFamily
    );
    let pre_merge = experiment_spec("min_review_changed_lines").expect("registered experiment");
    assert_eq!(
        pre_merge.focus.primary_metric(),
        ExperimentPrimaryMetric::TokensPerFinishedFamily
    );
    let post_merge_focus = ExperimentFocus {
        primary_stage: "post_merge_review",
        ..COORD_ALPHA.focus
    };
    assert_eq!(post_merge_focus.primary_metric(), ExperimentPrimaryMetric::TokensPerRun);
}

const COORD_ALPHA: ExperimentSpec = ExperimentSpec {
    key: "coord_alpha",
    lane: Some(ExperimentLane::CoordinatorContext),
    requires: &[],
    splits: false,
    focus: ExperimentFocus {
        guardrail: None,
        qualification_source: QualificationSource::PrimaryStage,
        primary_stage: "filed_work",
        applicable_drivers: ApplicableDrivers::All,
        run_predicate: None,
    },
};
const COORD_BETA: ExperimentSpec = ExperimentSpec {
    key: "coord_beta",
    lane: Some(ExperimentLane::CoordinatorContext),
    requires: &[],
    splits: false,
    focus: ExperimentFocus {
        guardrail: None,
        qualification_source: QualificationSource::PrimaryStage,
        primary_stage: "filed_work",
        applicable_drivers: ApplicableDrivers::All,
        run_predicate: None,
    },
};
const COORD_SPLIT: ExperimentSpec = ExperimentSpec {
    key: "coord_split",
    lane: Some(ExperimentLane::CoordinatorContext),
    requires: &[],
    splits: true,
    focus: ExperimentFocus {
        guardrail: None,
        qualification_source: QualificationSource::PrimaryStage,
        primary_stage: "filed_work",
        applicable_drivers: ApplicableDrivers::All,
        run_predicate: None,
    },
};
const COORD_SPECS: &[ExperimentSpec] = &[COORD_ALPHA, COORD_BETA, ALPHA, DELTA];

fn coordinator_arms(on: &[&str]) -> ExperimentArmSet {
    resolve_coordinator_arms(COORD_SPECS, &|name| on.contains(&name))
}

#[test]
fn coordinator_lane_experiments_never_split_even_when_splits_is_true() {
    let specs = [COORD_SPLIT];
    let on = [TOKEN_EXPERIMENTS_FLAG, "coord_split", "coord_split_ab_split"];
    let flag = |name: &str| on.contains(&name);
    assert_eq!(experiment_state(&specs, "coord_split", &flag), ExperimentState::All);
    let resolved = resolve_coordinator_arms(&specs, &flag);
    assert_eq!(resolved.get("coord_split"), Some(ExperimentArm::Treatment));
    assert_ne!(resolved.get("coord_split"), Some(ExperimentArm::Control));
}

#[test]
fn resolve_coordinator_arms_is_all_or_nothing_and_omits_other_lanes() {
    let on = [TOKEN_EXPERIMENTS_FLAG, "coord_alpha", "alpha", "delta"];
    let resolved = coordinator_arms(&on);
    assert_eq!(resolved.get("coord_alpha"), Some(ExperimentArm::Treatment));
    assert_eq!(
        resolved.get("alpha"),
        None,
        "worker-lane experiments are not coordinator arms"
    );
    assert_eq!(
        resolved.get("delta"),
        None,
        "laneless experiments are not coordinator arms"
    );
    assert_eq!(resolved.encode(), r#"{"coord_alpha":"treatment"}"#);

    assert!(coordinator_arms(&[TOKEN_EXPERIMENTS_FLAG]).is_empty());
    assert_eq!(coordinator_arms(&[TOKEN_EXPERIMENTS_FLAG]).encode(), "{}");
}

#[test]
fn the_first_coordinator_experiment_wins_the_lane() {
    let on = [TOKEN_EXPERIMENTS_FLAG, "coord_alpha", "coord_beta"];
    assert_eq!(
        experiment_state(COORD_SPECS, "coord_alpha", &|name| on.contains(&name)),
        ExperimentState::All
    );
    assert_eq!(
        experiment_state(COORD_SPECS, "coord_beta", &|name| on.contains(&name)),
        ExperimentState::Held { holder: "coord_alpha" }
    );
    let resolved = coordinator_arms(&on);
    assert_eq!(resolved.get("coord_alpha"), Some(ExperimentArm::Treatment));
    assert_eq!(
        resolved.get("coord_beta"),
        None,
        "a held coordinator experiment records nothing"
    );
}

#[test]
fn the_master_switch_clears_coordinator_arms() {
    let on = ["coord_alpha"];
    assert!(coordinator_arms(&on).is_empty());
}

#[test]
fn coordinator_lane_experiments_do_not_split_in_the_registry() {
    for spec in EXPERIMENT_REGISTRY.iter() {
        if spec.lane == Some(ExperimentLane::CoordinatorContext) {
            assert!(
                !spec.splits,
                "{} is a coordinator-lane experiment and cannot split",
                spec.key
            );
        }
    }
    assert_eq!(ExperimentLane::CoordinatorContext.as_str(), "coordinator_context");
}

#[test]
fn review_guide_when_ready_and_post_merge_review_slim_are_retired_as_adopted() {
    for key in [REVIEW_GUIDE_WHEN_READY_EXPERIMENT, POST_MERGE_REVIEW_SLIM_EXPERIMENT] {
        assert!(is_retired_experiment(key), "{key}");
        let retired = retired_experiment(key).expect("retired");
        assert_eq!(retired.on, "2026-12-03", "{key}");
        assert_eq!(retired.outcome, RetiredExperimentOutcome::Adopted, "{key}");
        assert!(
            EXPERIMENT_REGISTRY.iter().all(|spec| spec.key != key),
            "retired {key} must not remain in EXPERIMENT_REGISTRY"
        );
    }
    let post_merge_holders: Vec<&str> = EXPERIMENT_REGISTRY
        .iter()
        .filter(|spec| spec.lane == Some(ExperimentLane::PostMergeReview))
        .map(|spec| spec.key)
        .collect();
    assert_eq!(
        post_merge_holders,
        vec![
            POST_MERGE_SIZE_ELIGIBILITY_EXPERIMENT,
            POST_MERGE_FOLLOWUP_BAR_EXPERIMENT,
            POST_MERGE_REVIEW_SONNET_EXPERIMENT,
        ],
        "the retired slim experiment leaves the lane to the size, follow-up, and sonnet post-merge experiments"
    );
}

#[test]
fn the_routing_experiments_hold_no_lane_and_split() {
    for key in [CI_FIX_STANDARD_TIER_V2_EXPERIMENT, INVESTIGATION_ROUTING_EXPERIMENT] {
        let spec = EXPERIMENT_REGISTRY.iter().find(|spec| spec.key == key).expect(key);
        assert_eq!(spec.lane, None, "{key}");
        assert!(spec.splits, "{key}");
        assert!(spec.requires.is_empty(), "{key}");
    }
    assert_eq!(
        ab_split_flag_name(CI_FIX_STANDARD_TIER_V2_EXPERIMENT),
        CI_FIX_STANDARD_TIER_V2_AB_SPLIT_FLAG
    );
    assert_eq!(
        ab_split_flag_name(CI_FIX_DETAILED_BRIEF_EXPERIMENT),
        CI_FIX_DETAILED_BRIEF_AB_SPLIT_FLAG
    );
    assert_eq!(
        ab_split_flag_name(INVESTIGATION_ROUTING_EXPERIMENT),
        INVESTIGATION_ROUTING_AB_SPLIT_FLAG
    );
}

#[test]
fn the_routing_experiments_run_together_and_stop_independently() {
    let (_tmp, store) = store();
    let keys = [CI_FIX_STANDARD_TIER_V2_EXPERIMENT, INVESTIGATION_ROUTING_EXPERIMENT];
    for key in keys {
        assert!(!store.is_experiment_treated(key, 0), "{key} ships inert");
        store.set(key, true).unwrap();
    }
    for key in keys {
        assert_eq!(store.experiment_state(key), ExperimentState::Split, "{key}");
        assert!(store.is_experiment_treated(key, 49), "{key}");
        assert!(!store.is_experiment_treated(key, 50), "{key}");
    }
    store.set(CI_FIX_STANDARD_TIER_V2_EXPERIMENT, false).unwrap();
    assert!(!store.is_experiment_treated(CI_FIX_STANDARD_TIER_V2_EXPERIMENT, 0));
    assert!(store.is_experiment_treated(INVESTIGATION_ROUTING_EXPERIMENT, 0));

    store.set(INVESTIGATION_ROUTING_AB_SPLIT_FLAG, false).unwrap();
    assert!(store.is_experiment_treated(INVESTIGATION_ROUTING_EXPERIMENT, 99));
    store.set(TOKEN_EXPERIMENTS_FLAG, false).unwrap();
    for key in keys {
        assert!(
            !store.is_experiment_treated(key, 0),
            "{key} stops with the master switch"
        );
    }
}

#[test]
fn the_store_ships_every_experiment_inert() {
    let (_tmp, store) = store();
    assert_eq!(
        store.experiment_state(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT),
        ExperimentState::Off
    );
    assert_eq!(
        store.experiment_state(WORKER_AUTOCOMPACT_EXPERIMENT),
        ExperimentState::Off
    );
    assert_eq!(store.experiment_state(BATCHED_SEARCH_EXPERIMENT), ExperimentState::Off);
    for bucket in [0, 50, 99] {
        assert!(store.resolve_experiment_arms(|_| bucket).is_empty());
    }
}

#[test]
fn the_store_resolves_coordinator_arms_from_the_live_flags() {
    let (_tmp, store) = store();
    assert!(
        store.resolve_coordinator_experiment_arms().is_empty(),
        "coordinator-lane experiments ship inert"
    );
    store.set(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT, true).unwrap();
    store.set(CLAUDE_LEAN_ENVIRONMENT_AB_SPLIT_FLAG, false).unwrap();
    assert!(
        store.resolve_coordinator_experiment_arms().is_empty(),
        "laneless experiments do not appear on the coordinator arm set"
    );
    assert_eq!(store.resolve_coordinator_experiment_arms().encode(), "{}");

    store.set(COORDINATOR_SIZE_ROTATION_EXPERIMENT, true).unwrap();
    assert_eq!(
        store.experiment_state(COORDINATOR_SIZE_ROTATION_EXPERIMENT),
        ExperimentState::All
    );
    assert_eq!(
        store.resolve_coordinator_experiment_arms().encode(),
        r#"{"coordinator_size_rotation":"treatment"}"#
    );

    // Enabling coordinator_autocompact wins the coordinator_context lane and
    // holds coordinator_size_rotation.
    store.set(COORDINATOR_AUTOCOMPACT_EXPERIMENT, true).unwrap();
    assert_eq!(
        store.experiment_state(COORDINATOR_AUTOCOMPACT_EXPERIMENT),
        ExperimentState::All
    );
    assert_eq!(
        store.experiment_state(COORDINATOR_SIZE_ROTATION_EXPERIMENT),
        ExperimentState::Held {
            holder: COORDINATOR_AUTOCOMPACT_EXPERIMENT,
        }
    );
    assert_eq!(
        store.resolve_coordinator_experiment_arms().encode(),
        r#"{"coordinator_autocompact":"treatment"}"#
    );

    // Master switch stops both at once.
    store.set(TOKEN_EXPERIMENTS_FLAG, false).unwrap();
    assert_eq!(
        store.experiment_state(COORDINATOR_AUTOCOMPACT_EXPERIMENT),
        ExperimentState::Off
    );
    assert_eq!(
        store.experiment_state(COORDINATOR_SIZE_ROTATION_EXPERIMENT),
        ExperimentState::Off
    );
    assert!(store.resolve_coordinator_experiment_arms().is_empty());
}

#[test]
fn adopted_review_experiments_retire_flags_and_free_the_pre_merge_lane() {
    let (_tmp, store) = store();
    for key in [
        DELTA_REREVIEW_EXPERIMENT,
        CODEX_REVIEW_SOL_EXPERIMENT,
        SUPERVISOR_STANDARD_TIER_EXPERIMENT,
        REVISION_GATE_BAR_EXPERIMENT,
    ] {
        assert!(experiment_spec(key).is_none());
        assert_eq!(
            retired_experiment(key).unwrap().outcome,
            RetiredExperimentOutcome::Adopted
        );
        assert!(store.set(key, true).is_err());
        assert!(store.set(&ab_split_flag_name(key), false).is_err());
        assert!(store.resolve_experiment_arms(|_| 0).get(key).is_none());
        let mut recorded = [(key, ExperimentArm::Control)].into_iter().collect();
        store.stop_experiments_not_running(&mut recorded);
        assert_eq!(recorded.get(key), Some(ExperimentArm::Control));
    }
    // Stale `revision_gate_bar` overrides load quietly; `min_review_changed_lines`
    // can take the `pre_merge_review` lane.
    let flags_path = _tmp.path().join("post-adoption-flags.toml");
    std::fs::write(
        &flags_path,
        concat!(
            "token_experiments = true\n",
            "review_batch_fanout = true\n",
            "delta_rereview = true\n",
            "delta_rereview_ab_split = false\n",
            "revision_gate_bar = true\n",
            "revision_gate_bar_ab_split = false\n",
            "min_review_changed_lines = true\n",
        ),
    )
    .unwrap();
    let reloaded = FeatureFlagsStore::new(flags_path);
    reloaded.load().unwrap();
    assert!(reloaded.get(REVISION_GATE_BAR_EXPERIMENT).is_none());
    assert_eq!(
        reloaded.experiment_state(MIN_REVIEW_CHANGED_LINES_EXPERIMENT),
        ExperimentState::Split
    );
}

#[test]
fn review_gate_experiments_are_registered_in_pre_merge_lane() {
    let spec = EXPERIMENT_REGISTRY
        .iter()
        .find(|spec| spec.key == MIN_REVIEW_CHANGED_LINES_EXPERIMENT)
        .unwrap();
    assert_eq!(spec.lane, Some(ExperimentLane::PreMergeReview));
    assert!(spec.requires.is_empty());
    assert!(spec.splits);
    assert_eq!(
        ab_split_flag_name(MIN_REVIEW_CHANGED_LINES_EXPERIMENT),
        MIN_REVIEW_CHANGED_LINES_AB_SPLIT_FLAG
    );
    assert_eq!(MIN_REVIEW_CHANGED_LINES_TREATMENT, 10);
}

#[test]
fn review_gate_experiments_ship_inert_and_split_from_their_flags() {
    let key = MIN_REVIEW_CHANGED_LINES_EXPERIMENT;
    let (_tmp, store) = store();
    assert_eq!(store.experiment_state(key), ExperimentState::Off, "{key} ships inert");
    assert!(store.resolve_experiment_arms(|_| 10).get(key).is_none());

    store.set(key, true).unwrap();
    assert_eq!(store.experiment_state(key), ExperimentState::Split);
    assert_eq!(
        store.resolve_experiment_arms(|_| 10).get(key),
        Some(ExperimentArm::Treatment)
    );
    assert_eq!(
        store.resolve_experiment_arms(|_| 90).get(key),
        Some(ExperimentArm::Control)
    );

    store.set(&ab_split_flag_name(key), false).unwrap();
    assert_eq!(store.experiment_state(key), ExperimentState::All);

    store.set(TOKEN_EXPERIMENTS_FLAG, false).unwrap();
    assert_eq!(store.experiment_state(key), ExperimentState::Off);
}

fn assert_applicable_driver_slugs_are_known(key: &str, drivers: ApplicableDrivers) {
    let ApplicableDrivers::Only(drivers) = drivers else {
        return;
    };
    assert!(!drivers.is_empty(), "{key} has no applicable drivers");
    for driver in drivers {
        assert!(
            boss_protocol::DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER.contains(driver),
            "{key} names unknown driver {driver}"
        );
    }
}

#[test]
fn every_registered_experiment_uses_its_declared_applicable_drivers() {
    for entry in RETIRED_EXPERIMENTS {
        assert_eq!(
            experiment_applicable_drivers(entry.key),
            entry.applicable_drivers,
            "{}",
            entry.key
        );
        assert_applicable_driver_slugs_are_known(entry.key, entry.applicable_drivers);
    }
    for spec in EXPERIMENTS.iter() {
        assert_eq!(
            experiment_applicable_drivers(spec.key),
            spec.focus.applicable_drivers,
            "{}",
            spec.key
        );
        assert_applicable_driver_slugs_are_known(spec.key, spec.focus.applicable_drivers);
    }
    assert_eq!(
        experiment_applicable_drivers("unregistered_key"),
        ApplicableDrivers::All
    );
}

#[test]
fn driver_scoped_resolution_records_not_applicable_without_drawing_an_arm() {
    let claude_only = ExperimentSpec {
        focus: ExperimentFocus {
            applicable_drivers: ApplicableDrivers::Only(&["claude"]),
            ..experiment("claude_only", None).focus
        },
        ..experiment("claude_only", None)
    };
    let all_drivers = experiment("all_drivers", None);
    let claude_all = ExperimentSpec {
        focus: ExperimentFocus {
            applicable_drivers: ApplicableDrivers::Only(&["claude"]),
            ..experiment("claude_all", None).focus
        },
        ..experiment("claude_all", None)
    };
    let specs = [claude_only, all_drivers, claude_all];
    let on = |name: &str| {
        matches!(
            name,
            TOKEN_EXPERIMENTS_FLAG
                | "claude_only"
                | "claude_only_ab_split"
                | "all_drivers"
                | "all_drivers_ab_split"
                | "claude_all"
        )
    };

    let grok_arms = resolve_arms_for_driver(&specs, Some("grok"), &on, &|key| {
        assert_ne!(
            key, "claude_only",
            "inapplicable driver must not draw a bucket for claude_only"
        );
        assert_ne!(
            key, "claude_all",
            "inapplicable driver must not draw a bucket for claude_all"
        );
        0
    });
    assert_eq!(grok_arms.get("claude_only"), Some(ExperimentArm::NotApplicable));
    assert!(!grok_arms.is_treated("claude_only"));
    assert_eq!(grok_arms.get("claude_all"), Some(ExperimentArm::NotApplicable));
    assert!(!grok_arms.is_treated("claude_all"));
    assert_eq!(
        grok_arms.get("all_drivers"),
        Some(ExperimentArm::Treatment),
        "all-driver experiment still enrols grok"
    );
    // Round-trip encode/decode preserves not_applicable.
    let encoded = grok_arms.encode();
    assert_eq!(ExperimentArmSet::decode(&encoded).unwrap(), grok_arms);

    // Claude launches draw treatment/control normally.
    let claude_treated = resolve_arms_for_driver(&specs, Some("claude"), &on, &|_| 10);
    assert_eq!(claude_treated.get("claude_only"), Some(ExperimentArm::Treatment));
    let claude_control = resolve_arms_for_driver(&specs, Some("claude"), &on, &|_| 90);
    assert_eq!(claude_control.get("claude_only"), Some(ExperimentArm::Control));
}

#[test]
fn agy_3p_is_its_own_experiment_population_across_scopes() {
    let claude_only = ExperimentSpec {
        focus: ExperimentFocus {
            applicable_drivers: ApplicableDrivers::Only(&["claude"]),
            ..experiment("claude_only", None).focus
        },
        ..experiment("claude_only", None)
    };
    let claude_codex = ExperimentSpec {
        focus: ExperimentFocus {
            applicable_drivers: ApplicableDrivers::Only(&["claude", "codex"]),
            ..experiment("claude_codex", None).focus
        },
        ..experiment("claude_codex", None)
    };
    let all_drivers = experiment("all_drivers", None);
    let specs = [claude_only, claude_codex, all_drivers];
    let on = |name: &str| {
        matches!(
            name,
            TOKEN_EXPERIMENTS_FLAG
                | "claude_only"
                | "claude_only_ab_split"
                | "claude_codex"
                | "claude_codex_ab_split"
                | "all_drivers"
                | "all_drivers_ab_split"
        )
    };

    let agy_3p_arms = resolve_arms_for_driver(&specs, Some("agy-3p"), &on, &|key| {
        assert_ne!(key, "claude_only");
        assert_ne!(key, "claude_codex");
        0
    });
    assert_eq!(agy_3p_arms.get("claude_only"), Some(ExperimentArm::NotApplicable));
    assert_eq!(agy_3p_arms.get("claude_codex"), Some(ExperimentArm::NotApplicable));
    assert_eq!(
        agy_3p_arms.get("all_drivers"),
        Some(ExperimentArm::Treatment),
        "unscoped experiments enrol agy-3p"
    );
    assert!(!ApplicableDrivers::Only(&["agy"]).includes("agy-3p"));
    assert!(!ApplicableDrivers::Only(&["claude"]).includes("agy-3p"));
    assert!(!ApplicableDrivers::Only(&["claude", "codex"]).includes("agy-3p"));
    assert!(ApplicableDrivers::Only(&["agy-3p"]).includes("agy-3p"));
    assert!(ApplicableDrivers::All.includes("agy-3p"));
}

#[test]
fn stopping_an_experiment_keeps_not_applicable_instead_of_marking_stopped() {
    let mut arms = ExperimentArmSet::new();
    arms.insert(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT, ExperimentArm::NotApplicable);
    arms.insert(BATCHED_SEARCH_EXPERIMENT, ExperimentArm::Treatment);
    arms.stop_where_not_running(|_| false);
    assert_eq!(
        arms.get(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT),
        Some(ExperimentArm::NotApplicable),
        "a family that was never applicable must not turn into a stopped family"
    );
    assert_eq!(arms.get(BATCHED_SEARCH_EXPERIMENT), Some(ExperimentArm::Stopped));
}

#[test]
fn every_token_experiment_records_kiro_as_not_applicable() {
    for spec in EXPERIMENT_REGISTRY.iter().copied() {
        assert!(!spec.focus.applicable_drivers.includes("kiro"), "{}", spec.key);
        assert!(!spec.focus.applicable_drivers.includes("bedrock"), "{}", spec.key);
        // A single-entry registry removes lane contention; all prerequisites
        // and both split modes are exercised without drawing any bucket.
        for split in [true, false] {
            let arms = resolve_arms_for_driver(
                &[spec],
                Some("kiro"),
                &|name| split || name != ab_split_flag_name(spec.key),
                &|_| panic!("Kiro must not draw a token-experiment arm"),
            );
            if spec.lane == Some(ExperimentLane::CoordinatorContext) {
                assert!(arms.is_empty(), "coordinator experiments never enroll worker families");
            } else {
                assert_eq!(arms.get(spec.key), Some(ExperimentArm::NotApplicable), "{}", spec.key);
            }
            assert_eq!(ExperimentArmSet::decode(&arms.encode()).unwrap(), arms);
        }
    }
}

#[test]
fn retired_experiments_preserve_historical_records_and_order() {
    let expected = &[
        RetiredExperiment {
            reporting_focus: retired_experiment(BATCHED_SEARCH_EXPERIMENT).unwrap().reporting_focus,
            key: BATCHED_SEARCH_EXPERIMENT,
            applicable_drivers: ApplicableDrivers::All,
            on: "2026-12-01",
            outcome: RetiredExperimentOutcome::Dropped,
            successor: None,
        },
        RetiredExperiment {
            reporting_focus: retired_experiment(WORKER_AUTOCOMPACT_EXPERIMENT)
                .unwrap()
                .reporting_focus,
            key: WORKER_AUTOCOMPACT_EXPERIMENT,
            applicable_drivers: ApplicableDrivers::Only(&["claude"]),
            on: "2026-12-01",
            outcome: RetiredExperimentOutcome::Adopted,
            successor: None,
        },
        RetiredExperiment {
            reporting_focus: retired_experiment(TERSE_WORKER_OUTPUT_EXPERIMENT)
                .unwrap()
                .reporting_focus,
            key: TERSE_WORKER_OUTPUT_EXPERIMENT,
            applicable_drivers: ApplicableDrivers::All,
            on: "2026-12-02",
            outcome: RetiredExperimentOutcome::Restarted,
            successor: Some(TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT),
        },
        RetiredExperiment {
            reporting_focus: retired_experiment(RETIRED_CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT)
                .unwrap()
                .reporting_focus,
            key: RETIRED_CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT,
            applicable_drivers: ApplicableDrivers::Only(&["claude"]),
            on: "2026-12-03",
            outcome: RetiredExperimentOutcome::Restarted,
            successor: Some(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT),
        },
        RetiredExperiment {
            reporting_focus: retired_experiment(REVIEW_GUIDE_WHEN_READY_EXPERIMENT)
                .unwrap()
                .reporting_focus,
            key: REVIEW_GUIDE_WHEN_READY_EXPERIMENT,
            applicable_drivers: ApplicableDrivers::All,
            on: "2026-12-03",
            outcome: RetiredExperimentOutcome::Adopted,
            successor: None,
        },
        RetiredExperiment {
            reporting_focus: retired_experiment(POST_MERGE_REVIEW_SLIM_EXPERIMENT)
                .unwrap()
                .reporting_focus,
            key: POST_MERGE_REVIEW_SLIM_EXPERIMENT,
            applicable_drivers: ApplicableDrivers::All,
            on: "2026-12-03",
            outcome: RetiredExperimentOutcome::Adopted,
            successor: None,
        },
        RetiredExperiment {
            reporting_focus: retired_experiment(TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT)
                .unwrap()
                .reporting_focus,
            key: TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT,
            applicable_drivers: ApplicableDrivers::All,
            on: "2026-12-05",
            outcome: RetiredExperimentOutcome::Dropped,
            successor: None,
        },
        RetiredExperiment {
            reporting_focus: retired_experiment(DELTA_REREVIEW_EXPERIMENT).unwrap().reporting_focus,
            key: DELTA_REREVIEW_EXPERIMENT,
            applicable_drivers: ApplicableDrivers::All,
            on: "2026-12-06",
            outcome: RetiredExperimentOutcome::Adopted,
            successor: None,
        },
        RetiredExperiment {
            reporting_focus: retired_experiment(CODEX_REVIEW_SOL_EXPERIMENT).unwrap().reporting_focus,
            key: CODEX_REVIEW_SOL_EXPERIMENT,
            applicable_drivers: ApplicableDrivers::All,
            on: "2026-12-06",
            outcome: RetiredExperimentOutcome::Adopted,
            successor: None,
        },
        RetiredExperiment {
            reporting_focus: retired_experiment(SUPERVISOR_STANDARD_TIER_EXPERIMENT)
                .unwrap()
                .reporting_focus,
            key: SUPERVISOR_STANDARD_TIER_EXPERIMENT,
            applicable_drivers: ApplicableDrivers::All,
            on: "2026-12-08",
            outcome: RetiredExperimentOutcome::Adopted,
            successor: None,
        },
        RetiredExperiment {
            reporting_focus: retired_experiment(CI_FIX_STANDARD_TIER_EXPERIMENT)
                .unwrap()
                .reporting_focus,
            key: CI_FIX_STANDARD_TIER_EXPERIMENT,
            applicable_drivers: ApplicableDrivers::All,
            on: "2026-12-08",
            outcome: RetiredExperimentOutcome::Restarted,
            successor: Some(CI_FIX_STANDARD_TIER_V2_EXPERIMENT),
        },
        RetiredExperiment {
            reporting_focus: retired_experiment(CI_AS_BUILD_EXPERIMENT).unwrap().reporting_focus,
            key: CI_AS_BUILD_EXPERIMENT,
            applicable_drivers: ApplicableDrivers::All,
            on: "2026-12-09",
            outcome: RetiredExperimentOutcome::Adopted,
            successor: None,
        },
        RetiredExperiment {
            reporting_focus: retired_experiment(REVISION_GATE_BAR_EXPERIMENT)
                .unwrap()
                .reporting_focus,
            key: REVISION_GATE_BAR_EXPERIMENT,
            applicable_drivers: ApplicableDrivers::All,
            on: "2026-12-10",
            outcome: RetiredExperimentOutcome::Adopted,
            successor: None,
        },
    ];
    assert_eq!(RETIRED_EXPERIMENTS, expected);
}

#[test]
fn real_coordinator_experiments_never_reach_a_family_arm_set() {
    for key in [COORDINATOR_AUTOCOMPACT_EXPERIMENT, COORDINATOR_SIZE_ROTATION_EXPERIMENT] {
        let (_tmp, store) = store();
        store.set(key, true).unwrap();
        let family = store.resolve_experiment_arms(|_| 0);
        assert_eq!(family.get(key), None, "{key} must not be recorded for a worker family");
        assert!(family.is_empty(), "{key}: {}", family.encode());
        assert_eq!(
            store.resolve_coordinator_experiment_arms().get(key),
            Some(ExperimentArm::Treatment),
            "{key} is a coordinator arm"
        );
    }
}

#[test]
fn is_token_experiment_flag_derives_from_registry_and_excludes_non_experiments() {
    for spec in EXPERIMENT_REGISTRY.iter() {
        assert!(is_token_experiment_flag(spec.key), "{}", spec.key);
        let split = ab_split_flag_name(spec.key);
        assert_eq!(is_token_experiment_flag(&split), spec.splits, "{split}");
    }
    for non_experiment in [
        "token_experiments",
        "coordinator_experiment_flags",
        "background_coordinator",
        "worker_rpc_tier",
        "not_a_real_flag",
    ] {
        assert!(!is_token_experiment_flag(non_experiment), "{non_experiment}");
    }
}
