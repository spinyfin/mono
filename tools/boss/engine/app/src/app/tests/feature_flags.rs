use super::*;
use boss_feature_flags::ExperimentState;

async fn next_event(sink: &Arc<SessionSink>, request_id: &str) -> FrontendEvent {
    let envelope = tokio::time::timeout(std::time::Duration::from_secs(10), sink.next())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(envelope.request_id.as_deref(), Some(request_id));
    envelope.payload
}

fn dispatch(state: &Arc<ServerState>, sink: &Arc<SessionSink>, request_id: &str) -> Dispatch {
    Dispatch::builder()
        .server_state(state.clone())
        .work_db(state.work_db.clone())
        .sink(sink.clone())
        .session_id("caller")
        .request_id(request_id)
        .recv_instant(std::time::Instant::now())
        .decode_ms(0.0)
        .build()
}

async fn set(
    state: &Arc<ServerState>,
    sink: &Arc<SessionSink>,
    id: &str,
    name: &str,
    enabled: bool,
    source: Option<&str>,
) {
    crate::app::engine_meta::handle_set_feature_flag(
        dispatch(state, sink, id),
        FrontendRequest::SetFeatureFlag {
            name: name.to_owned(),
            enabled,
            source: source.map(str::to_owned),
        },
    )
    .await;
    match next_event(sink, id).await {
        FrontendEvent::FeatureFlagSet { name: n, enabled: e } => assert_eq!((n.as_str(), e), (name, enabled)),
        other => panic!("expected feature_flag_set, got {other:?}"),
    }
}

async fn list(state: &Arc<ServerState>, sink: &Arc<SessionSink>, id: &str) -> Vec<boss_protocol::FeatureFlagSnapshot> {
    crate::app::engine_meta::handle_list_feature_flags(dispatch(state, sink, id), FrontendRequest::ListFeatureFlags)
        .await;
    match next_event(sink, id).await {
        FrontendEvent::FeatureFlagsList { flags, experiments } => {
            assert_eq!(experiments.len(), boss_feature_flags::EXPERIMENT_REGISTRY.len());
            flags
        }
        other => panic!("expected feature_flags_list, got {other:?}"),
    }
}

fn find<'a>(flags: &'a [boss_protocol::FeatureFlagSnapshot], name: &str) -> &'a boss_protocol::FeatureFlagSnapshot {
    flags.iter().find(|flag| flag.name == name).unwrap()
}

#[tokio::test]
async fn review_quota_hold_cli_switch_updates_dispatch_and_unset_restores_default() {
    let (state, _dir) = test_server_state();
    let sink = make_session_sink();
    let name = boss_feature_flags::REVIEW_QUOTA_HOLD_FLAG;
    let before = list(&state, &sink, "before").await;
    assert!(find(&before, name).enabled && find(&before, name).default_enabled);
    let guide = state
        .work_db
        .create_pr_review_guide_execution("quota-comparison", "example/repo")
        .unwrap();
    let observed = boss_engine_utils::epoch_time::now_epoch_secs();
    let snapshot = boss_protocol::DriverQuotaSnapshot {
        entries: vec![boss_protocol::DriverQuotaEntry {
            driver: "codex".into(),
            observed_at_epoch_s: observed,
            outcome: boss_protocol::DriverQuotaOutcome::Reading(boss_protocol::DriverQuotaReading::from_windows(
                vec![
                    boss_protocol::DriverQuotaLimit::builder()
                        .id("weekly")
                        .label("Current week")
                        .applies_to_dispatch(true)
                        .used_percent(100.0)
                        .window(boss_protocol::DriverQuotaWindow::Weekly)
                        .resets_at_epoch_s(observed + 3600)
                        .source("fixture")
                        .build(),
                ],
                0,
            )),
        }],
        ..Default::default()
    };
    state.work_db.record_quota_snapshot(&snapshot, observed).unwrap();
    assert!(state.work_db.check_provider_before_launch(&guide.id, "codex").is_err());
    set(&state, &sink, "off", name, false, Some("bossctl")).await;
    state.work_db.check_provider_before_launch(&guide.id, "codex").unwrap();
    assert!(
        state
            .work_db
            .get_execution(&guide.id)
            .unwrap()
            .dispatch_wait_reason
            .is_none()
    );
    crate::app::engine_meta::handle_unset_feature_flag(
        dispatch(&state, &sink, "unset"),
        FrontendRequest::UnsetFeatureFlag {
            name: name.into(),
            source: Some("bossctl".into()),
        },
    )
    .await;
    assert!(matches!(
        next_event(&sink, "unset").await,
        FrontendEvent::FeatureFlagSet { enabled: true, .. }
    ));
    assert!(state.work_db.check_provider_before_launch(&guide.id, "codex").is_err());
}

#[tokio::test]
async fn a_cli_set_is_seen_by_the_engine_reader_and_the_app_pane_listing() {
    let (state, _dir) = test_server_state();
    let sink = make_session_sink();
    let before = list(&state, &sink, "before").await;
    assert!(!find(&before, "claude_lean_environment_v2").enabled);
    assert!(!find(&before, "claude_lean_environment_v2").overridden);

    set(&state, &sink, "on", "claude_lean_environment_v2", true, Some("bossctl")).await;
    // The engine's own reader, which every flag consumer goes through.
    assert!(state.feature_flags.is_enabled("claude_lean_environment_v2"));
    // What the app's Feature Flags pane reads on its next refresh.
    let after = list(&state, &sink, "after").await;
    let flag = find(&after, "claude_lean_environment_v2");
    assert!(flag.enabled && flag.overridden && !flag.default_enabled);
    assert_eq!(flag.category, "experiments");
    // Consumers that react to the flag see it as they would from the app:
    // switching the experiment on starts a half-and-half split, and its
    // `_ab_split` flag then moves it to every family.
    assert_eq!(
        state.feature_flags.experiment_state("claude_lean_environment_v2"),
        ExperimentState::Split
    );
    set(
        &state,
        &sink,
        "all",
        "claude_lean_environment_v2_ab_split",
        false,
        Some("bossctl"),
    )
    .await;
    assert_eq!(
        state.feature_flags.experiment_state("claude_lean_environment_v2"),
        ExperimentState::All
    );
    set(&state, &sink, "off", "claude_lean_environment_v2", false, None).await;
    assert_eq!(
        state.feature_flags.experiment_state("claude_lean_environment_v2"),
        ExperimentState::Off
    );
}

#[tokio::test]
async fn unset_returns_a_flag_to_its_default_and_persists() {
    let (state, _dir) = test_server_state();
    let sink = make_session_sink();
    set(&state, &sink, "on", "claude_lean_environment_v2", true, Some("bossctl")).await;
    crate::app::engine_meta::handle_unset_feature_flag(
        dispatch(&state, &sink, "unset"),
        FrontendRequest::UnsetFeatureFlag {
            name: "claude_lean_environment_v2".to_owned(),
            source: Some("bossctl".to_owned()),
        },
    )
    .await;
    match next_event(&sink, "unset").await {
        FrontendEvent::FeatureFlagSet { name, enabled } => {
            assert_eq!((name.as_str(), enabled), ("claude_lean_environment_v2", false))
        }
        other => panic!("expected feature_flag_set, got {other:?}"),
    }
    assert!(!state.feature_flags.is_enabled("claude_lean_environment_v2"));
    let flags = list(&state, &sink, "list").await;
    assert!(!find(&flags, "claude_lean_environment_v2").overridden);
    let on_disk = std::fs::read_to_string(state.feature_flags.path()).unwrap();
    assert!(!on_disk.contains("claude_lean_environment_v2"), "{on_disk}");
}

#[tokio::test]
async fn setting_or_unsetting_an_unknown_flag_is_refused_without_changing_anything() {
    let (state, _dir) = test_server_state();
    let sink = make_session_sink();
    let flags_before = list(&state, &sink, "before").await;
    crate::app::engine_meta::handle_set_feature_flag(
        dispatch(&state, &sink, "set"),
        FrontendRequest::SetFeatureFlag {
            name: "not_a_real_flag".to_owned(),
            enabled: true,
            source: Some("bossctl".to_owned()),
        },
    )
    .await;
    match next_event(&sink, "set").await {
        FrontendEvent::WorkError { message } => assert!(message.contains("not_a_real_flag"), "{message}"),
        other => panic!("expected a refusal, got {other:?}"),
    }
    crate::app::engine_meta::handle_unset_feature_flag(
        dispatch(&state, &sink, "unset"),
        FrontendRequest::UnsetFeatureFlag {
            name: "not_a_real_flag".to_owned(),
            source: None,
        },
    )
    .await;
    match next_event(&sink, "unset").await {
        FrontendEvent::WorkError { message } => assert!(message.contains("not_a_real_flag"), "{message}"),
        other => panic!("expected a refusal, got {other:?}"),
    }
    assert_eq!(list(&state, &sink, "after").await, flags_before);
}

#[tokio::test]
async fn the_pane_listing_names_the_experiment_holding_a_lane() {
    use boss_feature_flags::{BLOCKING_WAITS_EXPERIMENT, CI_FIX_DETAILED_BRIEF_EXPERIMENT, TOKEN_EXPERIMENTS_FLAG};

    let (state, _dir) = test_server_state();
    let sink = make_session_sink();
    set(&state, &sink, "master", TOKEN_EXPERIMENTS_FLAG, true, None).await;
    set(&state, &sink, "holder", BLOCKING_WAITS_EXPERIMENT, true, None).await;
    set(&state, &sink, "held", CI_FIX_DETAILED_BRIEF_EXPERIMENT, true, None).await;

    crate::app::engine_meta::handle_list_feature_flags(
        dispatch(&state, &sink, "list"),
        FrontendRequest::ListFeatureFlags,
    )
    .await;
    match next_event(&sink, "list").await {
        FrontendEvent::FeatureFlagsList { experiments, .. } => {
            let held = experiments
                .iter()
                .find(|entry| entry.key == CI_FIX_DETAILED_BRIEF_EXPERIMENT)
                .expect("ci_fix_detailed_brief is listed");
            assert_eq!(held.state, "held");
            assert_eq!(held.held_by.as_deref(), Some(BLOCKING_WAITS_EXPERIMENT));
            assert_eq!(held.state_label(), format!("held by {BLOCKING_WAITS_EXPERIMENT}"));
        }
        other => panic!("expected feature_flags_list, got {other:?}"),
    }
}

#[tokio::test]
async fn cli_admission_flag_controls_routing_at_runtime() {
    let (state, _dir) = test_server_state();
    let sink = make_session_sink();
    let name = boss_feature_flags::DRIVER_CLI_ADMISSION_FLAG;
    let flags = list(&state, &sink, "before").await;
    assert!(find(&flags, name).enabled && find(&flags, name).default_enabled);
    state
        .work_db
        .set_driver_traffic_split(boss_protocol::DriverTrafficSplit::new(0, 100, 0, 0))
        .unwrap();
    state
        .work_db
        .record_driver_cli_admission("claude", Some("version refused"))
        .unwrap();
    assert!(state.work_db.driver_availability().unwrap().all_unavailable);
    set(&state, &sink, "off", name, false, Some("bossctl")).await;
    assert!(!state.work_db.driver_availability().unwrap().all_unavailable);
    crate::app::engine_meta::handle_unset_feature_flag(
        dispatch(&state, &sink, "unset"),
        FrontendRequest::UnsetFeatureFlag {
            name: name.into(),
            source: Some("bossctl".into()),
        },
    )
    .await;
    assert!(matches!(
        next_event(&sink, "unset").await,
        FrontendEvent::FeatureFlagSet { enabled: true, .. }
    ));
    assert!(state.work_db.driver_availability().unwrap().all_unavailable);
}

fn cleanup_product(state: &Arc<ServerState>) -> String {
    state.settings.set("coordinator.direct_developer_mode", true).unwrap();
    state
        .work_db
        .create_product(
            boss_protocol::CreateProductInput::builder()
                .name("Boss")
                .repo_remote_url("https://github.com/example/boss")
                .build(),
        )
        .unwrap()
        .id
}

async fn flag_cleanup(state: &Arc<ServerState>, name: &str, keep: Option<bool>) -> FrontendEvent {
    let sink = make_session_sink();
    crate::app::engine_meta::flag_cleanup::handle(
        dispatch(state, &sink, "cleanup"),
        FrontendRequest::FeatureFlagCleanup {
            name: name.into(),
            keep_enabled: keep,
            app_local_enabled: None,
        },
    )
    .await;
    next_event(&sink, "cleanup").await
}

#[tokio::test]
async fn flag_cleanup_plain_on_and_off_briefs_and_chore_defaults() {
    for enabled in [true, false] {
        let (state, _dir) = test_server_state();
        let product = cleanup_product(&state);
        state.feature_flags.set("editorial_controls", enabled).unwrap();
        let event = flag_cleanup(&state, "editorial_controls", None).await;
        assert!(matches!(event, FrontendEvent::FeatureFlagCleanup {
            suggested_enabled: Some(value), task_id: None, ..
        } if value == enabled));
        let event = flag_cleanup(&state, "editorial_controls", Some(enabled)).await;
        let FrontendEvent::FeatureFlagCleanup { task_id: Some(id), .. } = event else {
            panic!("{event:?}")
        };
        let task = state
            .work_db
            .flag_cleanup_task(&product, "editorial_controls", None)
            .unwrap()
            .unwrap();
        assert_eq!(task.id, id);
        assert!(task.autostart);
        assert!(
            state
                .work_db
                .list_ready_executions()
                .unwrap()
                .iter()
                .any(|run| run.work_item_id == task.id)
        );
        assert_eq!(task.kind, boss_protocol::TaskKind::Chore);
        assert_eq!(task.effort_level, Some(boss_protocol::EffortLevel::Small));
        assert_eq!(task.reasoning, Some(boss_protocol::ReasoningMode::Standard));
        assert!(
            task.name
                .ends_with(if enabled { "permanently on" } else { "permanently off" })
        );
        for required in [
            "editorial_controls",
            "Locate the registration and every reference",
            "never leave it registered but defaulted",
            "bin/checkleft run",
            "bazel build",
            "bazel test",
            "update tests",
        ] {
            assert!(task.description.contains(required), "{required}: {}", task.description);
        }
        assert!(task.description.contains(if enabled {
            "delete the OFF branch"
        } else {
            "delete the feature code path"
        }));
        assert!(!task.description.contains(&task.id));
    }
}

#[tokio::test]
async fn flag_cleanup_split_pair_requires_choice_and_deduplicates_both_names() {
    let (state, _dir) = test_server_state();
    let product = cleanup_product(&state);
    state.feature_flags.set("token_experiments", true).unwrap();
    state.feature_flags.set("containing_project_slim", true).unwrap();
    // Remove lane holds so this fixture exercises a live split.
    for spec in boss_feature_flags::EXPERIMENT_REGISTRY.iter() {
        if spec.key != "containing_project_slim" {
            state.feature_flags.set(spec.key, false).unwrap();
        }
    }
    let event = flag_cleanup(&state, "containing_project_slim_ab_split", None).await;
    assert!(matches!(event, FrontendEvent::FeatureFlagCleanup {
        ref name, ref current_state, suggested_enabled: None, task_id: None, ..
    } if name == "containing_project_slim" && current_state.contains("Split")));
    let first = flag_cleanup(&state, "containing_project_slim_ab_split", Some(false)).await;
    let FrontendEvent::FeatureFlagCleanup {
        task_id: Some(first), ..
    } = first
    else {
        panic!("{first:?}")
    };
    let second = flag_cleanup(&state, "containing_project_slim", Some(true)).await;
    assert!(matches!(second, FrontendEvent::FeatureFlagCleanup { task_id: Some(id), .. } if id == first));
    let preview = flag_cleanup(&state, "containing_project_slim", None).await;
    assert!(matches!(preview, FrontendEvent::FeatureFlagCleanup { task_id: Some(id), .. } if id == first));
    let task = state
        .work_db
        .flag_cleanup_task(&product, "containing_project_slim", None)
        .unwrap()
        .unwrap();
    for required in [
        "containing_project_slim_ab_split",
        "RETIRED_EXPERIMENTS",
        "Dropped",
        "historical outcome readouts",
        "lane membership",
    ] {
        assert!(task.description.contains(required), "{required}: {}", task.description);
    }
}

#[tokio::test]
async fn flag_cleanup_rejects_wrong_mode_unknown_flags_and_stale_confirmation() {
    let (state, _dir) = test_server_state();
    assert!(matches!(
        flag_cleanup(&state, "editorial_controls", Some(false)).await,
        FrontendEvent::WorkError { .. }
    ));
    cleanup_product(&state);
    assert!(matches!(
        flag_cleanup(&state, "unknown_flag", Some(false)).await,
        FrontendEvent::WorkError { .. }
    ));
    state.feature_flags.set("editorial_controls", true).unwrap();
    assert!(
        matches!(flag_cleanup(&state, "editorial_controls", Some(false)).await, FrontendEvent::WorkError { message } if message.contains("state changed"))
    );
}

#[tokio::test]
async fn flag_cleanup_driver_scope_is_ambiguous_even_without_a_split() {
    let (state, _dir) = test_server_state();
    cleanup_product(&state);
    state.feature_flags.set("token_experiments", true).unwrap();
    state.feature_flags.set("claude_lean_environment_v2", true).unwrap();
    state
        .feature_flags
        .set("claude_lean_environment_v2_ab_split", false)
        .unwrap();
    assert!(matches!(
        flag_cleanup(&state, "claude_lean_environment_v2", None).await,
        FrontendEvent::FeatureFlagCleanup {
            suggested_enabled: None,
            task_id: None,
            ..
        }
    ));
}

#[tokio::test]
async fn flag_cleanup_duplicate_guard_is_atomic_and_survives_renames() {
    let (state, _dir) = test_server_state();
    let product = cleanup_product(&state);
    let threads: Vec<_> = (0..4)
        .map(|_| {
            let state = state.clone();
            let product = product.clone();
            std::thread::spawn(move || {
                state
                    .work_db
                    .flag_cleanup_task(
                        &product,
                        "editorial_controls",
                        Some(
                            boss_protocol::CreateChoreInput::builder()
                                .product_id(product.clone())
                                .name("Remove editorial controls")
                                .build(),
                        ),
                    )
                    .unwrap()
                    .unwrap()
                    .id
            })
        })
        .collect();
    let ids: Vec<_> = threads.into_iter().map(|thread| thread.join().unwrap()).collect();
    assert!(ids.iter().all(|id| id == &ids[0]));
    state
        .work_db
        .update_work_item(
            &ids[0],
            boss_protocol::WorkItemPatch::builder().name("Renamed cleanup").build(),
        )
        .unwrap();
    assert_eq!(
        state
            .work_db
            .flag_cleanup_task(&product, "editorial_controls", None)
            .unwrap()
            .unwrap()
            .id,
        ids[0]
    );
    state
        .work_db
        .update_work_item(
            &ids[0],
            boss_protocol::WorkItemPatch::builder().status("archived").build(),
        )
        .unwrap();
    assert!(
        state
            .work_db
            .flag_cleanup_task(&product, "editorial_controls", None)
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn flag_cleanup_app_local_value_is_required_and_used_only_for_the_watchdog() {
    let (state, _dir) = test_server_state();
    cleanup_product(&state);
    assert!(matches!(
        flag_cleanup(&state, "boss.uiStalls.monitoring", None).await,
        FrontendEvent::WorkError { .. }
    ));
    let sink = make_session_sink();
    crate::app::engine_meta::flag_cleanup::handle(
        dispatch(&state, &sink, "cleanup"),
        FrontendRequest::FeatureFlagCleanup {
            name: "boss.uiStalls.monitoring".into(),
            keep_enabled: None,
            app_local_enabled: Some(true),
        },
    )
    .await;
    assert!(matches!(
        next_event(&sink, "cleanup").await,
        FrontendEvent::FeatureFlagCleanup {
            suggested_enabled: Some(true),
            task_id: None,
            ..
        }
    ));
}

#[tokio::test]
async fn experiment_state_request_returns_the_complete_committed_pair() {
    let (state, _dir) = test_server_state();
    let sink = make_session_sink();
    for (mode, expected) in [
        ("off", (false, true)),
        ("split", (true, true)),
        ("all", (true, false)),
        ("off", (false, false)),
    ] {
        crate::app::engine_meta::handle_set_experiment_state(
            dispatch(&state, &sink, mode),
            FrontendRequest::SetExperimentState {
                name: "containing_project_slim".into(),
                state: mode.into(),
            },
        )
        .await;
        let FrontendEvent::FeatureFlagsList { flags, .. } = next_event(&sink, mode).await else {
            panic!("expected committed flags snapshot");
        };
        assert_eq!(
            (
                find(&flags, "containing_project_slim").enabled,
                find(&flags, "containing_project_slim_ab_split").enabled
            ),
            expected
        );
    }
}

#[tokio::test]
async fn light_review_fallback_switch_is_listed_and_mirrored_on_set_and_unset() {
    let (state, _dir) = test_server_state();
    let sink = make_session_sink();
    let name = boss_feature_flags::LIGHT_REVIEW_AGY_FALLBACK_FLAG;
    let flags = list(&state, &sink, "before").await;
    assert!(find(&flags, name).enabled && find(&flags, name).default_enabled);
    set(&state, &sink, "off", name, false, Some("bossctl")).await;
    assert_eq!(state.work_db.get_metadata(name).unwrap().as_deref(), Some("false"));
    crate::app::engine_meta::handle_unset_feature_flag(
        dispatch(&state, &sink, "unset"),
        FrontendRequest::UnsetFeatureFlag {
            name: name.into(),
            source: Some("bossctl".into()),
        },
    )
    .await;
    assert!(matches!(
        next_event(&sink, "unset").await,
        FrontendEvent::FeatureFlagSet { enabled: true, .. }
    ));
    assert_eq!(state.work_db.get_metadata(name).unwrap().as_deref(), Some("true"));
}
