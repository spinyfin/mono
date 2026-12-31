use super::*;

#[tokio::test]
async fn different_pr_intent_refusal_is_plain_and_preserves_request() {
    for stored_state in ["testing", "failed", "boss:superseded_by_conflict"] {
        let (state, _temp) = test_server_state(trunk_client_for("http://unused.invalid".to_owned()));
        let active_pr = "https://github.com/brianduff/flunge/pull/2143";
        let requested_pr = "https://github.com/brianduff/flunge/pull/2144";
        let (_, id) = seed_trunk_queue_chore(&state.work_db, "different-pr", requested_pr);
        seed_active_trunk_intent(&state.work_db, &id, active_pr, Some(stored_state));
        let active = state.work_db.get_active_trunk_merge_intent(&id).unwrap().unwrap();
        let sink = make_session_sink();
        reply_duplicate_trunk_merge_click(&sink, "request", id.clone(), requested_pr.to_owned(), active);
        match sink.next().await.unwrap().payload {
            FrontendEvent::WorkError { message } => {
                assert_eq!(
                    message,
                    "Another PR still has a merge request on this card; cancel that request before merging this PR."
                );
                assert_plain_merge_message(&message);
            }
            other => panic!("expected different-PR refusal, got {other:?}"),
        }
        let retained = state.work_db.get_active_trunk_merge_intent(&id).unwrap().unwrap();
        assert_eq!(retained.pr_url, active_pr);
        assert_eq!(retained.last_trunk_state.as_deref(), Some(stored_state));
        assert_eq!(retained.submit_count, 1);
    }
}

#[tokio::test]
async fn trunk_server_failure_has_plain_reply_and_rolls_back_intent() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/submitPullRequest"))
        .respond_with(ResponseTemplate::new(500).set_body_string("internal submitPullRequest failure"))
        .mount(&server)
        .await;
    let (state, _temp) = test_server_state(trunk_client_for(server.uri()));
    let (_, id) = seed_trunk_queue_chore(
        &state.work_db,
        "submit-server-failure",
        "https://github.com/brianduff/flunge/pull/980",
    );
    let sink = make_session_sink();
    handle_merge_when_ready(
        dispatch_ctx(&state, &sink),
        boss_protocol::rpc::MergeWhenReady {
            work_item_id: id.clone(),
            confirmed_revisions: vec![],
            design_plan_consent: None,
        },
    )
    .await;
    match sink.next().await.unwrap().payload {
        FrontendEvent::WorkError { message } => {
            assert_eq!(
                message,
                "This PR could not be added to the merge queue; try again shortly."
            );
            assert_plain_merge_message(&message);
        }
        other => panic!("expected submission refusal, got {other:?}"),
    }
    assert!(state.work_db.get_active_trunk_merge_intent(&id).unwrap().is_none());
    let WorkItem::Chore(task) = state.work_db.get_work_item(&id).unwrap() else {
        panic!("expected chore");
    };
    assert_eq!(task.merge_queue_state, None);
}

#[tokio::test]
async fn missing_card_reply_is_plain() {
    let (state, _temp) = test_server_state(trunk_client_for("http://unused.invalid".to_owned()));
    let sink = make_session_sink();
    handle_merge_when_ready(
        dispatch_ctx(&state, &sink),
        boss_protocol::rpc::MergeWhenReady {
            work_item_id: "missing-card".to_owned(),
            confirmed_revisions: vec![],
            design_plan_consent: None,
        },
    )
    .await;
    match sink.next().await.unwrap().payload {
        FrontendEvent::WorkError { message } => {
            assert_eq!(
                message,
                "This card could not be loaded; refresh the board and try again."
            );
            assert_plain_merge_message(&message);
        }
        other => panic!("expected missing-card refusal, got {other:?}"),
    }
}

#[test]
fn rebase_arm_reply_hides_diagnostic_details() {
    let message = rebase_arm_error(None, "trunk merge intent insert was ignored: internal_token");
    assert_eq!(message, "This PR was not queued for merging; try again shortly.");
    assert_plain_merge_message(&message);
}
