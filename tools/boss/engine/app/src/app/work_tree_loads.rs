//! Engine-wide board loads keyed by `(product_id, done_sections)`.
//! `fetch_seq` is correlation and `delta` is a per-session encoding choice.
use super::*;

type BoardSlot = Arc<StdMutex<Option<boss_work_db::board_projection::CachedProjection>>>;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct BoardViewKey {
    pub(super) product_id: String,
    pub(super) done_sections: Option<boss_protocol::DoneSectionSelection>,
}

impl BoardViewKey {
    pub(super) fn new(product_id: &str, done_sections: Option<boss_protocol::DoneSectionSelection>) -> Self {
        Self {
            product_id: product_id.to_owned(),
            done_sections: done_sections.map(|sel| sel.canonicalized()),
        }
    }
}

const MAX_RETAINED_PRODUCTS: usize = 4;
const MAX_VIEWS_PER_PRODUCT: usize = 2;

struct ProductProjections {
    last_accessed: std::time::Instant,
    views: HashMap<Option<boss_protocol::DoneSectionSelection>, (std::time::Instant, BoardSlot)>,
}

#[derive(Default)]
pub(super) struct WorkTreeLoads {
    flights: boss_single_flight::SingleFlight<BoardViewKey, (u64, i64), (u64, boss_protocol::WorkTree)>,
    // data_version is comparable only on the SAME connection. This dedicated
    // reader holds no transaction and never acquires the writer connection.
    probe: StdMutex<Option<WorkDb>>,
    // Per-item runtimes and per-owner review projections shared by every
    // product's assembly, validated against per-item epochs in each load's
    // own snapshot (see `board_runtime_cache` and `board_review_cache`).
    caches: boss_work_db::board_caches::BoardCaches,
    // At most `MAX_RETAINED_PRODUCTS` retained products, each with at most
    // `MAX_VIEWS_PER_PRODUCT` selection variants so section toggles and day
    // rollovers on one product never evict other products' warm projections.
    // Individual locks preserve parallel reads for different products/views.
    projections: StdMutex<HashMap<String, ProductProjections>>,
}

impl WorkTreeLoads {
    pub(super) fn load(
        &self,
        db: &WorkDb,
        revision: &AtomicU64,
        metrics: &boss_metrics::Registry,
        product_id: &str,
        done_sections: Option<&boss_protocol::DoneSectionSelection>,
        trace: &mut boss_metrics::population_timing::PopulationTrace,
    ) -> Result<Arc<boss_single_flight::Loaded<(u64, boss_protocol::WorkTree)>>, String> {
        let key = BoardViewKey::new(product_id, done_sections.cloned());
        let selection = key.done_sections.clone();
        self.flights.run(
            key.clone(),
            || self.freshness(db, revision),
            || {
                // Dispatch supplied this request's independent read-only
                // connection. Only the batch owner scans it (with Deferred).
                // The detached spawn_blocking job survives client disconnects.
                let snapshot_revision = revision.load(Ordering::SeqCst);
                let slot = self.projection(&key);
                let mut projection = slot.lock().expect("board projection poisoned");
                let (tree, refresh) = db
                    .refresh_board_projection_for_selection(
                        product_id,
                        &mut projection,
                        trace,
                        &self.caches,
                        boss_engine_utils::epoch_time::now_epoch_secs(),
                        selection.as_ref(),
                    )
                    .map_err(|err| err.to_string())?;
                match refresh {
                    boss_work_db::board_projection::Refresh::Snapshot(reason) => {
                        boss_engine_runtime::board_invalidation_metrics::record_full_assembly(metrics);
                        metrics.counter_inc_by_dynamic(
                            &format!("board.projection.snapshot.{reason}"),
                            "Board projection snapshot recoveries.",
                            1,
                        );
                    }
                    boss_work_db::board_projection::Refresh::Incremental(count) => {
                        metrics.counter_inc_by_dynamic(
                            "board.projection.incremental",
                            "Incremental board refreshes.",
                            1,
                        );
                        metrics.counter_inc_by_dynamic(
                            "board.projection.cards",
                            "Cards refreshed incrementally.",
                            count as u64,
                        );
                    }
                }
                Ok((snapshot_revision, tree))
            },
        )
    }

    fn projection(&self, key: &BoardViewKey) -> BoardSlot {
        let now = std::time::Instant::now();
        let mut projections = self.projections.lock().expect("board projections poisoned");
        if let Some(product_entry) = projections.get_mut(&key.product_id) {
            product_entry.last_accessed = now;
            if let Some((accessed, slot)) = product_entry.views.get_mut(&key.done_sections) {
                *accessed = now;
                return slot.clone();
            }
            if product_entry.views.len() >= MAX_VIEWS_PER_PRODUCT {
                // Evict only this product's oldest selection variant so
                // toggles and local-day rollovers never evict other products.
                let victim = product_entry
                    .views
                    .iter()
                    .min_by_key(|(_, (accessed, _))| *accessed)
                    .map(|(sel, _)| sel.clone())
                    .unwrap();
                product_entry.views.remove(&victim);
            }
            let slot = Arc::new(StdMutex::new(None));
            product_entry
                .views
                .insert(key.done_sections.clone(), (now, slot.clone()));
            return slot;
        }
        if projections.len() >= MAX_RETAINED_PRODUCTS {
            // Eviction affects reuse only. An in-flight reader owns its Arc,
            // and a later request starts from a fresh database snapshot.
            let victim = projections
                .iter()
                .min_by_key(|(_, entry)| entry.last_accessed)
                .map(|(id, _)| id.clone())
                .unwrap();
            projections.remove(&victim);
        }
        let slot = Arc::new(StdMutex::new(None));
        let mut views = HashMap::new();
        views.insert(key.done_sections.clone(), (now, slot.clone()));
        projections.insert(
            key.product_id.clone(),
            ProductProjections {
                last_accessed: now,
                views,
            },
        );
        slot
    }
    // Both fences are database-wide: unrelated writes may conservatively
    // require a follow-up, but never serialize scans for different products.
    fn freshness(&self, db: &WorkDb, revision: &AtomicU64) -> Result<(u64, i64), String> {
        let revision = revision.load(Ordering::SeqCst);
        let mut probe = self.probe.lock().expect("tree freshness probe poisoned");
        if probe.is_none() {
            *probe = Some(db.reader().map_err(|err| err.to_string())?);
        }
        let version = probe
            .as_ref()
            .unwrap()
            .read_data_version()
            .map_err(|err| err.to_string())?;
        Ok((revision, version))
    }
}

#[cfg(test)]
#[path = "work_tree_loads_tests.rs"]
mod tests;
