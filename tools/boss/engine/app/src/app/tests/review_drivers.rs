use super::*;

async fn next_review_drivers(
    sink: &SessionSink,
    request_id: Option<&str>,
) -> (boss_protocol::ReviewDrivers, Vec<String>) {
    let envelope = tokio::time::timeout(std::time::Duration::from_secs(10), sink.next())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(envelope.request_id.as_deref(), request_id);
    match envelope.payload {
        FrontendEvent::ReviewDriversResult { current, eligible } => (current, eligible),
        other => panic!("expected review drivers result, got {other:?}"),
    }
}

#[tokio::test]
async fn get_and_set_review_drivers_round_trip_and_publish() {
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
        .subscribe("subscriber", &[boss_protocol::TOPIC_REVIEW_DRIVERS.to_owned()])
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

    crate::app::engine_meta::handle_get_review_drivers(dispatch("get-default"), FrontendRequest::GetReviewDrivers)
        .await;
    let (current, eligible) = next_review_drivers(&caller, Some("get-default")).await;
    assert_eq!(current, boss_protocol::ReviewDrivers::default());
    assert_eq!(eligible, vec!["agy", "claude", "codex"]);

    let incoming = boss_protocol::ReviewDrivers::new("claude", "agy");
    crate::app::engine_meta::handle_set_review_drivers(
        dispatch("set-pair"),
        FrontendRequest::SetReviewDrivers {
            drivers: incoming.clone(),
        },
    )
    .await;
    let (applied, eligible) = next_review_drivers(&caller, Some("set-pair")).await;
    assert_eq!(applied, incoming);
    assert_eq!(eligible, vec!["agy", "claude", "codex"]);
    assert_eq!(next_review_drivers(&subscriber, None).await.0, applied);
    assert_eq!(state.work_db.get_review_drivers().unwrap(), applied);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(20), unrelated.next())
            .await
            .is_err()
    );

    crate::app::engine_meta::handle_set_review_drivers(
        dispatch("set-bad"),
        FrontendRequest::SetReviewDrivers {
            drivers: boss_protocol::ReviewDrivers::new("claude", "grok"),
        },
    )
    .await;
    let envelope = tokio::time::timeout(std::time::Duration::from_secs(10), caller.next())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(envelope.request_id.as_deref(), Some("set-bad"));
    match envelope.payload {
        FrontendEvent::WorkError { .. } => {}
        other => panic!("expected work error, got {other:?}"),
    }
    assert_eq!(state.work_db.get_review_drivers().unwrap(), incoming);
}
