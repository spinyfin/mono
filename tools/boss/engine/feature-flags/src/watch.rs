//! Change subscriptions for runtime consumers that must stop immediately.

use super::{FeatureFlagsStore, StoreState};
use tokio::sync::watch;

impl FeatureFlagsStore {
    /// Subscribe atomically to the effective value and its transition counter.
    /// The counter preserves an off/on transition even if a receiver is busy.
    pub fn subscribe(&self, name: &str) -> Option<watch::Receiver<(bool, u64)>> {
        let spec = self.flag_specs().iter().find(|spec| spec.name == name)?;
        let mut inner = self.inner.lock().expect("feature-flags lock poisoned");
        let enabled = inner.overrides.get(name).copied().unwrap_or(spec.default_enabled);
        Some(
            inner
                .watchers
                .entry(name.to_owned())
                .or_insert_with(|| watch::channel((enabled, 0)).0)
                .subscribe(),
        )
    }

    pub(super) fn notify_watchers(&self, inner: &StoreState) {
        for (name, sender) in &inner.watchers {
            let enabled = inner.overrides.get(name).copied().unwrap_or_else(|| {
                self.flag_specs()
                    .iter()
                    .any(|spec| spec.name == name && spec.default_enabled)
            });
            sender.send_if_modified(|state| {
                if state.0 == enabled {
                    return false;
                }
                *state = (enabled, state.1.wrapping_add(1));
                true
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subscriptions_keep_transitions_and_follow_unset_and_reload() {
        let dir = tempfile::tempdir().unwrap();
        let store = FeatureFlagsStore::new(dir.path().join("flags.toml"));
        let name = crate::CLIENT_NETWORK_API_FLAG;
        let receiver = store.subscribe(name).unwrap();
        assert_eq!(*receiver.borrow(), (true, 0));
        store.set(name, false).unwrap();
        store.set(name, true).unwrap();
        assert_eq!(*receiver.borrow(), (true, 2));
        store.set(name, false).unwrap();
        store.unset(name).unwrap();
        assert_eq!(*receiver.borrow(), (true, 4));
        std::fs::write(store.path(), format!("{name} = false\n")).unwrap();
        store.load().unwrap();
        assert_eq!(*receiver.borrow(), (false, 5));
    }
}
