//! Database adapter for the incremental hub model. Journal and card reads share
//! one snapshot. Invalidation IDs never establish completeness; committed input
//! changes do, including writes by another connection before event publication.
use super::*;
use boss_board_projection::{Change, MAX_AFFECTED, MAX_CARDS, Projection};
use boss_metrics::population_timing::{PopulationTrace, elapsed_ms, segment};
use std::collections::BTreeSet;

#[derive(Debug, PartialEq, Eq)]
pub enum Refresh {
    Snapshot(&'static str),
    Incremental(usize),
}

#[derive(bon::Builder)]
#[builder(builder_type(vis = "pub(crate)"), start_fn(vis = "pub(crate)"))]
pub struct CachedProjection {
    model: Projection,
    validity: HashMap<String, (bool, Option<i64>)>,
    /// Retained per-card provenance, kept beside `model` so unchanged cards
    /// only re-run provenance SQL when a card or one of its sources changes.
    /// Both the model and this map count toward `MAX_RETAINED_BYTES`.
    provenance: HashMap<String, Option<Box<boss_protocol::WorkProvenance>>>,
    selection: Option<boss_protocol::DoneSectionSelection>,
    selective_index: Option<super::done_sections::SelectiveIndex>,
    provenance_enabled: bool,
    pub retained_bytes: usize,
}

impl CachedProjection {
    #[cfg(test)]
    pub(crate) fn encoded_bytes(&self) -> usize {
        serde_json::to_vec(self.tree()).unwrap().len() + serde_json::to_vec(&self.provenance).unwrap().len()
    }

    /// Retained facts, without merge popover prose. Public responses rebuild
    /// that presentation from these same facts on their response copy.
    pub fn tree(&self) -> &WorkTree {
        self.model.tree()
    }
}

const MAX_RETAINED_BYTES: usize = 32 * 1024 * 1024;

/// Per-refresh knobs: the done-lane selection and an injectable retained-size
/// bound.
pub(crate) struct RefreshLimits<'a> {
    pub(crate) done_sections: Option<&'a boss_protocol::DoneSectionSelection>,
    pub(crate) max_retained_bytes: usize,
}

impl WorkDb {
    pub fn refresh_board_projection(
        &self,
        product: &str,
        projection: &mut Option<CachedProjection>,
        trace: &mut PopulationTrace,
        caches: &board_caches::BoardCaches,
        now: i64,
    ) -> Result<(WorkTree, Refresh)> {
        self.refresh_board_projection_for_selection(product, projection, trace, caches, now, None)
    }

    pub fn refresh_board_projection_for_selection(
        &self,
        product: &str,
        projection: &mut Option<CachedProjection>,
        trace: &mut PopulationTrace,
        caches: &board_caches::BoardCaches,
        now: i64,
        done_sections: Option<&boss_protocol::DoneSectionSelection>,
    ) -> Result<(WorkTree, Refresh)> {
        self.refresh_board_projection_limited(
            product,
            projection,
            trace,
            caches,
            now,
            RefreshLimits {
                done_sections,
                max_retained_bytes: MAX_RETAINED_BYTES,
            },
        )
    }

    /// Same as [`Self::refresh_board_projection_for_selection`], with an
    /// injectable retained-size bound. Production uses 32 MiB; tests inject a
    /// few KiB so eviction does not allocate a 32 MiB card.
    pub(crate) fn refresh_board_projection_limited(
        &self,
        product: &str,
        projection: &mut Option<CachedProjection>,
        trace: &mut PopulationTrace,
        caches: &board_caches::BoardCaches,
        now: i64,
        limits: RefreshLimits<'_>,
    ) -> Result<(WorkTree, Refresh)> {
        let RefreshLimits {
            done_sections,
            max_retained_bytes,
        } = limits;
        // Everything before the board's own queries: the connection, and the
        // first read, which is what pins this transaction's snapshot. A wait
        // for the connection or for a database lock is spent here, so it is
        // timed apart from the query stages that follow.
        trace.enter_stage(segment::DB_SNAPSHOT);
        let opening = std::time::Instant::now();
        let mut connection = self.connect()?;
        let conn = connection.transaction_with_behavior(TransactionBehavior::Deferred)?;
        let (first, revision): (u64, u64) = conn.query_row(
            "SELECT COALESCE(MIN(sequence), 0), COALESCE(MAX(sequence), 0) FROM board_changes",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        trace.record_plain(segment::DB_SNAPSHOT, elapsed_ms(opening));
        let provenance_enabled = crate::work_provenance::is_enabled(&conn)?;
        let reason = match projection.as_mut() {
            None => "cold",
            Some(model) if model.tree().product.id != product => "product",
            Some(model) if model.selection.as_ref() != done_sections => "selection",
            Some(model) if model.provenance_enabled != provenance_enabled => "provenance_flag",
            Some(model) if model.model.revision() > revision || model.model.revision() + 1 < first => "journal_gap",
            Some(model) => match incremental(&conn, model, revision, now)? {
                Ok(count) => {
                    let mut tree = model.tree().clone();
                    for card in tree.tasks.iter_mut().chain(&mut tree.chores) {
                        card.provenance = model.provenance.get(&card.id).cloned().flatten();
                    }
                    trace.set_items(tree.tasks.len() + tree.chores.len());
                    if !retainable(&tree, model.retained_bytes, max_retained_bytes) {
                        *projection = None;
                    }
                    let runtimes = tree
                        .task_runtimes
                        .iter()
                        .map(|r| (r.work_item_id.as_str(), r))
                        .collect();
                    crate::merge_popover::attach(&conn, &mut tree.tasks, &mut tree.chores, &runtimes);
                    // Re-read compact comparison facts and the runtime rule so
                    // captures and flag toggles update eligibility on cached boards.
                    crate::revision_helpers::attach_review_guide_eligibility(&conn, &mut tree.tasks, &mut tree.chores)?;
                    return Ok((tree, Refresh::Incremental(count)));
                }
                Err(reason) => reason,
            },
        };
        // Exactly one complete read, with no retry loop or partial publication.
        // It can run for minutes on a large board, so report its progress, but
        // only when no board was retained: rebuilds forced by broad input
        // changes, journal gaps or affected limits are routine and quick, and
        // would flash a refresh indicator on an already-loaded board.
        if matches!(reason, "cold" | "product") {
            trace.begin_cold_build();
        }
        let mut validity = HashMap::new();
        let mut selective_index = None;
        let tree = Self::assemble_work_tree_with_selection(
            &conn,
            product,
            trace,
            Some(caches),
            now,
            Some(&mut validity),
            done_sections,
            Some(&mut selective_index),
        )?;
        // Bound retained state by both cardinality and encoded size. Oversized
        // products still work through the existing snapshot path.
        // Three bytes cover the changing comma counts in tasks, chores and
        // runtimes. Updating each record's size plus one then stays a
        // conservative bound (within six bytes) even across empty lanes.
        // Keep facts in the cache, and render pure merge prose on response
        // copies. The byte bound measures what is actually retained.
        let mut retained = tree.clone();
        let mut provenance = HashMap::with_capacity(retained.tasks.len() + retained.chores.len());
        for card in retained.tasks.iter_mut().chain(&mut retained.chores) {
            card.merge_popover_status = None;
            // Eligibility and skip prose are re-derived from comparison facts
            // and the runtime rule on response copies, keeping retained bytes small.
            card.review_guide_eligible = None;
            card.review_guide_skip_reason = None;
            provenance.insert(card.id.clone(), card.provenance.take());
        }
        let retained_bytes = serde_json::to_vec(&retained)?.len()
            + 3
            + 2
            + provenance.iter().try_fold(0, |bytes, (id, value)| {
                provenance_entry_bytes(id, value).map(|size| bytes + size)
            })?;
        *projection = if retainable(&retained, retained_bytes, max_retained_bytes) {
            Some(CachedProjection {
                model: Projection::snapshot(revision, retained),
                validity,
                provenance,
                selection: done_sections.cloned(),
                selective_index,
                provenance_enabled,
                retained_bytes,
            })
        } else {
            None
        };
        Ok((tree, Refresh::Snapshot(reason)))
    }
}

fn retainable(tree: &WorkTree, bytes: usize, max_retained_bytes: usize) -> bool {
    tree.tasks.len() + tree.chores.len() <= MAX_CARDS && bytes <= max_retained_bytes
}

fn record_bytes(record: &impl serde::Serialize) -> Result<usize> {
    Ok(serde_json::to_vec(record)?.len() + 1)
}

fn provenance_entry_bytes(id: &str, value: &Option<Box<boss_protocol::WorkProvenance>>) -> Result<usize> {
    // Encoded map key, colon, value and a conservative trailing comma.
    Ok(serde_json::to_vec(id)?.len() + 1 + record_bytes(value)?)
}

fn references_changed_item(source: &boss_protocol::WorkProvenanceSource, changed: &BTreeSet<String>) -> bool {
    use boss_protocol::WorkProvenanceSource::*;
    match source {
        WorkItem { id, .. } => changed.contains(id),
        DigestEvent {
            event_id,
            handled_work_item_id,
            ..
        } => changed.contains(event_id) || handled_work_item_id.as_ref().is_some_and(|id| changed.contains(id)),
        SplitFollowup {
            origin_work_item_id, ..
        } => origin_work_item_id.as_ref().is_some_and(|id| changed.contains(id)),
        WorkerExecution { work_item_id, .. } => work_item_id.as_ref().is_some_and(|id| changed.contains(id)),
        // Project writes already invalidate the whole projection.
        PullRequest { .. }
        | Project { .. }
        | DesignDoc { .. }
        | CiBuild { .. }
        | PrComment { .. }
        | Automation { .. }
        | ReviewBatch { .. }
        | CoordinatorChat { .. }
        | ExternalTracker { .. }
        | Thread { .. } => false,
    }
}

fn incremental(
    conn: &Connection,
    cached: &mut CachedProjection,
    revision: u64,
    now: i64,
) -> Result<std::result::Result<usize, &'static str>> {
    let model = &mut cached.model;
    let mut stmt = conn.prepare("SELECT item_id FROM board_changes WHERE sequence > ?1 ORDER BY sequence")?;
    let changes: Vec<Option<String>> = collect_rows(stmt.query_map([model.revision()], |row| row.get(0))?)?;
    if changes.iter().any(Option::is_none) {
        return Ok(Err("broad_input"));
    }
    let mut seeds: BTreeSet<_> = changes.into_iter().flatten().collect();
    // Cross-item reads and elapsed deadlines need refresh without a write.
    for (id, (cacheable, expires_at)) in &cached.validity {
        if !cacheable || expires_at.is_some_and(|at| at <= now) {
            seeds.insert(id.clone());
        }
    }
    // Union the old and new graphs to a fixed point, with a hard bound on
    // both recursive SQL output and in-memory expansion (cycles included).
    let affected = loop {
        let previous = seeds.clone();
        // Retained sources also form dependency edges, including references
        // outside this product and sources that have since been deleted.
        let dependents: Vec<_> = cached
            .provenance
            .iter()
            .filter_map(|(id, provenance)| {
                provenance
                    .as_ref()
                    .filter(|p| p.sources.iter().any(|source| references_changed_item(source, &seeds)))
                    .map(|_| id.clone())
            })
            .collect();
        seeds.extend(dependents);
        let Ok(old) = model.affected(seeds.clone()) else {
            return Ok(Err("affected_limit"));
        };
        let mut stmt = conn.prepare(
            "WITH RECURSIVE affected(id) AS (
                 SELECT value FROM json_each(?1)
                 UNION SELECT t.parent_task_id FROM tasks t JOIN affected a ON t.id = a.id WHERE t.parent_task_id IS NOT NULL
                 UNION SELECT t.id FROM tasks t JOIN affected a ON t.parent_task_id = a.id
                 UNION SELECT d.dependent_id
                       FROM work_item_dependencies d
                       JOIN affected a ON d.prerequisite_id = a.id
                       JOIN tasks t ON t.id = d.dependent_id
                       WHERE d.relation = 'blocks' AND t.human_driven = 1
                 LIMIT ?2
             ) SELECT id FROM affected")?;
        let current: BTreeSet<String> = collect_rows(
            stmt.query_map(params![serde_json::to_string(&old)?, MAX_AFFECTED + 1], |row| {
                row.get(0)
            })?,
        )?
        .into_iter()
        .collect();
        if current.len() > MAX_AFFECTED {
            return Ok(Err("affected_limit"));
        }
        if current == previous {
            break current;
        }
        seeds = current;
    };
    let product = model.tree().product.id.clone();
    let dependencies = collect_product_dependencies(conn, &product)?;
    // Peers in other products are journalled like any row, so a rename or
    // status change over there lands in `affected`.
    let next_external_refs = if dependencies != model.tree().dependencies
        || model
            .tree()
            .external_dependency_refs
            .iter()
            .any(|peer| affected.contains(&peer.id))
    {
        let tree = model.tree();
        let local_ids = tree
            .projects
            .iter()
            .map(|project| project.id.as_str())
            .chain(tree.tasks.iter().chain(&tree.chores).map(|task| task.id.as_str()));
        Some(crate::cross_product_dependencies::collect_external_dependency_refs(
            conn,
            &product,
            &dependencies,
            local_ids,
        )?)
    } else {
        None
    };
    let (read_ids, next_done_sections, next_dependency_refs) = if let Some(selection) = cached.selection.as_ref() {
        let Some(index) = cached.selective_index.as_mut() else {
            return Ok(Err("selective_index_missing"));
        };
        let parked_projects: std::collections::HashSet<&str> = model
            .tree()
            .projects
            .iter()
            .filter(|p| p.parked_at.is_some())
            .map(|p| p.id.as_str())
            .collect();
        let project_ids: std::collections::HashSet<&str> =
            model.tree().projects.iter().map(|p| p.id.as_str()).collect();
        let visibility_changed = index.apply_affected(conn, &product, &parked_projects, selection, &affected)?;
        let visible_affected: BTreeSet<String> = affected
            .iter()
            .filter(|id| index.visible_ids.contains(id.as_str()))
            .cloned()
            .collect();
        let needs_dep_refs_refresh = visibility_changed
            || dependencies != model.tree().dependencies
            || model
                .tree()
                .dependency_refs
                .iter()
                .any(|dep_ref| affected.contains(&dep_ref.id));
        let dependency_refs = if needs_dep_refs_refresh {
            Some(super::done_sections::collect_hidden_dependency_refs(
                conn,
                &product,
                &index.visible_ids,
                &index.rows,
                &project_ids,
                &dependencies,
            )?)
        } else {
            None
        };
        (visible_affected, Some(index.done_sections.clone()), dependency_refs)
    } else {
        (affected.clone(), None, None)
    };
    let mut patch = if read_ids.is_empty() {
        board_patch::WorkRuntimePatch::default()
    } else {
        board_patch::read_cards(conn, &product, &read_ids, &[], now)?
    };
    let mut patch_provenance = Vec::with_capacity(patch.items.len());
    for entry in &mut patch.items {
        match &mut entry.item {
            WorkItem::Task(task) | WorkItem::Chore(task) => {
                task.merge_popover_status = None;
                // Keep the retained model free of these derived fields; the
                // response copy re-derives them from `kind` and PR/guide state.
                task.review_guide_eligible = None;
                task.review_guide_skip_reason = None;
                patch_provenance.push((task.id.clone(), task.provenance.take()));
            }
            _ => unreachable!("board patch contains only cards"),
        }
    }
    let mut removed_bytes = serde_json::to_vec(&model.tree().dependencies)?.len()
        + serde_json::to_vec(&model.tree().done_sections)?.len()
        + serde_json::to_vec(&model.tree().dependency_refs)?.len()
        + serde_json::to_vec(&model.tree().external_dependency_refs)?.len();
    for task in model.tree().tasks.iter().chain(&model.tree().chores) {
        if affected.contains(&task.id) {
            removed_bytes += record_bytes(task)?;
            if let Some(value) = cached.provenance.get(&task.id) {
                removed_bytes += provenance_entry_bytes(&task.id, value)?;
            }
        }
    }
    for runtime in &model.tree().task_runtimes {
        if affected.contains(&runtime.work_item_id) {
            removed_bytes += record_bytes(runtime)?;
        }
    }
    let mut added_bytes = serde_json::to_vec(&dependencies)?.len()
        + serde_json::to_vec(next_done_sections.as_deref().unwrap_or(&model.tree().done_sections))?.len()
        + serde_json::to_vec(next_dependency_refs.as_deref().unwrap_or(&model.tree().dependency_refs))?.len()
        + serde_json::to_vec(
            next_external_refs
                .as_deref()
                .unwrap_or(&model.tree().external_dependency_refs),
        )?
        .len();
    for entry in &patch.items {
        let task = match &entry.item {
            WorkItem::Task(task) | WorkItem::Chore(task) => task,
            _ => unreachable!("board patch contains only cards"),
        };
        added_bytes += record_bytes(task)? + record_bytes(&entry.runtime)?;
    }
    for (id, value) in &patch_provenance {
        added_bytes += provenance_entry_bytes(id, value)?;
    }
    let count = patch.items.len();
    let (tasks, runtimes) = patch
        .items
        .into_iter()
        .map(|entry| {
            let task = match entry.item {
                WorkItem::Task(task) | WorkItem::Chore(task) => task,
                _ => unreachable!("board patch contains only cards"),
            };
            (task, entry.runtime)
        })
        .unzip();
    cached.validity.retain(|id, _| !affected.contains(id));
    cached.validity.extend(patch.validity);
    cached.provenance.retain(|id, _| !affected.contains(id));
    cached.provenance.extend(patch_provenance);
    model
        .apply(Change {
            base: model.revision(),
            revision,
            affected,
            tasks,
            runtimes,
        })
        .expect("bounded change against the locked projection");
    model.set_dependencies(dependencies);
    if let Some(done_sections) = next_done_sections {
        model.set_done_sections(done_sections);
    }
    if let Some(dependency_refs) = next_dependency_refs {
        model.set_dependency_refs(dependency_refs);
    }
    if let Some(external_refs) = next_external_refs {
        model.set_external_dependency_refs(external_refs);
    }
    cached.retained_bytes = cached.retained_bytes.saturating_sub(removed_bytes) + added_bytes;
    Ok(Ok(count))
}
