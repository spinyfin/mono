//! Bounded per-product Navigator delta ring buffer keyed by `(epoch_id, revision)`.
//!
//! Stores strictly increasing card revisions so clients that briefly disconnect
//! can replay missed deltas without a full snapshot. Any revision gap, foreign
//! epoch, future cursor, or cursor evicted past `capacity` (`N_ring`) falls back
//! cleanly to an authoritative snapshot.

use crate::Recovery;
use std::collections::{BTreeMap, VecDeque};

/// One atomic card diff transitioning a product from `base_revision` to `revision`.
///
/// `M` is optional per-delta metadata (board uses `()`, runbooks store the
/// updated summary so a summary-only change can occupy a ring slot).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NavigatorDeltaEntry<C, M = ()> {
    pub base_revision: u64,
    pub revision: u64,
    pub upserted: Vec<C>,
    pub removed_root_ids: Vec<String>,
    pub meta: M,
}

/// Why a catch-up plan fell back to a full snapshot instead of replaying deltas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavigatorResetReason {
    Unspecified,
    EpochChanged,
    CursorExpired,
}

/// Result of resolving a client's optional resume cursor against the ring.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatchUpPlan<C, M = ()> {
    Snapshot {
        epoch_id: String,
        revision: u64,
        cards: Vec<C>,
        reason: NavigatorResetReason,
    },
    Deltas {
        epoch_id: String,
        revision: u64,
        deltas: Vec<NavigatorDeltaEntry<C, M>>,
    },
}

/// Per-product bounded delta history keyed by `(epoch_id, revision)`.
pub struct NavigatorDeltaRing<C, M = ()> {
    epoch_id: String,
    capacity: usize,
    latest_revision: u64,
    cards: BTreeMap<String, C>,
    deltas: VecDeque<NavigatorDeltaEntry<C, M>>,
}

impl<C, M> NavigatorDeltaRing<C, M> {
    pub fn new(epoch_id: String, capacity: usize, revision: u64, cards: BTreeMap<String, C>) -> Self {
        Self {
            epoch_id,
            capacity,
            latest_revision: revision,
            cards,
            deltas: VecDeque::with_capacity(capacity.min(64)),
        }
    }

    pub fn epoch_id(&self) -> &str {
        &self.epoch_id
    }

    pub fn revision(&self) -> u64 {
        self.latest_revision
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn len(&self) -> usize {
        self.deltas.len()
    }

    pub fn is_empty(&self) -> bool {
        self.deltas.is_empty()
    }

    pub fn cards(&self) -> &BTreeMap<String, C> {
        &self.cards
    }

    /// Replace the authoritative state and start a new epoch, clearing prior deltas.
    pub fn reset(&mut self, epoch_id: String, revision: u64, cards: BTreeMap<String, C>) {
        self.epoch_id = epoch_id;
        self.latest_revision = revision;
        self.cards = cards;
        self.deltas.clear();
    }
}

impl<C: Clone, M> NavigatorDeltaRing<C, M> {
    pub fn cards_vec(&self) -> Vec<C> {
        self.cards.values().cloned().collect()
    }
}

impl<C: Clone + PartialEq, M: Clone + PartialEq> NavigatorDeltaRing<C, M> {
    /// Compute and record a delta against the current card map.
    ///
    /// Rejects non-monotonic revisions before mutating state so callers can
    /// recover with a fresh epoch snapshot via [`Self::reset`]. Unchanged card
    /// sets at `revision >= latest_revision` return `Ok(None)` without advancing
    /// `latest_revision` or consuming a ring slot unless
    /// `record_if_unchanged` is set (used for summary-only runbook updates).
    pub fn apply_revision_with_meta(
        &mut self,
        revision: u64,
        next_cards: BTreeMap<String, C>,
        meta: M,
        record_if_unchanged: bool,
    ) -> Result<Option<NavigatorDeltaEntry<C, M>>, Recovery> {
        if revision < self.latest_revision {
            return Err(Recovery::RevisionGap);
        }
        let mut upserted = Vec::new();
        for (root_id, card) in &next_cards {
            if self.cards.get(root_id) != Some(card) {
                upserted.push(card.clone());
            }
        }
        let removed_root_ids: Vec<String> = self
            .cards
            .keys()
            .filter(|root_id| !next_cards.contains_key(*root_id))
            .cloned()
            .collect();
        if upserted.is_empty() && removed_root_ids.is_empty() && !record_if_unchanged {
            return Ok(None);
        }
        if revision == self.latest_revision {
            return Err(Recovery::RevisionGap);
        }
        let entry = NavigatorDeltaEntry {
            base_revision: self.latest_revision,
            revision,
            upserted,
            removed_root_ids,
            meta,
        };
        self.latest_revision = revision;
        self.cards = next_cards;
        if self.capacity > 0 {
            while self.deltas.len() >= self.capacity {
                self.deltas.pop_front();
            }
            self.deltas.push_back(entry.clone());
        }
        Ok(Some(entry))
    }

    /// Resolve an optional `(epoch_id, revision)` resume cursor into either a
    /// contiguous delta replay or a full snapshot fallback.
    pub fn catch_up(&self, resume: Option<(&str, u64)>) -> CatchUpPlan<C, M> {
        let Some((epoch_id, seq)) = resume else {
            return self.snapshot_plan(NavigatorResetReason::Unspecified);
        };
        if epoch_id != self.epoch_id {
            return self.snapshot_plan(NavigatorResetReason::EpochChanged);
        }
        if seq == self.latest_revision {
            return CatchUpPlan::Deltas {
                epoch_id: self.epoch_id.clone(),
                revision: self.latest_revision,
                deltas: Vec::new(),
            };
        }
        if seq > self.latest_revision {
            return self.snapshot_plan(NavigatorResetReason::CursorExpired);
        }
        let Some(start) = self.deltas.iter().position(|entry| entry.base_revision == seq) else {
            return self.snapshot_plan(NavigatorResetReason::CursorExpired);
        };
        let mut expected_base = seq;
        let mut deltas = Vec::with_capacity(self.deltas.len() - start);
        for entry in self.deltas.iter().skip(start) {
            if entry.base_revision != expected_base {
                return self.snapshot_plan(NavigatorResetReason::CursorExpired);
            }
            expected_base = entry.revision;
            deltas.push(entry.clone());
        }
        if expected_base != self.latest_revision {
            return self.snapshot_plan(NavigatorResetReason::CursorExpired);
        }
        CatchUpPlan::Deltas {
            epoch_id: self.epoch_id.clone(),
            revision: self.latest_revision,
            deltas,
        }
    }

    fn snapshot_plan(&self, reason: NavigatorResetReason) -> CatchUpPlan<C, M> {
        CatchUpPlan::Snapshot {
            epoch_id: self.epoch_id.clone(),
            revision: self.latest_revision,
            cards: self.cards_vec(),
            reason,
        }
    }
}

impl<C: Clone + PartialEq, M: Clone + PartialEq + Default> NavigatorDeltaRing<C, M> {
    /// Compute and record a card-only delta (`meta` is `Default`, unchanged
    /// sets are skipped).
    pub fn apply_revision(
        &mut self,
        revision: u64,
        next_cards: BTreeMap<String, C>,
    ) -> Result<Option<NavigatorDeltaEntry<C, M>>, Recovery> {
        self.apply_revision_with_meta(revision, next_cards, M::default(), false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cards(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
        entries
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    fn ring(epoch: &str, capacity: usize, revision: u64, entries: &[(&str, &str)]) -> NavigatorDeltaRing<String, ()> {
        NavigatorDeltaRing::new(epoch.into(), capacity, revision, cards(entries))
    }

    #[test]
    fn cold_start_and_epoch_mismatch_return_snapshots() {
        let ring = ring("e1", 4, 10, &[("a", "v1")]);
        assert_eq!(
            ring.catch_up(None),
            CatchUpPlan::Snapshot {
                epoch_id: "e1".into(),
                revision: 10,
                cards: vec!["v1".into()],
                reason: NavigatorResetReason::Unspecified,
            }
        );
        assert_eq!(
            ring.catch_up(Some(("old-epoch", 10))),
            CatchUpPlan::Snapshot {
                epoch_id: "e1".into(),
                revision: 10,
                cards: vec!["v1".into()],
                reason: NavigatorResetReason::EpochChanged,
            }
        );
    }

    #[test]
    fn non_contiguous_revisions_replay_cleanly_and_noop_skips_ring_slot() {
        let mut ring = ring("e1", 4, 10, &[("a", "v1")]);
        // Identical state at a higher revision does not advance or consume a slot.
        assert_eq!(ring.apply_revision(12, cards(&[("a", "v1")])).unwrap(), None);
        assert_eq!(ring.revision(), 10);
        assert!(ring.is_empty());

        let d1 = ring
            .apply_revision(15, cards(&[("a", "v1"), ("b", "v1")]))
            .unwrap()
            .unwrap();
        assert_eq!(d1.base_revision, 10);
        assert_eq!(d1.revision, 15);
        assert_eq!(d1.upserted, vec!["v1".to_owned()]);
        assert!(d1.removed_root_ids.is_empty());

        let d2 = ring.apply_revision(22, cards(&[("b", "v2")])).unwrap().unwrap();
        assert_eq!(d2.base_revision, 15);
        assert_eq!(d2.revision, 22);
        assert_eq!(d2.upserted, vec!["v2".to_owned()]);
        assert_eq!(d2.removed_root_ids, vec!["a".to_owned()]);

        // Resume at initial boundary replays both deltas.
        assert_eq!(
            ring.catch_up(Some(("e1", 10))),
            CatchUpPlan::Deltas {
                epoch_id: "e1".into(),
                revision: 22,
                deltas: vec![d1, d2.clone()],
            }
        );
        // Resume at middle boundary replays only the tail.
        assert_eq!(
            ring.catch_up(Some(("e1", 15))),
            CatchUpPlan::Deltas {
                epoch_id: "e1".into(),
                revision: 22,
                deltas: vec![d2],
            }
        );
        // Resume at head replays empty deltas (caught up).
        assert_eq!(
            ring.catch_up(Some(("e1", 22))),
            CatchUpPlan::Deltas {
                epoch_id: "e1".into(),
                revision: 22,
                deltas: vec![],
            }
        );
        // Resume at non-boundary revision or future revision falls back to snapshot.
        for bad in [12, 16, 99] {
            assert_eq!(
                ring.catch_up(Some(("e1", bad))),
                CatchUpPlan::Snapshot {
                    epoch_id: "e1".into(),
                    revision: 22,
                    cards: vec!["v2".into()],
                    reason: NavigatorResetReason::CursorExpired,
                }
            );
        }
    }

    #[test]
    fn evicting_past_capacity_expires_cursor_at_exact_boundary() {
        let mut ring = ring("e1", 3, 1, &[("a", "0")]);
        ring.apply_revision(2, cards(&[("a", "1")])).unwrap();
        ring.apply_revision(3, cards(&[("a", "2")])).unwrap();
        ring.apply_revision(4, cards(&[("a", "3")])).unwrap();
        // Exactly 3 deltas retained: 1->2, 2->3, 3->4. Cursor 1 is still valid.
        assert_eq!(ring.len(), 3);
        match ring.catch_up(Some(("e1", 1))) {
            CatchUpPlan::Deltas { deltas, revision, .. } => {
                assert_eq!(revision, 4);
                assert_eq!(deltas.len(), 3);
            }
            other => panic!("expected deltas at exact ring capacity, got {other:?}"),
        }
        // Fourth delta evicts 1->2; cursor 1 is now expired, cursor 2 still works.
        ring.apply_revision(5, cards(&[("a", "4")])).unwrap();
        assert_eq!(ring.len(), 3);
        assert_eq!(
            ring.catch_up(Some(("e1", 1))),
            CatchUpPlan::Snapshot {
                epoch_id: "e1".into(),
                revision: 5,
                cards: vec!["4".into()],
                reason: NavigatorResetReason::CursorExpired,
            }
        );
        match ring.catch_up(Some(("e1", 2))) {
            CatchUpPlan::Deltas { deltas, revision, .. } => {
                assert_eq!(revision, 5);
                assert_eq!(deltas.len(), 3);
            }
            other => panic!("expected deltas from cursor 2, got {other:?}"),
        }
    }

    #[test]
    fn revision_regression_and_same_revision_mutation_reject_without_mutating() {
        let mut ring = ring("e1", 4, 10, &[("a", "v1")]);
        assert_eq!(
            ring.apply_revision(9, cards(&[("a", "v2")])),
            Err(Recovery::RevisionGap)
        );
        assert_eq!(
            ring.apply_revision(10, cards(&[("a", "v2")])),
            Err(Recovery::RevisionGap)
        );
        assert_eq!(ring.revision(), 10);
        assert_eq!(ring.cards(), &cards(&[("a", "v1")]));
        // Unchanged cards at the exact current revision are a benign no-op.
        assert_eq!(ring.apply_revision(10, cards(&[("a", "v1")])).unwrap(), None);

        ring.reset("e2".into(), 5, cards(&[("a", "v2")]));
        assert_eq!(ring.epoch_id(), "e2");
        assert_eq!(ring.revision(), 5);
        assert!(ring.is_empty());
        assert_eq!(
            ring.catch_up(Some(("e1", 10))),
            CatchUpPlan::Snapshot {
                epoch_id: "e2".into(),
                revision: 5,
                cards: vec!["v2".into()],
                reason: NavigatorResetReason::EpochChanged,
            }
        );
    }

    #[test]
    fn zero_capacity_ring_never_retains_deltas() {
        let mut ring = ring("e1", 0, 1, &[("a", "0")]);
        ring.apply_revision(2, cards(&[("a", "1")])).unwrap();
        assert_eq!(ring.len(), 0);
        assert_eq!(
            ring.catch_up(Some(("e1", 1))),
            CatchUpPlan::Snapshot {
                epoch_id: "e1".into(),
                revision: 2,
                cards: vec!["1".into()],
                reason: NavigatorResetReason::CursorExpired,
            }
        );
    }

    #[test]
    fn summary_only_revision_records_when_requested() {
        let mut ring = NavigatorDeltaRing::<String, String>::new("e1".into(), 4, 10, cards(&[("a", "v1")]));
        assert_eq!(
            ring.apply_revision_with_meta(11, cards(&[("a", "v1")]), "s1".into(), false)
                .unwrap(),
            None
        );
        assert_eq!(ring.revision(), 10);
        let entry = ring
            .apply_revision_with_meta(11, cards(&[("a", "v1")]), "s1".into(), true)
            .unwrap()
            .unwrap();
        assert_eq!(entry.base_revision, 10);
        assert_eq!(entry.revision, 11);
        assert!(entry.upserted.is_empty());
        assert!(entry.removed_root_ids.is_empty());
        assert_eq!(entry.meta, "s1");
        assert_eq!(ring.revision(), 11);
    }
}
