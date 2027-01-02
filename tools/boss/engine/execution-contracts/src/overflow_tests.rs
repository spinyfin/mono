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
        let index = boss_protocol::worker_identity::main_index_for_ordinal(MAX_WORKER_POOL_SIZE + n).unwrap();
        assert_eq!(id, format!("worker-{index}"));
        assert_eq!(
            slot_id_from_worker_id(&id),
            boss_protocol::worker_identity::WorkerSlotIdentity::new(
                boss_protocol::worker_identity::WorkerSlotPool::Local(boss_protocol::DispatchPool::Main),
                index,
            )
            .unwrap()
            .to_legacy_slot()
        );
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

#[tokio::test]
async fn overflow_survivor_is_readopted_after_restart_without_reissuing_its_slot() {
    let original = WorkerPool::new(MAX_WORKER_POOL_SIZE);
    for n in 0..MAX_WORKER_POOL_SIZE {
        original.claim_working(&format!("regular-{n}"), None).await.unwrap();
    }
    let survivor = original
        .claim_worker_force_with_overflow("survivor", None, true)
        .await
        .unwrap();
    assert_eq!(survivor, "worker-33");
    drop(original);

    let restarted = WorkerPool::new(MAX_WORKER_POOL_SIZE);
    assert!(restarted.reclaim_slot(&survivor, "survivor").await);
    restarted.mark_working(&survivor).await;
    assert_eq!(restarted.busy_count().await, 1);
    assert!(restarted.claimed_execution_ids().await.contains("survivor"));
    assert!(restarted.reclaim_slot(&survivor, "survivor").await);
    assert!(!restarted.reclaim_slot(&survivor, "different-execution").await);
    for n in 0..MAX_WORKER_POOL_SIZE {
        restarted.claim_working(&format!("regular-{n}"), None).await.unwrap();
    }
    assert_eq!(restarted.busy_count().await, MAX_WORKER_POOL_SIZE + 1);
    assert_eq!(
        restarted
            .claim_worker_force_with_overflow("next", None, true)
            .await
            .as_deref(),
        Some("worker-34")
    );
    assert!(restarted.release_worker_if_execution(&survivor, "survivor", None).await);
    assert!(!restarted.claimed_execution_ids().await.contains("survivor"));
    assert_eq!(restarted.busy_count().await, MAX_WORKER_POOL_SIZE);
    assert!(restarted.claim_worker("automatic", None).await.is_none());
    assert_eq!(
        restarted
            .claim_worker_force_with_overflow("replacement", None, true)
            .await
            .as_deref(),
        Some("worker-33")
    );
}

#[tokio::test]
async fn overflow_readoption_restores_upper_boundary_and_rejects_invalid_identities() {
    let pool = WorkerPool::new(1);
    let beyond_allocation = format!("worker-{}", MAX_WORKER_POOL_SIZE + MAX_WORKER_OVERFLOW + 1);
    for invalid in [
        beyond_allocation.as_str(),
        "worker-200",
        "worker-033",
        "worker-0",
        "review-33",
    ] {
        assert!(!pool.reclaim_slot(invalid, "invalid").await, "{invalid}");
    }
    assert!(pool.reclaim_slot("worker-40", "last-overflow").await);
    assert_eq!(pool.busy_count().await, 1);
    assert_eq!(pool.capacity_sync(), 1);
    assert!(pool.claimed_execution_ids().await.contains("last-overflow"));
    assert!(
        pool.release_worker_if_execution("worker-40", "last-overflow", None)
            .await
    );
    assert_eq!(pool.busy_count().await, 0);
    assert!(pool.claimed_execution_ids().await.is_empty());
    for _ in 0..MAX_WORKER_POOL_SIZE {
        assert!(pool.claim_worker("regular", None).await.is_some());
    }
    assert!(pool.claim_worker("automatic", None).await.is_none());
    assert!(pool.claim_worker_force("forced", None).await.is_none());
    assert!(pool.claim_worker_spill("spill", None, usize::MAX).await.is_none());
    for other in [
        WorkerPool::new_automation(1),
        WorkerPool::new_review(1),
        WorkerPool::new_progression(1),
    ] {
        assert!(!other.reclaim_slot("worker-40", "wrong-pool").await);
        assert!(
            !other
                .reclaim_slot(&format!("{}{}", other.prefix, other.hard_cap + 1), "overflow")
                .await
        );
    }
}
