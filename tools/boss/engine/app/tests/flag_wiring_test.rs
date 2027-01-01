use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use boss_engine_app::flags::{ENGINE_DECLARATIONS, ENGINE_EXPERIMENTS, ENGINE_FLAGS, ENGINE_ROUTE_TRIALS};
use boss_feature_flags::{FeatureFlagSpec, FeatureFlagsStore, FlagDeclaration, REGISTRY};

mod flag_wiring_scan;

fn source_key(path: &str) -> &str {
    path.rsplit_once("tools/boss/").map_or(path, |(_, suffix)| suffix)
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
    let scan = flag_wiring_scan::scan(&sources);
    assert!(!scan.declarations.is_empty(), "no declarations scanned");
    assert!(!scan.lookups.is_empty(), "no legacy consumers scanned");
    let errors = wiring_errors(&scan, ENGINE_DECLARATIONS, &ENGINE_FLAGS);
    assert!(errors.is_empty(), "{}", errors.join("\n"));
    for declaration in ENGINE_DECLARATIONS {
        for entry in declaration.entries {
            match entry.kind {
                boss_feature_flags::FlagKind::ExperimentFlag(spec) => assert!(ENGINE_EXPERIMENTS.contains(&spec)),
                boss_feature_flags::FlagKind::RouteTrialFlag(spec) => assert!(ENGINE_ROUTE_TRIALS.contains(&spec)),
                _ => {}
            }
        }
    }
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
