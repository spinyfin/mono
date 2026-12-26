use super::super::tests::{make_session_sink, test_server_state};
use super::*;
use boss_protocol::{
    ConditionKind, ConditionScope, CreateChoreInput, CreateProductInput, GITHUB_TRAFFIC_PAUSED_ISSUE_KIND,
    TOPIC_ENGINE_HEALTH, WorkItemPatch,
};
use boss_work_db::WorkDbTestCreators;

fn make_dispatch(state: &Arc<ServerState>, sink: &Arc<SessionSink>, request_id: &str) -> Dispatch {
    Dispatch::builder()
        .server_state(state.clone())
        .work_db(state.work_db.clone())
        .sink(sink.clone())
        .session_id("test-caller")
        .request_id(request_id)
        .recv_instant(std::time::Instant::now())
        .decode_ms(0.0)
        .build()
}

async fn recv_payload(sink: &SessionSink) -> FrontendEvent {
    tokio::time::timeout(std::time::Duration::from_secs(5), sink.next())
        .await
        .expect("timed out waiting for response")
        .expect("sink closed")
        .payload
}

#[tokio::test]
async fn github_api_traffic_flag_controls_gate_health_conditions_and_merge_while_taxonomy_works() {
    let (state, _dir) = test_server_state();
    state
        .feature_flags
        .set(boss_feature_flags::CURRENT_CONDITIONS_FEED_FLAG, true)
        .unwrap();

    let health_sink = make_session_sink();
    state
        .topic_broker
        .register_session("app-health", health_sink.clone())
        .await;
    state
        .topic_broker
        .subscribe("app-health", &[TOPIC_ENGINE_HEALTH.to_owned()])
        .await;

    let rpc_sink = make_session_sink();

    // Pause GitHub traffic via SetFeatureFlag (the RPC behind `bossctl github pause` and Feature Flags UI).
    handle_set_feature_flag(
        make_dispatch(&state, &rpc_sink, "pause-1"),
        FrontendRequest::SetFeatureFlag {
            name: boss_feature_flags::GITHUB_API_TRAFFIC_FLAG.to_owned(),
            enabled: false,
            source: Some("bossctl".to_owned()),
        },
    )
    .await;
    assert!(matches!(
        recv_payload(&rpc_sink).await,
        FrontendEvent::FeatureFlagSet { enabled: false, .. }
    ));
    assert!(state.is_github_traffic_paused());

    // Subscribed app receives an immediate EngineHealthResult carrying `github_traffic_paused`.
    let FrontendEvent::EngineHealthResult { report } = recv_payload(&health_sink).await else {
        panic!("expected broadcast EngineHealthResult");
    };
    assert!(report.is_github_traffic_paused());
    assert!(report.issues.iter().any(|i| i.kind == GITHUB_TRAFFIC_PAUSED_ISSUE_KIND));

    // `GetConditions` reports `github_traffic_paused` on `queue:github`.
    conditions::handle_get_conditions(
        make_dispatch(&state, &rpc_sink, "cond-1"),
        FrontendRequest::GetConditions,
    )
    .await;
    let FrontendEvent::ConditionsResult { enabled, conditions } = recv_payload(&rpc_sink).await else {
        panic!("expected ConditionsResult");
    };
    assert!(enabled);
    assert!(conditions.iter().any(|c| {
        c.kind == ConditionKind::GithubTrafficPaused && c.scope == ConditionScope::Queue("github".to_owned())
    }));

    // Taxonomy CRUD remains usable while GitHub traffic is paused.
    let product = state
        .work_db
        .create_product(
            CreateProductInput::builder()
                .name("Mono")
                .description("Monorepo")
                .repo_remote_url("https://github.com/spinyfin/mono.git")
                .build(),
        )
        .expect("product creation must succeed while GitHub is paused");
    let chore = state
        .work_db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("Test chore")
                .description("Desc")
                .autostart(false)
                .build(),
        )
        .expect("chore creation must succeed while GitHub is paused");
    state
        .work_db
        .update_work_item(
            &chore.id,
            WorkItemPatch {
                status: Some("in_review".to_owned()),
                pr_url: Some("https://github.com/spinyfin/mono/pull/99".to_owned()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();

    // Pressing Merge while paused returns a clear, non-generic paused message.
    review::handle_merge_when_ready(
        make_dispatch(&state, &rpc_sink, "merge-1"),
        FrontendRequest::MergeWhenReady {
            work_item_id: chore.id.clone(),
            confirmed_revisions: vec![],
            design_plan_consent: None,
        },
    )
    .await;
    match recv_payload(&rpc_sink).await {
        FrontendEvent::WorkError { message } => {
            assert_eq!(message, merge_when_ready::GITHUB_PAUSED_MERGE_MESSAGE);
        }
        other => panic!("expected paused Merge refusal, got {other:?}"),
    }

    // Resume via UnsetFeatureFlag (the RPC behind `bossctl github resume`).
    handle_unset_feature_flag(
        make_dispatch(&state, &rpc_sink, "resume-1"),
        FrontendRequest::UnsetFeatureFlag {
            name: boss_feature_flags::GITHUB_API_TRAFFIC_FLAG.to_owned(),
            source: Some("bossctl".to_owned()),
        },
    )
    .await;
    assert!(matches!(
        recv_payload(&rpc_sink).await,
        FrontendEvent::FeatureFlagSet { enabled: true, .. }
    ));
    assert!(!state.is_github_traffic_paused());

    let FrontendEvent::EngineHealthResult { report: resumed_report } = recv_payload(&health_sink).await else {
        panic!("expected resumed EngineHealthResult");
    };
    assert!(!resumed_report.is_github_traffic_paused());

    conditions::handle_get_conditions(
        make_dispatch(&state, &rpc_sink, "cond-2"),
        FrontendRequest::GetConditions,
    )
    .await;
    let FrontendEvent::ConditionsResult {
        conditions: resumed_conditions,
        ..
    } = recv_payload(&rpc_sink).await
    else {
        panic!("expected resumed ConditionsResult");
    };
    assert!(
        resumed_conditions
            .iter()
            .all(|c| c.kind != ConditionKind::GithubTrafficPaused)
    );
}
