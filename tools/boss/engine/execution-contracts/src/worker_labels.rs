//! Slot display labels for dispatch JSON and `bossctl dispatch diagnose`.

use boss_protocol::DispatchPool;
use boss_protocol::worker_identity::{WorkerSlotIdentity, WorkerSlotPool, is_overflow_slot, main_ordinal_for_index};

use crate::{MAX_WORKER_POOL_SIZE, WORKER_PAGE_SIZE};

/// Page name stored in `dispatch.jsonl` `page` details for an
/// interactive/main-pool `slot_id` (page 0 `"Bridge Crew"`, page 1
/// `"Lower Decks"`, later pages `"Deck N"`), or `None` for slots outside
/// that pool (automation, review, progression, or remote virtual slots).
/// Kept for stable JSON spelling in `dispatch.jsonl`; `bossctl dispatch
/// diagnose` omits the `page` field from rendered details and uses
/// [`worker_pool_display_label`] instead.
pub fn worker_page_label(slot_id: u8) -> Option<String> {
    let identity = WorkerSlotIdentity::from_legacy_slot(slot_id)?;
    if identity.pool != WorkerSlotPool::Local(DispatchPool::Main) {
        return None;
    }
    let ordinal = main_ordinal_for_index(identity.index.get())?;
    if ordinal >= MAX_WORKER_POOL_SIZE {
        return None;
    }
    Some(match ordinal / WORKER_PAGE_SIZE {
        0 => "Bridge Crew".to_owned(),
        1 => "Lower Decks".to_owned(),
        n => format!("Deck {}", n + 1),
    })
}

/// User-facing pool name for a legacy slot (`"interactive"`, `"automation"`,
/// `"overflow"`, `"review"`, `"progression"`, or `"remote"`). Used by
/// `bossctl dispatch diagnose` to label each slot with its physical pool
/// (including the upper interactive slots and remote virtual slots).
pub fn worker_pool_display_label(slot_id: u8) -> Option<&'static str> {
    let identity = WorkerSlotIdentity::from_legacy_slot(slot_id)?;
    if is_overflow_slot(slot_id) {
        return Some("overflow");
    }
    Some(match identity.pool {
        WorkerSlotPool::Local(DispatchPool::Main) => "interactive",
        WorkerSlotPool::Local(DispatchPool::Automation) => "automation",
        WorkerSlotPool::Local(DispatchPool::Review) => "review",
        WorkerSlotPool::Local(DispatchPool::Progression) => "progression",
        WorkerSlotPool::Remote => "remote",
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOWER_MAIN_SLOTS: u8 = 16;

    #[test]
    fn worker_page_label_partitions_interactive_pool_only() {
        for slot in 1u8..=WORKER_PAGE_SIZE as u8 {
            assert_eq!(worker_page_label(slot).as_deref(), Some("Bridge Crew"), "slot {slot}");
        }
        for slot in (WORKER_PAGE_SIZE as u8 + 1)..=LOWER_MAIN_SLOTS {
            assert_eq!(worker_page_label(slot).as_deref(), Some("Lower Decks"), "slot {slot}");
        }
        for slot in 45u8..=52 {
            assert_eq!(worker_page_label(slot).as_deref(), Some("Deck 3"), "slot {slot}");
        }
        for slot in 53u8..=60 {
            assert_eq!(worker_page_label(slot).as_deref(), Some("Deck 4"), "slot {slot}");
        }
        // The page after Deck 4 starts past the overflow slots.
        assert_eq!(worker_page_label(69).as_deref(), Some("Deck 5"));
        assert_eq!(worker_page_label(136).as_deref(), Some("Deck 13"));
        assert_eq!(worker_page_label(0), None);
        assert_eq!(worker_page_label(61), None);
        assert_eq!(worker_page_label(137), None);
        assert_eq!(worker_page_label(LOWER_MAIN_SLOTS + 1), None);
        assert_eq!(worker_page_label(boss_protocol::REMOTE_SLOT_BASE), None);
    }

    #[test]
    fn worker_pool_display_label_names_each_pool() {
        for slot in 1u8..=LOWER_MAIN_SLOTS {
            assert_eq!(worker_pool_display_label(slot), Some("interactive"), "slot {slot}");
        }
        for slot in (45u8..=60).chain(69..=136) {
            assert_eq!(worker_pool_display_label(slot), Some("interactive"), "slot {slot}");
        }
        assert_eq!(worker_pool_display_label(17), Some("automation"));
        assert_eq!(worker_pool_display_label(24), Some("automation"));
        assert_eq!(worker_pool_display_label(25), Some("review"));
        assert_eq!(worker_pool_display_label(40), Some("review"));
        assert_eq!(worker_pool_display_label(41), Some("progression"));
        assert_eq!(worker_pool_display_label(44), Some("progression"));
        assert_eq!(
            worker_pool_display_label(boss_protocol::REMOTE_SLOT_BASE),
            Some("remote")
        );
        assert_eq!(worker_pool_display_label(0), None);
        for slot in 61u8..=68 {
            assert_eq!(worker_pool_display_label(slot), Some("overflow"), "slot {slot}");
        }
        assert_eq!(worker_pool_display_label(137), None);
    }
}
