use super::*;

#[tokio::test]
async fn a_merge_github_never_answered_is_asked_for_again_on_the_next_settle() {
    let f = fixture(APPROVED);
    let requested = f.request_accepted(APPROVED);
    f.attempt_ended();
    let repair = conflict_attempt(&f, APPROVED, "base");
    f.db.mark_conflict_resolution_succeeded(&repair, Some(APPROVED))
        .unwrap();
    *f.github.unanswered.lock().unwrap() = 1;
    let events = f.settle_recording().await;
    assert_eq!(f.github.merges(), [APPROVED]);
    assert_eq!(
        events,
        vec![(
            f.candidate.product_id.clone(),
            f.candidate.work_item_id.clone(),
            "merge_retry_scheduled".to_owned(),
        )],
        "scheduling a remerge retry must refresh the card with the retry reason and time"
    );
    assert_eq!(
        f.standing().unwrap().id,
        requested.id,
        "an outage does not cancel the click"
    );
    assert!(f.submitted_head().is_none());
    let backoff_events = f.settle_recording().await;
    assert!(backoff_events.is_empty(), "backoff-held settle does not republish");
    assert_eq!(f.github.merges().len(), 1, "backoff holds the next automatic request");
    f.make_merge_retry_due();
    f.settle().await;
    assert_eq!(f.github.merges().len(), 2);
    assert_eq!(f.submitted_head().as_deref(), Some(APPROVED));
    assert_eq!(f.standing().unwrap().automatic_merges, 1);
}

#[tokio::test]
async fn remerge_unanswered_uses_five_try_allowance_when_transient_retry_kill_switch_is_off() {
    let f = fixture(APPROVED);
    let requested = f.request_accepted(APPROVED);
    f.attempt_ended();
    let repair = conflict_attempt(&f, APPROVED, "base");
    f.db.mark_conflict_resolution_succeeded(&repair, Some(APPROVED))
        .unwrap();
    *f.github.unanswered.lock().unwrap() = u32::MAX;
    crate::merge_when_ready::with_merge_transient_retry_enabled(false, async {
        f.settle().await;
        assert_eq!(
            f.standing().unwrap().id,
            requested.id,
            "an outage does not cancel the click on the first unanswered attempt"
        );
        assert!(
            f.db.merge_retry_due(&requested.id, boss_engine_utils::epoch_time::now_epoch_secs())
                .unwrap(),
            "no retry row should be scheduled when kill switch is off"
        );
        for _ in 1..MAX_UNANSWERED_REMERGES {
            assert!(f.standing().is_some());
            f.settle().await;
        }
    })
    .await;
    assert!(f.standing().is_none());
    let shown = f.on_card().unwrap();
    assert_eq!(shown.status, MERGE_INTENT_LAPSED);
    assert_eq!(shown.reason.as_deref(), Some(MERGE_INTENT_REASON_REMERGE_UNANSWERED));
    let sentence = shown.detail.unwrap();
    assert!(sentence.contains("did not answer 5 automatic requests"), "{sentence}");
    assert!(!sentence.contains("refused"), "{sentence}");
}

#[tokio::test]
async fn an_outage_that_outlasts_the_bound_ends_the_request_without_blaming_a_refusal() {
    let f = fixture(APPROVED);
    f.request_accepted(APPROVED);
    f.attempt_ended();
    let repair = conflict_attempt(&f, APPROVED, "base");
    f.db.mark_conflict_resolution_succeeded(&repair, Some(APPROVED))
        .unwrap();
    *f.github.unanswered.lock().unwrap() = u32::MAX;
    for i in 0..6 {
        assert!(f.standing().is_some());
        if i > 0 {
            f.make_merge_retry_due();
        }
        f.settle().await;
    }
    assert!(f.standing().is_none());
    let shown = f.on_card().unwrap();
    assert_eq!(shown.status, MERGE_INTENT_NEEDS_REVIEW);
    assert_eq!(
        shown.reason.as_deref(),
        Some(MERGE_INTENT_REASON_GITHUB_RETRY_EXHAUSTED)
    );
    let sentence = shown.detail.unwrap();
    assert!(sentence.contains("after six attempts"), "{sentence}");
    assert!(!sentence.contains("refused"), "{sentence}");
}
