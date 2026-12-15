use super::*;
use crate::app::engine_meta::{handle_get_engine_pool_config, handle_get_settings, handle_set_setting};
use boss_protocol::SelectedProductState;

/// The read the app sends after a `resync_required` to recover the
/// registration-time `engine_pool_config` push. It must answer the caller's
/// request id with the server's configured sizes and model, and unlike
/// `RegisterAppSession` it must not register a session.
#[tokio::test]
async fn get_engine_pool_config_replies_correlated_with_server_config() {
    let (state, _dir) = test_server_state();
    let sink = make_session_sink();
    let dispatch = Dispatch::builder()
        .server_state(state.clone())
        .work_db(state.work_db.clone())
        .sink(sink.clone())
        .session_id("session-reader")
        .request_id("req-pool-1")
        .recv_instant(std::time::Instant::now())
        .decode_ms(0.0)
        .build();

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
        Dispatch::builder()
            .server_state(state.clone())
            .work_db(state.work_db.clone())
            .sink(req_sink.clone())
            .session_id("session-app")
            .request_id("req-set-1")
            .recv_instant(std::time::Instant::now())
            .decode_ms(0.0)
            .build(),
        FrontendRequest::SetSetting {
            key: "coordinator.model".into(),
            enabled: None,
            value: Some("sonnet".into()),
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
            coordinators,
        } => {
            assert_eq!(key, "coordinator.model");
            assert!(!enabled);
            assert_eq!(value.as_deref(), Some("sonnet"));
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
        Dispatch::builder()
            .server_state(state.clone())
            .work_db(state.work_db.clone())
            .sink(err_sink.clone())
            .session_id("session-app")
            .request_id("req-set-bad")
            .recv_instant(std::time::Instant::now())
            .decode_ms(0.0)
            .build(),
        FrontendRequest::SetSetting {
            key: "coordinator.model".into(),
            enabled: None,
            value: Some("gpt-5".into()),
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
        Dispatch::builder()
            .server_state(state.clone())
            .work_db(state.work_db.clone())
            .sink(list_sink.clone())
            .session_id("session-app")
            .request_id("req-list-1")
            .recv_instant(std::time::Instant::now())
            .decode_ms(0.0)
            .build(),
        FrontendRequest::GetSettings,
    )
    .await;
    list_sink.close();
    let list_reply = list_sink.next().await.expect("SettingsList reply");
    match list_reply.payload {
        FrontendEvent::SettingsList {
            string_settings,
            coordinators,
            ..
        } => {
            assert_eq!(
                string_settings.len(),
                boss_engine_runtime::settings::STRING_REGISTRY.len(),
                "GetSettings must return every registered string setting"
            );
            let model = string_settings
                .iter()
                .find(|setting| setting.key == "coordinator.model")
                .expect("coordinator.model in SettingsList");
            assert_eq!(model.value, "sonnet");
            let boothby_mode = string_settings
                .iter()
                .find(|setting| setting.key == "boothby.mode")
                .expect("boothby.mode in SettingsList");
            assert_eq!(boothby_mode.value, "propose");
            let coords = coordinators.expect("coordinators snapshot");
            assert_eq!(coords.interactive.model, "sonnet");
        }
        other => panic!("expected SettingsList, got {other:?}"),
    }
}
