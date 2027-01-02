//! Pool-qualified identities, independent of runtime capacity and legacy slot offsets.

use std::num::NonZeroU32;

use boss_worker_slot_layout::{self as layout, SlotPool};
use serde::{Deserialize, Serialize};

use crate::{DispatchPool, REMOTE_SLOT_BASE};

/// Regular main-pool slots.
pub const MAIN_WORKER_CAPACITY: usize = layout::regular_capacity(SlotPool::Main);
/// Automation-pool slots.
pub const AUTOMATION_WORKER_CAPACITY: usize = layout::regular_capacity(SlotPool::Automation);
/// Review-pool slots.
pub const REVIEW_WORKER_CAPACITY: usize = layout::regular_capacity(SlotPool::Review);
/// Progression-pool slots.
pub const PROGRESSION_WORKER_CAPACITY: usize = layout::regular_capacity(SlotPool::Progression);
/// Extra slots that explicit main-worker launches may occupy.
pub const MAX_WORKER_OVERFLOW: usize = layout::OVERFLOW_CAPACITY;

// Local slots never reach into the remote virtual range.
const _: () = assert!(layout::BLOCKS[layout::BLOCKS.len() - 1].last_slot() < REMOTE_SLOT_BASE);

/// Whether `slot` is reserved for explicit launches beyond regular capacity.
pub fn is_overflow_slot(slot: u8) -> bool {
    layout::block_for_slot(slot).is_some_and(|block| block.overflow)
}

/// Allocated slot ranges for a pool, derived from the authoritative layout.
pub fn slot_ranges(pool: DispatchPool, overflow: bool) -> impl Iterator<Item = std::ops::RangeInclusive<u8>> {
    layout::BLOCKS
        .iter()
        .filter(move |block| block.pool == slot_pool(pool) && block.overflow == overflow)
        .map(|block| block.first_slot..=block.last_slot())
}

/// Pool-local index of the `ordinal`-th allocated slot of `pool`.
/// Regular blocks are visited in table order, then overflow.
/// `ordinal` is 0-based and matches a worker pool's slot-vector position.
pub fn index_for_ordinal(pool: DispatchPool, ordinal: usize) -> Option<u32> {
    layout::index_for_ordinal(slot_pool(pool), ordinal)
}

/// Inverse of [`index_for_ordinal`].
pub fn ordinal_for_index(pool: DispatchPool, index: u32) -> Option<usize> {
    layout::ordinal_for_index(slot_pool(pool), index)
}

/// Main-pool form of [`index_for_ordinal`]. Worker-pool construction, force-grow
/// and overflow re-adoption mint `worker-N` from this so appending a regular
/// main block cannot reuse overflow identities.
pub fn main_index_for_ordinal(ordinal: usize) -> Option<u32> {
    index_for_ordinal(DispatchPool::Main, ordinal)
}

/// Inverse of [`main_index_for_ordinal`].
pub fn ordinal_for_main_index(index: u32) -> Option<usize> {
    ordinal_for_index(DispatchPool::Main, index)
}

fn dispatch_pool(pool: SlotPool) -> DispatchPool {
    match pool {
        SlotPool::Main => DispatchPool::Main,
        SlotPool::Automation => DispatchPool::Automation,
        SlotPool::Review => DispatchPool::Review,
        SlotPool::Progression => DispatchPool::Progression,
    }
}

fn slot_pool(pool: DispatchPool) -> SlotPool {
    match pool {
        DispatchPool::Main => SlotPool::Main,
        DispatchPool::Automation => SlotPool::Automation,
        DispatchPool::Review => SlotPool::Review,
        DispatchPool::Progression => SlotPool::Progression,
    }
}

/// Remote virtual slots are not a dispatch pool: their execution can be of any kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerSlotPool {
    Local(DispatchPool),
    Remote,
}

/// A positive index within a pool, never a global numeric slot or persona lease.
/// The same index in two pools denotes two different identities.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerSlotIdentity {
    pub pool: WorkerSlotPool,
    pub index: NonZeroU32,
}

impl WorkerSlotIdentity {
    pub fn new(pool: WorkerSlotPool, index: u32) -> Option<Self> {
        Some(Self {
            pool,
            index: NonZeroU32::new(index)?,
        })
    }

    /// Decode a legacy slot. Local slots follow `boss_worker_slot_layout`,
    /// `REMOTE_SLOT_BASE..=u8::MAX` is remote, and every other value is invalid.
    pub fn from_legacy_slot(slot: u8) -> Option<Self> {
        if slot >= REMOTE_SLOT_BASE {
            return Self::new(WorkerSlotPool::Remote, u32::from(slot - (REMOTE_SLOT_BASE - 1)));
        }
        let block = layout::block_for_slot(slot)?;
        Self::new(
            WorkerSlotPool::Local(dispatch_pool(block.pool)),
            block.first_index + u32::from(slot - block.first_slot),
        )
    }

    /// Larger canonical identities cannot be squeezed into another pool's range.
    pub fn to_legacy_slot(self) -> Option<u8> {
        match self.pool {
            WorkerSlotPool::Local(pool) => layout::slot_for_index(slot_pool(pool), self.index.get()),
            WorkerSlotPool::Remote => u8::try_from(u32::from(REMOTE_SLOT_BASE) - 1 + self.index.get().min(256)).ok(),
        }
    }

    /// Parse pool worker IDs (`worker-N` up to the main pool's allocation,
    /// including overflow), plus `worker-200` through `worker-255` for remote
    /// virtual slots. Other ordinals are unallocated, not aliases for another
    /// pool. Noncanonical decimal spellings are rejected.
    pub fn from_legacy_worker_id(id: &str) -> Option<Self> {
        let (prefix, pool) = [
            ("worker-", WorkerSlotPool::Local(DispatchPool::Main)),
            ("auto-worker-", WorkerSlotPool::Local(DispatchPool::Automation)),
            ("review-", WorkerSlotPool::Local(DispatchPool::Review)),
            ("progression-", WorkerSlotPool::Local(DispatchPool::Progression)),
        ]
        .into_iter()
        .find(|(prefix, _)| id.starts_with(prefix))?;
        let suffix = id.strip_prefix(prefix)?;
        let index = suffix.parse::<u32>().ok()?;
        if suffix != index.to_string() {
            return None;
        }
        if prefix == "worker-" && index >= u32::from(REMOTE_SLOT_BASE) {
            return Self::from_legacy_slot(u8::try_from(index).ok()?);
        }
        let identity = Self::new(pool, index)?;
        identity.to_legacy_slot()?;
        Some(identity)
    }

    pub fn to_legacy_worker_id(self) -> Option<String> {
        let slot = self.to_legacy_slot()?;
        let prefix = match self.pool {
            WorkerSlotPool::Local(DispatchPool::Main) => "worker-",
            WorkerSlotPool::Local(DispatchPool::Automation) => "auto-worker-",
            WorkerSlotPool::Local(DispatchPool::Review) => "review-",
            WorkerSlotPool::Local(DispatchPool::Progression) => "progression-",
            WorkerSlotPool::Remote => return Some(format!("worker-{slot}")),
        };
        Some(format!("{prefix}{}", self.index))
    }
}

#[cfg(test)]
mod tests;
