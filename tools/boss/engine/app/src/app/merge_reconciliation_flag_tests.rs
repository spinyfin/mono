use super::*;
use crate::app::tests::{make_session_sink, test_server_state};

#[tokio::test]
async fn cli_kill_switch_changes_reach_the_registered_app_without_reconnect() {
    assert_cli_switch_reaches_app(boss_feature_flags::MERGE_REQUEST_STATE_RECONCILIATION_FLAG).await;
}

#[tokio::test]
async fn cli_compositor_switches_reach_mounted_views_without_reconnect() {
    assert_cli_switch_reaches_app(boss_feature_flags::MACOS_EXPLICIT_SHADOW_PATHS_FLAG).await;
    assert_cli_switch_reaches_app(boss_feature_flags::MACOS_STATIC_PROGRESS_FLAG).await;
    assert_cli_switch_reaches_app(boss_feature_flags::MACOS_SUSPEND_HIDDEN_ANIMATIONS_FLAG).await;
}

#[tokio::test]
async fn cli_native_diff_switch_changes_reach_open_surfaces_without_reconnect() {
    assert_cli_switch_reaches_app(boss_feature_flags::NATIVE_DIFF_VIEWER_FLAG).await;
}

#[tokio::test]
async fn cli_merge_click_history_switch_reaches_the_registered_app_without_reconnect() {
    assert_cli_switch_reaches_app(boss_feature_flags::MERGE_CLICK_HISTORY_FLAG).await;
}

#[tokio::test]
async fn cli_chat_bottom_visibility_switch_reaches_open_chat_without_reconnect() {
    assert_cli_switch_reaches_app(boss_feature_flags::COORDINATOR_CHAT_BOTTOM_VISIBILITY_FLAG).await;
}

#[tokio::test]
async fn cli_agent_status_clock_switch_reaches_open_surfaces_without_reconnect() {
    assert_cli_switch_reaches_app(boss_feature_flags::COORDINATOR_CHAT_AGENT_STATUS_CLOCK_FLAG).await;
}

#[tokio::test]
async fn cli_coalesce_rejected_work_tree_refetch_switch_reaches_the_registered_app() {
    assert_cli_switch_reaches_app(boss_feature_flags::COALESCE_REJECTED_WORK_TREE_REFETCH_FLAG).await;
}

async fn assert_cli_switch_reaches_app(name: &str) {
    let (state, _dir) = test_server_state();
    let app = make_session_sink();
    state.register_app_session("mac-app".into(), app.clone()).await;
    for (request, expected) in [
        (
            FrontendRequest::SetFeatureFlag {
                name: name.into(),
                enabled: false,
                source: Some("cli".into()),
            },
            false,
        ),
        (
            FrontendRequest::UnsetFeatureFlag {
                name: name.into(),
                source: Some("cli".into()),
            },
            true,
        ),
    ] {
        let cli = make_session_sink();
        let ctx = Dispatch::builder()
            .server_state(state.clone())
            .work_db(Arc::new(state.work_db.query_connection().unwrap()))
            .sink(cli.clone())
            .session_id("cli")
            .request_id("toggle")
            .recv_instant(std::time::Instant::now())
            .decode_ms(0.0)
            .build();
        super::super::dispatch::dispatch_request(ctx, request, false).await;
        let reply = cli.queue.lock().unwrap().pop_front().expect("CLI acknowledgement");
        assert!(matches!(reply.payload, FrontendEvent::FeatureFlagSet { enabled, .. } if enabled == expected));
        let push = app.queue.lock().unwrap().pop_front().expect("live app flag update");
        assert!(push.request_id.is_none());
        let FrontendEvent::FeatureFlagsList { flags, .. } = push.payload else {
            panic!("expected flag snapshot");
        };
        assert_eq!(flags.iter().find(|flag| flag.name == name).unwrap().enabled, expected);
    }
}

#[tokio::test]
async fn ci_retry_repair_switch_reaches_database_through_requests() {
    let (state, _dir) = test_server_state();
    let name = boss_feature_flags::CI_RETRY_REQUIRES_REPAIR_FLAG;
    assert_eq!(state.work_db.get_metadata(name).unwrap().as_deref(), Some("true"));
    for enabled in [false, true, false] {
        let cli = make_session_sink();
        let ctx = Dispatch::builder()
            .server_state(state.clone())
            .work_db(Arc::new(state.work_db.query_connection().unwrap()))
            .sink(cli)
            .session_id("cli")
            .request_id("toggle")
            .recv_instant(std::time::Instant::now())
            .decode_ms(0.0)
            .build();
        super::super::dispatch::dispatch_request(
            ctx,
            FrontendRequest::SetFeatureFlag {
                name: name.into(),
                enabled,
                source: Some("cli".into()),
            },
            false,
        )
        .await;
        assert_eq!(state.work_db.ci_retry_requires_repair_enabled().unwrap(), enabled);
    }
    let cli = make_session_sink();
    let ctx = Dispatch::builder()
        .server_state(state.clone())
        .work_db(Arc::new(state.work_db.query_connection().unwrap()))
        .sink(cli)
        .session_id("cli")
        .request_id("unset")
        .recv_instant(std::time::Instant::now())
        .decode_ms(0.0)
        .build();
    super::super::dispatch::dispatch_request(
        ctx,
        FrontendRequest::UnsetFeatureFlag {
            name: name.into(),
            source: Some("cli".into()),
        },
        false,
    )
    .await;
    assert!(state.work_db.ci_retry_requires_repair_enabled().unwrap());
}
