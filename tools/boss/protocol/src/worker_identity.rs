//! Pool-qualified identities, independent of runtime capacity and legacy slot offsets.

use std::num::NonZeroU32;

use serde::{Deserialize, Serialize};

use crate::{DispatchPool, REMOTE_SLOT_BASE};

/// First legacy slot of the upper main range (main indexes 17..=32).
const MAIN_UPPER_SLOT_FIRST: u8 = 45;
/// Last legacy slot of the upper main range, including explicit-launch overflow.
const MAIN_UPPER_SLOT_LAST: u8 = MAIN_OVERFLOW_SLOT_FIRST + MAX_WORKER_OVERFLOW as u8 - 1;
const MAIN_OVERFLOW_SLOT_FIRST: u8 = 61;

/// Explicit main-worker launches may occupy eight extra slots.
pub const MAX_WORKER_OVERFLOW: usize = 8;

const _: () =
    assert!(MAX_WORKER_OVERFLOW > 0 && MAX_WORKER_OVERFLOW <= (REMOTE_SLOT_BASE - MAIN_OVERFLOW_SLOT_FIRST) as usize);

/// Overflow slots follow all regular local pools.
pub fn is_overflow_slot(slot: u8) -> bool {
    (MAIN_OVERFLOW_SLOT_FIRST..=MAIN_UPPER_SLOT_LAST).contains(&slot)
}
/// `legacy slot - offset` is the main index for the upper main range.
const MAIN_UPPER_SLOT_OFFSET: u8 = 28;
const MAIN_UPPER_INDEX_LAST: u32 = (MAIN_UPPER_SLOT_LAST - MAIN_UPPER_SLOT_OFFSET) as u32;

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

    /// Decode only the frozen legacy allocation ranges. Gaps are invalid.
    ///
    /// | legacy slots | identity |
    /// |---|---|
    /// | 1..=16 | main 1..=16 |
    /// | 17..=24 | automation 1..=8 |
    /// | 25..=40 | review 1..=16 |
    /// | 41..=44 | progression 1..=4 |
    /// | 45..=60 | main 17..=32 |
    /// | 61..=68 | main overflow 33..=40 |
    /// | 69..=199 | unallocated |
    /// | `REMOTE_SLOT_BASE..=u8::MAX` | remote |
    ///
    /// Main indexes 17..=32 sit above the progression range rather than
    /// shifting the automation, review and progression ranges, so no existing
    /// slot number moves.
    ///
    /// Keep these constants in sync with `execution-contracts` pool-size
    /// constants (verified by `legacy_codec_boundaries_match_pool_size_constants`
    /// in `tools/boss/engine/execution-contracts/src/lib.rs`).
    pub fn from_legacy_slot(slot: u8) -> Option<Self> {
        let (pool, offset) = match slot {
            1..=16 => (WorkerSlotPool::Local(DispatchPool::Main), 0),
            MAIN_UPPER_SLOT_FIRST..=MAIN_UPPER_SLOT_LAST => {
                (WorkerSlotPool::Local(DispatchPool::Main), MAIN_UPPER_SLOT_OFFSET)
            }
            17..=24 => (WorkerSlotPool::Local(DispatchPool::Automation), 16),
            25..=40 => (WorkerSlotPool::Local(DispatchPool::Review), 24),
            41..=44 => (WorkerSlotPool::Local(DispatchPool::Progression), 40),
            REMOTE_SLOT_BASE..=u8::MAX => (WorkerSlotPool::Remote, REMOTE_SLOT_BASE - 1),
            _ => return None,
        };
        Self::new(pool, u32::from(slot - offset))
    }

    /// Larger canonical identities cannot be squeezed into another pool's range.
    pub fn to_legacy_slot(self) -> Option<u8> {
        let (offset, count) = match self.pool {
            WorkerSlotPool::Local(DispatchPool::Main) => {
                let index = self.index.get();
                return match index {
                    1..=16 => Some(index as u8),
                    17..=MAIN_UPPER_INDEX_LAST => Some((index + u32::from(MAIN_UPPER_SLOT_OFFSET)) as u8),
                    _ => None,
                };
            }
            WorkerSlotPool::Local(DispatchPool::Automation) => (16, 8),
            WorkerSlotPool::Local(DispatchPool::Review) => (24, 16),
            WorkerSlotPool::Local(DispatchPool::Progression) => (40, 4),
            WorkerSlotPool::Remote => (u32::from(REMOTE_SLOT_BASE) - 1, 256 - u32::from(REMOTE_SLOT_BASE)),
        };
        (self.index.get() <= count).then(|| (offset + self.index.get()) as u8)
    }

    /// Parse pool worker IDs (`worker-1` through `worker-40` for the main pool),
    /// plus `worker-200` through `worker-255` for remote virtual slots.
    /// `worker-41` through `worker-199` are unallocated, not aliases for another pool. Noncanonical decimal spellings are rejected.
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
