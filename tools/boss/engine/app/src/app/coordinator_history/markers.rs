//! What keeps a repeat history import cheap: the markers that say which
//! sources are already stored, and the per-pass cache of the work-item lookups
//! that attribute turns to products.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::hash::Hash;

use anyhow::Result;
use boss_engine_coordinator_chat::SourceMarker;
use boss_protocol::WorkItem;
use boss_work_db::WorkDb;

/// The markers stored by earlier imports, and where new ones are recorded.
pub(super) struct ImportMarkers<'a> {
    work_db: &'a WorkDb,
    stored: HashMap<String, String>,
}

impl<'a> ImportMarkers<'a> {
    /// `read_unchanged` ignores what is stored, so every source is read again.
    pub(super) fn load(work_db: &'a WorkDb, read_unchanged: bool) -> Result<Self> {
        let stored = if read_unchanged {
            HashMap::new()
        } else {
            work_db.coordinator_history_import_markers()?
        };
        Ok(Self { work_db, stored })
    }

    /// Whether the source is exactly as it was when it was last imported.
    pub(super) fn is_unchanged(&self, marker: Option<&SourceMarker>) -> bool {
        marker.is_some_and(|marker| self.stored.get(&marker.key) == Some(&marker.fingerprint))
    }

    /// Call only once everything the source holds has been stored. A failure
    /// here only means the source is read again next time.
    pub(super) fn record(&self, marker: Option<&SourceMarker>) {
        let Some(marker) = marker else {
            return;
        };
        if let Err(err) = self
            .work_db
            .record_coordinator_history_import_marker(&marker.key, &marker.fingerprint)
        {
            tracing::warn!(source_key = %marker.key, ?err, "failed recording coordinator history import marker");
        }
    }
}

/// The product and entity references a work item contributes to a turn.
#[derive(Clone)]
pub(super) struct WorkItemAttribution {
    pub(super) product_id: String,
    pub(super) entities: Vec<String>,
}

impl WorkItemAttribution {
    fn of(item: &WorkItem) -> Self {
        let (product_id, entities) = match item {
            WorkItem::Product(p) => (p.id.clone(), Vec::new()),
            WorkItem::Project(p) => (p.product_id.clone(), vec![format!("project:{}", p.id)]),
            WorkItem::Task(t) | WorkItem::Chore(t) => {
                let mut entities = vec![format!("task:{}", t.id)];
                entities.extend(t.project_id.as_deref().map(|id| format!("project:{id}")));
                (t.product_id.clone(), entities)
            }
        };
        Self { product_id, entities }
    }
}

type Memo<K, V> = RefCell<HashMap<K, Option<V>>>;

/// Work-item lookups, each made at most once. Loading a work item is far more
/// expensive than reading a turn, and a history mentions the same few items in
/// turn after turn. Build one per pass: it never notices later edits.
pub(super) struct WorkLookups<'a> {
    work_db: &'a WorkDb,
    work_items: Memo<String, WorkItemAttribution>,
    short_ids: Memo<(String, i64), WorkItemAttribution>,
    projects: Memo<String, (String, String)>,
    bare_short_ids: Memo<i64, (String, String)>,
}

fn memoized<K: Eq + Hash, V: Clone>(memo: &Memo<K, V>, key: K, load: impl FnOnce(&K) -> Option<V>) -> Option<V> {
    if let Some(hit) = memo.borrow().get(&key) {
        return hit.clone();
    }
    let value = load(&key);
    memo.borrow_mut().insert(key, value.clone());
    value
}

impl<'a> WorkLookups<'a> {
    pub(super) fn new(work_db: &'a WorkDb) -> Self {
        Self {
            work_db,
            work_items: Memo::default(),
            short_ids: Memo::default(),
            projects: Memo::default(),
            bare_short_ids: Memo::default(),
        }
    }

    pub(super) fn work_item(&self, id: &str) -> Option<WorkItemAttribution> {
        memoized(&self.work_items, id.to_owned(), |id| {
            self.work_db
                .get_work_item(id)
                .ok()
                .map(|item| WorkItemAttribution::of(&item))
        })
    }

    pub(super) fn work_item_by_short_id(&self, product_id: &str, short_id: i64) -> Option<WorkItemAttribution> {
        memoized(
            &self.short_ids,
            (product_id.to_owned(), short_id),
            |(product_id, short_id)| {
                let item = self.work_db.get_work_item_by_short_id(product_id, *short_id).ok()?;
                item.map(|item| WorkItemAttribution::of(&item))
            },
        )
    }

    /// `(project id, product id)`.
    pub(super) fn project(&self, id: &str) -> Option<(String, String)> {
        memoized(&self.projects, id.to_owned(), |id| {
            let project = self.work_db.get_project(id).ok()?;
            Some((project.id, project.product_id))
        })
    }

    /// `(product id, item id)` for a short id that only one product uses.
    pub(super) fn unambiguous_short_id(&self, short_id: i64) -> Option<(String, String)> {
        memoized(&self.bare_short_ids, short_id, |short_id| {
            let candidates = self.work_db.list_short_id_candidates(*short_id).ok()?;
            let products: BTreeSet<&str> = candidates.iter().map(|c| c.product.id.as_str()).collect();
            if products.len() != 1 {
                return None;
            }
            candidates.first().map(|c| (c.product.id.clone(), c.id.clone()))
        })
    }
}
