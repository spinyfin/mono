//! The authoritative layout of local worker slots.
//!
//! A slot is a persisted number: it appears in session names and stored worker
//! identities. Grow the layout by appending a [`SlotBlock`] over unallocated
//! slots; never move or renumber an existing one. Remote virtual slots are not
//! part of this table.

pub mod prose;
pub mod swift;

#[cfg(test)]
mod tests;

/// The local pool a block of slots belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotPool {
    Main,
    Automation,
    Review,
    Progression,
}

impl SlotPool {
    pub const ALL: [Self; 4] = [Self::Main, Self::Automation, Self::Review, Self::Progression];
}

/// Consecutive slots holding consecutive indexes of one pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlotBlock {
    pub pool: SlotPool,
    pub first_slot: u8,
    /// Pool-local index (from 1) held by `first_slot`.
    pub first_index: u32,
    pub len: u8,
    /// Overflow slots serve explicit launches only and are not regular capacity.
    pub overflow: bool,
}

impl SlotBlock {
    const fn regular(pool: SlotPool, first_slot: u8, first_index: u32, len: u8) -> Self {
        Self {
            pool,
            first_slot,
            first_index,
            len,
            overflow: false,
        }
    }

    pub const fn last_slot(&self) -> u8 {
        self.first_slot + (self.len - 1)
    }

    pub const fn last_index(&self) -> u32 {
        self.first_index + (self.len - 1) as u32
    }

    pub const fn contains_slot(&self, slot: u8) -> bool {
        slot >= self.first_slot && slot <= self.last_slot()
    }
}

/// Every allocated local slot, in ascending slot order.
pub const BLOCKS: &[SlotBlock] = &[
    SlotBlock::regular(SlotPool::Main, 1, 1, 16),
    SlotBlock::regular(SlotPool::Automation, 17, 1, 8),
    SlotBlock::regular(SlotPool::Review, 25, 1, 16),
    SlotBlock::regular(SlotPool::Progression, 41, 1, 4),
    SlotBlock::regular(SlotPool::Main, 45, 17, 16),
    SlotBlock {
        pool: SlotPool::Main,
        first_slot: 61,
        first_index: 33,
        len: 8,
        overflow: true,
    },
    SlotBlock::regular(SlotPool::Main, 69, 41, 68),
];

// Blocks are non-empty, ascending and disjoint; slot 0 is never allocated.
const _: () = {
    let mut i = 0;
    let mut previous_last = 0;
    while i < BLOCKS.len() {
        assert!(BLOCKS[i].len > 0 && BLOCKS[i].first_slot > previous_last);
        previous_last = BLOCKS[i].last_slot();
        i += 1;
    }
};

const fn count(pool: SlotPool, overflow: bool) -> usize {
    let mut i = 0;
    let mut total = 0;
    while i < BLOCKS.len() {
        if BLOCKS[i].pool as u8 == pool as u8 && BLOCKS[i].overflow == overflow {
            total += BLOCKS[i].len as usize;
        }
        i += 1;
    }
    total
}

/// Regular (non-overflow) slots allocated to `pool`.
pub const fn regular_capacity(pool: SlotPool) -> usize {
    count(pool, false)
}

/// Extra main-pool slots available to explicit launches.
pub const OVERFLOW_CAPACITY: usize = count(SlotPool::Main, true);

/// The block holding `slot`, or `None` for an unallocated slot.
pub fn block_for_slot(slot: u8) -> Option<&'static SlotBlock> {
    BLOCKS.iter().find(|block| block.contains_slot(slot))
}

/// The slot holding `pool`'s `index`, or `None` beyond the pool's allocation.
pub fn slot_for_index(pool: SlotPool, index: u32) -> Option<u8> {
    BLOCKS
        .iter()
        .find(|block| block.pool == pool && (block.first_index..=block.last_index()).contains(&index))
        .map(|block| block.first_slot + (index - block.first_index) as u8)
}

const fn pool_eq(left: SlotPool, right: SlotPool) -> bool {
    left as u8 == right as u8
}

/// Pool-local index of the `ordinal`-th allocated slot of `pool`.
///
/// Regular blocks are visited in table order, then overflow blocks.
/// `ordinal` is 0-based across that sequence, which is also a worker
/// pool's slot-vector position. Appending a regular block therefore
/// keeps overflow identities on overflow ordinals.
pub const fn index_for_ordinal(pool: SlotPool, ordinal: usize) -> Option<u32> {
    index_for_ordinal_in(BLOCKS, pool, ordinal)
}

const fn index_for_ordinal_in(blocks: &[SlotBlock], pool: SlotPool, mut ordinal: usize) -> Option<u32> {
    let mut pass = 0;
    while pass < 2 {
        let overflow = pass == 1;
        let mut i = 0;
        while i < blocks.len() {
            if pool_eq(blocks[i].pool, pool) && blocks[i].overflow == overflow {
                let len = blocks[i].len as usize;
                if ordinal < len {
                    return Some(blocks[i].first_index + ordinal as u32);
                }
                ordinal -= len;
            }
            i += 1;
        }
        pass += 1;
    }
    None
}

/// Inverse of [`index_for_ordinal`]: the 0-based ordinal of `index` in `pool`.
pub const fn ordinal_for_index(pool: SlotPool, index: u32) -> Option<usize> {
    ordinal_for_index_in(BLOCKS, pool, index)
}

const fn ordinal_for_index_in(blocks: &[SlotBlock], pool: SlotPool, index: u32) -> Option<usize> {
    let mut ordinal = 0;
    let mut pass = 0;
    while pass < 2 {
        let overflow = pass == 1;
        let mut i = 0;
        while i < blocks.len() {
            if pool_eq(blocks[i].pool, pool) && blocks[i].overflow == overflow {
                if index >= blocks[i].first_index && index <= blocks[i].last_index() {
                    return Some(ordinal + (index - blocks[i].first_index) as usize);
                }
                ordinal += blocks[i].len as usize;
            }
            i += 1;
        }
        pass += 1;
    }
    None
}
