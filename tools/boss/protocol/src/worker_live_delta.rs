//! Session-local live-worker reconciliation. Snapshots also carry board metadata;
//! deltas replace those small maps only when their contents change.
use crate::{DoingSection, FrontendEvent, LiveWorkerState, QueuedDispatch};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct WorkerLiveDelta {
    pub sequence: u64,
    pub base_sequence: u64,
    pub upserts: Vec<LiveWorkerState>,
    pub removals: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doing_sections: Option<BTreeMap<String, DoingSection>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued_dispatch: Option<BTreeMap<String, QueuedDispatch>>,
}

#[derive(Default)]
pub struct WorkerLiveCache {
    sequence: u64,
    previous: Option<FrontendEvent>,
}

impl WorkerLiveCache {
    /// Called while holding the outbound queue lock, so sequence allocation,
    /// comparison and queue admission share the same ordering.
    pub fn update(&mut self, mut snapshot: FrontendEvent, full: bool) -> Option<FrontendEvent> {
        let FrontendEvent::WorkerLiveStatesList {
            sequence,
            states,
            doing_sections,
            queued_dispatch,
        } = &mut snapshot
        else {
            return Some(snapshot);
        };
        let mut delta = None;
        if !full
            && let Some(FrontendEvent::WorkerLiveStatesList {
                states: old,
                doing_sections: old_sections,
                queued_dispatch: old_dispatch,
                ..
            }) = &self.previous
        {
            let before: BTreeMap<_, _> = old.iter().map(|s| (&s.run_id, s)).collect();
            let after: BTreeMap<_, _> = states.iter().map(|s| (&s.run_id, s)).collect();
            let upserts: Vec<_> = states
                .iter()
                .filter(|s| before.get(&s.run_id) != Some(s))
                .cloned()
                .collect();
            let removals: Vec<_> = before
                .keys()
                .filter(|id| !after.contains_key(*id))
                .map(|id| (*id).clone())
                .collect();
            let sections = (doing_sections != old_sections).then(|| doing_sections.clone());
            let dispatch = (queued_dispatch != old_dispatch).then(|| queued_dispatch.clone());
            if upserts.is_empty() && removals.is_empty() && sections.is_none() && dispatch.is_none() {
                return None;
            }
            delta = Some(FrontendEvent::WorkerLiveStatesDelta {
                update: WorkerLiveDelta::builder()
                    .sequence(self.sequence + 1)
                    .base_sequence(self.sequence)
                    .upserts(upserts)
                    .removals(removals)
                    .maybe_doing_sections(sections)
                    .maybe_queued_dispatch(dispatch)
                    .build(),
            });
        }
        self.sequence += 1;
        *sequence = self.sequence;
        self.previous = Some(snapshot.clone());
        Some(delta.unwrap_or(snapshot))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn worker(id: &str, slot: u8) -> LiveWorkerState {
        serde_json::from_value(json!({"run_id": id, "slot_id": slot, "model": "test",
            "shell_pid": 0, "activity": "working"}))
        .unwrap()
    }

    fn snapshot(states: Vec<LiveWorkerState>) -> FrontendEvent {
        FrontendEvent::WorkerLiveStatesList {
            sequence: 0,
            states,
            doing_sections: BTreeMap::new(),
            queued_dispatch: BTreeMap::new(),
        }
    }

    #[test]
    fn board_metadata_changes_and_clears_without_worker_upserts() {
        let mut cache = WorkerLiveCache::default();
        cache.update(snapshot(vec![]), false).unwrap();
        let mut next = snapshot(vec![]);
        let FrontendEvent::WorkerLiveStatesList {
            doing_sections,
            queued_dispatch,
            ..
        } = &mut next
        else {
            unreachable!()
        };
        doing_sections.insert("card".into(), DoingSection::Reviewing);
        queued_dispatch.insert(
            "queued".into(),
            QueuedDispatch {
                pool: crate::DispatchPool::Main,
                position: Some(0),
                next_up: true,
            },
        );
        let FrontendEvent::WorkerLiveStatesDelta { update } = cache.update(next.clone(), false).unwrap() else {
            panic!("metadata delta")
        };
        assert!(update.upserts.is_empty());
        assert_eq!(update.doing_sections.unwrap()["card"], DoingSection::Reviewing);
        assert!(update.queued_dispatch.unwrap()["queued"].next_up);
        assert!(cache.update(next, false).is_none());
        let FrontendEvent::WorkerLiveStatesDelta { update } = cache.update(snapshot(vec![]), false).unwrap() else {
            panic!("metadata clear")
        };
        assert_eq!(update.doing_sections, Some(BTreeMap::new()));
        assert_eq!(update.queued_dispatch, Some(BTreeMap::new()));
    }

    #[test]
    fn change_add_remove_unchanged_and_resync() {
        let mut cache = WorkerLiveCache::default();
        let a = worker("a", 1);
        let b = worker("b", 2);
        assert!(matches!(
            cache.update(snapshot(vec![a.clone()]), false),
            Some(FrontendEvent::WorkerLiveStatesList { sequence: 1, .. })
        ));
        assert!(cache.update(snapshot(vec![a.clone()]), false).is_none());
        let mut changed = a.clone();
        changed.current_tool = Some("Read".into());
        let event = cache.update(snapshot(vec![changed.clone(), b.clone()]), false).unwrap();
        let FrontendEvent::WorkerLiveStatesDelta { update } = &event else {
            panic!("delta")
        };
        assert_eq!((update.base_sequence, update.sequence), (1, 2));
        assert_eq!(update.upserts, vec![changed.clone(), b.clone()]);
        assert!(update.removals.is_empty());
        assert!(update.doing_sections.is_none());
        assert!(update.queued_dispatch.is_none());
        let wire = serde_json::to_value(&event).unwrap();
        assert_eq!(wire["type"], "worker_live_states_delta");
        let decoded: FrontendEvent = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), wire);
        let FrontendEvent::WorkerLiveStatesDelta { update } = cache.update(snapshot(vec![b.clone()]), false).unwrap()
        else {
            panic!("removal")
        };
        assert_eq!(update.removals, vec!["a"]);
        assert!(update.upserts.is_empty());
        assert_eq!(update.sequence, 3);
        assert!(matches!(
            cache.update(snapshot(vec![b]), true),
            Some(FrontendEvent::WorkerLiveStatesList { sequence: 4, .. })
        ));
        let FrontendEvent::WorkerLiveStatesDelta { update } = cache.update(snapshot(vec![]), false).unwrap() else {
            panic!("empty")
        };
        assert_eq!(update.removals, vec!["b"]);
        assert_eq!(update.base_sequence, 4);
        assert!(matches!(
            WorkerLiveCache::default().update(snapshot(vec![]), false),
            Some(FrontendEvent::WorkerLiveStatesList { sequence: 1, .. })
        ));
    }
}
