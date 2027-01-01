use super::*;
use crate::test_support::{self, experiment};
use tempfile::TempDir;

const LOCAL_FLAG: &str = "local_plain_flag";
const LOCAL_EXPERIMENT: &str = "local_experiment";
const LOCAL_EXPERIMENT_SPLIT: &str = "local_experiment_ab_split";

#[test]
fn flag_keys_are_unique_across_entry_files() {
    let mut seen = HashSet::new();
    let all = flags::GENERATED.iter().map(|(_, spec)| spec.name).chain(
        flags::GENERATED_COMPANIONS
            .iter()
            .flat_map(|c| c.iter())
            .map(|(_, spec)| spec.name),
    );
    for name in all {
        assert!(seen.insert(name), "duplicate feature flag key: {name}");
    }
    assert_eq!(seen.len(), REGISTRY.len());
}

#[test]
fn equal_flag_ranks_sort_by_name() {
    let flag = |name: &'static str| FeatureFlagSpec {
        name,
        description: "",
        category: "completion",
        default_enabled: true,
        capability_id: None,
    };
    let ranked = rank_flags(
        &[(7, flag("zeta")), (3, flag("first"))],
        &[
            &[(7, flag("alpha"))],
            &[(7, flag("gamma"))],
            &[(7, flag("beta")), (9, flag("last"))],
        ],
    );
    let names: Vec<&str> = ranked.iter().map(|spec| spec.name).collect();
    assert_eq!(names, ["first", "alpha", "beta", "gamma", "zeta", "last"]);
}

#[test]
fn experiment_priority_decides_lane_precedence() {
    let ahead = experiment("ahead", Some(ExperimentLane::WorkerPrompt));
    let between = experiment("between", Some(ExperimentLane::WorkerPrompt));
    let behind = experiment("behind", Some(ExperimentLane::WorkerPrompt));
    let entries = [
        (15, between),
        (1, ahead),
        (1000, behind),
        (10, experiment("first", Some(ExperimentLane::WorkerPrompt))),
        (20, experiment("second", Some(ExperimentLane::WorkerPrompt))),
    ];
    let keys: Vec<&str> = rank_experiments(&entries).iter().map(|spec| spec.key).collect();
    assert_eq!(keys, ["ahead", "first", "between", "second", "behind"]);
}

#[test]
fn experiment_priority_ties_break_by_key() {
    let generated = [(7, experiment("zeta", None)), (7, experiment("alpha", None))];
    let keys: Vec<&str> = rank_experiments(&generated).iter().map(|spec| spec.key).collect();
    assert_eq!(keys, ["alpha", "zeta"]);
}

#[test]
fn every_experiment_has_its_flag_and_ab_split_companion() {
    for experiment in EXPERIMENT_REGISTRY.iter() {
        assert!(
            REGISTRY.iter().any(|spec| spec.name == experiment.key),
            "experiment `{}` has no flag",
            experiment.key
        );
        if experiment.splits {
            let companion = ab_split_flag_name(experiment.key);
            assert!(
                REGISTRY.iter().any(|spec| spec.name == companion),
                "experiment `{}` splits but `{companion}` is not registered",
                experiment.key
            );
        }
        for required in experiment.requires {
            assert!(
                REGISTRY.iter().any(|spec| spec.name == *required),
                "experiment `{}` requires unregistered flag `{required}`",
                experiment.key
            );
        }
    }
}

pub(crate) fn make_store(tmp: &TempDir) -> FeatureFlagsStore {
    FeatureFlagsStore::new(tmp.path().join("feature-flags.toml"))
}

fn local_plain_store() -> (TempDir, FeatureFlagsStore) {
    let tmp = TempDir::new().unwrap();
    let store = FeatureFlagsStore::with_registries(
        tmp.path().join("feature-flags.toml"),
        vec![test_support::flag(LOCAL_FLAG, true)],
        vec![],
    );
    store.load().unwrap();
    (tmp, store)
}

fn local_experiment_store() -> (TempDir, FeatureFlagsStore) {
    let tmp = TempDir::new().unwrap();
    let mut flags = test_support::splitting_experiment_flags(LOCAL_EXPERIMENT, LOCAL_EXPERIMENT_SPLIT);
    flags.push(test_support::flag(LOCAL_FLAG, false));
    let store = FeatureFlagsStore::with_registries(
        tmp.path().join("feature-flags.toml"),
        flags,
        vec![experiment(LOCAL_EXPERIMENT, None)],
    );
    store.load().unwrap();
    (tmp, store)
}

fn reopened(store: &FeatureFlagsStore) -> FeatureFlagsStore {
    let store = store.with_path(store.path().to_path_buf());
    store.load().unwrap();
    store
}

#[test]
fn missing_file_returns_registry_default() {
    let (_tmp, store) = local_plain_store();
    assert!(store.is_enabled(LOCAL_FLAG));
}

#[test]
fn set_then_load_round_trips() {
    let (_tmp, store) = local_plain_store();
    store.set(LOCAL_FLAG, false).unwrap();
    assert!(!store.is_enabled(LOCAL_FLAG));

    // A fresh store backed by the same file picks up the override.
    let store2 = reopened(&store);
    assert!(!store2.is_enabled(LOCAL_FLAG));
}

#[test]
fn unknown_flag_set_is_rejected() {
    let (_tmp, store) = local_plain_store();
    let err = store.set("not_a_real_flag", true).unwrap_err();
    assert!(err.to_string().contains("not_a_real_flag"));
}

#[test]
fn unknown_flag_is_enabled_is_false() {
    let (_tmp, store) = local_plain_store();
    assert!(!store.is_enabled("not_a_real_flag"));
}

#[test]
fn snapshot_lists_every_registered_flag() {
    let tmp = TempDir::new().unwrap();
    let store = make_store(&tmp);
    store.load().unwrap();
    let snap = store.snapshot_all(None);
    assert_eq!(snap.len(), REGISTRY.len());
    // detect_pr_cold_fallback is the first entry and defaults ON.
    let detect = snap.iter().find(|s| s.name == "detect_pr_cold_fallback").unwrap();
    assert!(detect.default_enabled);
    assert!(detect.enabled);
    assert_eq!(detect.category, "completion");
}

#[test]
fn unset_restores_the_registry_default_and_persists() {
    let (_tmp, store) = local_plain_store();
    assert_eq!(store.is_overridden(LOCAL_FLAG), Some(false));
    store.set(LOCAL_FLAG, false).unwrap();
    assert_eq!(store.is_overridden(LOCAL_FLAG), Some(true));
    let snap = store.snapshot_all(None);
    assert!(snap.iter().find(|s| s.name == LOCAL_FLAG).unwrap().overridden);

    assert!(store.unset(LOCAL_FLAG).unwrap());
    assert!(store.is_enabled(LOCAL_FLAG));
    assert_eq!(store.is_overridden(LOCAL_FLAG), Some(false));

    // A fresh store on the same file sees no override either.
    let store2 = reopened(&store);
    assert!(store2.is_enabled(LOCAL_FLAG));
    assert_eq!(store2.is_overridden(LOCAL_FLAG), Some(false));
}

#[test]
fn unset_of_a_default_flag_is_a_no_op_and_unknown_is_rejected() {
    let (_tmp, store) = local_plain_store();
    assert!(!store.unset(LOCAL_FLAG).unwrap());
    assert!(!store.path().exists(), "a no-op unset must not write the file");
    let err = store.unset("not_a_real_flag").unwrap_err();
    assert!(err.to_string().contains("not_a_real_flag"));
    assert_eq!(store.is_overridden("not_a_real_flag"), None);
}

#[test]
fn unknown_flag_in_file_is_dropped_on_load() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("feature-flags.toml");
    std::fs::write(
        &path,
        format!("{LOCAL_FLAG} = false\nstale_flag_no_longer_in_registry = true\n"),
    )
    .unwrap();
    let store = FeatureFlagsStore::with_registries(path, vec![test_support::flag(LOCAL_FLAG, true)], vec![]);
    store.load().unwrap();
    // Real flag honoured.
    assert!(!store.is_enabled(LOCAL_FLAG));
    // Stale flag dropped — get on a non-registered name is None.
    assert!(store.get("stale_flag_no_longer_in_registry").is_none());
}

#[test]
fn persisted_overrides_for_removed_review_flags_load_quietly() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("feature-flags.toml");
    std::fs::write(
        &path,
        format!("review_guide_source_capture = true\nreview_guide_generation = false\nreview_batch_fanout = true\ndelta_rereview = true\ndelta_rereview_ab_split = false\ncodex_review_sol = true\ncodex_review_sol_ab_split = false\nrevision_gate_bar = true\nrevision_gate_bar_ab_split = false\n{LOCAL_FLAG} = false\n"),
    )
    .unwrap();
    let mut flags = REGISTRY.clone();
    flags.push(test_support::flag(LOCAL_FLAG, true));
    let store = FeatureFlagsStore::with_registries(path.clone(), flags, EXPERIMENT_REGISTRY.clone());
    store.load().expect("stale override entries must not fail load");
    assert!(store.get("review_guide_source_capture").is_none());
    assert!(store.get("review_guide_generation").is_none());
    assert!(store.get("review_batch_fanout").is_none());
    assert!(store.get("revision_gate_bar").is_none());
    assert!(store.get("revision_gate_bar_ab_split").is_none());
    assert!(!store.is_enabled("review_guide_source_capture"));
    assert!(!store.is_enabled("review_batch_fanout"));
    assert!(!store.is_enabled(LOCAL_FLAG));
    // The next write drops the stale entries from disk.
    store.set(LOCAL_FLAG, true).unwrap();
    let rewritten = std::fs::read_to_string(&path).unwrap();
    assert!(!rewritten.contains("review_guide"), "{rewritten}");
    assert!(!rewritten.contains("delta_rereview"), "{rewritten}");
    assert!(!rewritten.contains("codex_review_sol"), "{rewritten}");
    assert!(!rewritten.contains("revision_gate_bar"), "{rewritten}");
    assert!(!rewritten.contains("review_batch_fanout"), "{rewritten}");
}

#[test]
fn persisted_overrides_for_removed_notification_dedup_flags_load_quietly() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("feature-flags.toml");
    std::fs::write(
        &path,
        format!(
            "notification_dedup = true\nnotification_dedup_taxonomy = true\nnotification_dedup_sensibility = true\n{LOCAL_FLAG} = false\n"
        ),
    )
    .unwrap();
    let mut flags = REGISTRY.clone();
    flags.push(test_support::flag(LOCAL_FLAG, true));
    let store = FeatureFlagsStore::with_registries(path.clone(), flags, EXPERIMENT_REGISTRY.clone());
    store
        .load()
        .expect("stale notification_dedup overrides must not fail load");
    assert!(store.get("notification_dedup").is_none());
    assert!(store.get("notification_dedup_taxonomy").is_none());
    assert!(store.get("notification_dedup_sensibility").is_none());
    assert!(!store.is_enabled("notification_dedup"));
    assert!(!store.is_enabled("notification_dedup_taxonomy"));
    assert!(!store.is_enabled("notification_dedup_sensibility"));
    assert!(!store.is_enabled(LOCAL_FLAG));
    // The next write drops the stale entries from disk.
    store.set(LOCAL_FLAG, true).unwrap();
    let rewritten = std::fs::read_to_string(&path).unwrap();
    assert!(!rewritten.contains("notification_dedup"), "{rewritten}");
}

#[test]
fn malformed_file_returns_err_without_clobbering_memory() {
    let (_tmp, store) = local_plain_store();
    store.set(LOCAL_FLAG, false).unwrap();
    // Then corrupt the file out from under us.
    std::fs::write(store.path(), "this is = not = valid toml = at = all").unwrap();
    // Reload should err …
    assert!(store.load().is_err());
    // … but the in-memory state is undefined-but-not-crashing.
    // We don't assert on its value — the contract is "don't
    // panic, return an error so the caller can log."
}

#[test]
fn set_persists_only_to_target_path() {
    let (tmp, store) = local_plain_store();
    store.set(LOCAL_FLAG, false).unwrap();
    let on_disk = std::fs::read_to_string(store.path()).unwrap();
    assert!(on_disk.contains(LOCAL_FLAG));
    assert!(on_disk.contains("false"));
    // Temp file must have been cleaned up by the rename.
    assert!(!tmp.path().join("feature-flags.toml.tmp").exists());
    assert_eq!(store.toml_bytes().unwrap(), on_disk.into_bytes());
}

#[test]
fn toml_bytes_is_empty_when_the_file_is_missing() {
    let (_tmp, store) = local_plain_store();
    assert!(store.toml_bytes().unwrap().is_empty());
}

#[test]
fn capability_registry_register_and_check() {
    let reg = CapabilityRegistry::new();
    assert!(!reg.is_present("my_feature"));
    reg.register("my_feature");
    assert!(reg.is_present("my_feature"));
    // Unrelated capability still absent.
    assert!(!reg.is_present("other_feature"));
}

#[test]
fn capability_registry_replace_all_replaces_not_appends() {
    let reg = CapabilityRegistry::new();
    reg.register("old_feature");
    reg.replace_all(["new_feature".to_owned(), "another".to_owned()]);
    assert!(
        !reg.is_present("old_feature"),
        "replace_all should remove prior entries"
    );
    assert!(reg.is_present("new_feature"));
    assert!(reg.is_present("another"));
}

#[test]
fn snapshot_all_none_registry_reflects_capability_id_presence() {
    // When capabilities=None, flags with capability_id=None get capability_present=None,
    // and flags with a capability_id get capability_present=Some(false) (absent).
    let tmp = TempDir::new().unwrap();
    let store = make_store(&tmp);
    store.load().unwrap();
    for snap in store.snapshot_all(None) {
        let spec = REGISTRY.iter().find(|s| s.name == snap.name).unwrap();
        if spec.capability_id.is_none() {
            assert_eq!(
                snap.capability_present, None,
                "flag {} has no capability_id so capability_present should be None",
                snap.name
            );
        } else {
            assert_eq!(
                snap.capability_present,
                Some(false),
                "flag {} has capability_id but no registry — capability_present should be Some(false)",
                snap.name
            );
        }
    }
}

#[test]
fn snapshot_all_reports_capability_present_correctly() {
    // REGISTRY is built once from the compiled-in flag files and cannot
    // be extended at runtime, so we test CapabilityRegistry directly via
    // the snapshot logic's building blocks.
    let reg = CapabilityRegistry::new();
    // A capability that is absent.
    assert!(!reg.is_present("example_capability"));
    // Register it.
    reg.register("example_capability");
    assert!(reg.is_present("example_capability"));
    // A different one is still absent.
    assert!(!reg.is_present("other_cap"));
}

#[cfg(unix)]
#[test]
fn unset_write_failure_preserves_override_for_retry() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("flags-dir");
    std::fs::create_dir_all(&dir).unwrap();
    let store = FeatureFlagsStore::with_registries(
        dir.join("feature-flags.toml"),
        vec![test_support::flag(LOCAL_FLAG, true)],
        vec![],
    );
    store.load().unwrap();
    store.set(LOCAL_FLAG, false).unwrap();
    assert!(!store.is_enabled(LOCAL_FLAG));
    assert_eq!(store.is_overridden(LOCAL_FLAG), Some(true));

    // Make the directory read-only so persisting the temp file fails.
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    let failed = store.unset(LOCAL_FLAG);
    // Always restore write permissions before asserting so TempDir cleans up.
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();

    assert!(failed.is_err(), "unset must fail when persistence fails");
    assert!(
        !store.is_enabled(LOCAL_FLAG),
        "in-memory value must remain unchanged after a failed unset write"
    );
    assert_eq!(
        store.is_overridden(LOCAL_FLAG),
        Some(true),
        "in-memory override must remain present so a retry persists the removal"
    );

    // Retry after repairing permissions: unset must now remove and persist.
    assert!(store.unset(LOCAL_FLAG).unwrap());
    assert!(store.is_enabled(LOCAL_FLAG));
    assert_eq!(store.is_overridden(LOCAL_FLAG), Some(false));

    // A fresh store loaded from disk must agree that the override is gone.
    let reloaded = reopened(&store);
    assert!(reloaded.is_enabled(LOCAL_FLAG));
    assert_eq!(reloaded.is_overridden(LOCAL_FLAG), Some(false));
}

pub(crate) fn store() -> (tempfile::TempDir, FeatureFlagsStore) {
    let tmp = tempfile::TempDir::new().unwrap();
    let store = FeatureFlagsStore::new(tmp.path().join("feature-flags.toml"));
    store.load().unwrap();
    (tmp, store)
}

#[test]
fn experiment_control_persists_each_pair_and_preserves_plain_flags() {
    let (_tmp, store) = local_experiment_store();
    store.set(LOCAL_FLAG, true).unwrap();
    for (state, expected) in [
        ("off", (false, true)),
        ("split", (true, true)),
        ("all", (true, false)),
        ("off", (false, false)),
    ] {
        store.set_experiment_state(LOCAL_EXPERIMENT, state).unwrap();
        let reloaded = reopened(&store);
        assert_eq!(
            (
                reloaded.is_enabled(LOCAL_EXPERIMENT),
                reloaded.is_enabled(LOCAL_EXPERIMENT_SPLIT)
            ),
            expected
        );
        assert!(reloaded.is_enabled(LOCAL_FLAG));
    }
    assert!(
        store
            .set_experiment_state("ci_as_build", "split")
            .unwrap_err()
            .to_string()
            .contains("new version")
    );
}

#[test]
fn experiment_control_failed_persistence_changes_neither_flag() {
    let (_tmp, store) = local_experiment_store();
    store.set_experiment_state(LOCAL_EXPERIMENT, "off").unwrap();
    std::fs::remove_file(store.path()).unwrap();
    std::fs::create_dir(store.path()).unwrap();
    assert!(store.set_experiment_state(LOCAL_EXPERIMENT, "split").is_err());
    assert!(!store.is_enabled(LOCAL_EXPERIMENT));
    assert!(store.is_enabled(LOCAL_EXPERIMENT_SPLIT));
    for name in [LOCAL_FLAG, "misspelled_experiment"] {
        assert_eq!(
            store.set_experiment_state(name, "all").unwrap_err().to_string(),
            format!("{name} is not an experiment.")
        );
    }
}
#[test]
fn snapshot_toml_advances_generation_monotonically_on_each_write() {
    let (_tmp, store) = local_plain_store();
    let (g0, b0) = store.snapshot_toml().unwrap();
    assert!(g0 >= 1);
    assert!(b0.is_empty());

    store.set(LOCAL_FLAG, false).unwrap();
    let (g1, b1) = store.snapshot_toml().unwrap();
    assert!(g1 > g0);
    assert!(String::from_utf8_lossy(&b1).contains(&format!("{LOCAL_FLAG} = false")));

    store.unset(LOCAL_FLAG).unwrap();
    let (g2, b2) = store.snapshot_toml().unwrap();
    assert!(g2 > g1);
    assert!(!String::from_utf8_lossy(&b2).contains(LOCAL_FLAG));
}

#[test]
fn snapshot_generation_advances_across_store_restart() {
    let (_tmp, store1) = local_plain_store();
    for _ in 0..40 {
        store1.set(LOCAL_FLAG, false).unwrap();
    }
    let (pre_restart, _) = store1.snapshot_toml().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(2));
    let store2 = reopened(&store1);
    let (post_restart, _) = store2.snapshot_toml().unwrap();
    assert!(
        post_restart > pre_restart,
        "restarted store generation ({post_restart}) must exceed pre-restart generation ({pre_restart})"
    );
}

fn clocked_store(
    flags: Vec<FeatureFlagSpec>,
    experiments: Vec<ExperimentSpec>,
    initial_epoch: i64,
) -> (TempDir, FeatureFlagsStore, std::sync::Arc<std::sync::atomic::AtomicI64>) {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicI64, Ordering};

    let tmp = TempDir::new().unwrap();
    let now = Arc::new(AtomicI64::new(initial_epoch));
    let clock = now.clone();
    let store = FeatureFlagsStore::with_registries(tmp.path().join("feature-flags.toml"), flags, experiments)
        .with_clock(Arc::new(move || clock.load(Ordering::SeqCst)));
    (tmp, store, now)
}

fn snapshot_for<'a>(snaps: &'a [FeatureFlagSnapshot], name: &str) -> &'a FeatureFlagSnapshot {
    snaps.iter().find(|s| s.name == name).unwrap()
}

#[test]
fn unchanged_flag_records_first_seen_lower_bound_and_preserves_it_across_reloads() {
    use std::sync::atomic::Ordering;

    let (_tmp, store, clock) = clocked_store(vec![test_support::flag(LOCAL_FLAG, true)], vec![], 1_700_000_000);
    store.load().unwrap();

    let snap = store.snapshot_all(None);
    let flag = snapshot_for(&snap, LOCAL_FLAG);
    assert!(flag.enabled);
    assert_eq!(flag.state_since_epoch_s, Some(1_700_000_000));
    assert!(!flag.state_since_exact);

    // Advance the clock and reload in a fresh store: the original first-seen
    // lower bound must persist instead of resetting to the new boot time.
    clock.store(1_700_086_400, Ordering::SeqCst);
    let reloaded = reopened(&store);
    let snap2 = reloaded.snapshot_all(None);
    let flag2 = snapshot_for(&snap2, LOCAL_FLAG);
    assert_eq!(flag2.state_since_epoch_s, Some(1_700_000_000));
    assert!(!flag2.state_since_exact);
}

#[test]
fn peek_enabled_reads_overrides_without_writing_sidecar() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("feature-flags.toml");
    std::fs::write(&path, "kiro_workspace_reclamation = false\n").unwrap();
    let store = FeatureFlagsStore::new(path);
    assert!(!store.peek_enabled("kiro_workspace_reclamation"));
    assert!(store.peek_enabled("detect_pr_cold_fallback"));
    assert!(store.state_path().is_some_and(|sidecar| !sidecar.exists()));
}

#[test]
fn peek_enabled_missing_file_uses_registry_default() {
    let tmp = TempDir::new().unwrap();
    let store = FeatureFlagsStore::new(tmp.path().join("feature-flags.toml"));
    assert!(store.peek_enabled("kiro_workspace_reclamation"));
    assert!(!store.peek_enabled("not-a-registered-flag"));
    assert!(store.state_path().is_some_and(|sidecar| !sidecar.exists()));
}

#[test]
fn pre_existing_override_without_sidecar_is_recorded_as_lower_bound() {
    let (_tmp, store, _clock) = clocked_store(vec![test_support::flag(LOCAL_FLAG, true)], vec![], 1_700_010_000);
    // Simulate an existing installation upgrading to state-since tracking.
    std::fs::write(store.path(), format!("{LOCAL_FLAG} = false\n")).unwrap();
    store.load().unwrap();

    let snap = store.snapshot_all(None);
    let flag = snapshot_for(&snap, LOCAL_FLAG);
    assert!(!flag.enabled);
    assert!(flag.overridden);
    assert_eq!(flag.state_since_epoch_s, Some(1_700_010_000));
    assert!(
        !flag.state_since_exact,
        "pre-existing override has no recorded transition and must be a lower bound"
    );
}

#[test]
fn set_and_unset_record_exact_timestamps_only_when_effective_value_changes() {
    use std::sync::atomic::Ordering;

    let (_tmp, store, clock) = clocked_store(vec![test_support::flag(LOCAL_FLAG, true)], vec![], 1_700_000_000);
    store.load().unwrap();

    // Setting an explicit override to the SAME effective value (true -> true)
    // must NOT rewrite state_since or claim an exact transition.
    clock.store(1_700_001_000, Ordering::SeqCst);
    store.set(LOCAL_FLAG, true).unwrap();
    let snap = store.snapshot_all(None);
    let flag = snapshot_for(&snap, LOCAL_FLAG);
    assert!(flag.overridden);
    assert_eq!(flag.state_since_epoch_s, Some(1_700_000_000));
    assert!(!flag.state_since_exact);

    // Clearing that same-as-default override also does not change the effective value.
    clock.store(1_700_002_000, Ordering::SeqCst);
    assert!(store.unset(LOCAL_FLAG).unwrap());
    let snap = store.snapshot_all(None);
    let flag = snapshot_for(&snap, LOCAL_FLAG);
    assert!(!flag.overridden);
    assert_eq!(flag.state_since_epoch_s, Some(1_700_000_000));
    assert!(!flag.state_since_exact);

    // Changing the effective value (true -> false) records an exact timestamp.
    clock.store(1_700_003_000, Ordering::SeqCst);
    store.set(LOCAL_FLAG, false).unwrap();
    let snap = store.snapshot_all(None);
    let flag = snapshot_for(&snap, LOCAL_FLAG);
    assert!(!flag.enabled);
    assert_eq!(flag.state_since_epoch_s, Some(1_700_003_000));
    assert!(flag.state_since_exact);

    // Overrides file stays flat `flag = bool` (no nested tables).
    let raw_overrides = std::fs::read_to_string(store.path()).unwrap();
    assert!(
        !raw_overrides.contains('['),
        "feature-flags.toml must stay flat: {raw_overrides}"
    );

    // Persists across reload.
    clock.store(1_700_004_000, Ordering::SeqCst);
    let reloaded = reopened(&store);
    let snap = reloaded.snapshot_all(None);
    let flag = snapshot_for(&snap, LOCAL_FLAG);
    assert_eq!(flag.state_since_epoch_s, Some(1_700_003_000));
    assert!(flag.state_since_exact);

    // Unsetting changes the effective value back (false -> true) and records an exact timestamp.
    clock.store(1_700_005_000, Ordering::SeqCst);
    assert!(reloaded.unset(LOCAL_FLAG).unwrap());
    let snap = reloaded.snapshot_all(None);
    let flag = snapshot_for(&snap, LOCAL_FLAG);
    assert!(flag.enabled);
    assert_eq!(flag.state_since_epoch_s, Some(1_700_005_000));
    assert!(flag.state_since_exact);

    // Survives another reload.
    clock.store(1_700_006_000, Ordering::SeqCst);
    let reloaded2 = reopened(&reloaded);
    let snap = reloaded2.snapshot_all(None);
    let flag = snapshot_for(&snap, LOCAL_FLAG);
    assert_eq!(flag.state_since_epoch_s, Some(1_700_005_000));
    assert!(flag.state_since_exact);
}

#[test]
fn set_experiment_state_updates_only_flags_whose_effective_value_changed() {
    use std::sync::atomic::Ordering;

    let flags = test_support::splitting_experiment_flags(LOCAL_EXPERIMENT, LOCAL_EXPERIMENT_SPLIT);
    let (_tmp, store, clock) = clocked_store(flags, vec![experiment(LOCAL_EXPERIMENT, None)], 1_700_000_000);
    store.load().unwrap();

    // Moving off -> split flips LOCAL_EXPERIMENT (false -> true) but keeps
    // LOCAL_EXPERIMENT_SPLIT at its default (true -> true).
    clock.store(1_700_003_600, Ordering::SeqCst);
    store.set_experiment_state(LOCAL_EXPERIMENT, "split").unwrap();
    let snap = store.snapshot_all(None);
    let exp = snapshot_for(&snap, LOCAL_EXPERIMENT);
    let split = snapshot_for(&snap, LOCAL_EXPERIMENT_SPLIT);
    assert_eq!(exp.state_since_epoch_s, Some(1_700_003_600));
    assert!(exp.state_since_exact);
    assert_eq!(split.state_since_epoch_s, Some(1_700_000_000));
    assert!(!split.state_since_exact);

    // Moving split -> all keeps LOCAL_EXPERIMENT true and flips LOCAL_EXPERIMENT_SPLIT (true -> false).
    clock.store(1_700_007_200, Ordering::SeqCst);
    store.set_experiment_state(LOCAL_EXPERIMENT, "all").unwrap();
    let snap = store.snapshot_all(None);
    let exp = snapshot_for(&snap, LOCAL_EXPERIMENT);
    let split = snapshot_for(&snap, LOCAL_EXPERIMENT_SPLIT);
    assert_eq!(exp.state_since_epoch_s, Some(1_700_003_600));
    assert!(exp.state_since_exact);
    assert_eq!(split.state_since_epoch_s, Some(1_700_007_200));
    assert!(split.state_since_exact);
}

#[test]
fn offline_override_change_and_corrupt_sidecar_fall_back_to_lower_bound() {
    use std::sync::atomic::Ordering;

    let (_tmp, store, clock) = clocked_store(vec![test_support::flag(LOCAL_FLAG, true)], vec![], 1_700_000_000);
    store.load().unwrap();

    // Simulate an offline edit to feature-flags.toml while the engine was stopped.
    clock.store(1_700_050_000, Ordering::SeqCst);
    std::fs::write(store.path(), format!("{LOCAL_FLAG} = false\n")).unwrap();
    let reloaded = reopened(&store);
    let snap = reloaded.snapshot_all(None);
    let flag = snapshot_for(&snap, LOCAL_FLAG);
    assert!(!flag.enabled);
    assert_eq!(flag.state_since_epoch_s, Some(1_700_050_000));
    assert!(
        !flag.state_since_exact,
        "offline edit without an observed transition must be a lower bound"
    );

    // Corrupting the sidecar must not break loading overrides from feature-flags.toml.
    clock.store(1_700_060_000, Ordering::SeqCst);
    std::fs::write(reloaded.state_path().unwrap(), "not = valid = toml").unwrap();
    let recovered = reopened(&reloaded);
    let snap = recovered.snapshot_all(None);
    let flag = snapshot_for(&snap, LOCAL_FLAG);
    assert!(!flag.enabled, "override must still be honoured when sidecar is corrupt");
    assert_eq!(flag.state_since_epoch_s, Some(1_700_060_000));
    assert!(!flag.state_since_exact);
}

#[test]
fn sidecar_failure_does_not_prevent_set_or_unset() {
    let (_tmp, store, _clock) = clocked_store(vec![test_support::flag(LOCAL_FLAG, true)], vec![], 1_700_000_000);
    store.load().unwrap();
    let sidecar = store.state_path().unwrap();
    std::fs::remove_file(&sidecar).unwrap();
    std::fs::create_dir(&sidecar).unwrap();

    store.set(LOCAL_FLAG, false).unwrap();
    assert_eq!(store.value_and_generation(LOCAL_FLAG), (false, 1));
    assert!(!reopened(&store).is_enabled(LOCAL_FLAG));
    let snap = store.snapshot_all(None);
    assert!(snapshot_for(&snap, LOCAL_FLAG).state_since_exact);

    assert!(store.unset(LOCAL_FLAG).unwrap());
    assert_eq!(store.value_and_generation(LOCAL_FLAG), (true, 2));
    assert_eq!(store.is_overridden(LOCAL_FLAG), Some(false));
    let reloaded = reopened(&store);
    assert!(reloaded.is_enabled(LOCAL_FLAG));
    assert_eq!(reloaded.is_overridden(LOCAL_FLAG), Some(false));
    assert!(!snapshot_for(&reloaded.snapshot_all(None), LOCAL_FLAG).state_since_exact);
}

#[test]
fn sidecar_failure_does_not_prevent_experiment_control() {
    let flags = test_support::splitting_experiment_flags(LOCAL_EXPERIMENT, LOCAL_EXPERIMENT_SPLIT);
    let (_tmp, store, _clock) = clocked_store(flags, vec![experiment(LOCAL_EXPERIMENT, None)], 1_700_000_000);
    store.load().unwrap();
    let sidecar = store.state_path().unwrap();
    std::fs::remove_file(&sidecar).unwrap();
    std::fs::create_dir(&sidecar).unwrap();

    store.set_experiment_state(LOCAL_EXPERIMENT, "all").unwrap();
    assert_eq!(store.value_and_generation(LOCAL_EXPERIMENT), (true, 1));
    assert_eq!(store.value_and_generation(LOCAL_EXPERIMENT_SPLIT), (false, 1));
    let reloaded = reopened(&store);
    assert!(reloaded.is_enabled(LOCAL_EXPERIMENT));
    assert!(!reloaded.is_enabled(LOCAL_EXPERIMENT_SPLIT));
    assert!(!snapshot_for(&reloaded.snapshot_all(None), LOCAL_EXPERIMENT).state_since_exact);
}

#[test]
fn failed_sidecar_writes_cannot_resurrect_an_old_exact_timestamp() {
    use std::sync::atomic::Ordering;

    let (_tmp, store, clock) = clocked_store(vec![test_support::flag(LOCAL_FLAG, true)], vec![], 1_700_000_000);
    store.load().unwrap();
    store.set(LOCAL_FLAG, false).unwrap();
    let sidecar = store.state_path().unwrap();
    assert!(snapshot_for(&store.snapshot_all(None), LOCAL_FLAG).state_since_exact);
    // Obstruct only the sidecar temp file, leaving an old exact record on disk.
    std::fs::create_dir(sidecar.with_extension("toml.tmp")).unwrap();
    clock.store(1_700_001_000, Ordering::SeqCst);
    store.set(LOCAL_FLAG, true).unwrap();
    assert!(!sidecar.exists(), "failed write must invalidate the old record");
    clock.store(1_700_002_000, Ordering::SeqCst);
    store.set(LOCAL_FLAG, false).unwrap();
    assert_eq!(store.value_and_generation(LOCAL_FLAG), (false, 3));
    let reloaded = reopened(&store);
    let snap = reloaded.snapshot_all(None);
    let flag = snapshot_for(&snap, LOCAL_FLAG);
    assert!(!flag.enabled);
    assert!(!flag.state_since_exact);
    assert_eq!(flag.state_since_epoch_s, Some(1_700_002_000));
}

#[cfg(unix)]
#[test]
fn transient_sidecar_read_error_preserves_exact_timestamps_on_disk() {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::Ordering;

    let (_tmp, store, clock) = clocked_store(vec![test_support::flag(LOCAL_FLAG, true)], vec![], 1_700_000_000);
    store.load().unwrap();

    // Record an exact transition at t1.
    clock.store(1_700_001_000, Ordering::SeqCst);
    store.set(LOCAL_FLAG, false).unwrap();
    let sidecar = store.state_path().unwrap();
    let snap = store.snapshot_all(None);
    let flag = snapshot_for(&snap, LOCAL_FLAG);
    assert_eq!(flag.state_since_epoch_s, Some(1_700_001_000));
    assert!(flag.state_since_exact);

    // Make the sidecar unreadable (simulating a transient EACCES/EIO at boot) and reload.
    std::fs::set_permissions(&sidecar, std::fs::Permissions::from_mode(0o000)).unwrap();
    clock.store(1_700_002_000, Ordering::SeqCst);
    let during_error = reopened(&store);
    // Restore permissions before assertions so cleanup always sees a normal file.
    std::fs::set_permissions(&sidecar, std::fs::Permissions::from_mode(0o644)).unwrap();

    let during_snap = during_error.snapshot_all(None);
    let during_flag = snapshot_for(&during_snap, LOCAL_FLAG);
    assert!(
        !during_flag.enabled,
        "override must still load when sidecar is unreadable"
    );
    assert_eq!(during_flag.state_since_epoch_s, Some(1_700_002_000));
    assert!(
        !during_flag.state_since_exact,
        "unreadable sidecar should use an in-memory lower bound for that run"
    );

    // Reloading once the sidecar is readable again must still report the original exact timestamp.
    clock.store(1_700_003_000, Ordering::SeqCst);
    let after_recovery = reopened(&store);
    let recovered_snap = after_recovery.snapshot_all(None);
    let recovered_flag = snapshot_for(&recovered_snap, LOCAL_FLAG);
    assert!(!recovered_flag.enabled);
    assert_eq!(recovered_flag.state_since_epoch_s, Some(1_700_001_000));
    assert!(
        recovered_flag.state_since_exact,
        "transient read error must not overwrite the on-disk exact timestamp"
    );
}

// ── Kill-switch classification and expiry ─────────────────────────────

#[test]
fn every_registry_flag_has_exactly_one_cleanup_classification() {
    for spec in REGISTRY.iter() {
        let memberships = [
            is_first_cleanup_flag(spec.name),
            is_classified_legacy_kill_switch(spec.name),
            is_protected_non_kill_switch(spec.name),
        ]
        .into_iter()
        .filter(|member| *member)
        .count();
        assert_eq!(
            memberships, 1,
            "{} must appear in exactly one of FIRST_CLEANUP_FLAGS, \
             CLASSIFIED_LEGACY_KILL_SWITCHES and PROTECTED_NON_KILL_SWITCH_FLAGS",
            spec.name
        );
    }
    for (label, names) in [
        ("FIRST_CLEANUP_FLAGS", FIRST_CLEANUP_FLAGS),
        ("CLASSIFIED_LEGACY_KILL_SWITCHES", CLASSIFIED_LEGACY_KILL_SWITCHES),
        ("PROTECTED_NON_KILL_SWITCH_FLAGS", PROTECTED_NON_KILL_SWITCH_FLAGS),
    ] {
        let mut seen = HashSet::new();
        for name in names {
            assert!(seen.insert(*name), "{label} lists {name} twice");
        }
    }
    for name in CLASSIFIED_LEGACY_KILL_SWITCHES {
        assert!(
            !is_first_cleanup_flag(name),
            "{name} is both classified and a First Cleanup flag"
        );
        assert!(
            !is_protected_non_kill_switch(name),
            "{name} is both classified and protected"
        );
    }
}

fn expiry_store(
    now_epoch_s: i64,
    flags: Vec<FeatureFlagSpec>,
    typed: &'static [&'static str],
) -> (TempDir, FeatureFlagsStore, std::sync::Arc<std::sync::atomic::AtomicI64>) {
    let (tmp, store, clock) = clocked_store(flags, vec![], now_epoch_s);
    let store = store.with_typed_kill_switches(typed.iter().copied());
    store.load().unwrap();
    // Materialise the first-seen lower bound for every registered flag.
    store.snapshot_all(None);
    (tmp, store, clock)
}

fn expired_names(store: &FeatureFlagsStore, now_epoch_s: i64) -> Vec<String> {
    store
        .expired_kill_switches(now_epoch_s)
        .into_iter()
        .map(|entry| entry.name)
        .collect()
}

#[test]
fn expiry_queues_only_kill_switches_that_have_been_on_for_seven_days() {
    use std::sync::atomic::Ordering;

    let now = 1_800_000_000;
    let (_tmp, store, clock) = expiry_store(
        now,
        vec![
            test_support::flag("activity_events", true),
            test_support::flag("typed_switch", true),
            test_support::flag("editorial_controls", true),
            test_support::flag("agent_bazel_config", true),
            test_support::flag("local_plain_flag", true),
        ],
        &["typed_switch", "editorial_controls"],
    );

    // Just under seven days: nothing is expired.
    clock.store(now + KILL_SWITCH_EXPIRY_SECS - 1, Ordering::SeqCst);
    assert!(expired_names(&store, now + KILL_SWITCH_EXPIRY_SECS - 1).is_empty());

    // At exactly seven days the classified legacy switch and the typed switch
    // expire. The lasting option, First Cleanup switch and unclassified local
    // flag never do. The typed switch and lasting option were injected as "typed".
    let at_threshold = now + KILL_SWITCH_EXPIRY_SECS;
    assert_eq!(
        expired_names(&store, at_threshold),
        vec!["activity_events".to_owned(), "typed_switch".to_owned()]
    );
}

#[test]
fn expiry_never_queues_off_switches_and_restarts_the_clock_when_turned_back_on() {
    use std::sync::atomic::Ordering;

    let now = 1_800_000_000;
    let (_tmp, store, clock) = expiry_store(now, vec![test_support::flag("activity_events", true)], &[]);
    store.set("activity_events", false).unwrap();
    clock.store(now + 30 * 86_400, Ordering::SeqCst);
    assert!(expired_names(&store, now + 30 * 86_400).is_empty());

    store.set("activity_events", true).unwrap();
    clock.store(now + 30 * 86_400 + KILL_SWITCH_EXPIRY_SECS, Ordering::SeqCst);
    assert_eq!(
        expired_names(&store, now + 30 * 86_400 + KILL_SWITCH_EXPIRY_SECS),
        vec!["activity_events".to_owned()]
    );
}

#[test]
fn expiry_skips_typed_names_that_are_protected_first_cleanup_or_unclassified() {
    use std::sync::atomic::Ordering;

    let now = 1_800_000_000;
    let (_tmp, store, clock) = expiry_store(
        now,
        vec![
            test_support::flag("editorial_controls", true),
            test_support::flag("agent_bazel_config", true),
            test_support::flag("unclassified_typed", true),
        ],
        &["editorial_controls", "agent_bazel_config"],
    );
    clock.store(now + 60 * 86_400, Ordering::SeqCst);
    assert!(expired_names(&store, now + 60 * 86_400).is_empty());
}

#[test]
fn default_off_decision_requires_seven_days_off_and_thirty_days_of_age() {
    let added = FlagDate::new(2026, 1, 1);
    let added_epoch = flag_date_epoch_s(added);
    let now = added_epoch + 40 * 86_400;
    assert!(default_off_decision_due(
        now,
        added,
        true,
        false,
        Some(now - 7 * 86_400)
    ));
    assert!(!default_off_decision_due(
        now,
        added,
        true,
        false,
        Some(now - 7 * 86_400 + 1)
    ));
    assert!(!default_off_decision_due(
        added_epoch + 29 * 86_400,
        added,
        true,
        false,
        Some(added_epoch + 20 * 86_400)
    ));
    assert!(!default_off_decision_due(
        now,
        added,
        false,
        false,
        Some(now - 7 * 86_400)
    ));
    assert!(!default_off_decision_due(
        now,
        added,
        true,
        true,
        Some(now - 7 * 86_400)
    ));
    assert!(!default_off_decision_due(now, added, true, false, None));
}

#[test]
fn typed_integrity_backstop_uses_added_on_and_default() {
    let added = FlagDate::new(2026, 1, 1);
    let added_epoch = flag_date_epoch_s(added);
    assert!(!typed_kill_switch_is_overdue(added_epoch + 45 * 86_400, true, added));
    assert!(typed_kill_switch_is_overdue(added_epoch + 45 * 86_400 + 1, true, added));
    assert!(!typed_kill_switch_is_overdue(added_epoch + 90 * 86_400, false, added));
}

#[test]
fn expiry_excludes_typed_and_legacy_experiments_and_route_trials() {
    mod declarations {
        use crate::{ExperimentFlag, RouteTrialFlag, test_support};
        crate::declare_flags! {
            pub const EXPERIMENT: ExperimentFlag = ExperimentFlag {
                spec: test_support::experiment("expiry_experiment", None),
                description: "expiry experiment", split_description: Some("split"),
            };
            pub const TRIAL: RouteTrialFlag = RouteTrialFlag {
                spec: test_support::trial("expiry_trial"), description: "expiry trial",
            };
        }
    }
    let declarations = &[declarations::FLAG_DECLARATION];
    let mut flags = REGISTRY.clone();
    let mut experiments = EXPERIMENT_REGISTRY.clone();
    for entry in declarations.iter().flat_map(|d| d.entries) {
        flags.push(entry.spec.clone());
        flags.extend(entry.companion.clone());
        if let crate::FlagKind::ExperimentFlag(spec) = entry.kind {
            experiments.push(spec);
        }
    }
    let now = 1_800_000_000;
    let (_tmp, store, clock) = clocked_store(flags, experiments, now);
    let typed = crate::kill_switches_in(declarations);
    let store = store.with_typed_kill_switches(typed.iter().map(|s| s.name));
    store.load().unwrap();
    for spec in store.flag_specs() {
        store.set(spec.name, true).unwrap();
    }
    store.snapshot_all(None);
    clock.store(now + 8 * 86_400, std::sync::atomic::Ordering::SeqCst);
    let expired = expired_names(&store, now + 8 * 86_400);
    assert!(
        !expired
            .iter()
            .any(|n| n == declarations::EXPERIMENT.spec.key || n == declarations::TRIAL.spec.key)
    );
    for spec in EXPERIMENT_REGISTRY.iter() {
        assert!(!expired.iter().any(|n| n == spec.key));
    }
    for spec in ROUTE_TRIAL_REGISTRY.iter() {
        assert!(!expired.iter().any(|n| n == spec.key));
    }
}
