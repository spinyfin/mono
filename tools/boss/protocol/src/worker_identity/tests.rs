use boss_worker_slot_layout::{BLOCKS, block_for_slot};

use super::*;

/// Identities already persisted in session names and stored rows. These never
/// change, however the layout grows.
#[test]
fn persisted_identities_keep_their_slots() {
    for (slot, id) in [
        (1, "worker-1"),
        (16, "worker-16"),
        (17, "auto-worker-1"),
        (24, "auto-worker-8"),
        (25, "review-1"),
        (40, "review-16"),
        (41, "progression-1"),
        (44, "progression-4"),
        (45, "worker-17"),
        (60, "worker-32"),
        (61, "worker-33"),
        (68, "worker-40"),
        (200, "worker-200"),
        (255, "worker-255"),
    ] {
        let identity = WorkerSlotIdentity::from_legacy_worker_id(id).unwrap();
        assert_eq!(identity.to_legacy_slot(), Some(slot), "{id}");
        assert_eq!(WorkerSlotIdentity::from_legacy_slot(slot), Some(identity), "{id}");
        assert_eq!(identity.to_legacy_worker_id().as_deref(), Some(id));
    }
}

#[test]
fn every_slot_is_rejected_or_round_trips_to_a_unique_identity() {
    let mut ids = std::collections::HashSet::new();
    for slot in 0..=u8::MAX {
        let identity = WorkerSlotIdentity::from_legacy_slot(slot);
        assert_eq!(
            identity.is_some(),
            block_for_slot(slot).is_some() || slot >= REMOTE_SLOT_BASE,
            "{slot}"
        );
        assert_eq!(
            is_overflow_slot(slot),
            block_for_slot(slot).is_some_and(|block| block.overflow)
        );
        let Some(identity) = identity else { continue };
        assert_eq!(identity.to_legacy_slot(), Some(slot));
        let id = identity.to_legacy_worker_id().unwrap();
        assert_eq!(WorkerSlotIdentity::from_legacy_worker_id(&id), Some(identity), "{id}");
        assert!(ids.insert(id), "slot {slot} reuses a worker id");
    }
}

#[test]
fn invalid_and_overlapping_legacy_values_are_rejected() {
    let main_end = MAIN_WORKER_CAPACITY + MAX_WORKER_OVERFLOW;
    let past_the_end = [
        format!("worker-{}", main_end + 1),
        format!("auto-worker-{}", AUTOMATION_WORKER_CAPACITY + 1),
        format!("review-{}", REVIEW_WORKER_CAPACITY + 1),
        format!("progression-{}", PROGRESSION_WORKER_CAPACITY + 1),
    ];
    for id in past_the_end.iter().map(String::as_str).chain([
        "",
        "worker-0",
        "worker-199",
        "worker-256",
        "worker-01",
        "worker-+1",
        "worker--1",
        "worker-",
        "worker-a",
        "worker-4294967296",
        "remote-1",
        "review-0",
        "auto-worker-0",
        "progression-0",
    ]) {
        assert_eq!(WorkerSlotIdentity::from_legacy_worker_id(id), None, "{id}");
    }
    let first_unallocated = BLOCKS.iter().map(|block| block.last_slot()).max().unwrap() + 1;
    assert_eq!(WorkerSlotIdentity::from_legacy_slot(0), None);
    assert_eq!(WorkerSlotIdentity::from_legacy_slot(first_unallocated), None);
}

#[test]
fn canonical_indexes_are_positive_and_independent_of_legacy_capacity() {
    let pools = [
        WorkerSlotPool::Local(DispatchPool::Main),
        WorkerSlotPool::Local(DispatchPool::Automation),
        WorkerSlotPool::Local(DispatchPool::Review),
        WorkerSlotPool::Local(DispatchPool::Progression),
        WorkerSlotPool::Remote,
    ];
    for pool in pools {
        assert_eq!(WorkerSlotIdentity::new(pool, 0), None);
        for index in [33, 109, 256, 1024, u32::MAX] {
            let identity = WorkerSlotIdentity::new(pool, index).unwrap();
            let json = serde_json::to_string(&identity).unwrap();
            assert_eq!(serde_json::from_str::<WorkerSlotIdentity>(&json).unwrap(), identity);
            for other in pools {
                assert_eq!(
                    identity == WorkerSlotIdentity::new(other, index).unwrap(),
                    pool == other
                );
            }
            let remote_count = 256 - u32::from(REMOTE_SLOT_BASE);
            let main_count = (MAIN_WORKER_CAPACITY + MAX_WORKER_OVERFLOW) as u32;
            if (pool != WorkerSlotPool::Remote || index > remote_count)
                && (pool != WorkerSlotPool::Local(DispatchPool::Main) || index > main_count)
            {
                assert_eq!(identity.to_legacy_slot(), None);
                assert_eq!(identity.to_legacy_worker_id(), None);
            }
        }
    }
    assert!(serde_json::from_str::<WorkerSlotIdentity>(r#"{"pool":{"local":"main"},"index":0}"#).is_err());
}

#[test]
fn main_ordinals_walk_regular_blocks_then_overflow() {
    let mut ordinal = 0;
    let mut indexes = Vec::new();
    while let Some(index) = main_index_for_ordinal(ordinal) {
        assert_eq!(ordinal_for_main_index(index), Some(ordinal), "index {index}");
        let identity = WorkerSlotIdentity::new(WorkerSlotPool::Local(DispatchPool::Main), index).unwrap();
        let slot = identity.to_legacy_slot().unwrap();
        assert_eq!(is_overflow_slot(slot), ordinal >= MAIN_WORKER_CAPACITY, "{index}");
        indexes.push(index);
        ordinal += 1;
    }
    assert_eq!(indexes.len(), MAIN_WORKER_CAPACITY + MAX_WORKER_OVERFLOW);
    assert_eq!(main_index_for_ordinal(indexes.len()), None);
}

#[test]
fn persisted_main_identities_keep_their_ordinals() {
    assert_eq!(main_index_for_ordinal(0), Some(1));
    let worker_17 = WorkerSlotIdentity::from_legacy_worker_id("worker-17").unwrap();
    assert_eq!(worker_17.to_legacy_slot(), Some(45));
    assert_eq!(ordinal_for_main_index(worker_17.index.get()), Some(16));
    assert_eq!(main_index_for_ordinal(16), Some(17));
    let worker_33 = WorkerSlotIdentity::from_legacy_worker_id("worker-33").unwrap();
    assert_eq!(worker_33.to_legacy_slot(), Some(61));
    assert_eq!(
        ordinal_for_main_index(worker_33.index.get()),
        Some(MAIN_WORKER_CAPACITY)
    );
    assert_eq!(main_index_for_ordinal(MAIN_WORKER_CAPACITY), Some(33));
}
