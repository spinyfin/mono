use super::*;

#[tokio::test]
async fn open_question_is_hidden_until_task_is_awaiting_an_answer() {
    let (state, _dir, _execution, task_id) = parked_question_task().await;
    let (tx, _rx) = tokio::sync::oneshot::channel::<()>();
    let sink = Arc::new(SessionSink::new(tx, crate::app::frontend_metrics::test_registry()));
    state.topic_broker.register_session("decisions", sink.clone()).await;
    state
        .topic_broker
        .subscribe("decisions", &["work.decisions".into()])
        .await;
    for (status, reason, expected) in [
        ("active", None, 0),
        ("done", None, 0),
        ("blocked", Some("dependencies"), 0),
        ("blocked", Some("awaiting_operator_answer"), 1),
    ] {
        let conn = state.work_db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET status = ?1, blocked_reason = ?2 WHERE id = ?3",
            rusqlite::params![status, reason, task_id],
        )
        .unwrap();
        // Recreate the proposal-before-finalization window: status changes
        // normally withdraw the fixture's already-parked question.
        conn.execute(
            "UPDATE operator_questions SET status = 'open', withdrawn_reason = NULL WHERE work_item_id = ?1",
            [&task_id],
        )
        .unwrap();
        drop(conn);
        state.topic_broker.refresh_decisions(&state.work_db, true).await;
        assert_eq!(next_snapshot(&sink).await.len(), expected, "{status}: {reason:?}");
    }
}

#[tokio::test]
async fn candidate_raise_is_visible_on_an_unparked_origin() {
    let (state, _dir, _execution, task_id) = parked_question_task().await;
    let conn = state.work_db.connect().unwrap();
    conn.execute(
        "UPDATE operator_questions SET question_kind = 'candidate_review' WHERE work_item_id = ?1",
        [&task_id],
    )
    .unwrap();
    conn.execute(
        "UPDATE tasks SET status = 'in_review', blocked_reason = NULL WHERE id = ?1",
        [&task_id],
    )
    .unwrap();
    let still_open: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM operator_questions WHERE work_item_id = ?1 AND status = 'open')",
            [&task_id],
            |row| row.get(0),
        )
        .unwrap();
    assert!(still_open, "candidate raise must survive an origin status change");
    drop(conn);
    let (tx, _rx) = tokio::sync::oneshot::channel::<()>();
    let sink = Arc::new(SessionSink::new(tx, crate::app::frontend_metrics::test_registry()));
    state.topic_broker.register_session("decisions", sink.clone()).await;
    state
        .topic_broker
        .subscribe("decisions", &["work.decisions".into()])
        .await;
    state.topic_broker.refresh_decisions(&state.work_db, true).await;
    assert_eq!(next_snapshot(&sink).await.len(), 1);
}

#[tokio::test]
async fn origin_gap_decision_is_visible_on_unparked_and_done_origin_and_clears_on_answer() {
    let (state, _dir, _execution, task_id) = parked_question_task().await;
    let conn = state.work_db.connect().unwrap();
    conn.execute(
        "UPDATE operator_questions SET status = 'withdrawn', withdrawn_reason = 'setup' WHERE work_item_id = ?1",
        [&task_id],
    )
    .unwrap();
    conn.execute(
        "UPDATE tasks SET status = 'active', blocked_reason = NULL WHERE id = ?1",
        [&task_id],
    )
    .unwrap();
    drop(conn);

    let question = boss_protocol::OperatorQuestion {
        text: "Use the shared environment for the blocked work?".into(),
        explanation: "Context:\nChoose whether to use the shared environment.\nYes:\nUse it.\nNo:\nLeave blocked.\nRecommendation:\nI recommend Yes because it is available.".into(),
        answer_type: boss_protocol::OperatorAnswerType::YesNo,
    };
    let outcome = state
        .work_db
        .record_origin_gap(
            &boss_work_db::OriginGapIntake::builder()
                .source_key("notif-origin-gap")
                .origin_task_id(&task_id)
                .blocker_kind(boss_work_db::BlockerKind::OwnerDecision)
                .summary("Run migration on staging")
                .reason("Needs owner approval")
                .unblock_condition("Owner chooses environment")
                .question(question)
                .build(),
        )
        .unwrap();
    let gap_qid = match outcome {
        boss_work_db::OriginGapIntakeOutcome::Recorded(gap) => gap.question_id.unwrap(),
        other => panic!("expected recorded gap, got {other:?}"),
    };

    let (tx, _rx) = tokio::sync::oneshot::channel::<()>();
    let sink = Arc::new(SessionSink::new(tx, crate::app::frontend_metrics::test_registry()));
    state.topic_broker.register_session("decisions", sink.clone()).await;
    state
        .topic_broker
        .subscribe("decisions", &["work.decisions".into()])
        .await;
    state.topic_broker.refresh_decisions(&state.work_db, true).await;
    let active_snapshot = next_snapshot(&sink).await;
    assert_eq!(active_snapshot.len(), 1);
    assert_eq!(active_snapshot[0].question_id, gap_qid);

    // Completing the origin must keep the open origin-gap decision in the feed.
    state
        .work_db
        .connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&task_id])
        .unwrap();
    state.topic_broker.refresh_decisions(&state.work_db, true).await;
    let done_snapshot = next_snapshot(&sink).await;
    assert_eq!(done_snapshot.len(), 1);
    assert_eq!(done_snapshot[0].question_id, gap_qid);

    // Answering clears it from the feed.
    state
        .work_db
        .answer_operator_question(&gap_qid, boss_protocol::OperatorAnswer::YesNo { value: true })
        .unwrap();
    state.topic_broker.refresh_decisions(&state.work_db, true).await;
    assert!(next_snapshot(&sink).await.is_empty());
}

async fn next_snapshot(sink: &SessionSink) -> Vec<boss_protocol::OperatorDecisionNotification> {
    let envelope = tokio::time::timeout(std::time::Duration::from_secs(2), sink.next())
        .await
        .unwrap()
        .unwrap();
    let FrontendEvent::OperatorDecisionSnapshot { questions } = envelope.payload else {
        panic!("expected decision snapshot: {envelope:?}");
    };
    questions
}

#[tokio::test]
async fn global_feed_discovers_question_and_cancels_after_answer() {
    let (state, _dir, _execution, task_id) = parked_question_task().await;
    let (tx, _rx) = tokio::sync::oneshot::channel::<()>();
    let sink = Arc::new(SessionSink::new(tx, crate::app::frontend_metrics::test_registry()));
    state.topic_broker.register_session("session-test", sink.clone()).await;
    crate::app::subscriptions::handle_subscribe(
        dispatch_with_peer(&state, &sink, None),
        FrontendRequest::Subscribe {
            topics: vec!["work.decisions".into()],
        },
    )
    .await;
    let questions = next_snapshot(&sink).await;
    let task = question_task(&state, &task_id);
    assert_eq!(questions.len(), 1);
    assert_eq!(questions[0].work_item_id, task_id);
    assert_eq!(questions[0].product_id, task.product_id);
    assert_eq!(questions[0].question_id, task.operator_question.unwrap().id);
    assert_eq!(
        questions[0].label,
        format!("#{}: {}", task.short_id.unwrap(), task.name)
    );
    assert!(matches!(
        sink.next().await.unwrap().payload,
        FrontendEvent::Subscribed { .. }
    ));
    // Resync re-subscribes an existing topic: it must still replay state.
    crate::app::subscriptions::handle_subscribe(
        dispatch_with_peer(&state, &sink, None),
        FrontendRequest::Subscribe {
            topics: vec!["work.decisions".into()],
        },
    )
    .await;
    assert_eq!(next_snapshot(&sink).await, questions);
    assert!(matches!(
        sink.next().await.unwrap().payload,
        FrontendEvent::Subscribed { .. }
    ));
    // The answer handler's normal work publisher must also refresh the global
    // feed, without a subscription to this task's product.
    answer_question(&state, &task_id, false).await;
    assert!(next_snapshot(&sink).await.is_empty());
}

#[tokio::test]
async fn execution_publisher_covers_creation_and_status_override_withdrawal() {
    let (state, _dir, _execution, task_id) = parked_question_task().await;
    let task = question_task(&state, &task_id);
    let (tx, _rx) = tokio::sync::oneshot::channel::<()>();
    let sink = Arc::new(SessionSink::new(tx, crate::app::frontend_metrics::test_registry()));
    state.topic_broker.register_session("decisions", sink.clone()).await;
    state
        .topic_broker
        .subscribe("decisions", &["work.decisions".into()])
        .await;
    state
        .publisher
        .publish_work_item_changed(&task.product_id, &task_id, "question_created")
        .await;
    assert_eq!(next_snapshot(&sink).await.len(), 1);
    state
        .work_db
        .update_work_item(
            &task_id,
            boss_protocol::WorkItemPatch {
                status: Some("todo".into()),
                ..Default::default()
            },
        )
        .unwrap();
    state
        .publisher
        .publish_work_item_changed(&task.product_id, &task_id, "status_edited")
        .await;
    assert!(next_snapshot(&sink).await.is_empty());
}
