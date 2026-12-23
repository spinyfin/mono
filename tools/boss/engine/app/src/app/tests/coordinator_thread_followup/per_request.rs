//! The follow-up pass under one thread per request.
use super::*;

fn open_threads(state: &ServerState, product: &str) -> Vec<CoordinatorThreadSummary> {
    state
        .work_db
        .list_coordinator_threads(Some(product), false, None, 50)
        .unwrap()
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
