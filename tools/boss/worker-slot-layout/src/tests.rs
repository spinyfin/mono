use std::collections::HashSet;

use super::*;

#[test]
fn every_slot_allocates_one_identity_and_round_trips() {
    let mut identities = HashSet::new();
    for slot in 0..=u8::MAX {
        let Some(block) = block_for_slot(slot) else {
            continue;
        };
        let index = block.first_index + u32::from(slot - block.first_slot);
        assert!(
            identities.insert((block.pool as u8, index)),
            "slot {slot} reuses an identity"
        );
        assert_eq!(slot_for_index(block.pool, index), Some(slot));
    }
    assert_eq!(
        identities.len(),
        BLOCKS.iter().map(|block| usize::from(block.len)).sum()
    );
}

#[test]
fn pool_indexes_are_contiguous_and_rejected_outside_the_allocation() {
    for pool in SlotPool::ALL {
        let overflow = if pool == SlotPool::Main { OVERFLOW_CAPACITY } else { 0 };
        let total = (regular_capacity(pool) + overflow) as u32;
        for index in 1..=total {
            assert!(slot_for_index(pool, index).is_some(), "{pool:?} {index}");
        }
        assert_eq!(slot_for_index(pool, 0), None);
        assert_eq!(slot_for_index(pool, total + 1), None);
    }
}

#[test]
fn ordinals_walk_regular_blocks_then_overflow() {
    for pool in SlotPool::ALL {
        let mut ordinal = 0;
        let mut indexes = Vec::new();
        while let Some(index) = index_for_ordinal(pool, ordinal) {
            assert_eq!(ordinal_for_index(pool, index), Some(ordinal), "{pool:?} {index}");
            indexes.push(index);
            ordinal += 1;
        }
        let overflow = if pool == SlotPool::Main { OVERFLOW_CAPACITY } else { 0 };
        assert_eq!(indexes.len(), regular_capacity(pool) + overflow);
        assert_eq!(index_for_ordinal(pool, indexes.len()), None);
        assert_eq!(ordinal_for_index(pool, 0), None);

        let regular = regular_capacity(pool);
        for (position, index) in indexes.iter().copied().enumerate() {
            let slot = slot_for_index(pool, index).unwrap();
            let block = block_for_slot(slot).unwrap();
            assert_eq!(block.overflow, position >= regular, "{pool:?} ordinal {position}");
        }
    }
}
