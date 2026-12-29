use super::super::engine_meta::{handle_get_engine_pool_config, handle_get_settings, handle_set_setting};
use super::super::*;
use boss_protocol::SelectedProductState;

/// The read the app sends after a `resync_required` to recover the
/// registration-time `engine_pool_config` push. It must answer the caller's
/// request id with the server's configured sizes and model, and unlike
/// `RegisterAppSession` it must not register a session.
#[tokio::test]
async fn get_engine_pool_config_replies_correlated_with_server_config() {
    let (state, _dir) = test_server_state();
    let sink = make_session_sink();
    let dispatch = state.dispatch_ctx(&sink, "session-reader", "req-pool-1");

    handle_get_engine_pool_config(dispatch, FrontendRequest::GetEnginePoolConfig).await;

    sink.close();
    let envelope = sink.next().await.expect("handler must send a response");
    assert!(sink.next().await.is_none(), "handler must send exactly one response");
    assert_eq!(envelope.request_id.as_deref(), Some("req-pool-1"));
    let FrontendEvent::EnginePoolConfig {
        worker_slots,
        automation_slots,
        review_slots,
        coordinator_model,
        coordinator_effort,
        coordinators,
    } = envelope.payload
    else {
        panic!("expected EnginePoolConfig, got {:?}", envelope.payload);
    };
    assert_eq!(worker_slots, state.worker_pool_size);
    assert_eq!(automation_slots, state.automation_pool_size);
    assert_eq!(review_slots, state.review_pool_size);
    assert_eq!(coordinator_model, state.coordinator.model);
    assert_eq!(coordinator_effort.as_deref(), Some("default"));
    let coordinators = coordinators.expect("coordinators snapshot present");
    assert_eq!(coordinators.interactive.model, "opus");
    assert_eq!(coordinators.interactive.effort, "default");
    assert_eq!(coordinators.background.model, "opus");
    assert_eq!(coordinators.background.effort, "medium");
    assert_eq!(
        state.selected_product_state().await,
        SelectedProductState::AppNotConnected,
        "a read must not register an app session",
    );
}

#[tokio::test]
async fn set_setting_validates_persists_pushes_pool_config_and_never_restarts_interactive() {
    let (state, _dir) = test_server_state();
    // Seed a created interactive coordinator record on opus/default.
    state
        .work_db
        .record_coordinator_tmux_spawn_intent_with_backend_and_effort(
            "boss-coordinator",
            "tok-live",
            ("opus", None),
            None,
            boss_protocol::CoordinatorBackend::Chat,
            (Some("gen-1"), None, Some("first_creation")),
        )
        .unwrap();
    assert!(
        state
            .work_db
            .record_coordinator_tmux_session_created("tok-live")
            .unwrap()
    );

    // Register an app session so we can observe pushed EnginePoolConfig updates.
    let app_sink = make_session_sink();
    state.register_app_session("session-app".into(), app_sink.clone()).await;

    // 1. Valid string setting update succeeds, persists, pushes EnginePoolConfig,
    //    and leaves the running interactive record untouched (restart_pending = true).
    let req_sink = make_session_sink();
    handle_set_setting(
        state.dispatch_ctx(&req_sink, "session-app", "req-set-1"),
        FrontendRequest::SetSetting {
            key: "coordinator.model".into(),
            enabled: None,
            value: Some("sonnet".into()),
            int_value: None,
        },
    )
    .await;
    req_sink.close();
    let reply = req_sink.next().await.expect("SettingSet reply");
    match reply.payload {
        FrontendEvent::SettingSet {
            key,
            enabled,
            value,
            int_value,
            coordinators,
        } => {
            assert_eq!(key, "coordinator.model");
            assert!(!enabled);
            assert_eq!(value.as_deref(), Some("sonnet"));
            assert_eq!(int_value, None);
            let coords = coordinators.expect("coordinators snapshot");
            assert_eq!(coords.interactive.model, "sonnet");
            assert_eq!(coords.interactive.running_model.as_deref(), Some("opus"));
            assert!(coords.interactive.restart_pending);
        }
        other => panic!("expected SettingSet, got {other:?}"),
    }
    // Interactive session must NOT have been restarted or mutated.
    assert_eq!(
        state.work_db.coordinator_tmux_record().unwrap().unwrap().spawn_token,
        "tok-live"
    );
    // Registered app session received the pushed EnginePoolConfig.
    let pushed = app_sink.next().await.expect("pushed EnginePoolConfig");
    match pushed.payload {
        FrontendEvent::EnginePoolConfig {
            coordinator_model,
            coordinators,
            ..
        } => {
            assert_eq!(coordinator_model, "sonnet");
            assert!(coordinators.unwrap().interactive.restart_pending);
        }
        other => panic!("expected EnginePoolConfig push, got {other:?}"),
    }

    // 2. Rejected model value (non-Claude) returns WorkError and leaves state unchanged.
    let err_sink = make_session_sink();
    handle_set_setting(
        state.dispatch_ctx(&err_sink, "session-app", "req-set-bad"),
        FrontendRequest::SetSetting {
            key: "coordinator.model".into(),
            enabled: None,
            value: Some("gpt-5".into()),
            int_value: None,
        },
    )
    .await;
    err_sink.close();
    let err_reply = err_sink.next().await.expect("error reply");
    assert!(matches!(err_reply.payload, FrontendEvent::WorkError { .. }));
    assert_eq!(
        state.settings.get_string("coordinator.model").as_deref(),
        Some("sonnet")
    );

    // 3. GetSettings returns string_settings and coordinators.
    let list_sink = make_session_sink();
    handle_get_settings(
        state.dispatch_ctx(&list_sink, "session-app", "req-list-1"),
        FrontendRequest::GetSettings,
    )
    .await;
    list_sink.close();
    let list_reply = list_sink.next().await.expect("SettingsList reply");
    match list_reply.payload {
        FrontendEvent::SettingsList {
            string_settings,
            int_settings,
            coordinators,
            ..
        } => {
            assert_eq!(
                string_settings.len(),
                boss_engine_runtime::settings::STRING_REGISTRY.len()
            );
            assert!(
                string_settings
                    .iter()
                    .any(|s| s.key == "coordinator.model" && s.value == "sonnet")
            );
            assert!(
                string_settings
                    .iter()
                    .any(|s| s.key == "coordinator.driver" && s.value == "claude")
            );
            assert_eq!(int_settings.len(), boss_engine_runtime::settings::INT_REGISTRY.len());
            let inactivity_spec = boss_engine_runtime::settings::INT_REGISTRY
                .iter()
                .find(|spec| spec.key == boss_engine_runtime::settings::COORDINATOR_THREAD_INACTIVITY_HOURS_SETTING)
                .expect("inactivity spec");
            assert!(int_settings.iter().any(|s| {
                s.key == inactivity_spec.key
                    && s.default_value == inactivity_spec.default
                    && s.value == inactivity_spec.default
                    && s.min == inactivity_spec.min
                    && s.max == inactivity_spec.max
            }));
            let retention_spec = boss_engine_runtime::settings::INT_REGISTRY
                .iter()
                .find(|spec| spec.key == boss_engine_runtime::settings::COORDINATOR_HISTORY_RETENTION_DAYS_SETTING)
                .expect("retention spec");
            assert!(int_settings.iter().any(|s| {
                s.key == retention_spec.key
                    && s.default_value == retention_spec.default
                    && s.value == retention_spec.default
                    && s.min == retention_spec.min
                    && s.max == retention_spec.max
            }));
            let coords = coordinators.expect("coordinators snapshot");
            assert_eq!(coords.interactive.model, "sonnet");
        }
        other => panic!("expected SettingsList, got {other:?}"),
    }
}

#[tokio::test]
async fn set_setting_int_validates_persists_and_rejects_mismatched_payloads() {
    let (state, _dir) = test_server_state();
    let key = boss_engine_runtime::settings::COORDINATOR_THREAD_INACTIVITY_HOURS_SETTING;

    // 1. Valid integer update persists and echoes int_value.
    let ok_sink = make_session_sink();
    handle_set_setting(
        state.dispatch_ctx(&ok_sink, "session-app", "req-int-ok"),
        FrontendRequest::SetSetting {
            key: key.into(),
            enabled: None,
            value: None,
            int_value: Some(48),
        },
    )
    .await;
    ok_sink.close();
    match ok_sink.next().await.expect("SettingSet reply").payload {
        FrontendEvent::SettingSet {
            key: echoed_key,
            enabled,
            value,
            int_value,
            ..
        } => {
            assert_eq!(echoed_key, key);
            assert!(!enabled);
            assert_eq!(value, None);
            assert_eq!(int_value, Some(48));
        }
        other => panic!("expected SettingSet, got {other:?}"),
    }
    assert_eq!(state.settings.get_int(key), Some(48));

    // 2. Out-of-range integer value returns WorkError and leaves state unchanged.
    let inactivity_spec = boss_engine_runtime::settings::INT_REGISTRY
        .iter()
        .find(|spec| spec.key == key)
        .expect("inactivity spec");
    for bad in [inactivity_spec.min - 1, inactivity_spec.max + 1] {
        let err_sink = make_session_sink();
        handle_set_setting(
            state.dispatch_ctx(&err_sink, "session-app", "req-int-bad"),
            FrontendRequest::SetSetting {
                key: key.into(),
                enabled: None,
                value: None,
                int_value: Some(bad),
            },
        )
        .await;
        err_sink.close();
        assert!(matches!(
            err_sink.next().await.expect("WorkError reply").payload,
            FrontendEvent::WorkError { .. }
        ));
        assert_eq!(state.settings.get_int(key), Some(48));
    }

    // 3. Mismatched payload fields are rejected.
    let mismatch_sink = make_session_sink();
    handle_set_setting(
        state.dispatch_ctx(&mismatch_sink, "session-app", "req-int-mismatch"),
        FrontendRequest::SetSetting {
            key: key.into(),
            enabled: Some(true),
            value: None,
            int_value: Some(24),
        },
    )
    .await;
    mismatch_sink.close();
    assert!(matches!(
        mismatch_sink.next().await.expect("WorkError reply").payload,
        FrontendEvent::WorkError { .. }
    ));

    let missing_sink = make_session_sink();
    handle_set_setting(
        state.dispatch_ctx(&missing_sink, "session-app", "req-int-missing"),
        FrontendRequest::SetSetting {
            key: key.into(),
            enabled: None,
            value: None,
            int_value: None,
        },
    )
    .await;
    missing_sink.close();
    assert!(matches!(
        missing_sink.next().await.expect("WorkError reply").payload,
        FrontendEvent::WorkError { .. }
    ));
}
