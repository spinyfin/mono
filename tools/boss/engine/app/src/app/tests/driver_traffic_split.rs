use super::*;

async fn next_split(sink: &SessionSink, request_id: Option<&str>) -> boss_protocol::DriverTrafficSplit {
    let envelope = tokio::time::timeout(std::time::Duration::from_secs(10), sink.next())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(envelope.request_id.as_deref(), request_id);
    match envelope.payload {
        FrontendEvent::DriverTrafficSplitResult { split, .. } => split,
        other => panic!("expected split result, got {other:?}"),
    }
}

#[tokio::test]
async fn set_driver_traffic_split_replies_and_publishes_to_subscribers() {
    let (state, _dir) = test_server_state();
    let caller = make_session_sink();
    let subscriber = make_session_sink();
    let unrelated = make_session_sink();
    for (id, sink) in [
        ("caller", &caller),
        ("subscriber", &subscriber),
        ("unrelated", &unrelated),
    ] {
        state.topic_broker.register_session(id, sink.clone()).await;
    }
    state
        .topic_broker
        .subscribe("subscriber", &[boss_protocol::TOPIC_DRIVER_TRAFFIC_SPLIT.to_owned()])
        .await;
    let dispatch = |request_id: &str| {
        Dispatch::builder()
            .server_state(state.clone())
            .work_db(state.work_db.clone())
            .sink(caller.clone())
            .session_id("caller")
            .request_id(request_id)
            .recv_instant(std::time::Instant::now())
            .decode_ms(0.0)
            .build()
    };

    let incoming = boss_protocol::DriverTrafficSplit::new(0, 40, 30, 30);
    crate::app::engine_meta::handle_set_driver_traffic_split(
        dispatch("shares"),
        FrontendRequest::SetDriverTrafficSplit { split: incoming },
    )
    .await;
    let applied = next_split(&caller, Some("shares")).await;
    assert_eq!((applied.claude, applied.codex, applied.agy), (40, 30, 30));
    assert_eq!(next_split(&subscriber, None).await, applied);
    assert_eq!(state.work_db.get_driver_traffic_split().unwrap(), applied);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(20), unrelated.next())
            .await
            .is_err()
    );
}

fn quota_signal(reset: i64) -> boss_engine_driver::ProviderLimitSignal {
    boss_engine_driver::ProviderLimitSignal {
        kind: boss_engine_driver::ProviderLimitKind::QuotaExhausted,
        provider_message: "429: quota exhausted".into(),
        reset_epoch_s: Some(reset),
        retry_after_secs: None,
    }
}

async fn next_split_event(sink: &SessionSink, request_id: Option<&str>) -> FrontendEvent {
    let envelope = tokio::time::timeout(std::time::Duration::from_secs(10), sink.next())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(envelope.request_id.as_deref(), request_id);
    envelope.payload
}

#[tokio::test]
async fn get_driver_traffic_split_reports_effective_routing_without_editing_configured() {
    let (state, _dir) = test_server_state();
    let configured = boss_protocol::DriverTrafficSplit::new(0, 50, 0, 50);
    state.work_db.set_driver_traffic_split(configured).unwrap();
    let reset = boss_engine_utils::epoch_time::now_epoch_secs() + 3600;
    state
        .work_db
        .record_driver_exhaustion("agy", "exec_quota", &quota_signal(reset), reset - 3600)
        .unwrap();

    let caller = make_session_sink();
    crate::app::engine_meta::handle_get_driver_traffic_split(
        Dispatch::builder()
            .server_state(state.clone())
            .work_db(state.work_db.clone())
            .sink(caller.clone())
            .session_id("caller")
            .request_id("get-split")
            .recv_instant(std::time::Instant::now())
            .decode_ms(0.0)
            .build(),
        FrontendRequest::GetDriverTrafficSplit,
    )
    .await;
    match next_split_event(&caller, Some("get-split")).await {
        FrontendEvent::DriverTrafficSplitResult { split, routing } => {
            assert_eq!(split, configured);
            assert_eq!(split, state.work_db.get_driver_traffic_split().unwrap());
            assert_eq!(
                routing.effective,
                Some(boss_protocol::DriverTrafficSplit::new(0, 100, 0, 0))
            );
            assert!(!routing.all_unavailable);
            assert!(
                routing
                    .exclusions
                    .iter()
                    .any(|line| line.starts_with("agy excluded: quota exhausted until ")),
                "{:?}",
                routing.exclusions
            );
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn exhaustion_publishes_health_and_effective_split_to_subscribers() {
    let (state, _dir) = test_server_state();
    state
        .work_db
        .set_driver_traffic_split(boss_protocol::DriverTrafficSplit::new(25, 25, 25, 25))
        .unwrap();
    let health = make_session_sink();
    let split = make_session_sink();
    state.topic_broker.register_session("health", health.clone()).await;
    state.topic_broker.register_session("split", split.clone()).await;
    state
        .topic_broker
        .subscribe("health", &[boss_protocol::TOPIC_ENGINE_HEALTH.to_owned()])
        .await;
    state
        .topic_broker
        .subscribe("split", &[boss_protocol::TOPIC_DRIVER_TRAFFIC_SPLIT.to_owned()])
        .await;

    let reset = boss_engine_utils::epoch_time::now_epoch_secs() + 3600;
    state
        .work_db
        .record_driver_exhaustion("agy", "exec_quota", &quota_signal(reset), reset - 3600)
        .unwrap();
    state
        .work_db
        .record_driver_exhaustion("agy", "exec_quota_again", &quota_signal(reset), reset - 3600)
        .unwrap();
    state.publish_driver_availability_if_changed().await;

    match tokio::time::timeout(std::time::Duration::from_secs(10), health.next())
        .await
        .unwrap()
        .unwrap()
        .payload
    {
        FrontendEvent::EngineHealthResult { report } => {
            let quota: Vec<_> = report
                .issues
                .iter()
                .filter(|issue| issue.kind == boss_protocol::DRIVER_QUOTA_EXHAUSTED_ISSUE_KIND)
                .collect();
            assert_eq!(quota.len(), 1, "{:?}", report.issues);
            assert!(quota[0].body.contains("429: quota exhausted"));
            assert!(quota[0].title.contains("Antigravity"));
        }
        other => panic!("{other:?}"),
    }
    match next_split_event(&split, None).await {
        FrontendEvent::DriverTrafficSplitResult { split, routing } => {
            assert_eq!(split, boss_protocol::DriverTrafficSplit::new(25, 25, 25, 25));
            assert_eq!(routing.effective.unwrap().agy, 0);
            assert!(!routing.all_unavailable);
        }
        other => panic!("{other:?}"),
    }

    state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE metadata SET value=json_set(value, '$.agy.until_epoch_s', ?1) WHERE key='driver_exhaustion'",
            [boss_engine_utils::epoch_time::now_epoch_secs() - 1],
        )
        .unwrap();
    state.publish_driver_availability_if_changed().await;
    match tokio::time::timeout(std::time::Duration::from_secs(10), health.next())
        .await
        .unwrap()
        .unwrap()
        .payload
    {
        FrontendEvent::EngineHealthResult { report } => {
            assert!(
                report
                    .issues
                    .iter()
                    .all(|issue| issue.kind != boss_protocol::DRIVER_QUOTA_EXHAUSTED_ISSUE_KIND),
                "{:?}",
                report.issues
            );
        }
        other => panic!("{other:?}"),
    }
}
