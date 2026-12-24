//! In-memory registry of per-instance live state and lifecycle locks.

use std::collections::BTreeMap;
use std::sync::Arc;

use boss_protocol::MAIN_COORDINATOR_INSTANCE_ID;
use tokio::sync::Mutex;

/// The part of an instance's live state the registry itself reads and writes.
pub trait InstanceSlot: Default {
    /// Registered pane PID of a secondary instance.
    fn pane_pid(&self) -> Option<libc::pid_t>;
    fn set_pane_pid(&mut self, pid: Option<libc::pid_t>);
}

/// Registry holding `main` plus lazy per-device `device:<device_id>` ACP
/// coordinator instances, keyed by `instance_id`.
///
/// Secondary instances do not have an idle-reap timer yet; reaping waits for
/// measured traffic/RSS bounds under `client_api_limits`.
pub struct CoordinatorRegistry<S> {
    slots: BTreeMap<String, S>,
    instance_locks: BTreeMap<String, Arc<Mutex<()>>>,
}

impl<S> Default for CoordinatorRegistry<S> {
    fn default() -> Self {
        Self {
            slots: BTreeMap::new(),
            instance_locks: BTreeMap::new(),
        }
    }
}

impl<S: InstanceSlot> CoordinatorRegistry<S> {
    pub fn main(&self) -> Option<&S> {
        self.slots.get(MAIN_COORDINATOR_INSTANCE_ID)
    }

    pub fn main_mut(&mut self) -> &mut S {
        self.slot_mut(MAIN_COORDINATOR_INSTANCE_ID)
    }

    pub fn slot(&self, instance_id: &str) -> Option<&S> {
        self.slots.get(instance_id)
    }

    pub fn slot_mut(&mut self, instance_id: &str) -> &mut S {
        self.slots.entry(instance_id.to_owned()).or_default()
    }

    /// Every live slot, for engine shutdown.
    pub fn slots_mut(&mut self) -> impl Iterator<Item = &mut S> {
        self.slots.values_mut()
    }

    /// The lifecycle lock of a secondary instance. Locks are never dropped, so
    /// every caller for one id serializes on the same mutex, including callers
    /// that were waiting while the instance was removed.
    pub fn instance_lock(&mut self, instance_id: &str) -> Arc<Mutex<()>> {
        self.instance_locks.entry(instance_id.to_owned()).or_default().clone()
    }

    /// `main` followed by every secondary instance that has a slot.
    pub fn instance_ids(&self) -> Vec<String> {
        let secondary = self.slots.keys().filter(|id| *id != MAIN_COORDINATOR_INSTANCE_ID);
        std::iter::once(MAIN_COORDINATOR_INSTANCE_ID.to_owned())
            .chain(secondary.cloned())
            .collect()
    }

    /// Drop a secondary instance's slot. Refused for `main`.
    pub fn remove_secondary(&mut self, instance_id: &str) {
        if instance_id != MAIN_COORDINATOR_INSTANCE_ID {
            self.slots.remove(instance_id);
        }
    }

    /// Register or clear a secondary instance's pane PID. Clearing never
    /// creates a slot, so a stopped instance is not brought back.
    pub fn set_pane_pid(&mut self, instance_id: &str, pid: Option<libc::pid_t>) {
        match pid {
            Some(_) => self.slot_mut(instance_id).set_pane_pid(pid),
            None => {
                if let Some(slot) = self.slots.get_mut(instance_id) {
                    slot.set_pane_pid(None);
                }
            }
        }
    }

    pub fn secondary_pane_pids(&self) -> Vec<(String, libc::pid_t)> {
        self.slots
            .iter()
            .filter(|(id, _)| id.as_str() != MAIN_COORDINATOR_INSTANCE_ID)
            .filter_map(|(id, slot)| slot.pane_pid().map(|pid| (id.clone(), pid)))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Slot(Option<libc::pid_t>);

    impl InstanceSlot for Slot {
        fn pane_pid(&self) -> Option<libc::pid_t> {
            self.0
        }

        fn set_pane_pid(&mut self, pid: Option<libc::pid_t>) {
            self.0 = pid;
        }
    }

    #[test]
    fn clearing_a_pid_never_creates_a_slot() {
        let mut registry = CoordinatorRegistry::<Slot>::default();
        registry.set_pane_pid("device:a", None);
        assert!(registry.slot("device:a").is_none());

        registry.set_pane_pid("device:a", Some(42));
        assert_eq!(registry.secondary_pane_pids(), vec![("device:a".to_owned(), 42)]);
        registry.set_pane_pid("device:a", None);
        assert!(registry.secondary_pane_pids().is_empty());
    }

    #[test]
    fn main_is_never_removed_or_reported_as_secondary() {
        let mut registry = CoordinatorRegistry::<Slot>::default();
        registry.main_mut().set_pane_pid(Some(7));
        registry.remove_secondary(MAIN_COORDINATOR_INSTANCE_ID);
        assert!(registry.main().is_some());
        assert!(registry.secondary_pane_pids().is_empty());
    }

    #[test]
    fn instance_lock_survives_removal() {
        let mut registry = CoordinatorRegistry::<Slot>::default();
        let before = registry.instance_lock("device:a");
        registry.slot_mut("device:a");
        registry.remove_secondary("device:a");
        assert!(Arc::ptr_eq(&before, &registry.instance_lock("device:a")));
    }
}
