use super::*;
use boss_protocol::worker_identity::MAX_WORKER_OVERFLOW;

#[tokio::test]
async fn overflow_is_bounded_reusable_and_excluded_from_ordinary_claims() {
    let pool = WorkerPool::new(MAX_WORKER_POOL_SIZE);
    for n in 0..MAX_WORKER_POOL_SIZE {
        pool.claim_working(&format!("regular-{n}"), None).await.unwrap();
    }
    for n in 0..MAX_WORKER_OVERFLOW {
        let id = pool
            .claim_worker_force_with_overflow(&format!("overflow-{n}"), None, true)
            .await
            .unwrap();
        assert_eq!(id, format!("worker-{}", MAX_WORKER_POOL_SIZE + n + 1));
        assert_eq!(slot_id_from_worker_id(&id), Some(61 + n as u8));
        pool.mark_working(&id).await;
    }
    assert_eq!(pool.busy_count().await, MAX_WORKER_POOL_SIZE + MAX_WORKER_OVERFLOW);
    assert!(
        pool.claim_worker_force_with_overflow("excess", None, true)
            .await
            .is_none()
    );
    assert_eq!(pool.slot_views().await.len(), MAX_WORKER_POOL_SIZE);
    pool.release_worker("worker-33", None).await;
    assert_eq!(pool.busy_count().await, MAX_WORKER_POOL_SIZE + MAX_WORKER_OVERFLOW - 1);
    assert!(pool.claim_worker("automatic", None).await.is_none());
    assert!(pool.claim_worker_force("recovery", None).await.is_none());
    assert!(pool.claim_worker_spill("automation", None, usize::MAX).await.is_none());
    assert_eq!(
        pool.claim_worker_force_with_overflow("replacement", None, true)
            .await
            .as_deref(),
        Some("worker-33")
    );
    assert!(!pool.release_worker_if_execution("worker-33", "overflow-0", None).await);
    assert!(pool.release_worker_if_execution("worker-33", "replacement", None).await);
}

#[tokio::test]
async fn other_pools_never_gain_overflow() {
    for pool in [
        WorkerPool::new_automation(MAX_AUTOMATION_POOL_SIZE),
        WorkerPool::new_review(MAX_REVIEW_POOL_SIZE),
        WorkerPool::new_progression(MAX_PROGRESSION_POOL_SIZE),
    ] {
        for n in 0..pool.hard_cap() {
            pool.claim_worker(&format!("exec-{n}"), None).await.unwrap();
        }
        assert!(
            pool.claim_worker_force_with_overflow("excess", None, true)
                .await
                .is_none()
        );
    }
}
