//! The `bedrock_concurrency_cap` switch decides whether a trailing Bedrock 429
//! is requeued as a provider limit or handled as an ordinary worker error.

use super::*;

const THROTTLED: &str = r#"{"type":"assistant","isApiErrorMessage":true,"message":{"role":"assistant","content":[{"type":"text","text":"API Error: ThrottlingException: Too many requests"}]}}"#;

/// Returns whether the sweep requeued the execution as a provider limit.
async fn requeued_as_provider_limit(cap_enabled: bool, prior_attempts: i64) -> bool {
    let (dir, db) = open_db();
    let product_id = create_product(&db);
    db.update_work_item(
        &product_id,
        crate::work::WorkItemPatch {
            default_driver: Some(boss_protocol::DRIVER_SLUG_BEDROCK.to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    db.set_bedrock_concurrency_cap(cap_enabled).unwrap();
    let work_item_id = create_active_chore(&db, &product_id, "test chore");
    let transcript = write_transcript(&dir, "t.jsonl", &[THROTTLED]);
    let db = Arc::new(db);
    let exec_id = create_running_execution(&db, &work_item_id, &transcript, prior_attempts);

    let live = Arc::new(LiveWorkerStateRegistry::new());
    let coordinator = make_coordinator(db.clone(), 2);
    let worker_id = coordinator.worker_pool().claim_worker(&exec_id, None).await.unwrap();
    let slot_id = boss_execution_contracts::slot_id_from_worker_id(&worker_id).unwrap();
    register_idle_slot(&live, slot_id, &exec_id, &work_item_id);

    let nudger = RecordingNudger::new();
    let (outcome, sink, _) = run_pass(&db, &live, &coordinator, &nudger, &mut HashSet::new()).await;
    if cap_enabled && prior_attempts == 3 {
        assert_eq!(outcome.escalated, 1);
        assert_eq!(outcome.resumed, 0);
        assert!(
            db.list_attention_items_for_work_item(&work_item_id)
                .unwrap()
                .iter()
                .any(|a| a.kind == ATTENTION_KIND_RECOVERY_EXHAUSTED)
        );
        assert!(
            db.list_executions(Some(&work_item_id))
                .unwrap()
                .iter()
                .all(|e| e.status.is_terminal())
        );
        assert!(
            sink.events()
                .await
                .iter()
                .any(|event| event.stage == Stage::TransientRecoveryExhausted.as_str())
        );
        let last_error = db.get_execution(&exec_id).unwrap().last_error.unwrap();
        assert!(!last_error.contains("Requeued"), "{last_error}");
    }
    db.list_executions(Some(&work_item_id))
        .unwrap()
        .iter()
        .any(|execution| {
            execution
                .last_error
                .as_deref()
                .is_some_and(|error| error.starts_with("Requeued after "))
        })
}

#[tokio::test]
async fn bedrock_429_requeues_as_a_provider_limit_only_while_the_cap_is_on() {
    assert!(requeued_as_provider_limit(true, 0).await);
    assert!(!requeued_as_provider_limit(false, 0).await);
}

#[tokio::test]
async fn bedrock_429_sweep_escalates_at_retry_budget() {
    assert!(!requeued_as_provider_limit(true, 3).await);
}
