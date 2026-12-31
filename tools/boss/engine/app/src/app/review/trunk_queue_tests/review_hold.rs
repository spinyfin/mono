use super::*;

use boss_protocol::{CREATED_VIA_PR_REVIEW_PREFIX, CreateRevisionInput};
use boss_work_db::{FakePrStateChecker, PrOpenState, TRUNK_INTENT_HELD_CANCELLED, TRUNK_INTENT_HELD_FOR_REVIEW};

/// A review fix holds a standing request while its submit is still pending at
/// Trunk. The request must survive the reply unchanged, so that releasing the
/// hold still has something to resubmit.
#[tokio::test]
async fn a_hold_started_during_the_submit_keeps_the_held_request() {
    let server = MockServer::start().await;
    let (state, _temp) = test_server_state(trunk_client_for(server.uri()));
    let pr_url = "https://github.com/brianduff/flunge/pull/2150";
    let (_, work_item_id) = seed_trunk_queue_chore(&state.work_db, "held-mid-submit", pr_url);
    state
        .work_db
        .record_merge_intent(&work_item_id, pr_url, Some("head-1"))
        .unwrap();

    let held_request = Arc::new(std::sync::Mutex::new(None));
    let (db, id, seen) = (state.work_db.clone(), work_item_id.clone(), held_request.clone());
    Mock::given(method("POST"))
        .and(path("/submitPullRequest"))
        .respond_with(move |_: &wiremock::Request| {
            db.create_review_finding_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(&id)
                    .description("Change it")
                    .created_via(format!("{CREATED_VIA_PR_REVIEW_PREFIX}finding-1"))
                    .build(),
                &FakePrStateChecker::always(PrOpenState::Open),
                true,
            )
            .unwrap();
            *seen.lock().unwrap() = db.active_merge_intent(&id, pr_url).unwrap();
            ResponseTemplate::new(200).set_body_json(serde_json::json!({}))
        })
        .expect(1)
        .mount(&server)
        .await;
    let sink = make_session_sink();

    handle_merge_when_ready(
        dispatch_ctx(&state, &sink),
        boss_protocol::rpc::MergeWhenReady {
            confirmed_revisions: vec![],
            work_item_id: work_item_id.clone(),
            design_plan_consent: None,
        },
    )
    .await;

    match sink.next().await.expect("a response should be enqueued").payload {
        FrontendEvent::MergeWhenReadyAccepted { action, .. } => assert_eq!(action, "merge_request_recorded"),
        other => panic!("expected the request to be reported as held, got {other:?}"),
    }
    let held = held_request.lock().unwrap().clone().expect("a held request");
    assert!(held.reason.is_some(), "the hold records why it waits");
    let after = state
        .work_db
        .active_merge_intent(&work_item_id, pr_url)
        .unwrap()
        .expect("the request still stands");
    assert_eq!((after.id, after.reason), (held.id, held.reason));
    let WorkItem::Chore(task) = state.work_db.get_work_item(&work_item_id).unwrap() else {
        panic!("expected a chore");
    };
    assert_ne!(task.merge_queue_state.as_deref(), Some("queued"));

    // Release: the poller confirms the cancel, then the settle step asks for
    // the PR to be submitted again.
    let submission = state
        .work_db
        .get_active_trunk_merge_intent(&work_item_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        submission.last_trunk_state.as_deref(),
        Some(TRUNK_INTENT_HELD_FOR_REVIEW)
    );
    assert!(
        state
            .work_db
            .confirm_trunk_merge_intent_hold_cancel(&submission.id, submission.last_trunk_state_at.as_deref())
            .unwrap()
    );
    assert!(
        state
            .work_db
            .mark_active_trunk_intent_awaiting_resubmit(&work_item_id, &[TRUNK_INTENT_HELD_CANCELLED])
            .unwrap()
    );
    server.verify().await;
}
