use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use boss_engine_app::flags::{
    ENGINE_DECLARATIONS, ENGINE_EXPERIMENTS, ENGINE_FLAGS, ENGINE_RETIRED_EXPERIMENTS, ENGINE_ROUTE_TRIALS,
};
use boss_feature_flags::{
    ExperimentSpec, FeatureFlagSpec, FeatureFlagsStore, FlagDeclaration, FlagKind, REGISTRY, RetiredExperiment,
    RouteTrialFlag, RouteTrialSpec,
};

mod flag_wiring_scan;

fn source_key(path: &str) -> &str {
    path.rsplit_once("tools/boss/").map_or(path, |(_, suffix)| suffix)
}

fn unique_keys<'a>(keys: impl IntoIterator<Item = &'a str>, label: &str) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut errors = vec![];
    for key in keys {
        if !seen.insert(key) {
            errors.push(format!("duplicate {label} key: {key}"));
        }
    }
    errors
}

fn joined_registry_errors(
    experiments: &[ExperimentSpec],
    trials: &[RouteTrialSpec],
    retired: &[RetiredExperiment],
) -> Vec<String> {
    let mut errors = unique_keys(experiments.iter().map(|spec| spec.key), "experiment");
    errors.extend(unique_keys(trials.iter().map(|spec| spec.key), "route trial"));
    errors.extend(unique_keys(retired.iter().map(|entry| entry.key), "retired experiment"));
    for spec in experiments {
        if retired.iter().any(|entry| entry.key == spec.key) {
            errors.push(format!("experiment key reuses retired key: {}", spec.key));
        }
    }
    for spec in trials {
        if experiments.iter().any(|experiment| experiment.key == spec.key) {
            errors.push(format!("trial key collides with experiment: {}", spec.key));
        }
        if retired.iter().any(|entry| entry.key == spec.key) {
            errors.push(format!("trial key reuses retired key: {}", spec.key));
        }
    }
    errors
}

fn wiring_errors(
    scan: &flag_wiring_scan::Scan,
    declarations: &[FlagDeclaration],
    flags: &[FeatureFlagSpec],
) -> Vec<String> {
    let mut errors = vec![];
    let expected: BTreeMap<_, _> = scan
        .declarations
        .iter()
        .map(|(source, count)| (source_key(source), *count))
        .collect();
    let mut joined = BTreeMap::new();
    let mut modules = BTreeSet::new();
    for declaration in declarations {
        *joined.entry(source_key(declaration.source)).or_default() += 1;
        if !modules.insert(declaration.module) {
            errors.push(format!("declaration joined twice: {}", declaration.module));
        }
        for entry in declaration.entries {
            match entry.kind {
                FlagKind::ExperimentFlag(_) => errors.push(format!(
                    "typed ExperimentFlag {} is not assigned; experiment lookups still read EXPERIMENT_REGISTRY",
                    entry.spec.name
                )),
                FlagKind::RouteTrialFlag(_) => errors.push(format!(
                    "typed RouteTrialFlag {} is not assigned; routing still reads ROUTE_TRIAL_REGISTRY",
                    entry.spec.name
                )),
                _ => {}
            }
            for spec in std::iter::once(&entry.spec).chain(entry.companion.iter()) {
                if !flags.iter().any(|flag| flag == spec) {
                    errors.push(format!("missing joined flag: {}", spec.name));
                }
            }
        }
    }
    if expected != joined {
        errors.push(format!("unjoined declarations: source={expected:?}, joined={joined:?}"));
    }
    let mut names = BTreeSet::new();
    for flag in flags {
        if !names.insert(flag.name) {
            errors.push(format!("duplicate flag name: {}", flag.name));
        }
    }
    for (path, name) in &scan.lookups {
        if !REGISTRY.iter().any(|spec| spec.name == name) {
            errors.push(format!("{path}: non-legacy string lookup {name:?}; use a typed flag"));
        }
    }
    errors
}

#[test]
fn every_production_declaration_is_joined_and_new_lookups_are_typed() {
    let root = PathBuf::from(std::env::var("TEST_SRCDIR").unwrap())
        .join(std::env::var("TEST_WORKSPACE").unwrap_or_else(|_| "_main".into()))
        .join("tools/boss");
    let sources = flag_wiring_scan::sources(&root);
    let scan = flag_wiring_scan::scan_production(&sources);
    assert!(!scan.declarations.is_empty(), "no declarations scanned");
    assert!(!scan.lookups.is_empty(), "no legacy consumers scanned");
    let errors = wiring_errors(&scan, ENGINE_DECLARATIONS, &ENGINE_FLAGS);
    assert!(errors.is_empty(), "{}", errors.join("\n"));
    assert_eq!(
        ENGINE_RETIRED_EXPERIMENTS.len(),
        boss_feature_flags::RETIRED_EXPERIMENTS.len(),
        "typed retired experiments are not read yet; historical lookups still use RETIRED_EXPERIMENTS"
    );
    let registry_errors =
        joined_registry_errors(&ENGINE_EXPERIMENTS, &ENGINE_ROUTE_TRIALS, &ENGINE_RETIRED_EXPERIMENTS);
    assert!(registry_errors.is_empty(), "{}", registry_errors.join("\n"));
}

#[test]
fn wiring_check_rejects_an_unjoined_slice_duplicate_name_and_new_string_lookup() {
    let source = "engine/example/src/lib.rs";
    let scan = flag_wiring_scan::Scan {
        declarations: BTreeMap::from([(source.into(), 1)]),
        lookups: BTreeSet::from([(source.into(), "new_untyped_flag".into())]),
    };
    let flag = boss_feature_flags::test_support::flag("duplicate_fixture", true);
    let errors = wiring_errors(&scan, &[], &[flag.clone(), flag]);
    assert!(errors.iter().any(|error| error.contains("unjoined declarations")));
    assert!(errors.iter().any(|error| error.contains("duplicate flag name")));
    assert!(errors.iter().any(|error| error.contains("non-legacy string lookup")));
}

#[test]
fn wiring_check_rejects_typed_route_trials_until_readers_consume_joined_lists() {
    const ENTRY: boss_feature_flags::FlagEntry = RouteTrialFlag {
        spec: boss_feature_flags::test_support::trial("typed_trial_fixture"),
        description: "Typed trial used to assert the wiring check rejects inert kinds",
    }
    .entry("typed_trial_fixture_ab_split");
    const DECLARATION: FlagDeclaration = FlagDeclaration {
        source: "engine/example/src/flags.rs",
        module: "example",
        entries: &[ENTRY],
    };
    let scan = flag_wiring_scan::Scan {
        declarations: BTreeMap::from([("engine/example/src/flags.rs".into(), 1)]),
        lookups: BTreeSet::new(),
    };
    let errors = wiring_errors(&scan, &[DECLARATION], std::slice::from_ref(&ENTRY.spec));
    assert!(
        errors.iter().any(|error| error.contains("typed RouteTrialFlag")),
        "{errors:?}"
    );
}

#[test]
fn joined_registry_check_rejects_duplicate_and_retired_keys() {
    let experiment = boss_feature_flags::test_support::experiment("shared_key", None);
    let trial = boss_feature_flags::test_support::trial("shared_key");
    let retired = RetiredExperiment {
        reporting_focus: None,
        applicable_drivers: boss_feature_flags::ApplicableDrivers::All,
        key: "shared_key",
        on: "2026-01-01",
        outcome: boss_feature_flags::RetiredExperimentOutcome::Dropped,
        successor: None,
    };
    let errors = joined_registry_errors(&[experiment, experiment], &[trial], &[retired]);
    assert!(errors.iter().any(|error| error.contains("duplicate experiment key")));
    assert!(errors.iter().any(|error| error.contains("reuses retired key")));
    assert!(errors.iter().any(|error| error.contains("collides with experiment")));
}

#[test]
fn joined_store_preserves_saved_overrides_and_state_timestamps() {
    let tmp = tempfile::TempDir::new().unwrap();
    let path = tmp.path().join("feature-flags.toml");
    let states = tmp.path().join("feature-flags-state.toml");
    // Derive fixtures from the registry: cleanup can remove any production flag.
    let flag = ENGINE_FLAGS.first().expect("engine has flags");
    let enabled = !flag.default_enabled;
    std::fs::write(&path, format!("{} = {enabled}\n", flag.name)).unwrap();
    std::fs::write(
        &states,
        format!(
            "[flags.{}]\nenabled = {enabled}\nsince_epoch_secs = 1234\nexact = true\n",
            flag.name
        ),
    )
    .unwrap();
    let store = FeatureFlagsStore::with_registries(path.clone(), ENGINE_FLAGS.clone(), ENGINE_EXPERIMENTS.clone());
    store.load().unwrap();
    let snapshot = store
        .snapshot_all(None)
        .into_iter()
        .find(|snapshot| snapshot.name == flag.name)
        .unwrap();
    assert_eq!(snapshot.enabled, enabled);
    assert!(snapshot.overridden);
    assert_eq!(snapshot.state_since_epoch_s, Some(1234));
    assert!(snapshot.state_since_exact);
    store.set(flag.name, enabled).unwrap();
    let overrides: BTreeMap<String, bool> = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(overrides.get(flag.name), Some(&enabled));
    let reopened = store.with_path(path);
    reopened.load().unwrap();
    assert_eq!(reopened.get(flag.name), Some(enabled));
    assert_eq!(
        reopened
            .snapshot_all(None)
            .into_iter()
            .find(|snapshot| snapshot.name == flag.name)
            .unwrap()
            .state_since_epoch_s,
        Some(1234)
    );
}
