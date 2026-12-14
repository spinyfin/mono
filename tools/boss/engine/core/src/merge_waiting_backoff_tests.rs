use super::*;
use boss_engine_merge_poller::Cooldown;

#[tokio::test]
async fn rate_limit_cools_down_without_spending_the_refusal_budget() {
    let (_dir, db, candidate, mut executor) = fixture();
    executor.failure = Some("rate_limit");
    let probe = probe(&candidate, OpenPrStatus::clean());
    let cooldown = Cooldown::new();
    let now_before = boss_engine_utils::epoch_time::now_epoch_secs();
    assert_eq!(
        resume(&db, &candidate, &probe, &executor, true, &cooldown)
            .await
            .unwrap(),
        ResumeOutcome::Progressed
    );
    assert!(cooldown.active(std::time::Instant::now()));
    let intent = db
        .active_merge_intent(&candidate.work_item_id, &candidate.pr_url)
        .unwrap()
        .unwrap();
    // Persisted retry is scheduled no earlier than the shared cooldown end.
    let cooldown_secs = boss_engine_merge_poller::MERGE_DISARM_COOLDOWN.as_secs() as i64;
    assert!(!db.merge_retry_due(&intent.id, now_before + cooldown_secs - 1).unwrap());
    // Even if a persisted retry is due, an active cooldown still holds the call.
    db.schedule_github_merge_retry(&intent.id, 0, 0, "GitHub rate limit")
        .unwrap();
    for _ in 0..5 {
        assert_eq!(
            resume(&db, &candidate, &probe, &executor, true, &cooldown)
                .await
                .unwrap(),
            ResumeOutcome::Unchanged
        );
    }
    assert_eq!(executor.heads.lock().unwrap().len(), 1);
    assert_eq!(with_streaks(&intent.id, |s| s.refusals), 0);
    forget_streaks(&intent.id);
}

#[tokio::test]
async fn rate_limited_waiting_merge_publishes_card_refresh() {
    let (_dir, db, candidate, mut executor) = fixture();
    executor.failure = Some("rate_limit");
    let probe = probe(&candidate, OpenPrStatus::clean());
    let cooldown = Cooldown::new();
    let publisher = crate::test_support::RecordingPublisher::default();

    assert!(!resume_waiting_merge_with_guard(&db, &publisher, &candidate, &probe, &executor, true, &cooldown).await);
    assert_eq!(publisher.lifecycle_reasons().await, vec!["waiting_merge_progress"]);
}

#[tokio::test]
async fn disabled_guard_ignores_cooldown_and_keeps_bounded_refusals() {
    super::super::super::with_merge_transient_retry_enabled(false, async {
        let (_dir, db, candidate, mut executor) = fixture();
        executor.failure = Some("rate_limit");
        let probe = probe(&candidate, OpenPrStatus::clean());
        let cooldown = Cooldown::new();
        cooldown.start(
            std::time::Instant::now(),
            boss_engine_merge_poller::MERGE_DISARM_COOLDOWN,
        );
        for _ in 0..UNCLASSIFIED_REFUSAL_LIMIT {
            resume(&db, &candidate, &probe, &executor, false, &cooldown)
                .await
                .unwrap();
        }
        assert_eq!(
            executor.heads.lock().unwrap().len(),
            UNCLASSIFIED_REFUSAL_LIMIT as usize
        );
        assert!(
            db.active_merge_intent(&candidate.work_item_id, &candidate.pr_url)
                .unwrap()
                .is_none()
        );
    })
    .await;
}
