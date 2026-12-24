//! Expiry offers an old topic for a fresh follow-up window.
use super::*;

#[tokio::test]
async fn a_freshly_expired_topic_is_offered_and_reopened_without_linked_items() {
    for per_request in [false, true] {
        let server = replying(
            json!({
                "action":"attach_existing", "confidence":0.95, "thread_ids":["thr_old"]
            })
            .to_string(),
        )
        .await;
        let (state, _dir) = state_for(&server);
        state
            .feature_flags
            .set(boss_feature_flags::COORDINATOR_THREAD_PER_REQUEST_FLAG, per_request)
            .unwrap();
        let product = product(&state);
        save_thread(
            &state,
            &product,
            "thr_old",
            "Old cache investigation",
            Trigger::Followup,
        );
        // No activity for longer than either classifier window.
        let expired_at = BASE_MS + 96 * 60 * 60 * 1000;
        state
            .work_db
            .finish_coordinator_threads(expired_at, &|_| Some(boss_work_db::CoordinatorThreadFinish::Expired))
            .unwrap();
        let next = SeedTurn::new(96 * 60 + 1, "About that cache investigation", "Let us revisit it.");
        seed_history(&state, &product, std::slice::from_ref(&next));

        run(&state, work_for(&product, &next)).await;

        assert!(server.prompt(0).contains("Old cache investigation"));
        assert_eq!(thread_ids_for(&state, &next), ["thr_old"]);
        assert_eq!(
            state.work_db.get_coordinator_thread("thr_old").unwrap().unwrap().status,
            CoordinatorThreadStatus::Active
        );
    }
}

#[tokio::test]
async fn an_expiry_older_than_the_followup_window_is_not_offered() {
    let server = replying(r#"{"action":"none"}"#).await;
    let (state, _dir) = state_for(&server);
    state
        .feature_flags
        .set(boss_feature_flags::COORDINATOR_THREAD_PER_REQUEST_FLAG, true)
        .unwrap();
    let product = product(&state);
    save_thread(&state, &product, "thr_old", "Forgotten cache topic", Trigger::Followup);
    state
        .work_db
        .finish_coordinator_threads(BASE_MS + 72 * 60 * 60 * 1000, &|_| {
            Some(boss_work_db::CoordinatorThreadFinish::Expired)
        })
        .unwrap();
    let next = SeedTurn::new(200 * 60, "A different request", "Investigating.");
    seed_history(&state, &product, std::slice::from_ref(&next));

    run(&state, work_for(&product, &next)).await;

    assert!(!server.prompt(0).contains("Forgotten cache topic"));
}
