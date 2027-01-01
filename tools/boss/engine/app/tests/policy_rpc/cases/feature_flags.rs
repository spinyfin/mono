use super::super::*;
use boss_feature_flags::test_support::{self, experiment};
use boss_feature_flags::{ApplicableDrivers, ExperimentFocus, ExperimentSpec, ExperimentState};
use boss_protocol::{CreateChoreInput, CreateProductInput};
use boss_work_db::WorkDbTestCreators;

const LOCAL_FLAG: &str = "local_plain_flag";
const LOCAL_EXPERIMENT: &str = "local_experiment";
const LOCAL_EXPERIMENT_SPLIT: &str = "local_experiment_ab_split";
const LOCAL_DRIVER: &str = "local_driver_experiment";
const LOCAL_DRIVER_SPLIT: &str = "local_driver_experiment_ab_split";

#[tokio::test]
async fn router_shadow_state_reaches_storage_at_startup_and_on_each_change() {
    let (state, _dir) = test_server_state();
    let sink = make_session_sink();
    let flag = boss_feature_flags::ROUTER_SHADOW_FLAG;
    let stored = || -> serde_json::Value {
        let raw = state.work_db.get_metadata("router_flags").unwrap().unwrap();
        serde_json::from_str::<serde_json::Value>(&raw).unwrap()[flag].clone()
    };
    assert_eq!(stored(), true);
    set(&state, &sink, "shadow-off", flag, false, Some("bossctl")).await;
    assert_eq!(stored(), false);
    engine_meta::handle_unset_feature_flag(
        dispatch(&state, &sink, "shadow-default"),
        FrontendRequest::UnsetFeatureFlag {
            name: flag.to_owned(),
            source: Some("bossctl".to_owned()),
        },
    )
    .await;
    assert_eq!(stored(), true);
}

#[tokio::test]
async fn bedrock_usage_capture_toggle_and_unset_reach_the_capture_reader() {
    let (state, _dir) = test_server_state();
    let sink = make_session_sink();
    let flag = boss_feature_flags::BEDROCK_USAGE_CAPTURE_FLAG;
    set(&state, &sink, "capture-off", flag, false, Some("bossctl")).await;
    assert_eq!(state.work_db.get_metadata(flag).unwrap().as_deref(), Some("false"));
    engine_meta::handle_unset_feature_flag(
        dispatch(&state, &sink, "capture-default"),
        FrontendRequest::UnsetFeatureFlag {
            name: flag.to_owned(),
            source: Some("bossctl".to_owned()),
        },
    )
    .await;
    assert_eq!(state.work_db.get_metadata(flag).unwrap().as_deref(), Some("true"));
}

#[tokio::test]
async fn reconcile_final_cost_capture_toggle_and_unset_reach_the_capture_reader() {
    let (state, _dir) = test_server_state();
    let sink = make_session_sink();
    let flag = boss_feature_flags::RECONCILE_FINAL_COST_CAPTURE_FLAG;
    assert_eq!(state.work_db.get_metadata(flag).unwrap().as_deref(), Some("true"));
    set(&state, &sink, "reconcile-capture-off", flag, false, Some("bossctl")).await;
    assert_eq!(state.work_db.get_metadata(flag).unwrap().as_deref(), Some("false"));
    engine_meta::handle_unset_feature_flag(
        dispatch(&state, &sink, "reconcile-capture-default"),
        FrontendRequest::UnsetFeatureFlag {
            name: flag.to_owned(),
            source: Some("bossctl".to_owned()),
        },
    )
    .await;
    assert_eq!(state.work_db.get_metadata(flag).unwrap().as_deref(), Some("true"));
}

#[tokio::test]
async fn agy_helium_default_flag_toggles_model_selection_at_runtime_and_loads_on_startup() {
    let _switch = boss_engine_driver::test_support::agy_helium_default_override(true);
    let (state, dir) = test_server_state();
    let sink = make_session_sink();
    let flag = boss_feature_flags::AGY_HELIUM_DEFAULT_FLAG;

    // Default ON: Helium for light/standard/review, Carbon for design/investigation.
    let flags = list(&state, &sink, "list-default").await;
    assert!(find(&flags, flag).enabled && find(&flags, flag).default_enabled);
    assert!(boss_engine_driver::agy_helium_default_enabled());
    let menu = boss_engine_driver::DriverRegistry::default()
        .require("agy")
        .unwrap()
        .descriptor()
        .model_menu;
    assert_eq!(menu.engine_default, "gemini-helium");
    assert_eq!(
        (menu.review_model_for_tier)(boss_protocol::ReviewModelTier::Balanced),
        "gemini-helium"
    );
    assert_eq!(
        (menu.default_model_for_level)(boss_protocol::EffortLevel::Small),
        "gemini-helium"
    );

    // Flip OFF at runtime: immediately restores Hydrogen (light) + Neon (standard/review).
    set(&state, &sink, "helium-off", flag, false, Some("bossctl")).await;
    assert!(!boss_engine_driver::agy_helium_default_enabled());
    let legacy_menu = boss_engine_driver::DriverRegistry::default()
        .require("agy")
        .unwrap()
        .descriptor()
        .model_menu;
    assert_eq!(legacy_menu.engine_default, "gemini-4-neon");
    assert_eq!(
        (legacy_menu.review_model_for_tier)(boss_protocol::ReviewModelTier::Balanced),
        "gemini-4-neon"
    );
    assert_eq!(
        (legacy_menu.default_model_for_level)(boss_protocol::EffortLevel::Small),
        "gemini-4-hydrogen"
    );
    assert_eq!(
        (legacy_menu.model_for_reasoning)(boss_protocol::ReasoningMode::Investigation),
        "gemini-4-carbon"
    );

    // Startup loads the persisted override from feature-flags.toml.
    boss_engine_driver::set_agy_helium_default_enabled(true);
    let cfg = Arc::new(RuntimeConfig::from_parts(
        boss_engine_runtime::config::WorkConfig::builder()
            .cwd(dir.path().to_path_buf())
            .db_path(state.work_db.path().to_path_buf())
            .build(),
        None,
    ));
    let _restarted = TestServer::from_config(
        cfg,
        ServerStateOverrides::builder()
            .work_db(WorkDb::open_existing(state.work_db.path().to_path_buf()).unwrap())
            .build(),
    );
    assert!(!boss_engine_driver::agy_helium_default_enabled());

    // Unset restores registry default (ON -> Helium).
    engine_meta::handle_unset_feature_flag(
        dispatch(&state, &sink, "helium-unset"),
        FrontendRequest::UnsetFeatureFlag {
            name: flag.to_owned(),
            source: Some("bossctl".to_owned()),
        },
    )
    .await;
    assert!(matches!(
        next_event(&sink, "helium-unset").await,
        FrontendEvent::FeatureFlagSet { enabled: true, .. }
    ));
    assert!(boss_engine_driver::agy_helium_default_enabled());
    assert_eq!(
        boss_engine_driver::DriverRegistry::default()
            .require("agy")
            .unwrap()
            .descriptor()
            .model_menu
            .engine_default,
        "gemini-helium"
    );
}

#[tokio::test]
async fn forwarded_card_decision_set_and_unset_reach_work_db() {
    let flag = boss_feature_flags::FORWARDED_CARD_DECISION_FLAG;
    let (state, _dir) = test_server_state();
    let sink = make_session_sink();
    assert_eq!(state.work_db.get_metadata(flag).unwrap().as_deref(), Some("true"));
    set(&state, &sink, "forwarded-card-off", flag, false, None).await;
    assert_eq!(state.work_db.get_metadata(flag).unwrap().as_deref(), Some("false"));
    engine_meta::handle_unset_feature_flag(
        dispatch(&state, &sink, "forwarded-card-default"),
        FrontendRequest::UnsetFeatureFlag {
            name: flag.into(),
            source: None,
        },
    )
    .await;
    assert!(matches!(
        next_event(&sink, "forwarded-card-default").await,
        FrontendEvent::FeatureFlagSet { enabled: true, .. }
    ));
    assert_eq!(state.work_db.get_metadata(flag).unwrap().as_deref(), Some("true"));
}

#[tokio::test]
async fn owner_question_placement_set_and_unset_reach_board_policy() {
    let flag = boss_feature_flags::OWNER_QUESTION_PLACEMENT_FLAG;
    let (state, _dir) = test_server_state();
    let sink = make_session_sink();
    set(&state, &sink, "owner-question-off", flag, false, None).await;
    assert_eq!(state.work_db.get_metadata(flag).unwrap().as_deref(), Some("false"));
    engine_meta::handle_unset_feature_flag(
        dispatch(&state, &sink, "owner-question-default"),
        FrontendRequest::UnsetFeatureFlag {
            name: flag.into(),
            source: None,
        },
    )
    .await;
    assert!(matches!(
        next_event(&sink, "owner-question-default").await,
        FrontendEvent::FeatureFlagSet { enabled: true, .. }
    ));
    assert_eq!(state.work_db.get_metadata(flag).unwrap().as_deref(), Some("true"));
}

#[tokio::test]
async fn forwarded_question_rewrites_set_and_unset_toggle_projected_cards() {
    let flag = boss_feature_flags::FORWARDED_QUESTION_REWRITES_FLAG;
    let (state, _dir) = test_server_state();
    assert_eq!(state.work_db.get_metadata(flag).unwrap().as_deref(), Some("true"));
    let product = state
        .work_db
        .create_product(
            CreateProductInput::builder()
                .name("Forwarded Cards")
                .repo_remote_url("https://github.com/acme/widget")
                .build(),
        )
        .unwrap();
    let task = state
        .work_db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(product.id.clone())
                .name("Storage cleanup")
                .build(),
        )
        .unwrap();
    {
        let conn = state.work_db.connect().unwrap();
        conn.execute(
            "INSERT INTO gatekeeper_events
             (id, work_item_id, product_id, execution_id, trigger_kind, original_payload_json,
              task_snapshot_updated_at, task_description_sha256, state, disposition, decision_summary, created_at)
             VALUES ('forward-event', ?1, ?2, 'worker', 'operator_question', '{}', '1', 'sha',
                     'resolved', 'forwarded', 'Internal audit reason', '1')",
            rusqlite::params![task.id, product.id],
        )
        .unwrap();
        let original = serde_json::to_string(&boss_protocol::OperatorQuestion {
            text: "Original question".into(),
            explanation: "Raw worker report".into(),
            answer_type: boss_protocol::OperatorAnswerType::YesNo,
        })
        .unwrap();
        conn.execute(
            "INSERT INTO operator_questions
             (id, work_item_id, execution_id, proposal_id, question_json, original_question_json,
              gatekeeper_event_id, status, created_at)
             VALUES ('oq_forward_flag', ?1, NULL, NULL, ?2, ?2, 'forward-event', 'open', '1')",
            rusqlite::params![task.id, original],
        )
        .unwrap();
        let detail = serde_json::json!({
            "resolution": {
                "outcome": "forward",
                "text": "Coordinator headline?",
                "explanation": "Context:\nCoordinator summary.\nRecommendation:\nYes."
            }
        });
        conn.execute(
            "INSERT INTO gatekeeper_actions
             (id, gatekeeper_event_id, action_kind, target_id, detail_json, created_at)
             VALUES ('forward-action', 'forward-event', 'forward_card', ?1, ?2, '2')",
            rusqlite::params![task.id, detail.to_string()],
        )
        .unwrap();
    }
    let metadata_changes = || -> i64 {
        state
            .work_db
            .connect()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM board_changes WHERE source = 'metadata'",
                [],
                |row| row.get(0),
            )
            .unwrap()
    };
    let projected = || {
        let (boss_protocol::WorkItem::Task(item) | boss_protocol::WorkItem::Chore(item)) =
            state.work_db.get_work_item(&task.id).unwrap()
        else {
            panic!("expected Task or Chore");
        };
        item.operator_question.unwrap()
    };

    assert_eq!(projected().text, "Coordinator headline?");
    assert!(projected().provenance.as_ref().unwrap().forwarded_rewrite);
    assert_eq!(
        state.work_db.list_operator_questions(&task.id).unwrap()[0]
            .question
            .text,
        "Coordinator headline?"
    );

    let sink = make_session_sink();
    let changes_before_off = metadata_changes();
    set(&state, &sink, "forward-off", flag, false, Some("bossctl")).await;
    assert_eq!(state.work_db.get_metadata(flag).unwrap().as_deref(), Some("false"));
    assert_eq!(metadata_changes(), changes_before_off + 1);
    assert_eq!(projected().text, "Original question");
    assert!(!projected().provenance.as_ref().unwrap().forwarded_rewrite);
    assert_eq!(
        state.work_db.list_operator_questions(&task.id).unwrap()[0]
            .question
            .text,
        "Original question"
    );

    let changes_before_unset = metadata_changes();
    engine_meta::handle_unset_feature_flag(
        dispatch(&state, &sink, "forward-default"),
        FrontendRequest::UnsetFeatureFlag {
            name: flag.into(),
            source: Some("bossctl".into()),
        },
    )
    .await;
    assert!(matches!(
        next_event(&sink, "forward-default").await,
        FrontendEvent::FeatureFlagSet { enabled: true, .. }
    ));
    assert_eq!(state.work_db.get_metadata(flag).unwrap().as_deref(), Some("true"));
    assert_eq!(metadata_changes(), changes_before_unset + 1);
    assert_eq!(projected().text, "Coordinator headline?");
    assert!(projected().provenance.as_ref().unwrap().forwarded_rewrite);
    assert_eq!(
        state.work_db.list_operator_questions(&task.id).unwrap()[0]
            .question
            .text,
        "Coordinator headline?"
    );
}

fn local_plain_state() -> (TestServer, tempfile::TempDir) {
    test_server_state_with_flag_registries(vec![test_support::flag(LOCAL_FLAG, false)], vec![])
}

fn local_experiment_state() -> (TestServer, tempfile::TempDir) {
    let mut flags = test_support::splitting_experiment_flags(LOCAL_EXPERIMENT, LOCAL_EXPERIMENT_SPLIT);
    flags.push(test_support::flag(LOCAL_FLAG, false));
    test_server_state_with_flag_registries(flags, vec![experiment(LOCAL_EXPERIMENT, None)])
}

fn local_driver_state() -> (TestServer, tempfile::TempDir) {
    let flags = test_support::splitting_experiment_flags(LOCAL_DRIVER, LOCAL_DRIVER_SPLIT);
    let spec = ExperimentSpec {
        focus: ExperimentFocus {
            applicable_drivers: ApplicableDrivers::Only(&["claude"]),
            ..experiment(LOCAL_DRIVER, None).focus
        },
        ..experiment(LOCAL_DRIVER, None)
    };
    test_server_state_with_flag_registries(flags, vec![spec])
}

pub(super) async fn next_event(sink: &Arc<SessionSink>, request_id: &str) -> FrontendEvent {
    let envelope = tokio::time::timeout(std::time::Duration::from_secs(10), sink.next())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(envelope.request_id.as_deref(), Some(request_id));
    envelope.payload
}

fn dispatch(state: &TestServer, sink: &Arc<SessionSink>, request_id: &str) -> Dispatch {
    state.dispatch_ctx(sink, "caller", request_id)
}

async fn set(state: &TestServer, sink: &Arc<SessionSink>, id: &str, name: &str, enabled: bool, source: Option<&str>) {
    engine_meta::handle_set_feature_flag(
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

async fn list(state: &TestServer, sink: &Arc<SessionSink>, id: &str) -> Vec<boss_protocol::FeatureFlagSnapshot> {
    engine_meta::handle_list_feature_flags(dispatch(state, sink, id), FrontendRequest::ListFeatureFlags).await;
    match next_event(sink, id).await {
        FrontendEvent::FeatureFlagsList { flags, experiments } => {
            assert_eq!(experiments.len(), state.feature_flags.experiment_specs().len());
            flags
        }
        other => panic!("expected feature_flags_list, got {other:?}"),
    }
}

fn find<'a>(flags: &'a [boss_protocol::FeatureFlagSnapshot], name: &str) -> &'a boss_protocol::FeatureFlagSnapshot {
    flags.iter().find(|flag| flag.name == name).unwrap()
}

#[tokio::test]
async fn review_guide_files_rule_set_and_unset_updates_storage_eligibility() {
    let (state, _dir) = test_server_state();
    let db = &state.work_db;
    let product = db
        .create_product(
            CreateProductInput::builder()
                .name("Guides")
                .repo_remote_url("https://github.com/acme/widget")
                .build(),
        )
        .unwrap();
    let task = db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(product.id)
                .name("Investigate code")
                .build(),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET kind = 'investigation' WHERE id = ?1", [&task.id])
        .unwrap();
    // With no file evidence, the default rule cannot call this doc-only.
    assert!(!db.review_guide_root_is_doc_only(&task.id).unwrap());
    let sink = make_session_sink();
    let name = boss_feature_flags::REVIEW_GUIDE_DOC_ONLY_FILES_FLAG;
    set(&state, &sink, "off", name, false, Some("bossctl")).await;
    assert!(db.review_guide_root_is_doc_only(&task.id).unwrap());
    assert!(db.review_guide_skip_source_capture(&task.id).unwrap());
    engine_meta::handle_unset_feature_flag(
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
    assert!(!db.review_guide_root_is_doc_only(&task.id).unwrap());
    assert!(!db.review_guide_skip_source_capture(&task.id).unwrap());
}

#[tokio::test]
async fn review_quota_hold_cli_switch_updates_dispatch_and_unset_restores_default() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = Arc::new(RuntimeConfig::from_parts(
        boss_engine_runtime::config::WorkConfig::builder()
            .cwd(dir.path().to_path_buf())
            .db_path(dir.path().join("state.db"))
            .enable_dispatch_ready_bus(true)
            .build(),
        None,
    ));
    let state = TestServer::from_config(cfg, ServerStateOverrides::default());
    let mut wakeups = state
        .execution_coordinator
        .event_bus()
        .subscribe(boss_event_bus::TopicFilter::kind(
            boss_event_bus::EventKind::DispatchReady,
        ));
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
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(1), wakeups.recv())
            .await
            .unwrap()
            .is_some()
    );
    state.work_db.check_provider_before_launch(&guide.id, "codex").unwrap();
    assert!(
        state
            .work_db
            .get_execution(&guide.id)
            .unwrap()
            .dispatch_wait_reason
            .is_none()
    );
    engine_meta::handle_unset_feature_flag(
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
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(1), wakeups.recv())
            .await
            .unwrap()
            .is_some()
    );
    assert!(state.work_db.check_provider_before_launch(&guide.id, "codex").is_err());
}

#[tokio::test]
async fn a_cli_set_is_seen_by_the_engine_reader_and_the_app_pane_listing() {
    let (state, _dir) = local_experiment_state();
    let sink = make_session_sink();
    let before = list(&state, &sink, "before").await;
    assert!(!find(&before, LOCAL_EXPERIMENT).enabled);
    assert!(!find(&before, LOCAL_EXPERIMENT).overridden);

    set(&state, &sink, "on", LOCAL_EXPERIMENT, true, Some("bossctl")).await;
    // The engine's own reader, which every flag consumer goes through.
    assert!(state.feature_flags.is_enabled(LOCAL_EXPERIMENT));
    // What the app's Feature Flags pane reads on its next refresh.
    let after = list(&state, &sink, "after").await;
    let flag = find(&after, LOCAL_EXPERIMENT);
    assert!(flag.enabled && flag.overridden && !flag.default_enabled);
    assert_eq!(flag.category, "experiments");
    // Consumers that react to the flag see it as they would from the app:
    // switching the experiment on starts a half-and-half split, and its
    // `_ab_split` flag then moves it to every family.
    assert_eq!(
        state.feature_flags.experiment_state(LOCAL_EXPERIMENT),
        ExperimentState::Split
    );
    set(&state, &sink, "all", LOCAL_EXPERIMENT_SPLIT, false, Some("bossctl")).await;
    assert_eq!(
        state.feature_flags.experiment_state(LOCAL_EXPERIMENT),
        ExperimentState::All
    );
    set(&state, &sink, "off", LOCAL_EXPERIMENT, false, None).await;
    assert_eq!(
        state.feature_flags.experiment_state(LOCAL_EXPERIMENT),
        ExperimentState::Off
    );
}

#[tokio::test]
async fn unset_returns_a_flag_to_its_default_and_persists() {
    let (state, _dir) = local_experiment_state();
    let sink = make_session_sink();
    set(&state, &sink, "on", LOCAL_EXPERIMENT, true, Some("bossctl")).await;
    engine_meta::handle_unset_feature_flag(
        dispatch(&state, &sink, "unset"),
        FrontendRequest::UnsetFeatureFlag {
            name: LOCAL_EXPERIMENT.to_owned(),
            source: Some("bossctl".to_owned()),
        },
    )
    .await;
    match next_event(&sink, "unset").await {
        FrontendEvent::FeatureFlagSet { name, enabled } => {
            assert_eq!((name.as_str(), enabled), (LOCAL_EXPERIMENT, false))
        }
        other => panic!("expected feature_flag_set, got {other:?}"),
    }
    assert!(!state.feature_flags.is_enabled(LOCAL_EXPERIMENT));
    let flags = list(&state, &sink, "list").await;
    assert!(!find(&flags, LOCAL_EXPERIMENT).overridden);
    let on_disk = std::fs::read_to_string(state.feature_flags.path()).unwrap();
    assert!(!on_disk.contains(LOCAL_EXPERIMENT), "{on_disk}");
}

#[tokio::test]
async fn setting_or_unsetting_an_unknown_flag_is_refused_without_changing_anything() {
    let (state, _dir) = test_server_state();
    let sink = make_session_sink();
    let flags_before = list(&state, &sink, "before").await;
    engine_meta::handle_set_feature_flag(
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
    engine_meta::handle_unset_feature_flag(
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
    use boss_feature_flags::{ExperimentLane, TOKEN_EXPERIMENTS_FLAG};

    const HOLDER: &str = "local_holder";
    const HELD: &str = "local_held";

    let mut flags = test_support::splitting_experiment_flags(HOLDER, "local_holder_ab_split");
    flags.extend([
        test_support::experiment_switch(HELD),
        test_support::experiment_split("local_held_ab_split"),
    ]);
    let (state, _dir) = test_server_state_with_flag_registries(
        flags,
        vec![
            experiment(HOLDER, Some(ExperimentLane::WorkerPrompt)),
            experiment(HELD, Some(ExperimentLane::WorkerPrompt)),
        ],
    );
    let sink = make_session_sink();
    set(&state, &sink, "master", TOKEN_EXPERIMENTS_FLAG, true, None).await;
    set(&state, &sink, "holder", HOLDER, true, None).await;
    set(&state, &sink, "held", HELD, true, None).await;

    engine_meta::handle_list_feature_flags(dispatch(&state, &sink, "list"), FrontendRequest::ListFeatureFlags).await;
    match next_event(&sink, "list").await {
        FrontendEvent::FeatureFlagsList { experiments, .. } => {
            let held = experiments
                .iter()
                .find(|entry| entry.key == HELD)
                .expect("local held experiment is listed");
            assert_eq!(held.state, "held");
            assert_eq!(held.held_by.as_deref(), Some(HOLDER));
            assert_eq!(held.state_label(), format!("held by {HOLDER}"));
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
    engine_meta::handle_unset_feature_flag(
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

#[tokio::test]
async fn short_window_pacing_flag_restores_unpaced_admission() {
    let (state, _dir) = test_server_state();
    let sink = make_session_sink();
    let name = boss_feature_flags::DRIVER_SHORT_WINDOW_PACING_FLAG;
    let flags = list(&state, &sink, "before").await;
    assert!(find(&flags, name).enabled && find(&flags, name).default_enabled);
    state
        .work_db
        .set_driver_traffic_split(boss_protocol::DriverTrafficSplit::new(0, 100, 0, 0))
        .unwrap();
    let observed = boss_engine_utils::epoch_time::now_epoch_secs();
    let snapshot = boss_protocol::DriverQuotaSnapshot {
        entries: vec![boss_protocol::DriverQuotaEntry {
            driver: "claude".into(),
            observed_at_epoch_s: observed,
            outcome: boss_protocol::DriverQuotaOutcome::Reading(boss_protocol::DriverQuotaReading::from_windows(
                vec![
                    boss_protocol::DriverQuotaLimit::builder()
                        .id("five_hour")
                        .label("Current session")
                        .applies_to_dispatch(true)
                        .used_percent(96.0)
                        .window(boss_protocol::DriverQuotaWindow::from_minutes(300))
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
    let before_off = state.work_db.driver_availability().unwrap();
    assert!(before_off.all_unavailable);
    assert!(
        before_off
            .pacing
            .iter()
            .any(|p| p.driver == "claude" && p.cap == Some(0))
    );
    assert!(
        state
            .work_db
            .driver_pacing_snapshot(observed)
            .unwrap()
            .iter()
            .any(|p| p.driver == "claude" && p.cap == Some(0))
    );
    set(&state, &sink, "off", name, false, Some("bossctl")).await;
    let while_off = state.work_db.driver_availability().unwrap();
    assert!(!while_off.all_unavailable);
    assert!(while_off.pacing.is_empty());
    assert!(state.work_db.driver_pacing_snapshot(observed).unwrap().is_empty());
    engine_meta::handle_unset_feature_flag(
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
    let after_unset = state.work_db.driver_availability().unwrap();
    assert!(after_unset.all_unavailable);
    assert!(
        after_unset
            .pacing
            .iter()
            .any(|p| p.driver == "claude" && p.cap == Some(0))
    );
    assert!(
        state
            .work_db
            .driver_pacing_snapshot(observed)
            .unwrap()
            .iter()
            .any(|p| p.driver == "claude" && p.cap == Some(0))
    );
}

fn cleanup_product(state: &TestServer) -> String {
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

async fn flag_cleanup(state: &TestServer, name: &str, keep: Option<bool>) -> FrontendEvent {
    let sink = make_session_sink();
    engine_meta::flag_cleanup::handle(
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
        let (state, _dir) = local_plain_state();
        let product = cleanup_product(&state);
        state.feature_flags.set(LOCAL_FLAG, enabled).unwrap();
        let event = flag_cleanup(&state, LOCAL_FLAG, None).await;
        assert!(matches!(event, FrontendEvent::FeatureFlagCleanup {
            suggested_enabled: Some(value), task_id: None, ..
        } if value == enabled));
        let event = flag_cleanup(&state, LOCAL_FLAG, Some(enabled)).await;
        let FrontendEvent::FeatureFlagCleanup { task_id: Some(id), .. } = event else {
            panic!("{event:?}")
        };
        let task = state
            .work_db
            .flag_cleanup_task(&product, LOCAL_FLAG, None)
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
            LOCAL_FLAG,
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
    let (state, _dir) = local_experiment_state();
    let product = cleanup_product(&state);
    state.feature_flags.set(LOCAL_EXPERIMENT, true).unwrap();
    let event = flag_cleanup(&state, LOCAL_EXPERIMENT_SPLIT, None).await;
    assert!(matches!(event, FrontendEvent::FeatureFlagCleanup {
        ref name, ref current_state, suggested_enabled: None, task_id: None, ..
    } if name == LOCAL_EXPERIMENT && current_state.contains("Split")));
    let first = flag_cleanup(&state, LOCAL_EXPERIMENT_SPLIT, Some(false)).await;
    let FrontendEvent::FeatureFlagCleanup {
        task_id: Some(first), ..
    } = first
    else {
        panic!("{first:?}")
    };
    let second = flag_cleanup(&state, LOCAL_EXPERIMENT, Some(true)).await;
    assert!(matches!(second, FrontendEvent::FeatureFlagCleanup { task_id: Some(id), .. } if id == first));
    let preview = flag_cleanup(&state, LOCAL_EXPERIMENT, None).await;
    assert!(matches!(preview, FrontendEvent::FeatureFlagCleanup { task_id: Some(id), .. } if id == first));
    let task = state
        .work_db
        .flag_cleanup_task(&product, LOCAL_EXPERIMENT, None)
        .unwrap()
        .unwrap();
    for required in [
        LOCAL_EXPERIMENT_SPLIT,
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
    let (state, _dir) = local_plain_state();
    assert!(matches!(
        flag_cleanup(&state, LOCAL_FLAG, Some(false)).await,
        FrontendEvent::WorkError { .. }
    ));
    cleanup_product(&state);
    assert!(matches!(
        flag_cleanup(&state, "unknown_flag", Some(false)).await,
        FrontendEvent::WorkError { .. }
    ));
    state.feature_flags.set(LOCAL_FLAG, true).unwrap();
    assert!(
        matches!(flag_cleanup(&state, LOCAL_FLAG, Some(false)).await, FrontendEvent::WorkError { message } if message.contains("state changed"))
    );
}

#[tokio::test]
async fn flag_cleanup_driver_scope_is_ambiguous_even_without_a_split() {
    let (state, _dir) = local_driver_state();
    cleanup_product(&state);
    state.feature_flags.set(LOCAL_DRIVER, true).unwrap();
    state.feature_flags.set(LOCAL_DRIVER_SPLIT, false).unwrap();
    assert!(matches!(
        flag_cleanup(&state, LOCAL_DRIVER, None).await,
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
                        LOCAL_FLAG,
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
            .flag_cleanup_task(&product, LOCAL_FLAG, None)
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
            .flag_cleanup_task(&product, LOCAL_FLAG, None)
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
    engine_meta::flag_cleanup::handle(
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

    // App-local engine lock recovery flag is also recognized and requires the
    // app-reported local setting.
    assert!(matches!(
        flag_cleanup(&state, "boss.engine.lockRecovery", None).await,
        FrontendEvent::WorkError { .. }
    ));
    engine_meta::flag_cleanup::handle(
        dispatch(&state, &sink, "cleanup-lock-recovery"),
        FrontendRequest::FeatureFlagCleanup {
            name: "boss.engine.lockRecovery".into(),
            keep_enabled: None,
            app_local_enabled: Some(false),
        },
    )
    .await;
    assert!(matches!(
        next_event(&sink, "cleanup-lock-recovery").await,
        FrontendEvent::FeatureFlagCleanup {
            suggested_enabled: Some(false),
            task_id: None,
            ..
        }
    ));
}

#[tokio::test]
async fn experiment_state_request_returns_the_complete_committed_pair() {
    let (state, _dir) = local_experiment_state();
    let sink = make_session_sink();
    for (mode, expected) in [
        ("off", (false, true)),
        ("split", (true, true)),
        ("all", (true, false)),
        ("off", (false, false)),
    ] {
        engine_meta::handle_set_experiment_state(
            dispatch(&state, &sink, mode),
            FrontendRequest::SetExperimentState {
                name: LOCAL_EXPERIMENT.into(),
                state: mode.into(),
            },
        )
        .await;
        let FrontendEvent::FeatureFlagsList { flags, .. } = next_event(&sink, mode).await else {
            panic!("expected committed flags snapshot");
        };
        assert_eq!(
            (
                find(&flags, LOCAL_EXPERIMENT).enabled,
                find(&flags, LOCAL_EXPERIMENT_SPLIT).enabled
            ),
            expected
        );
    }
}

#[tokio::test]
async fn split_prerequisite_resume_is_mirrored_at_startup_set_and_unset() {
    let (state, _dir) = test_server_state();
    let sink = make_session_sink();
    let name = boss_feature_flags::SPLIT_PREREQUISITE_RESUME_FLAG;
    assert_eq!(state.work_db.get_metadata(name).unwrap().as_deref(), Some("true"));
    set(&state, &sink, "off", name, false, Some("bossctl")).await;
    assert_eq!(state.work_db.get_metadata(name).unwrap().as_deref(), Some("false"));
    engine_meta::handle_unset_feature_flag(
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

#[tokio::test]
async fn merge_intent_scope_hold_veto_is_mirrored_at_startup_set_and_unset() {
    let (state, _dir) = test_server_state();
    let sink = make_session_sink();
    let name = boss_feature_flags::MERGE_INTENT_SCOPE_HOLD_VETO_FLAG;
    assert_eq!(state.work_db.get_metadata(name).unwrap().as_deref(), Some("true"));
    set(&state, &sink, "off", name, false, Some("bossctl")).await;
    assert_eq!(state.work_db.get_metadata(name).unwrap().as_deref(), Some("false"));
    engine_meta::handle_unset_feature_flag(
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

#[tokio::test]
async fn light_review_fallback_switch_is_listed_and_mirrored_on_set_and_unset() {
    let (state, _dir) = test_server_state();
    let sink = make_session_sink();
    let name = boss_feature_flags::LIGHT_REVIEW_AGY_FALLBACK_FLAG;
    let flags = list(&state, &sink, "before").await;
    assert!(find(&flags, name).enabled && find(&flags, name).default_enabled);
    set(&state, &sink, "off", name, false, Some("bossctl")).await;
    assert_eq!(state.work_db.get_metadata(name).unwrap().as_deref(), Some("false"));
    engine_meta::handle_unset_feature_flag(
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

#[tokio::test]
async fn list_surfaces_lower_bound_then_exact_state_since_across_rpc_and_engine_mutations() {
    let (state, _dir) = local_plain_state();
    let sink = make_session_sink();

    // Fresh flag: never changed, so state_since is a lower bound.
    let initial = list(&state, &sink, "initial").await;
    let flag = find(&initial, LOCAL_FLAG);
    assert!(!flag.enabled);
    let initial_since = flag
        .state_since_epoch_s
        .expect("list_feature_flags must include state_since_epoch_s");
    assert!(!flag.state_since_exact);

    // Changing through the RPC marks the timestamp exact.
    set(&state, &sink, "enable", LOCAL_FLAG, true, Some("bossctl")).await;
    let after_set = list(&state, &sink, "after-set").await;
    let flag = find(&after_set, LOCAL_FLAG);
    assert!(flag.enabled);
    let set_since = flag.state_since_epoch_s.unwrap();
    assert!(set_since >= initial_since);
    assert!(flag.state_since_exact);

    // Clearing the override back to default (false) also records an exact change.
    engine_meta::handle_unset_feature_flag(
        dispatch(&state, &sink, "unset"),
        FrontendRequest::UnsetFeatureFlag {
            name: LOCAL_FLAG.into(),
            source: Some("bossctl".into()),
        },
    )
    .await;
    assert!(matches!(
        next_event(&sink, "unset").await,
        FrontendEvent::FeatureFlagSet { enabled: false, .. }
    ));
    let after_unset = list(&state, &sink, "after-unset").await;
    let flag = find(&after_unset, LOCAL_FLAG);
    assert!(!flag.enabled);
    let unset_since = flag.state_since_epoch_s.unwrap();
    assert!(unset_since >= set_since);
    assert!(flag.state_since_exact);

    // Engine-side direct store mutation (bypassing the CLI/RPC) is recorded too.
    state.feature_flags.set(LOCAL_FLAG, true).unwrap();
    let after_engine = list(&state, &sink, "after-engine").await;
    let flag = find(&after_engine, LOCAL_FLAG);
    assert!(flag.enabled);
    assert!(flag.state_since_epoch_s.unwrap() >= unset_since);
    assert!(flag.state_since_exact);
}

#[tokio::test(flavor = "multi_thread")]
async fn set_and_unset_feature_flag_pushes_replica_to_connected_spoke() {
    use boss_protocol_spoke::{
        negotiate::{Contracts, feature},
        v1::{
            self, CommandResult, EnrollRequest, ResultCode, Stamp, command, enrollment_client::EnrollmentClient,
            record, spoke_frame, spoke_hub_client::SpokeHubClient,
        },
    };
    use rcgen::{
        BasicConstraints, CertificateParams, CertifiedIssuer, DnType, ExtendedKeyUsagePurpose, IsCa, KeyPair,
        KeyUsagePurpose, PKCS_ECDSA_P256_SHA256, SanType, string::Ia5String,
    };
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;
    use tokio::sync::mpsc;
    use tokio_stream::wrappers::ReceiverStream;
    use tonic::transport::{Certificate, ClientTlsConfig, Endpoint, Identity};

    let _ = rustls::crypto::ring::default_provider().install_default();
    let (state, dir) = test_server_state();
    state
        .work_db
        .set_host_transport("edge-1", boss_work_db::HostTransport::SpokeReady)
        .unwrap();

    // Generate a test server CA + hub certificate and bind a loopback hub.
    let credentials_dir = dir.path().join("hub-credentials");
    std::fs::create_dir(&credentials_dir).unwrap();
    std::fs::set_permissions(&credentials_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let cert_path = dir.path().join("hub.crt");
    let key_path = dir.path().join("hub.key");

    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    ca_params.distinguished_name.push(DnType::CommonName, "test server CA");
    let issuer = CertifiedIssuer::self_signed(ca_params, KeyPair::generate().unwrap()).unwrap();
    let server_key = KeyPair::generate().unwrap();
    let mut server_params = CertificateParams::default();
    server_params.subject_alt_names = vec![
        SanType::DnsName(Ia5String::try_from("localhost").unwrap()),
        SanType::IpAddress("127.0.0.1".parse().unwrap()),
    ];
    server_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    server_params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    let server_cert = server_params.signed_by(&server_key, &issuer).unwrap();
    std::fs::write(&cert_path, server_cert.pem()).unwrap();
    std::fs::write(&key_path, server_key.serialize_pem()).unwrap();
    let server_ca = Certificate::from_pem(issuer.pem());

    let hub_config = boss_engine_runtime::hub::HubConfig {
        listen: Some("127.0.0.1:0".into()),
        credentials_dir: Some(credentials_dir),
        tls_cert: Some(cert_path),
        tls_key: Some(key_path),
        hub_id: "hub".into(),
        authority_generation: "1".into(),
        spoke_hub_config: None,
    };
    let bound = boss_engine_runtime::hub::bind_hub_listener_sync(&hub_config, state.work_db.as_ref().clone())
        .unwrap()
        .expect("hub listener should bind");
    let addr = bound.local_addr;
    let stream = bound.stream.clone();
    let credentials = stream.credentials().clone();
    state.set_hub_stream(Some(stream.clone()));
    let serve_task = tokio::spawn(async move {
        let _ = bound.serve().await;
    });

    // Enroll edge-1 and connect a spoke peer that negotiates feature-flags/1.
    credentials.authorize_host("edge-1", "test").unwrap();
    let grant = credentials.issue_enrollment_token("edge-1", "job-1").unwrap();
    let spoke_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
    let csr_der = CertificateParams::default()
        .serialize_request(&spoke_key)
        .unwrap()
        .der()
        .to_vec();

    let anon_channel = Endpoint::from_shared(format!("https://127.0.0.1:{}", addr.port()))
        .unwrap()
        .tls_config(
            ClientTlsConfig::new()
                .ca_certificate(server_ca.clone())
                .domain_name("localhost"),
        )
        .unwrap()
        .connect()
        .await
        .unwrap();
    let cert = EnrollmentClient::new(anon_channel)
        .enroll(EnrollRequest {
            host_id: "edge-1".into(),
            job_id: "job-1".into(),
            request_id: "req-1".into(),
            token: grant.token.as_bytes().to_vec(),
            csr_der,
        })
        .await
        .unwrap()
        .into_inner();
    fn der_to_cert_pem(der: &[u8]) -> String {
        const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut b64 = String::with_capacity(der.len().div_ceil(3) * 4);
        for chunk in der.chunks(3) {
            let b0 = chunk[0] as u32;
            let b1 = *chunk.get(1).unwrap_or(&0) as u32;
            let b2 = *chunk.get(2).unwrap_or(&0) as u32;
            let triple = (b0 << 16) | (b1 << 8) | b2;
            b64.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
            b64.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
            b64.push(if chunk.len() > 1 {
                TABLE[((triple >> 6) & 0x3f) as usize] as char
            } else {
                '='
            });
            b64.push(if chunk.len() > 2 {
                TABLE[(triple & 0x3f) as usize] as char
            } else {
                '='
            });
        }
        let mut pem = String::from("-----BEGIN CERTIFICATE-----\n");
        for line in b64.as_bytes().chunks(64) {
            pem.push_str(std::str::from_utf8(line).unwrap());
            pem.push('\n');
        }
        pem.push_str("-----END CERTIFICATE-----\n");
        pem
    }

    let spoke_identity = Identity::from_pem(der_to_cert_pem(&cert.leaf_der), spoke_key.serialize_pem());
    let authed_channel = Endpoint::from_shared(format!("https://127.0.0.1:{}", addr.port()))
        .unwrap()
        .tls_config(
            ClientTlsConfig::new()
                .ca_certificate(server_ca)
                .domain_name("localhost")
                .identity(spoke_identity),
        )
        .unwrap()
        .connect()
        .await
        .unwrap();

    let mut features = Contracts::first_release().features;
    if !features
        .iter()
        .any(|f| f.name == feature::FEATURE_FLAGS && f.revision == 1)
    {
        features.push(v1::Feature {
            name: feature::FEATURE_FLAGS.into(),
            revision: 1,
        });
    }
    let (tx, rx) = mpsc::channel(8);
    tx.send(v1::SpokeFrame {
        body: Some(spoke_frame::Body::Hello(v1::Hello {
            host_id: "edge-1".into(),
            journal_id: "journal".into(),
            boot_id: "boot".into(),
            min_epoch: 1,
            max_epoch: 1,
            features,
            instance_nonce: vec![1; 16],
            first_retained: 1,
            ..Default::default()
        })),
    })
    .await
    .unwrap();
    let mut inbound = SpokeHubClient::new(authed_channel)
        .connect(ReceiverStream::new(rx))
        .await
        .unwrap()
        .into_inner();

    let welcome = match tokio::time::timeout(Duration::from_secs(5), inbound.message())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .body
    {
        Some(v1::hub_frame::Body::Welcome(welcome)) => welcome,
        other => panic!("expected welcome, got {other:?}"),
    };

    async fn next_command(
        inbound: &mut tonic::Streaming<v1::HubFrame>,
        tx: &mpsc::Sender<v1::SpokeFrame>,
    ) -> v1::Command {
        loop {
            let frame = tokio::time::timeout(Duration::from_secs(5), inbound.message())
                .await
                .expect("timed out waiting for FeatureFlags command on spoke")
                .unwrap()
                .expect("stream ended unexpectedly");
            match frame.body {
                Some(v1::hub_frame::Body::Pulse(pulse)) => {
                    let _ = tx
                        .send(v1::SpokeFrame {
                            body: Some(spoke_frame::Body::PulseReply(pulse)),
                        })
                        .await;
                }
                Some(v1::hub_frame::Body::RecordReceipt(_)) => {}
                Some(v1::hub_frame::Body::Command(cmd)) => return cmd,
                other => panic!("unexpected hub frame: {other:?}"),
            }
        }
    }

    async fn ack_ok(tx: &mpsc::Sender<v1::SpokeFrame>, command_journal_id: &str, cmd: &v1::Command, record_seq: u64) {
        tx.send(v1::SpokeFrame {
            body: Some(spoke_frame::Body::CommandReceipt(v1::Cursor {
                journal_id: command_journal_id.to_owned(),
                through: cmd.sequence,
            })),
        })
        .await
        .unwrap();
        tx.send(v1::SpokeFrame {
            body: Some(spoke_frame::Body::Record(v1::Record {
                sequence: record_seq,
                observed: Some(Stamp {
                    boot_id: "boot".into(),
                    wall_unix_ms: 1_700_000_000_000,
                    awake_ns: record_seq,
                    elapsed_ns: record_seq,
                }),
                body: Some(record::Body::Result(CommandResult {
                    command_id: cmd.command_id.clone(),
                    code: ResultCode::Ok.into(),
                    ..Default::default()
                })),
                ..Default::default()
            })),
        })
        .await
        .unwrap();
    }

    let sink = make_session_sink();
    let flag_name = boss_feature_flags::GITHUB_REPO_ADMIN_GUARD_FLAG;

    // 1. SetFeatureFlag -> false must push a FeatureFlags replica command.
    set(&state, &sink, "set-off", flag_name, false, Some("bossctl")).await;
    let set_cmd = next_command(&mut inbound, &tx).await;
    let Some(command::Body::FeatureFlags(set_flags)) = &set_cmd.body else {
        panic!(
            "expected FeatureFlags command after SetFeatureFlag, got {:?}",
            set_cmd.body
        );
    };
    let set_toml = String::from_utf8_lossy(&set_flags.toml);
    assert!(
        set_toml.contains("github_repo_admin_guard = false"),
        "expected disabled guard in pushed TOML, got: {set_toml:?}"
    );
    ack_ok(&tx, &welcome.command_journal_id, &set_cmd, 1).await;

    // 2. UnsetFeatureFlag must push an updated FeatureFlags replica command
    //    clearing the override so the spoke reverts to default (enabled).
    engine_meta::handle_unset_feature_flag(
        dispatch(&state, &sink, "unset"),
        FrontendRequest::UnsetFeatureFlag {
            name: flag_name.into(),
            source: Some("bossctl".into()),
        },
    )
    .await;
    assert!(matches!(
        next_event(&sink, "unset").await,
        FrontendEvent::FeatureFlagSet { enabled: true, .. }
    ));
    let unset_cmd = next_command(&mut inbound, &tx).await;
    let Some(command::Body::FeatureFlags(unset_flags)) = &unset_cmd.body else {
        panic!(
            "expected FeatureFlags command after UnsetFeatureFlag, got {:?}",
            unset_cmd.body
        );
    };
    assert!(
        unset_flags.generation > set_flags.generation,
        "unset generation {} must advance past set generation {}",
        unset_flags.generation,
        set_flags.generation
    );
    let unset_toml = String::from_utf8_lossy(&unset_flags.toml);
    assert!(
        !unset_toml.contains("github_repo_admin_guard"),
        "expected cleared guard override in pushed TOML, got: {unset_toml:?}"
    );
    ack_ok(&tx, &welcome.command_journal_id, &unset_cmd, 2).await;

    drop(tx);
    serve_task.abort();
    let _ = serve_task.await;
}

#[tokio::test]
async fn flag_changes_record_audit_entries_with_caller_class_key_values_and_time() {
    const AUDIT_FLAG: &str = "local_audit_flag";
    const AUDIT_FLAG_SECOND: &str = "local_audit_flag_second";

    let audit_path = boss_engine_runtime::audit::default_audit_log_path().unwrap();
    let (state, _dir) = test_server_state_with_flag_registries(
        vec![
            test_support::flag(AUDIT_FLAG, false),
            test_support::flag(AUDIT_FLAG_SECOND, true),
        ],
        vec![],
    );
    let sink = make_session_sink();
    let self_pid = std::process::id() as libc::pid_t;

    let dispatch_with_pid = |id: &str| state.dispatch_ctx_with_peer(&sink, "caller", id, Some(self_pid));

    // 1. Human app caller.
    state.set_app_pid(self_pid);
    engine_meta::handle_set_feature_flag(
        dispatch_with_pid("app-set"),
        FrontendRequest::SetFeatureFlag {
            name: AUDIT_FLAG.to_owned(),
            enabled: true,
            source: None,
        },
    )
    .await;
    let _ = next_event(&sink, "app-set").await;

    // 2. Interactive coordinator caller.
    state.set_boss_pid(self_pid);
    engine_meta::handle_set_feature_flag(
        dispatch_with_pid("coord-set"),
        FrontendRequest::SetFeatureFlag {
            name: AUDIT_FLAG_SECOND.to_owned(),
            enabled: false,
            source: Some("bossctl".to_owned()),
        },
    )
    .await;
    let _ = next_event(&sink, "coord-set").await;

    // 3. Terminal caller (not app, not coordinator).
    state.clear_boss_pid();
    state.set_app_pid(i32::MAX);
    engine_meta::handle_unset_feature_flag(
        dispatch_with_pid("term-unset"),
        FrontendRequest::UnsetFeatureFlag {
            name: AUDIT_FLAG.to_owned(),
            source: Some("bossctl".to_owned()),
        },
    )
    .await;
    let _ = next_event(&sink, "term-unset").await;

    // The audit log is shared by every test in this binary, so select this
    // test's records by its private flag names before asserting count/values.
    let content = std::fs::read_to_string(&audit_path).unwrap();
    let records: Vec<serde_json::Value> = content
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .filter(|val: &serde_json::Value| {
            val["event"] == "feature_flag_changed" && (val["key"] == AUDIT_FLAG || val["key"] == AUDIT_FLAG_SECOND)
        })
        .collect();
    assert_eq!(records.len(), 3, "{records:?}");

    let app = records
        .iter()
        .find(|record| record["key"] == AUDIT_FLAG && record["action"] == "set")
        .unwrap();
    assert_eq!(app["caller_class"], "human_app");
    assert_eq!(app["old_value"], false);
    assert_eq!(app["new_value"], true);
    assert!(app["ts"].is_string() && app["ts_epoch_s"].is_number());

    let coordinator = records
        .iter()
        .find(|record| record["key"] == AUDIT_FLAG_SECOND)
        .unwrap();
    assert_eq!(coordinator["caller_class"], "coordinator");
    assert_eq!(coordinator["old_value"], true);
    assert_eq!(coordinator["new_value"], false);

    let terminal = records
        .iter()
        .find(|record| record["key"] == AUDIT_FLAG && record["action"] == "unset")
        .unwrap();
    assert_eq!(terminal["caller_class"], "terminal");
    assert_eq!(terminal["old_value"], true);
    assert_eq!(terminal["new_value"], false);
}

#[tokio::test]
async fn allocation_changes_record_audit_entries_with_caller_class_and_values() {
    let audit_path = boss_engine_runtime::audit::default_audit_log_path().unwrap();
    let (state, _dir) = test_server_state();
    let sink = make_session_sink();
    let self_pid = std::process::id() as libc::pid_t;
    state.clear_boss_pid();
    state.set_app_pid(self_pid);

    let dispatch_with_pid = |id: &str| state.dispatch_ctx_with_peer(&sink, "caller", id, Some(self_pid));

    let before_split = state.work_db.get_driver_traffic_split().unwrap();
    let split = boss_protocol::DriverTrafficSplit {
        kiro: 85,
        ..boss_protocol::DriverTrafficSplit::with_agy_3p(1, 2, 3, 4, 5)
    };
    engine_meta::handle_set_driver_traffic_split(
        dispatch_with_pid("audit-driver-split"),
        FrontendRequest::SetDriverTrafficSplit { split },
    )
    .await;
    match next_event(&sink, "audit-driver-split").await {
        FrontendEvent::DriverTrafficSplitResult { split: applied, .. } => assert_eq!(applied, split),
        other => panic!("expected driver traffic split result, got {other:?}"),
    }

    let before_percentage = state.work_db.get_codex_sol_percentage().unwrap();
    engine_meta::handle_codex_sol_percentage(
        dispatch_with_pid("audit-codex-sol"),
        FrontendRequest::SetCodexSolPercentage { percentage: 37 },
    )
    .await;
    match next_event(&sink, "audit-codex-sol").await {
        FrontendEvent::CodexSolPercentage { percentage } => assert_eq!(percentage, 37),
        other => panic!("expected Codex Sol percentage, got {other:?}"),
    }

    // Select by this test's request ids: the log is shared by the whole binary.
    let content = std::fs::read_to_string(&audit_path).unwrap();
    let records: Vec<serde_json::Value> = content
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .filter(|val: &serde_json::Value| {
            (val["event"] == "driver_traffic_split_changed" && val["request_id"] == "audit-driver-split")
                || (val["event"] == "codex_sol_percentage_changed" && val["request_id"] == "audit-codex-sol")
        })
        .collect();
    assert_eq!(records.len(), 2, "{records:?}");

    let split_record = records
        .iter()
        .find(|record| record["event"] == "driver_traffic_split_changed")
        .unwrap();
    assert_eq!(split_record["caller_class"], "human_app");
    assert_eq!(split_record["setting"], "driver_traffic_split");
    assert_eq!(split_record["old_value"], serde_json::to_value(before_split).unwrap());
    assert_eq!(split_record["new_value"], serde_json::to_value(split).unwrap());
    assert!(split_record["ts"].is_string() && split_record["ts_epoch_s"].is_number());

    let sol_record = records
        .iter()
        .find(|record| record["event"] == "codex_sol_percentage_changed")
        .unwrap();
    assert_eq!(sol_record["caller_class"], "human_app");
    assert_eq!(sol_record["setting"], "codex_sol_percentage");
    assert_eq!(sol_record["old_value"], before_percentage);
    assert_eq!(sol_record["new_value"], 37);
    assert!(sol_record["ts"].is_string() && sol_record["ts_epoch_s"].is_number());
}

#[tokio::test]
async fn agy_credit_switch_changes_dispatch_and_unset_restores_default() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = Arc::new(RuntimeConfig::from_parts(
        boss_engine_runtime::config::WorkConfig::builder()
            .cwd(dir.path().to_path_buf())
            .db_path(dir.path().join("state.db"))
            .enable_dispatch_ready_bus(true)
            .build(),
        None,
    ));
    let state = TestServer::from_config(cfg, ServerStateOverrides::default());
    let sink = make_session_sink();
    let name = boss_feature_flags::AGY_CREDIT_AWARE_FLAG;
    let flags = list(&state, &sink, "before").await;
    assert!(find(&flags, name).enabled && find(&flags, name).default_enabled);
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let mut reading = boss_protocol::DriverQuotaReading::from_windows(
        vec![
            boss_protocol::DriverQuotaLimit::builder()
                .id("3p-weekly")
                .label("weekly")
                .applies_to_dispatch(true)
                .used_percent(100.0)
                .window(boss_protocol::DriverQuotaWindow::Weekly)
                .resets_at_epoch_s(now + 3600)
                .source("fixture")
                .build(),
        ],
        0,
    );
    reading.credits = Some(boss_protocol::DriverCreditState {
        codex: None,
        enabled: Some(true),
        remaining_credits: Some(20000),
        claude: None,
    });
    state
        .work_db
        .record_quota_snapshot(
            &boss_protocol::DriverQuotaSnapshot {
                entries: vec![boss_protocol::DriverQuotaEntry {
                    driver: "agy-3p".into(),
                    observed_at_epoch_s: now,
                    outcome: boss_protocol::DriverQuotaOutcome::Reading(reading),
                }],
                ..Default::default()
            },
            now,
        )
        .unwrap();
    assert!(state.work_db.driver_availability().unwrap().blocked.is_empty());
    set(&state, &sink, "off", name, false, Some("bossctl")).await;
    assert!(
        state
            .work_db
            .driver_availability()
            .unwrap()
            .blocked
            .iter()
            .any(|b| b.driver == "agy-3p")
    );
    engine_meta::handle_unset_feature_flag(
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
    assert!(state.work_db.driver_availability().unwrap().blocked.is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn opencode_text_progress_batching_switch_reaches_an_existing_session() {
    let _switch = boss_engine_driver::test_support::opencode_text_progress_batching_override(true);
    use boss_engine_driver::{AgentDriver, ProgressSessionConfig};

    let (state, _dir) = test_server_state();
    let sink = make_session_sink();
    let flag = boss_feature_flags::OPENCODE_TEXT_PROGRESS_BATCHING_FLAG;
    let driver = boss_engine_driver::OpencodeBedrockDriver::new();
    let mut session = driver.progress_session(&ProgressSessionConfig::default()).unwrap();
    let record = |dir: &str, frame: serde_json::Value| {
        serde_json::json!({
            "seq": 1,
            "ts_ms": 1000,
            "dir": dir,
            "line": frame.to_string(),
        })
    };
    session
        .normalize_progress_events(&record(
            "to_agent",
            serde_json::json!({"id": 1, "method": "session/new", "params": {"cwd": "/workspace"}}),
        ))
        .unwrap();
    session
        .normalize_progress_events(&record(
            "from_agent",
            serde_json::json!({"id": 1, "result": {"sessionId": "root"}}),
        ))
        .unwrap();
    let chunk = || {
        record(
            "from_agent",
            serde_json::json!({
                "method": "session/update",
                "params": {
                    "sessionId": "root",
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": {"type": "text", "text": "progress"}
                    }
                }
            }),
        )
    };

    // Default on: an immediate follow-up heartbeat is coalesced.
    assert_eq!(session.normalize_progress_events(&chunk()).unwrap().len(), 1);
    assert!(session.normalize_progress_events(&chunk()).unwrap().is_empty());

    // Explicitly disabling the flag reaches the already-created session now.
    set(&state, &sink, "batching-off", flag, false, Some("bossctl")).await;
    assert_eq!(session.normalize_progress_events(&chunk()).unwrap().len(), 1);
    assert_eq!(session.normalize_progress_events(&chunk()).unwrap().len(), 1);

    // Unsetting restores the default-on behaviour on that same session.
    engine_meta::handle_unset_feature_flag(
        dispatch(&state, &sink, "batching-default"),
        FrontendRequest::UnsetFeatureFlag {
            name: flag.to_owned(),
            source: Some("bossctl".to_owned()),
        },
    )
    .await;
    assert!(matches!(
        next_event(&sink, "batching-default").await,
        FrontendEvent::FeatureFlagSet { enabled: true, .. }
    ));
    let _ = session.normalize_progress_events(&chunk()).unwrap();
    assert!(session.normalize_progress_events(&chunk()).unwrap().is_empty());
}

const LOCAL_DECISION_SWITCH: &str = "local_decision_switch";

fn local_cleanup_state() -> (TestServer, tempfile::TempDir) {
    test_server_state_with_flag_registries(
        vec![
            test_support::flag("auto_flag_cleanup", true),
            test_support::flag("activity_events", true),
            test_support::flag("editorial_controls", true),
            test_support::flag("agent_bazel_config", true),
            test_support::flag(LOCAL_FLAG, true),
        ],
        vec![],
    )
}

fn local_decision_state() -> (TestServer, tempfile::TempDir) {
    test_server_state_with_flag_registries(vec![test_support::flag(LOCAL_DECISION_SWITCH, true)], vec![])
}

fn decision_switch(added_on: boss_feature_flags::FlagDate) -> boss_feature_flags::KillSwitch {
    boss_feature_flags::KillSwitch {
        name: LOCAL_DECISION_SWITCH,
        category: "completion",
        description: "local decision fixture",
        default_enabled: true,
        capability_id: None,
        added_on,
    }
}

#[tokio::test]
async fn auto_cleanup_sweep_files_one_batch_and_honours_the_pause_switch() {
    let (state, _dir) = local_cleanup_state();
    let product = cleanup_product(&state);
    let now = boss_engine_utils::epoch_time::now_epoch_secs();

    engine_meta::run_auto_flag_cleanup_sweep(&state, now + 7 * 86_400).await;

    let tasks = state.work_db.list_tasks(&product, None, None, false).unwrap();
    let cleanup: Vec<_> = tasks
        .iter()
        .filter(|task| {
            task.created_via
                .starts_with(boss_protocol::CREATED_VIA_FLAG_CLEANUP_PREFIX)
        })
        .collect();
    assert_eq!(cleanup.len(), 1, "{cleanup:#?}");
    let task = cleanup[0];
    assert!(task.created_via.ends_with("activity_events"), "{}", task.created_via);
    assert!(task.description.contains("activity_events"));
    assert!(task.description.contains("on since at least"));
    assert!(!task.created_via.contains("editorial_controls"));
    assert!(!task.created_via.contains("agent_bazel_config"));
    assert!(!task.created_via.contains(LOCAL_FLAG));

    // The same expired set does not file a second chore.
    engine_meta::run_auto_flag_cleanup_sweep(&state, now + 7 * 86_400).await;
    let tasks = state.work_db.list_tasks(&product, None, None, false).unwrap();
    assert_eq!(
        tasks
            .iter()
            .filter(|task| {
                task.created_via
                    .starts_with(boss_protocol::CREATED_VIA_FLAG_CLEANUP_PREFIX)
            })
            .count(),
        1
    );

    // The pause switch stops new automatic cleanup work.
    state.feature_flags.set("auto_flag_cleanup", false).unwrap();
    engine_meta::run_auto_flag_cleanup_sweep(&state, now + 14 * 86_400).await;
    let tasks = state.work_db.list_tasks(&product, None, None, false).unwrap();
    assert_eq!(
        tasks
            .iter()
            .filter(|task| {
                task.created_via
                    .starts_with(boss_protocol::CREATED_VIA_FLAG_CLEANUP_PREFIX)
            })
            .count(),
        1
    );
}

#[tokio::test]
async fn decision_chore_requires_a_long_off_period_and_age_and_files_once_per_switch_off() {
    let (state, _dir) = local_decision_state();
    cleanup_product(&state);
    state.feature_flags.set(LOCAL_DECISION_SWITCH, false).unwrap();
    let settings_before = state.feature_flags.toml_bytes().unwrap();
    let real_now = boss_engine_utils::epoch_time::now_epoch_secs();
    let old = boss_feature_flags::flag_date_from_epoch_s(real_now - 60 * 86_400);

    // Six days off is too short.
    assert!(
        engine_meta::run_flag_cleanup_decision_sweep(&state, real_now + 6 * 86_400, &[decision_switch(old)]).is_empty()
    );
    // Eight days off but only a few days past added_on is too young.
    let young = boss_feature_flags::flag_date_from_epoch_s(real_now);
    assert!(
        engine_meta::run_flag_cleanup_decision_sweep(&state, real_now + 8 * 86_400, &[decision_switch(young)])
            .is_empty()
    );

    let now = real_now + 8 * 86_400;
    let first = engine_meta::run_flag_cleanup_decision_sweep(&state, now, &[decision_switch(old)]);
    assert_eq!(first.len(), 1);
    let again = engine_meta::run_flag_cleanup_decision_sweep(&state, now, &[decision_switch(old)]);
    assert!(again.is_empty(), "the same off period must not file a second chore");

    // No saved setting changed while filing the chore.
    assert_eq!(state.feature_flags.toml_bytes().unwrap(), settings_before);
    let tasks = state
        .work_db
        .list_tasks(&state.work_db.list_products().unwrap()[0].id, None, None, false)
        .unwrap();
    let task = tasks
        .iter()
        .find(|task| task.created_via.starts_with("feature-flag-decision:"))
        .unwrap();
    let task = state.work_db.get_task_including_deleted(&task.id).unwrap().unwrap();
    assert!(task.human_driven);
    assert!(!task.autostart);
    assert!(task.name.contains("Decide the future"));
    assert!(task.description.contains("Keep it as a `LastingOption`"));
    assert!(task.description.contains("Remove it as `off`"));
    assert!(task.description.contains("Fix it and turn it back on"));
}

#[tokio::test]
async fn auto_cleanup_sweep_holds_legacy_teardown_until_on_switches_drain() {
    let (state, _dir) = local_cleanup_state();
    let product = cleanup_product(&state);
    let teardown = state
        .work_db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(product.clone())
                .name("Delete legacy generated_flags mechanism and &str FlagQuery after sweep drain, and time builds")
                .autostart(true)
                .build(),
        )
        .unwrap();
    assert!(!teardown.autostart, "held at creation, before the first sweep");

    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    engine_meta::run_auto_flag_cleanup_sweep(&state, now + 7 * 86_400).await;

    let held = state.work_db.flag_cleanup_teardown_task(&product).unwrap().unwrap();
    assert!(!held.autostart, "first observation stamps autostart false");
    let cleanups: Vec<_> = state
        .work_db
        .flag_cleanup_tasks(&product)
        .unwrap()
        .into_iter()
        .filter(|task| task.id != held.id)
        .collect();
    assert_eq!(cleanups.len(), 1, "{cleanups:#?}");
    let prereqs: Vec<_> = state
        .work_db
        .list_dependencies(boss_protocol::ListDependenciesInput {
            work_item: held.id.clone(),
            direction: Some(boss_protocol::DependencyDirection::Prereqs),
        })
        .unwrap()
        .prerequisites
        .into_iter()
        .map(|edge| edge.prerequisite_id)
        .collect();
    assert_eq!(prereqs, vec![cleanups[0].id.clone()]);

    state.feature_flags.set("activity_events", false).unwrap();
    engine_meta::run_auto_flag_cleanup_sweep(&state, now + 8 * 86_400).await;
    let still_held = state.work_db.flag_cleanup_teardown_task(&product).unwrap().unwrap();
    assert!(!still_held.autostart, "an open legacy cleanup still holds teardown");

    state
        .work_db
        .update_work_item(
            &cleanups[0].id,
            boss_protocol::WorkItemPatch::builder().status("done").build(),
        )
        .unwrap();
    engine_meta::run_auto_flag_cleanup_sweep(&state, now + 9 * 86_400).await;
    let released = state.work_db.flag_cleanup_teardown_task(&product).unwrap().unwrap();
    assert!(released.autostart);
    state
        .work_db
        .update_work_item(
            &released.id,
            boss_protocol::WorkItemPatch::builder().autostart(false).build(),
        )
        .unwrap();
    engine_meta::run_auto_flag_cleanup_sweep(&state, now + 10 * 86_400).await;
    assert!(
        !state
            .work_db
            .flag_cleanup_teardown_task(&product)
            .unwrap()
            .unwrap()
            .autostart,
        "owner pause survives subsequent sweeps"
    );
}
