//! Queue-failure requeue of an unchanged PR head.

use super::*;

#[tokio::test]
async fn a_queue_requeue_submits_the_same_head_even_when_the_executor_would_hold() {
    let f = fixture(APPROVED);
    f.request_accepted(APPROVED);
    f.github.during.lock().unwrap().hold_before_submit = true;
    let outcome = requeue_after_queue_failure(&f.db, &f.candidate, &f.github, APPROVED)
        .await
        .unwrap();
    assert_eq!(
        outcome,
        boss_engine_merge_poller::queue_ci_contract::QueueRequeueSubmission::Submitted
    );
    assert_eq!(f.github.merges(), vec![APPROVED.to_owned()]);
}

#[tokio::test]
async fn a_queue_requeue_records_a_failed_merge_observation_when_submit_fails() {
    let f = fixture(APPROVED);
    f.request_accepted(APPROVED);
    *f.github.refuse_with.lock().unwrap() = Some("GitHub rejected the merge".into());
    let err = requeue_after_queue_failure(&f.db, &f.candidate, &f.github, APPROVED)
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("GitHub rejected the merge"), "{err:#}");
    let history: Vec<_> =
        f.db.list_task_field_audit(&f.candidate.work_item_id)
            .unwrap()
            .into_iter()
            .filter(|row| row.property == "merge_intent")
            .map(|row| {
                let event: serde_json::Value = serde_json::from_str(row.new_value.as_deref().unwrap()).unwrap();
                (event["event"].as_str().unwrap().to_owned(), row.reason_code)
            })
            .collect();
    assert!(
        history.iter().any(|(event, _)| event == "merge_attempted"),
        "submit must record the attempt: {history:?}"
    );
    assert!(
        history
            .iter()
            .any(|(event, reason)| event == "attempt_failed" && reason.as_deref() == Some("merge_queue_requeue_error")),
        "a failed requeue must record a merge-failure observation: {history:?}"
    );
}

#[tokio::test]
async fn a_queue_requeue_records_a_disarm_when_rearm_fails_after_acceptance() {
    let f = fixture(APPROVED);
    f.request_accepted(APPROVED);
    f.db.connect()
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER fail_rearm BEFORE UPDATE OF decided_head_sha ON merge_intents
             BEGIN SELECT RAISE(ABORT, 'rearm failed'); END;",
        )
        .unwrap();

    let err = requeue_after_queue_failure(&f.db, &f.candidate, &f.github, APPROVED)
        .await
        .unwrap_err();

    assert!(format!("{err:#}").contains("rearm failed"), "{err:#}");
    assert_eq!(f.github.merges(), vec![APPROVED.to_owned()]);
    assert!(
        f.db.merge_disarm_pending(&f.candidate.work_item_id, PR).unwrap(),
        "an accepted merge that could not be recorded must be disarmed"
    );
}

#[tokio::test]
async fn a_queue_requeue_reports_a_request_that_ended_during_the_call() {
    let f = fixture(APPROVED);
    f.request_accepted(APPROVED);
    let db = f.db.clone();
    let work_item_id = f.candidate.work_item_id.clone();
    f.github.during.lock().unwrap().callback = Some(Box::new(move || {
        db.park_work_item_as_actor(&work_item_id, true, Some("later"), "human")
            .unwrap();
    }));

    let outcome = requeue_after_queue_failure(&f.db, &f.candidate, &f.github, APPROVED)
        .await
        .unwrap();

    assert_eq!(
        outcome,
        boss_engine_merge_poller::queue_ci_contract::QueueRequeueSubmission::RequestEnded
    );
    assert!(
        f.db.merge_disarm_pending(&f.candidate.work_item_id, PR).unwrap(),
        "the accepted merge must be disarmed when the request ended"
    );
}
