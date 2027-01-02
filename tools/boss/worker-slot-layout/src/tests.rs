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

#[test]
fn appended_regular_block_precedes_overflow_in_ordinal_order() {
    const BLOCKS_WITH_APPEND: &[SlotBlock] = &[
        SlotBlock::regular(SlotPool::Main, 1, 1, 2),
        SlotBlock::regular(SlotPool::Review, 3, 1, 1),
        SlotBlock {
            pool: SlotPool::Main,
            first_slot: 4,
            first_index: 3,
            len: 2,
            overflow: true,
        },
        SlotBlock::regular(SlotPool::Main, 6, 5, 2),
    ];

    // The appended regular workers come before the persisted overflow
    // identities even though their indexes and slots come after them.
    for (ordinal, index) in [1, 2, 5, 6, 3, 4].into_iter().enumerate() {
        assert_eq!(
            index_for_ordinal_in(BLOCKS_WITH_APPEND, SlotPool::Main, ordinal),
            Some(index)
        );
        assert_eq!(
            ordinal_for_index_in(BLOCKS_WITH_APPEND, SlotPool::Main, index),
            Some(ordinal)
        );
    }
    assert_eq!(index_for_ordinal_in(BLOCKS_WITH_APPEND, SlotPool::Main, 6), None);
    assert_eq!(ordinal_for_index_in(BLOCKS_WITH_APPEND, SlotPool::Main, 0), None);
    assert_eq!(ordinal_for_index_in(BLOCKS_WITH_APPEND, SlotPool::Main, 7), None);
    assert_eq!(index_for_ordinal_in(BLOCKS_WITH_APPEND, SlotPool::Review, 0), Some(1));
    assert_eq!(ordinal_for_index_in(BLOCKS_WITH_APPEND, SlotPool::Review, 1), Some(0));
    assert_eq!(index_for_ordinal_in(BLOCKS_WITH_APPEND, SlotPool::Review, 1), None);
    assert_eq!(ordinal_for_index_in(BLOCKS_WITH_APPEND, SlotPool::Review, 2), None);
}
