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
async fn flag_changes_record_audit_entries_with_caller_class_key_values_and_time() {
    let audit_path = boss_engine_runtime::audit::default_audit_log_path().unwrap();
    let initial_lines = std::fs::read_to_string(&audit_path)
        .map(|s| s.lines().count())
        .unwrap_or(0);

    let (state, _dir) = test_server_state();
    let sink = make_session_sink();
    let self_pid = std::process::id() as libc::pid_t;

    let dispatch_with_pid = |id: &str| {
        Dispatch::builder()
            .server_state(state.clone())
            .work_db(state.work_db.clone())
            .sink(sink.clone())
            .session_id("caller")
            .request_id(id)
            .peer_pid(self_pid)
            .recv_instant(std::time::Instant::now())
            .decode_ms(0.0)
            .build()
    };

    // 1. Human app caller
    state.set_app_pid(self_pid);
    crate::app::engine_meta::handle_set_feature_flag(
        dispatch_with_pid("app-set"),
        FrontendRequest::SetFeatureFlag {
            name: "delta_rereview".to_owned(),
            enabled: true,
            source: None,
        },
    )
    .await;
    let _ = next_event(&sink, "app-set").await;

    // 2. Interactive coordinator caller
    state.set_boss_pid(self_pid);
    crate::app::engine_meta::handle_set_feature_flag(
        dispatch_with_pid("coord-set"),
        FrontendRequest::SetFeatureFlag {
            name: "delta_rereview_ab_split".to_owned(),
            enabled: false,
            source: Some("bossctl".to_owned()),
        },
    )
    .await;
    let _ = next_event(&sink, "coord-set").await;

    // 3. Terminal caller (not app, not coordinator)
    state.clear_boss_pid();
    state.set_app_pid(i32::MAX);
    crate::app::engine_meta::handle_unset_feature_flag(
        dispatch_with_pid("term-unset"),
        FrontendRequest::UnsetFeatureFlag {
            name: "delta_rereview".to_owned(),
            source: Some("bossctl".to_owned()),
        },
    )
    .await;
    let _ = next_event(&sink, "term-unset").await;

    let content = std::fs::read_to_string(&audit_path).unwrap();
    let records: Vec<serde_json::Value> = content
        .lines()
        .skip(initial_lines)
        .filter_map(|line| serde_json::from_str(line).ok())
        .filter(|val: &serde_json::Value| val["event"] == "feature_flag_changed")
        .collect();
    assert_eq!(records.len(), 3, "{records:?}");

    assert_eq!(records[0]["caller_class"], "human_app");
    assert_eq!(records[0]["key"], "delta_rereview");
    assert_eq!(records[0]["old_value"], false);
    assert_eq!(records[0]["new_value"], true);
    assert!(records[0]["ts"].is_string() && records[0]["ts_epoch_s"].is_number());

    assert_eq!(records[1]["caller_class"], "coordinator");
    assert_eq!(records[1]["key"], "delta_rereview_ab_split");
    assert_eq!(records[1]["old_value"], true);
    assert_eq!(records[1]["new_value"], false);

    assert_eq!(records[2]["caller_class"], "terminal");
    assert_eq!(records[2]["action"], "unset");
    assert_eq!(records[2]["key"], "delta_rereview");
    assert_eq!(records[2]["old_value"], true);
    assert_eq!(records[2]["new_value"], false);
}
