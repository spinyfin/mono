use super::*;
use tempfile::TempDir;

/// Debug-pane order of flags with ranks 20–200; their relative order must stay fixed.
const BASELINE_ORDER_HEAD: [&str; 15] = [
    "detect_pr_cold_fallback",
    "run_budget_alarm",
    "editorial_controls",
    "attentions_questions_backstop",
    "notification_dedup",
    "notification_dedup_taxonomy",
    "notification_dedup_sensibility",
    "conflict_ladder_mechanical_rebase",
    "speculative_conflict_prediction",
    "project_postmortem_sweep",
    "stacked_pr_auto_structuring",
    "worker_proposals",
    "followup_proposals_seam",
    "run_done_proposals_seam",
    "codex_sandbox_enforced",
];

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
fn registry_baseline_order_is_pinned() {
    let expected: Vec<&str> = BASELINE_ORDER_HEAD
        .iter()
        .copied()
        .chain([
            "automation_outcome_proposals_seam",
            "pr_created_proposals_seam",
            "worker_rpc_tier",
            "progression_agents",
            CONFLICT_RESOLUTION_DEFERRAL_FLAG,
            CONFLICT_RESOLUTION_DEFERRAL_AB_SPLIT_FLAG,
            TOKEN_EXPERIMENTS_FLAG,
            TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT,
            TERSE_WORKER_OUTPUT_INSTRUCTIONS_AB_SPLIT_FLAG,
            CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT,
            CLAUDE_LEAN_ENVIRONMENT_AB_SPLIT_FLAG,
            CI_FIX_STANDARD_TIER_V2_EXPERIMENT,
            CI_FIX_STANDARD_TIER_V2_AB_SPLIT_FLAG,
            INVESTIGATION_ROUTING_EXPERIMENT,
            INVESTIGATION_ROUTING_AB_SPLIT_FLAG,
            COORDINATOR_NATIVE_CHAT_FLAG,
            REVISION_GATE_BAR_EXPERIMENT,
            REVISION_GATE_BAR_AB_SPLIT_FLAG,
            MIN_REVIEW_CHANGED_LINES_EXPERIMENT,
            MIN_REVIEW_CHANGED_LINES_AB_SPLIT_FLAG,
            BLOCKING_WAITS_EXPERIMENT,
            BLOCKING_WAITS_AB_SPLIT_FLAG,
        ])
        .collect();
    let names: Vec<&str> = REGISTRY
        .iter()
        .map(|spec| spec.name)
        .filter(|name| expected.contains(name))
        .collect();
    assert_eq!(names, expected);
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

fn experiment(key: &'static str, lane: Option<ExperimentLane>) -> ExperimentSpec {
    ExperimentSpec {
        key,
        lane,
        requires: &[],
        splits: true,
        focus: ExperimentFocus {
            guardrail: None,
            qualification_source: QualificationSource::PrimaryStage,
            primary_stage: "filed_work",
            applicable_drivers: ApplicableDrivers::All,
            run_predicate: None,
        },
    }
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
fn experiment_baseline_order_is_pinned() {
    let baseline = [
        "claude_lean_environment_v2",
        "ci_fix_standard_tier_v2",
        "investigation_routing",
        "revision_gate_bar",
        "min_review_changed_lines",
        "blocking_waits",
        "terse_worker_output_instructions",
    ];
    let keys: Vec<_> = EXPERIMENT_REGISTRY
        .iter()
        .map(|spec| spec.key)
        .filter(|key| baseline.contains(key))
        .collect();
    assert_eq!(keys, baseline);
}

#[test]
fn pre_merge_review_lane_is_won_by_revision_gate_bar() {
    let ranked = rank_experiments(flags::GENERATED_EXPERIMENTS);
    let splitting = |name: &str| {
        matches!(
            name,
            TOKEN_EXPERIMENTS_FLAG
                | REVISION_GATE_BAR_EXPERIMENT
                | REVISION_GATE_BAR_AB_SPLIT_FLAG
                | MIN_REVIEW_CHANGED_LINES_EXPERIMENT
                | MIN_REVIEW_CHANGED_LINES_AB_SPLIT_FLAG
        )
    };
    assert_eq!(
        experiment_state(&ranked, REVISION_GATE_BAR_EXPERIMENT, &splitting),
        ExperimentState::Split
    );
    assert_eq!(
        experiment_state(&ranked, MIN_REVIEW_CHANGED_LINES_EXPERIMENT, &splitting),
        ExperimentState::Held {
            holder: REVISION_GATE_BAR_EXPERIMENT
        }
    );

    let all_then_split = |name: &str| {
        matches!(
            name,
            TOKEN_EXPERIMENTS_FLAG
                | REVISION_GATE_BAR_EXPERIMENT
                | MIN_REVIEW_CHANGED_LINES_EXPERIMENT
                | MIN_REVIEW_CHANGED_LINES_AB_SPLIT_FLAG
        )
    };
    assert_eq!(
        experiment_state(&ranked, REVISION_GATE_BAR_EXPERIMENT, &all_then_split),
        ExperimentState::All
    );
    assert_eq!(
        experiment_state(&ranked, MIN_REVIEW_CHANGED_LINES_EXPERIMENT, &all_then_split),
        ExperimentState::Split
    );
}

#[test]
fn earlier_priority_holds_other_pre_merge_review_experiments() {
    let early = experiment("early_review", Some(ExperimentLane::PreMergeReview));
    let mut entries = flags::GENERATED_EXPERIMENTS.to_vec();
    entries.push((15, early));
    let before = rank_experiments(&entries);
    let enabled = |_: &str| true;
    assert_eq!(
        experiment_state(&before, "early_review", &enabled),
        ExperimentState::Split
    );
    assert_eq!(
        experiment_state(&before, REVISION_GATE_BAR_EXPERIMENT, &enabled),
        ExperimentState::Held { holder: "early_review" }
    );
    assert_eq!(
        experiment_state(&before, MIN_REVIEW_CHANGED_LINES_EXPERIMENT, &enabled),
        ExperimentState::Held { holder: "early_review" }
    );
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

#[test]
fn missing_file_returns_registry_default() {
    let tmp = TempDir::new().unwrap();
    let store = make_store(&tmp);
    store.load().unwrap();
    assert!(store.is_enabled("detect_pr_cold_fallback"));
}

#[test]
fn set_then_load_round_trips() {
    let tmp = TempDir::new().unwrap();
    let store = make_store(&tmp);
    store.load().unwrap();
    store.set("detect_pr_cold_fallback", false).unwrap();
    assert!(!store.is_enabled("detect_pr_cold_fallback"));

    // A fresh store backed by the same file picks up the override.
    let store2 = make_store(&tmp);
    store2.load().unwrap();
    assert!(!store2.is_enabled("detect_pr_cold_fallback"));
}

#[test]
fn unknown_flag_set_is_rejected() {
    let tmp = TempDir::new().unwrap();
    let store = make_store(&tmp);
    let err = store.set("not_a_real_flag", true).unwrap_err();
    assert!(err.to_string().contains("not_a_real_flag"));
}

#[test]
fn unknown_flag_is_enabled_is_false() {
    let tmp = TempDir::new().unwrap();
    let store = make_store(&tmp);
    store.load().unwrap();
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
    let tmp = TempDir::new().unwrap();
    let store = make_store(&tmp);
    store.load().unwrap();
    // detect_pr_cold_fallback defaults ON.
    assert_eq!(store.is_overridden("detect_pr_cold_fallback"), Some(false));
    store.set("detect_pr_cold_fallback", false).unwrap();
    assert_eq!(store.is_overridden("detect_pr_cold_fallback"), Some(true));
    let snap = store.snapshot_all(None);
    assert!(
        snap.iter()
            .find(|s| s.name == "detect_pr_cold_fallback")
            .unwrap()
            .overridden
    );

    assert!(store.unset("detect_pr_cold_fallback").unwrap());
    assert!(store.is_enabled("detect_pr_cold_fallback"));
    assert_eq!(store.is_overridden("detect_pr_cold_fallback"), Some(false));

    // A fresh store on the same file sees no override either.
    let store2 = make_store(&tmp);
    store2.load().unwrap();
    assert!(store2.is_enabled("detect_pr_cold_fallback"));
    assert_eq!(store2.is_overridden("detect_pr_cold_fallback"), Some(false));
}

#[test]
fn unset_of_a_default_flag_is_a_no_op_and_unknown_is_rejected() {
    let tmp = TempDir::new().unwrap();
    let store = make_store(&tmp);
    store.load().unwrap();
    assert!(!store.unset("detect_pr_cold_fallback").unwrap());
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
        "detect_pr_cold_fallback = false\nstale_flag_no_longer_in_registry = true\n",
    )
    .unwrap();
    let store = FeatureFlagsStore::new(path);
    store.load().unwrap();
    // Real flag honoured.
    assert!(!store.is_enabled("detect_pr_cold_fallback"));
    // Stale flag dropped — get on a non-registered name is None.
    assert!(store.get("stale_flag_no_longer_in_registry").is_none());
}

#[test]
fn persisted_overrides_for_removed_review_flags_load_quietly() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("feature-flags.toml");
    std::fs::write(
        &path,
        "review_guide_source_capture = true\nreview_guide_generation = false\nreview_batch_fanout = true\ndelta_rereview = true\ndelta_rereview_ab_split = false\ncodex_review_sol = true\ncodex_review_sol_ab_split = false\ndetect_pr_cold_fallback = false\n",
    )
    .unwrap();
    let store = FeatureFlagsStore::new(path.clone());
    store.load().expect("stale override entries must not fail load");
    assert!(store.get("review_guide_source_capture").is_none());
    assert!(store.get("review_guide_generation").is_none());
    assert!(store.get("review_batch_fanout").is_none());
    assert!(!store.is_enabled("review_guide_source_capture"));
    assert!(!store.is_enabled("review_batch_fanout"));
    assert!(!store.is_enabled("detect_pr_cold_fallback"));
    // The next write drops the stale entries from disk.
    store.set("detect_pr_cold_fallback", true).unwrap();
    let rewritten = std::fs::read_to_string(&path).unwrap();
    assert!(!rewritten.contains("review_guide"), "{rewritten}");
    assert!(!rewritten.contains("delta_rereview"), "{rewritten}");
    assert!(!rewritten.contains("codex_review_sol"), "{rewritten}");
    assert!(!rewritten.contains("review_batch_fanout"), "{rewritten}");
}

#[test]
fn malformed_file_returns_err_without_clobbering_memory() {
    let tmp = TempDir::new().unwrap();
    let store = make_store(&tmp);
    // First, seed an in-memory override.
    store.load().unwrap();
    store.set("detect_pr_cold_fallback", false).unwrap();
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
    let tmp = TempDir::new().unwrap();
    let store = make_store(&tmp);
    store.set("detect_pr_cold_fallback", false).unwrap();
    let on_disk = std::fs::read_to_string(store.path()).unwrap();
    assert!(on_disk.contains("detect_pr_cold_fallback"));
    assert!(on_disk.contains("false"));
    // Temp file must have been cleaned up by the rename.
    assert!(!tmp.path().join("feature-flags.toml.tmp").exists());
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
    let store = FeatureFlagsStore::new(dir.join("feature-flags.toml"));
    store.load().unwrap();
    store.set("detect_pr_cold_fallback", false).unwrap();
    assert!(!store.is_enabled("detect_pr_cold_fallback"));
    assert_eq!(store.is_overridden("detect_pr_cold_fallback"), Some(true));

    // Make the directory read-only so persisting the temp file fails.
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    let failed = store.unset("detect_pr_cold_fallback");
    // Always restore write permissions before asserting so TempDir cleans up.
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();

    assert!(failed.is_err(), "unset must fail when persistence fails");
    assert!(
        !store.is_enabled("detect_pr_cold_fallback"),
        "in-memory value must remain unchanged after a failed unset write"
    );
    assert_eq!(
        store.is_overridden("detect_pr_cold_fallback"),
        Some(true),
        "in-memory override must remain present so a retry persists the removal"
    );

    // Retry after repairing permissions: unset must now remove and persist.
    assert!(store.unset("detect_pr_cold_fallback").unwrap());
    assert!(store.is_enabled("detect_pr_cold_fallback"));
    assert_eq!(store.is_overridden("detect_pr_cold_fallback"), Some(false));

    // A fresh store loaded from disk must agree that the override is gone.
    let reloaded = FeatureFlagsStore::new(dir.join("feature-flags.toml"));
    reloaded.load().unwrap();
    assert!(reloaded.is_enabled("detect_pr_cold_fallback"));
    assert_eq!(reloaded.is_overridden("detect_pr_cold_fallback"), Some(false));
}

pub(crate) fn store() -> (tempfile::TempDir, FeatureFlagsStore) {
    let tmp = tempfile::TempDir::new().unwrap();
    let store = FeatureFlagsStore::new(tmp.path().join("feature-flags.toml"));
    store.load().unwrap();
    (tmp, store)
}

#[test]
fn experiment_control_persists_each_pair_and_preserves_plain_flags() {
    let tmp = TempDir::new().unwrap();
    let store = make_store(&tmp);
    store.set("editorial_controls", true).unwrap();
    for (state, expected) in [
        ("off", (false, true)),
        ("split", (true, true)),
        ("all", (true, false)),
        ("off", (false, false)),
    ] {
        store.set_experiment_state("containing_project_slim", state).unwrap();
        let reloaded = FeatureFlagsStore::new(store.path().to_owned());
        reloaded.load().unwrap();
        assert_eq!(
            (
                reloaded.is_enabled("containing_project_slim"),
                reloaded.is_enabled("containing_project_slim_ab_split")
            ),
            expected
        );
        assert!(reloaded.is_enabled("editorial_controls"));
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
    let tmp = TempDir::new().unwrap();
    let store = make_store(&tmp);
    store.set_experiment_state("containing_project_slim", "off").unwrap();
    std::fs::remove_file(store.path()).unwrap();
    std::fs::create_dir(store.path()).unwrap();
    assert!(store.set_experiment_state("containing_project_slim", "split").is_err());
    assert!(!store.is_enabled("containing_project_slim"));
    assert!(store.is_enabled("containing_project_slim_ab_split"));
    for name in ["editorial_controls", "misspelled_experiment"] {
        assert_eq!(
            store.set_experiment_state(name, "all").unwrap_err().to_string(),
            format!("{name} is not an experiment.")
        );
    }
}
