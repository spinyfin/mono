use super::*;
use crate::test_support::trial;
use tempfile::TempDir;

#[test]
fn snapshot_sorts_every_category_and_preserves_section_order() {
    let tmp = TempDir::new().unwrap();
    let store = FeatureFlagsStore::new(tmp.path().join("flags.toml"));
    let snapshots = store.snapshot_all(None);
    let mut categories = Vec::new();
    for spec in REGISTRY.iter() {
        if !categories.contains(&spec.category) {
            categories.push(spec.category);
        }
    }
    let mut expected = Vec::new();
    for category in categories {
        let mut names: Vec<_> = REGISTRY
            .iter()
            .filter(|spec| spec.category == category)
            .map(|spec| spec.name)
            .collect();
        names.sort_by_key(|name| name.to_lowercase());
        expected.extend(names);
    }
    assert_eq!(
        snapshots.iter().map(|flag| flag.name.as_str()).collect::<Vec<_>>(),
        expected
    );
    for (index, flag) in snapshots.iter().enumerate() {
        if let Some(base) = flag.name.strip_suffix("_ab_split") {
            assert!(index > 0);
            assert_eq!(snapshots[index - 1].name, base);
            assert_eq!(snapshots[index - 1].category, flag.category);
        }
    }
}

#[test]
fn newly_registered_flag_is_inserted_case_insensitively_in_its_section() {
    let tmp = TempDir::new().unwrap();
    let store = FeatureFlagsStore::new(tmp.path().join("flags.toml"));
    let spec = |name, category| FeatureFlagSpec {
        name,
        category,
        description: "Ordering fixture",
        default_enabled: false,
        capability_id: None,
    };
    // Deliberately interleave sections and register the split before its base.
    let mut registry = vec![
        spec("zulu", "second"),
        spec("beta_ab_split", "first"),
        spec("beta", "first"),
        spec("Alpha", "first"),
        spec("Zulu", "first"),
    ];
    let names = |specs: &[FeatureFlagSpec]| {
        store
            .snapshot_registry(specs, None)
            .into_iter()
            .map(|flag| flag.name)
            .collect::<Vec<_>>()
    };
    assert_eq!(names(&registry), ["zulu", "Alpha", "beta", "beta_ab_split", "Zulu"]);
    registry.push(spec("Charlie", "first"));
    assert_eq!(
        names(&registry),
        ["zulu", "Alpha", "beta", "beta_ab_split", "Charlie", "Zulu"]
    );
}

#[test]
fn trial_priority_decides_routing_lane_precedence() {
    let entries = [
        (15, trial("between")),
        (1, trial("ahead")),
        (1000, trial("behind")),
        (10, trial("first")),
        (20, trial("second")),
    ];
    let keys: Vec<&str> = rank_trials(&entries).iter().map(|spec| spec.key).collect();
    assert_eq!(keys, ["ahead", "first", "between", "second", "behind"]);
}

#[test]
fn trial_priority_ties_break_by_key() {
    let generated = [(7, trial("zeta")), (7, trial("alpha"))];
    let keys: Vec<&str> = rank_trials(&generated).iter().map(|spec| spec.key).collect();
    assert_eq!(keys, ["alpha", "zeta"]);
}
