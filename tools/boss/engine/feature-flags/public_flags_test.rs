use boss_feature_flags::{
    ExperimentFlag, FeatureFlagsStore, FlagDate, FlagKind, KillSwitch, LastingOption, RouteTrialFlag, declare_flags,
    test_support,
};

declare_flags! {
    pub const OPTION: LastingOption = LastingOption {
        name: "local_option", category: "test", description: "Optional fixture functionality",
        default_enabled: false, capability_id: None,
        keep_reason: "Operators need to pause this optional subsystem indefinitely.",
    };
    pub const SWITCH: KillSwitch = KillSwitch {
        name: "local_switch", category: "test", description: "New fixture behaviour",
        default_enabled: true, capability_id: None, added_on: FlagDate::new(2026, 12, 31),
    };
    pub const EXPERIMENT: ExperimentFlag = ExperimentFlag {
        spec: test_support::experiment("local_experiment", None),
        description: "Fixture experiment", split_description: Some("Split fixture families"),
    };
    pub const TRIAL: RouteTrialFlag = RouteTrialFlag {
        spec: test_support::trial("local_trial"), description: "Fixture routing trial",
    };
}

fn store(path: std::path::PathBuf) -> FeatureFlagsStore {
    let flags = FLAGS
        .iter()
        .flat_map(|entry| std::iter::once(entry.spec.clone()).chain(entry.companion.clone()))
        .collect();
    let experiments = FLAGS
        .iter()
        .filter_map(|entry| {
            if let FlagKind::ExperimentFlag(spec) = entry.kind {
                Some(spec)
            } else {
                None
            }
        })
        .collect();
    FeatureFlagsStore::with_registries(path, flags, experiments)
}

#[test]
fn downstream_typed_flags_preserve_defaults_and_live_overrides() {
    let tmp = tempfile::TempDir::new().unwrap();
    let store = store(tmp.path().join("feature-flags.toml"));
    store.load().unwrap();
    assert!(!store.is_enabled(&OPTION));
    assert!(store.is_enabled(&SWITCH));
    assert!(!store.is_enabled(&EXPERIMENT));
    assert!(!store.is_enabled(&TRIAL));
    assert!(store.get("local_experiment_ab_split").unwrap());
    store.set(SWITCH.name, false).unwrap();
    assert!(!store.is_enabled(&SWITCH));
    assert!(!store.is_enabled(SWITCH.name));
    assert!(!store.is_enabled(&SWITCH.name.to_owned()));
    store.unset(SWITCH.name).unwrap();
    assert!(store.is_enabled(&SWITCH));
}

#[test]
fn typed_registry_reads_and_round_trips_legacy_settings_and_state_schema() {
    let tmp = tempfile::TempDir::new().unwrap();
    let path = tmp.path().join("feature-flags.toml");
    std::fs::write(&path, "local_option = true\nlocal_switch = false\n").unwrap();
    let state_path = tmp.path().join("feature-flags-state.toml");
    std::fs::write(&state_path, "[flags.local_option]\nenabled = true\nsince_epoch_secs = 1234\nexact = true\n[flags.local_switch]\nenabled = false\nsince_epoch_secs = 2345\nexact = false\n").unwrap();
    let store = store(path.clone());
    store.load().unwrap();
    assert!(store.is_enabled(&OPTION));
    assert!(!store.is_enabled(&SWITCH));
    let snapshot = store.snapshot_all(None);
    let option = snapshot.iter().find(|flag| flag.name == OPTION.name).unwrap();
    assert_eq!(option.state_since_epoch_s, Some(1234));
    assert!(option.state_since_exact);
    let switch = snapshot.iter().find(|flag| flag.name == SWITCH.name).unwrap();
    assert_eq!(switch.state_since_epoch_s, Some(2345));
    assert!(!switch.state_since_exact);
    store.set(OPTION.name, true).unwrap();
    let overrides: std::collections::BTreeMap<String, bool> =
        toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(overrides.get(OPTION.name), Some(&true));
    let state: toml::Value = toml::from_str(&std::fs::read_to_string(state_path).unwrap()).unwrap();
    assert_eq!(state["flags"][OPTION.name]["since_epoch_secs"].as_integer(), Some(1234));
    let reopened = store.with_path(path);
    reopened.load().unwrap();
    assert!(reopened.is_enabled(&OPTION));
    assert!(!reopened.is_enabled(&SWITCH));
}
