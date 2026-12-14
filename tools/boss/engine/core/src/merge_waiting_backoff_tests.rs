use super::*;
use boss_engine_merge_poller::Cooldown;

#[tokio::test]
async fn rate_limit_cools_down_without_spending_the_refusal_budget() {
    let (_dir, db, candidate, mut executor) = fixture();
    executor.failure = Some("rate_limit");
    let probe = probe(&candidate, OpenPrStatus::clean());
    let cooldown = Cooldown::new();
    assert_eq!(
        resume(&db, &candidate, &probe, &executor, true, &cooldown)
            .await
            .unwrap(),
        ResumeOutcome::Unchanged
    );
    assert!(cooldown.active(std::time::Instant::now()));
    for _ in 0..5 {
        resume(&db, &candidate, &probe, &executor, true, &cooldown)
            .await
            .unwrap();
    }
    assert_eq!(executor.heads.lock().unwrap().len(), 1);
    let intent = db
        .active_merge_intent(&candidate.work_item_id, &candidate.pr_url)
        .unwrap()
        .unwrap();
    assert_eq!(with_streaks(&intent.id, |s| s.refusals), 0);
    forget_streaks(&intent.id);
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
