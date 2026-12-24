//! The follow-up pass under one thread per request.
use super::*;
use boss_protocol::CoordinatorThreadLink;

fn open_threads(state: &ServerState, product: &str) -> Vec<CoordinatorThreadSummary> {
    state
        .work_db
        .list_coordinator_threads(Some(product), false, None, 50)
        .unwrap()
}

async fn dispatch_flag(state: &Arc<ServerState>, request: FrontendRequest) {
    let ctx = Dispatch::builder()
        .server_state(state.clone())
        .work_db(Arc::new(state.work_db.query_connection().unwrap()))
        .sink(make_session_sink())
        .session_id("cli")
        .request_id("toggle")
        .recv_instant(std::time::Instant::now())
        .decode_ms(0.0)
        .build();
    crate::app::dispatch::dispatch_request(ctx, request, false).await;
}

#[tokio::test]
async fn the_set_flag_path_lets_running_work_hold_a_tracked_thread() {
    let server = replying(r#"{"action":"none"}"#).await;
    let (state, _dir) = state_for(&server);
    let product = product(&state);
    let task = chore(&state, &product, "Retry uploads");
    let mut running = save_thread(&state, &product, "thr_retry", "Upload retries", Trigger::Followup);
    running.links = vec![CoordinatorThreadLink {
        target_kind: CoordinatorThreadLinkKind::WorkItem,
        target_id: task.clone(),
        product_id: Some(product.clone()),
    }];
    state.work_db.save_coordinator_thread(&running).unwrap();
    state
        .work_db
        .track_coordinator_threads(&["thr_retry".to_owned()])
        .unwrap();
    state
        .work_db
        .connect()
        .unwrap()
        .execute("UPDATE tasks SET status='active' WHERE id=?1", [&task])
        .unwrap();
    let report = |at| {
        state
            .work_db
            .refresh_coordinator_thread_activity("thr_retry", Some("Result reported in chat"), true, at)
            .unwrap()
            .status
    };
    let name = boss_feature_flags::COORDINATOR_THREAD_PER_REQUEST_FLAG;

    assert_eq!(report(BASE_MS + 10), CoordinatorThreadStatus::Reported);

    dispatch_flag(
        &state,
        FrontendRequest::SetFeatureFlag {
            name: name.into(),
            enabled: false,
            source: Some("cli".into()),
        },
    )
    .await;
    assert_eq!(report(BASE_MS + 20), CoordinatorThreadStatus::Active);

    dispatch_flag(
        &state,
        FrontendRequest::UnsetFeatureFlag {
            name: name.into(),
            source: Some("cli".into()),
        },
    )
    .await;
    assert_eq!(report(BASE_MS + 30), CoordinatorThreadStatus::Reported);
}

#[tokio::test]
async fn an_unfinished_request_opens_a_listed_thread() {
    let reply = json!({
        "action": "open_request", "confidence": 0.9,
        "new_thread": {"title": "Upload retry behaviour", "status_line": "Choosing a delay"}
    });
    let server = replying(reply.to_string()).await;
    let (state, _dir) = state_for(&server);
    let product = product(&state);
    let request = SeedTurn::new(1, "Uploads are flaky, can you sort it", "Backoff or a fixed delay?");
    seed_history(&state, &product, std::slice::from_ref(&request));

    run(&state, work_for(&product, &request)).await;

    let threads = open_threads(&state, &product);
    assert_eq!(threads.len(), 1, "{threads:?}");
    assert_eq!(threads[0].title, "Upload retry behaviour");
    assert_eq!(thread_ids_for(&state, &request), vec![threads[0].id.clone()]);
    assert!(server.prompt(0).contains("open_request"));
}

#[tokio::test]
async fn a_follow_up_to_a_quick_question_lists_both_exchanges() {
    let reply = json!({
        "action": "promote_prior_turns", "confidence": 0.9, "prior_turn_uids": [turn_uid(1)],
        "new_thread": {"title": "Engine startup steps", "status_line": "Discussing"}
    });
    let server = replying(reply.to_string()).await;
    let (state, _dir) = state_for(&server);
    let product = product(&state);
    let question = SeedTurn::new(1, "What does the engine do on startup?", "It loads state.");
    let follow_up = SeedTurn::new(2, "Which state exactly?", "The work database.");
    seed_history(&state, &product, &[question.clone(), follow_up.clone()]);

    run(&state, work_for(&product, &follow_up)).await;

    let threads = open_threads(&state, &product);
    assert_eq!(threads.len(), 1, "{threads:?}");
    assert_eq!(thread_ids_for(&state, &question), vec![threads[0].id.clone()]);
    assert_eq!(thread_ids_for(&state, &follow_up), vec![threads[0].id.clone()]);
}

#[tokio::test]
async fn filing_after_a_discussion_resolves_the_discussion_thread() {
    let server = replying(r#"{"action":"attach_existing","confidence":0.9,"thread_ids":["thr_retry"]}"#).await;
    let (state, _dir) = state_for(&server);
    let product = product(&state);
    let task = chore(&state, &product, "Retry uploads");
    let question = SeedTurn::new(1, "Uploads are flaky", "Backoff or a fixed delay?");
    let mut filing = SeedTurn::new(2, "Backoff. File it", "Filed.");
    filing.latent = vec![task.clone()];
    seed_history(&state, &product, &[question.clone(), filing.clone()]);
    save_thread(&state, &product, "thr_retry", "Upload retries", Trigger::Followup);
    state
        .work_db
        .tag_coordinator_thread_turn("thr_retry", &turn_uid(1), "utility_followup", BASE_MS)
        .unwrap();
    state
        .work_db
        .track_coordinator_threads(&["thr_retry".to_owned()])
        .unwrap();
    // The thread reconciliation gives the filing turn before the model runs.
    state
        .work_db
        .save_coordinator_thread(
            &CoordinatorThreadSummary::builder()
                .id("thr_work_own")
                .primary_product_id(&product)
                .title("Retry uploads")
                .creation_trigger(Trigger::WorkItem)
                .status(CoordinatorThreadStatus::Resolved)
                .created_at(filing.started_at())
                .updated_at(filing.started_at())
                .last_activity_at(filing.started_at())
                .build(),
        )
        .unwrap();
    state
        .work_db
        .tag_coordinator_thread_turn("thr_work_own", &turn_uid(2), "engine_work_item", BASE_MS)
        .unwrap();

    run(&state, work_for(&product, &filing)).await;

    let threads = all_threads(&state, &product);
    assert_eq!(threads.len(), 1, "{threads:?}");
    assert_eq!(threads[0].id, "thr_retry");
    assert_eq!(threads[0].status, CoordinatorThreadStatus::Resolved);
    assert!(threads[0].links.iter().any(|link| link.target_id == task));
    assert_eq!(thread_ids_for(&state, &filing), vec!["thr_retry".to_owned()]);
}
