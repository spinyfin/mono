use super::*;

/// Cross-execution supersession of an active unparkable gatekeeper question
/// preserves the superseded question as a Notifications attention and must
/// publish `FrontendEvent::AttentionCreated` to subscribed clients once the
/// transaction commits — and must publish nothing if the transaction rolls back.
#[tokio::test]
async fn cross_execution_supersession_publishes_attention_created_and_suppresses_on_rollback() {
    let mut fx = WorkerFixture::new();
    let exec1_id = fx.execution_id.clone();
    fx.server_state
        .feature_flags
        .set("background_coordinator", true)
        .unwrap();
    let product_id = fx
        .server_state
        .work_db
        .get_work_item(&fx.work_item_id)
        .unwrap()
        .product_id()
        .to_owned();

    // Put the chore in `in_review` (unparkable) so supersession preserves the first
    // execution's question as a Notifications attention.
    fx.server_state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review' WHERE id = ?1",
            [&fx.work_item_id],
        )
        .unwrap();

    let push_session = "supersession-listener";
    let push_sink = make_session_sink();
    fx.server_state
        .topic_broker
        .register_session(push_session, push_sink.clone())
        .await;
    fx.server_state
        .topic_broker
        .subscribe(push_session, &[boss_protocol::work_product_topic(&product_id)])
        .await;

    // 1. Execution 1 submits an unparkable question -> queued in gatekeeper_events.
    let q1_payload = json!({
        "outcome": "blocked",
        "summary": "First execution needs an answer",
        "question": {
            "text": "Keep the legacy deployment target?",
            "answer_type": {"kind": "yes_no"},
            "explanation": "Context:\nLegacy target still has traffic.\nYes:\nKeep it.\nNo:\nDrop it.\nRecommendation:\nYes."
        }
    });
    let (p1, already1) = submitted(submit(&fx, ProposalKind::RunDone, q1_payload).await);
    assert!(!already1);
    assert_eq!(p1.state, ProposalState::Applied);
    let ev1 = fx
        .server_state
        .work_db
        .get_active_gatekeeper_event_for_item(&fx.work_item_id)
        .unwrap()
        .expect("first unparkable question must queue a gatekeeper event");
    let oq1_id = ev1.operator_question_id.clone().expect("question id");

    // 2. Register a second execution on the same item and force a rollback after
    //    `preserve_superseded_questions` has already run inside the transaction.
    let exec2 = boss_engine_runtime::test_support::create_ready_chore_execution(
        &fx.server_state.work_db,
        fx.work_item_id.clone(),
    );
    fx.server_state.worker_registry.register(fx.peer_pid, exec2.id.clone());
    fx.execution_id = exec2.id.clone();
    fx.server_state
        .work_db
        .connect()
        .unwrap()
        .execute_batch(&format!(
            "CREATE TRIGGER test_abort_superseding_proposal
             BEFORE INSERT ON worker_proposals
             WHEN NEW.execution_id = '{}'
             BEGIN
                 SELECT RAISE(ABORT, 'simulated rollback after supersession');
             END;",
            exec2.id
        ))
        .unwrap();

    let q2_payload = json!({
        "outcome": "blocked",
        "summary": "Second execution needs an answer",
        "question": {
            "text": "Should we rotate the build cache key?",
            "answer_type": {"kind": "yes_no"},
            "explanation": "Context:\nCache key is stale.\nYes:\nRotate it.\nNo:\nKeep it.\nRecommendation:\nYes."
        }
    });
    let rollback_reply = submit(&fx, ProposalKind::RunDone, q2_payload.clone()).await;
    assert!(
        matches!(
            &rollback_reply,
            FrontendEvent::ProposalRejected { error }
                if error.code == ProposalErrorCode::Internal
                    && error.message.contains("simulated rollback after supersession")
        ) || matches!(
            &rollback_reply,
            FrontendEvent::Error { message, .. }
                if message.contains("simulated rollback after supersession")
        ),
        "aborted transaction must surface the simulated rollback error, got {rollback_reply:?}"
    );
    assert!(
        fx.server_state
            .work_db
            .list_attention_groups(&product_id, None, None, Some("question"), None)
            .unwrap()
            .is_empty(),
        "rolled-back supersession must not persist an attention group"
    );
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(50), push_sink.next())
            .await
            .is_err(),
        "rolled-back supersession must not publish AttentionCreated"
    );

    // 3. Remove the abort trigger and resubmit from execution 2 -> commits and publishes AttentionCreated.
    fx.server_state
        .work_db
        .connect()
        .unwrap()
        .execute_batch("DROP TRIGGER test_abort_superseding_proposal;")
        .unwrap();
    let (p2, already2) = submitted(submit(&fx, ProposalKind::RunDone, q2_payload).await);
    assert!(!already2);
    assert_eq!(p2.state, ProposalState::Applied);

    push_sink.close();
    let mut found_attention = false;
    while let Some(frame) = push_sink.next().await {
        if let FrontendEvent::AttentionCreated { attention: _, group } = frame.payload
            && group.grouping_key == format!("worker_question|{exec1_id}|{oq1_id}")
        {
            assert_eq!(group.product_id, product_id);
            found_attention = true;
        }
    }
    assert!(
        found_attention,
        "committed cross-execution supersession must publish AttentionCreated to subscribed clients"
    );
}
