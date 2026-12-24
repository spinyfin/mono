//! Selective Done-section classification, scoped counts, incremental bucket
//! updates, and compact dependency references for `GetWorkTree`.
//!
//! Runs one lightweight scalar scan over live rows in a product on cold build
//! (omitting `description`, `completion_summary`, and per-card runtime/review/
//! navigator projections) so collapsed Done buckets never project, serialize,
//! or retain their full card rows. On incremental refreshes, reclassifies only
//! the journal's affected ids and adjusts per-bucket counts in place.

use super::*;
use boss_engine_utils::iso8601::parse_stored_timestamp;
use boss_protocol::{
    DONE_BUCKET_MERGING, DoneQueueNotice, DoneSectionSelection, DoneSectionSummary, TaskKind, TaskStatus,
    WorkItemDependency, WorkItemReference,
};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

#[derive(Debug, Clone)]
pub(super) enum RowPlacement {
    FoldedRevision,
    Open,
    Bucket {
        id: String,
        parked_merging: bool,
        blocked: bool,
    },
}

/// Compact per-ID classification retained alongside a selective cached
/// projection so incremental refreshes only re-read and reclassify the
/// journal's affected ids instead of rescanning the whole product.
#[derive(Debug, Clone)]
pub(super) struct IndexedRow {
    pub(super) project_id: Option<String>,
    pub(super) kind: TaskKind,
    pub(super) parent_task_id: Option<String>,
    pub(super) placement: RowPlacement,
    queue_notice: Option<(String, DoneQueueNotice)>,
}

/// Classification result and incremental index for one product under a
/// [`DoneSectionSelection`].
pub(super) struct SelectiveIndex {
    /// Compact classification state for every live non-archived task/chore row
    /// in the product.
    pub(super) rows: HashMap<String, IndexedRow>,
    /// Live row ids whose full cards should be projected and returned
    /// (all non-Done cards, all cards in expanded Done buckets, and any
    /// folded revisions whose chain root is visible).
    pub(super) visible_ids: HashSet<String>,
    /// Per-bucket summaries in authoritative order: `"merging"` followed by
    /// each recency bucket in `selection.recency_buckets`.
    pub(super) done_sections: Vec<DoneSectionSummary>,
    summary_index: HashMap<String, usize>,
}

impl SelectiveIndex {
    pub(super) fn row_count(&self) -> usize {
        self.rows.len()
    }

    /// Incrementally reclassify only `affected` ids against the current
    /// snapshot, adjusting per-bucket counts and `visible_ids` in place without
    /// rescanning unrelated product history. Returns whether any id in
    /// `affected` changed visibility.
    pub(super) fn apply_affected(
        &mut self,
        conn: &Connection,
        product_id: &str,
        parked_projects: &HashSet<&str>,
        selection: &DoneSectionSelection,
        affected: &BTreeSet<String>,
    ) -> Result<bool> {
        if affected.is_empty() {
            return Ok(false);
        }

        let ids_json = serde_json::to_string(&affected.iter().collect::<Vec<_>>())?;
        let fresh_rows = query_light_rows_for_ids(conn, product_id, &ids_json)?;

        let mut was_visible: HashMap<&str, bool> = HashMap::with_capacity(affected.len());
        for id in affected {
            let prev_vis = self.visible_ids.remove(id.as_str());
            was_visible.insert(id.as_str(), prev_vis);
            if let Some(old) = self.rows.remove(id.as_str()) {
                adjust_summary(&mut self.done_sections, &self.summary_index, &old, -1);
            }
        }

        let mut folded_affected: Vec<String> = Vec::new();
        for row in fresh_rows {
            let indexed = classify_light_row(conn, &row, parked_projects, selection)?;
            match &indexed.placement {
                RowPlacement::FoldedRevision => {
                    folded_affected.push(row.id.clone());
                }
                RowPlacement::Open => {
                    self.visible_ids.insert(row.id.clone());
                }
                RowPlacement::Bucket { id: bucket, .. } => {
                    adjust_summary(&mut self.done_sections, &self.summary_index, &indexed, 1);
                    if selection.is_expanded(bucket) {
                        self.visible_ids.insert(row.id.clone());
                    }
                }
            }
            self.rows.insert(row.id, indexed);
        }

        // Re-evaluate family visibility in `affected` now that rows have their
        // updated placement. The journal's affected set is closed over parent
        // links, so a changed revision brings its whole family with it.
        if selection.visible_revision_roots {
            include_revision_roots(&self.rows, &mut self.visible_ids, affected.iter());
        }
        include_folded_revisions(&self.rows, &mut self.visible_ids, folded_affected);

        let visibility_changed = affected
            .iter()
            .any(|id| was_visible.get(id.as_str()).copied().unwrap_or(false) != self.visible_ids.contains(id.as_str()));
        Ok(visibility_changed)
    }
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct LightRowMerging {
    merge_queue_state: Option<String>,
    blocked_reason: Option<String>,
    pr_url: Option<String>,
    pr_mergeable_state: Option<String>,
    has_active_merge_intent: bool,
    running_repair_parent_intent: bool,
}

struct LightRowState {
    status: TaskStatus,
    completed_at: Option<String>,
    updated_at: String,
    parked_at: Option<String>,
    merging: LightRowMerging,
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct LightRow {
    id: String,
    project_id: Option<String>,
    kind: TaskKind,
    parent_task_id: Option<String>,
    state: LightRowState,
    queue_detail: Option<String>,
    /// Open owner questions outrank Done bucketing and revision folding: a
    /// collapsed Done origin or a folded revision must still surface in
    /// Review ▸ Needs Attention.
    has_open_question: bool,
}

const LIGHT_ROW_COLUMNS: &str = "id, project_id, kind, status, parent_task_id, completed_at, updated_at,
    merge_queue_state, blocked_reason, parked_at, pr_url, pr_mergeable_state,
    EXISTS(SELECT 1 FROM merge_intents mi WHERE mi.work_item_id = tasks.id AND mi.on_card = 1 AND mi.status = 'active') AS has_active_merge_intent, merge_queue_detail,
    EXISTS(SELECT 1 FROM open_operator_questions oq WHERE oq.work_item_id = tasks.id) AS has_open_question,
    created_via,
    EXISTS(SELECT 1 FROM merge_intents mi JOIN tasks parent ON parent.id = mi.work_item_id
           WHERE mi.work_item_id = tasks.parent_task_id AND mi.on_card = 1 AND mi.status = 'active'
             AND parent.status NOT IN ('done', 'archived') AND parent.deleted_at IS NULL) AS parent_merge_intent,
    dispatch_failed_reason";

fn map_light_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<LightRow> {
    let kind_raw: String = row.get(2)?;
    let status_raw: String = row.get(3)?;
    let kind = parse_text_column::<TaskKind>(2, &kind_raw)?;
    let status = parse_text_column::<TaskStatus>(3, &status_raw)?;
    Ok(LightRow {
        id: row.get(0)?,
        project_id: row.get(1)?,
        kind: parse_text_column::<TaskKind>(2, &kind_raw)?,
        parent_task_id: row.get(4)?,
        queue_detail: row.get(13)?,
        has_open_question: row.get(14)?,
        state: LightRowState {
            status: parse_text_column::<TaskStatus>(3, &status_raw)?,
            completed_at: row.get(5)?,
            updated_at: row.get(6)?,
            parked_at: row.get(9)?,
            merging: LightRowMerging {
                merge_queue_state: row.get(7)?,
                blocked_reason: row.get(8)?,
                pr_url: row.get(10)?,
                pr_mergeable_state: row.get(11)?,
                has_active_merge_intent: row.get(12)?,
                running_repair_parent_intent: row.get::<_, bool>(16)?
                    && crate::merge_intent_board::is_running_repair(
                        &kind,
                        &status,
                        &row.get::<_, String>(15)?,
                        row.get::<_, Option<String>>(9)?.is_some()
                            || row
                                .get::<_, Option<String>>(17)?
                                .is_some_and(|reason| !reason.is_empty()),
                    ),
            },
        },
    })
}

fn query_light_rows_for_ids(conn: &Connection, product_id: &str, ids_json: &str) -> Result<Vec<LightRow>> {
    // A product index would reread all collapsed history for a small patch.
    let sql = format!(
        "SELECT {LIGHT_ROW_COLUMNS}
         FROM tasks INDEXED BY sqlite_autoindex_tasks_1
         WHERE product_id = ?1 AND deleted_at IS NULL AND status != 'archived'
           AND id IN (SELECT value FROM json_each(?2))"
    );
    let mut stmt = conn.prepare(&sql)?;
    collect_rows(stmt.query_map(params![product_id, ids_json], map_light_row)?)
}

fn classify_light_row(
    conn: &Connection,
    row: &LightRow,
    parked_projects: &HashSet<&str>,
    selection: &DoneSectionSelection,
) -> Result<IndexedRow> {
    let state = &row.state;
    let merging = &state.merging;
    if row.has_open_question {
        return Ok(IndexedRow {
            project_id: row.project_id.clone(),
            kind: row.kind.clone(),
            parent_task_id: row.parent_task_id.clone(),
            placement: RowPlacement::Open,
            queue_notice: None,
        });
    }
    if is_board_folded_revision(&row.kind, &state.status, merging.blocked_reason.as_deref())
        || (merging.running_repair_parent_intent && crate::merge_intent_board::folds_repair(conn, &row.id)?)
    {
        return Ok(IndexedRow {
            project_id: row.project_id.clone(),
            kind: row.kind.clone(),
            parent_task_id: row.parent_task_id.clone(),
            placement: RowPlacement::FoldedRevision,
            queue_notice: None,
        });
    }

    let candidate = crate::merge_conflict_merging::MergingCandidate::builder()
        .id(&row.id)
        .status(state.status.clone())
        .maybe_merge_queue_state(merging.merge_queue_state.as_deref())
        .maybe_blocked_reason(merging.blocked_reason.as_deref())
        .maybe_pr_url(merging.pr_url.as_deref())
        .maybe_pr_mergeable_state(merging.pr_mergeable_state.as_deref())
        .has_active_merge_intent(merging.has_active_merge_intent)
        .build();
    let placement = if crate::merge_conflict_merging::is_in_merging_section(conn, &candidate)? {
        let parked_merging = row.kind != TaskKind::Revision
            && is_parked_meta(state.parked_at.as_deref(), row.project_id.as_deref(), parked_projects);
        RowPlacement::Bucket {
            id: DONE_BUCKET_MERGING.to_owned(),
            parked_merging,
            // Every path into Merging presents the card as in review (see
            // `merge_conflict_merging::project`), so a blocked-only filter
            // matches none of them, whatever the persisted status says.
            blocked: false,
        }
    } else if state.status == TaskStatus::Done {
        let ts = parse_stored_timestamp(state.completed_at.as_deref().unwrap_or(&state.updated_at));
        RowPlacement::Bucket {
            id: selection.classify_completed_timestamp(ts).to_owned(),
            parked_merging: false,
            blocked: false,
        }
    } else {
        RowPlacement::Open
    };

    let queue_notice = if let RowPlacement::Bucket { id, parked_merging, .. } = &placement
        && id == DONE_BUCKET_MERGING
    {
        queue_notice(row, *parked_merging)
    } else {
        None
    };
    Ok(IndexedRow {
        project_id: row.project_id.clone(),
        kind: row.kind.clone(),
        parent_task_id: row.parent_task_id.clone(),
        placement,
        queue_notice,
    })
}

fn queue_notice(row: &LightRow, parked: bool) -> Option<(String, DoneQueueNotice)> {
    let detail: serde_json::Value = serde_json::from_str(row.queue_detail.as_deref()?).ok()?;
    if detail["source"].as_str()? != "trunk" {
        return None;
    }
    let state = detail["queue_state"].as_str()?;
    if state == "running" {
        return None;
    }
    Some((
        row.id.clone(),
        DoneQueueNotice::builder()
            .maybe_project_id(row.project_id.clone())
            .chore(is_chore_meta(&row.kind, row.project_id.as_deref()))
            .parked(parked)
            // Matches the Merging placement above.
            .blocked(false)
            .maybe_section_order(detail["section_order"].as_i64())
            .queue_state(state)
            .build(),
    ))
}

fn adjust_count(target: &mut usize, delta: isize) {
    if delta >= 0 {
        *target = target.saturating_add(delta as usize);
    } else {
        *target = target.saturating_sub(delta.unsigned_abs());
    }
}

fn adjust_map_count(map: &mut BTreeMap<String, usize>, key: &str, delta: isize) {
    if delta >= 0 {
        *map.entry(key.to_owned()).or_default() += delta as usize;
    } else if let Some(entry) = map.get_mut(key) {
        let next = entry.saturating_sub(delta.unsigned_abs());
        if next == 0 {
            map.remove(key);
        } else {
            *entry = next;
        }
    }
}

fn adjust_summary(
    summaries: &mut [DoneSectionSummary],
    summary_index: &HashMap<String, usize>,
    row: &IndexedRow,
    delta: isize,
) {
    let RowPlacement::Bucket {
        id: bucket,
        parked_merging,
        blocked,
    } = &row.placement
    else {
        return;
    };
    let Some(&idx) = summary_index.get(bucket.as_str()) else {
        return;
    };
    let summary = &mut summaries[idx];
    if let Some((id, notice)) = &row.queue_notice {
        if delta > 0 {
            summary.queue_notices.insert(id.clone(), notice.clone());
        } else {
            summary.queue_notices.remove(id);
        }
    }
    if *blocked {
        let counts = &mut summary.blocked_counts;
        if let Some(project_id) = &row.project_id {
            adjust_map_count(&mut counts.project_counts, project_id, delta);
            if *parked_merging {
                adjust_map_count(&mut counts.parked_project_counts, project_id, delta);
            }
        } else {
            let chore = is_chore_meta(&row.kind, None);
            adjust_count(
                if chore {
                    &mut counts.chore_count
                } else {
                    &mut counts.product_task_count
                },
                delta,
            );
            if *parked_merging {
                adjust_count(&mut counts.parked_product_count, delta);
                if chore {
                    adjust_count(&mut counts.parked_chore_count, delta);
                }
            }
        }
    }
    adjust_count(&mut summary.total_count, delta);
    if let Some(project_id) = row.project_id.as_deref() {
        adjust_map_count(&mut summary.project_counts, project_id, delta);
    } else if is_chore_meta(&row.kind, row.project_id.as_deref()) {
        adjust_count(&mut summary.chore_count, delta);
    } else {
        adjust_count(&mut summary.product_task_count, delta);
    }
    if *parked_merging {
        if let Some(project_id) = row.project_id.as_deref() {
            adjust_map_count(&mut summary.parked_project_counts, project_id, delta);
        } else {
            adjust_count(&mut summary.parked_product_count, delta);
            if is_chore_meta(&row.kind, row.project_id.as_deref()) {
                adjust_count(&mut summary.parked_chore_count, delta);
            }
        }
    }
}

/// Classify every live board row of `product_id` under `selection` using a
/// single lightweight scalar query (no descriptions, no runtimes, no reviews).
pub(super) fn classify_board(
    conn: &Connection,
    product_id: &str,
    parked_projects: &HashSet<&str>,
    selection: &DoneSectionSelection,
) -> Result<SelectiveIndex> {
    let sql = format!(
        "SELECT {LIGHT_ROW_COLUMNS}
         FROM tasks
         WHERE product_id = ?1 AND deleted_at IS NULL AND status != 'archived'"
    );
    let mut stmt = conn.prepare(&sql)?;
    let light_rows: Vec<LightRow> = collect_rows(stmt.query_map([product_id], map_light_row)?)?;

    // Pre-allocate summaries in deterministic order: "merging" first, then
    // each recency bucket from `selection.recency_buckets`.
    let mut summary_index: HashMap<String, usize> = HashMap::with_capacity(selection.recency_buckets.len() + 1);
    let mut summaries = Vec::with_capacity(selection.recency_buckets.len() + 1);
    summary_index.insert(DONE_BUCKET_MERGING.to_owned(), 0);
    summaries.push(DoneSectionSummary {
        id: DONE_BUCKET_MERGING.into(),
        expanded: selection.is_expanded(DONE_BUCKET_MERGING),
        total_count: 0,
        chore_count: 0,
        product_task_count: 0,
        project_counts: BTreeMap::new(),
        parked_project_counts: BTreeMap::new(),
        parked_product_count: 0,
        parked_chore_count: 0,
        queue_notices: BTreeMap::new(),
        blocked_counts: Default::default(),
    });
    for bucket in &selection.recency_buckets {
        summary_index.insert(bucket.id.clone(), summaries.len());
        summaries.push(DoneSectionSummary {
            id: bucket.id.clone(),
            expanded: selection.is_expanded(&bucket.id),
            total_count: 0,
            chore_count: 0,
            product_task_count: 0,
            project_counts: BTreeMap::new(),
            parked_project_counts: BTreeMap::new(),
            parked_product_count: 0,
            parked_chore_count: 0,
            queue_notices: BTreeMap::new(),
            blocked_counts: Default::default(),
        });
    }

    let mut rows: HashMap<String, IndexedRow> = HashMap::with_capacity(light_rows.len());
    let mut visible_ids = HashSet::new();
    let mut folded_ids: Vec<String> = Vec::new();

    for light in light_rows {
        let indexed = classify_light_row(conn, &light, parked_projects, selection)?;
        match &indexed.placement {
            RowPlacement::FoldedRevision => {
                folded_ids.push(light.id.clone());
            }
            RowPlacement::Open => {
                visible_ids.insert(light.id.clone());
            }
            RowPlacement::Bucket { id: bucket, .. } => {
                adjust_summary(&mut summaries, &summary_index, &indexed, 1);
                if selection.is_expanded(bucket) {
                    visible_ids.insert(light.id.clone());
                }
            }
        }
        rows.insert(light.id, indexed);
    }

    if selection.visible_revision_roots {
        let visible: Vec<String> = visible_ids.iter().cloned().collect();
        include_revision_roots(&rows, &mut visible_ids, visible.iter());
    }
    include_folded_revisions(&rows, &mut visible_ids, folded_ids);

    Ok(SelectiveIndex {
        rows,
        visible_ids,
        done_sections: summaries,
        summary_index,
    })
}

/// Make the chain root of every visible revision among `candidates` visible.
/// Runs before [`include_folded_revisions`] so those roots' families follow.
fn include_revision_roots<'a>(
    rows: &HashMap<String, IndexedRow>,
    visible_ids: &mut HashSet<String>,
    candidates: impl Iterator<Item = &'a String>,
) {
    for id in candidates {
        if !visible_ids.contains(id) || rows.get(id).is_none_or(|row| row.kind != TaskKind::Revision) {
            continue;
        }
        if let Some(root) = chain_root_id_indexed(id, rows)
            && rows.contains_key(root)
        {
            visible_ids.insert(root.to_owned());
        }
    }
}

/// Include folded revisions whose chain root is visible so expanded/open
/// cards keep complete revision rollups and `revision_seq` numbering.
fn include_folded_revisions(
    rows: &HashMap<String, IndexedRow>,
    visible_ids: &mut HashSet<String>,
    folded_ids: Vec<String>,
) {
    for rev_id in folded_ids {
        if let Some(root) = chain_root_id_indexed(&rev_id, rows)
            && visible_ids.contains(root)
        {
            visible_ids.insert(rev_id);
        }
    }
}

/// Resolve compact [`WorkItemReference`] metadata for every omitted live
/// task/chore of `product_id` referenced by a `dependencies` edge reachable from
/// any visible card or project.
pub(super) fn collect_hidden_dependency_refs(
    conn: &Connection,
    product_id: &str,
    visible_ids: &HashSet<String>,
    live_rows: &HashMap<String, IndexedRow>,
    project_ids: &HashSet<&str>,
    dependencies: &[WorkItemDependency],
) -> Result<Vec<WorkItemReference>> {
    if dependencies.is_empty() {
        return Ok(Vec::new());
    }
    let mut prereqs_by_dependent: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut dependents_by_prereq: HashMap<&str, Vec<&str>> = HashMap::new();
    for edge in dependencies {
        prereqs_by_dependent
            .entry(edge.dependent_id.as_str())
            .or_default()
            .push(edge.prerequisite_id.as_str());
        dependents_by_prereq
            .entry(edge.prerequisite_id.as_str())
            .or_default()
            .push(edge.dependent_id.as_str());
    }

    // BFS forward through prerequisites (for actionable frontier & gating labels)
    // and include direct dependents of visible items (for "what does this gate?").
    let mut visited: HashSet<&str> = HashSet::new();
    let mut queue: VecDeque<&str> = VecDeque::new();
    for id in visible_ids {
        if visited.insert(id.as_str()) {
            queue.push_back(id.as_str());
        }
    }
    for &pid in project_ids {
        if visited.insert(pid) {
            queue.push_back(pid);
        }
    }

    let mut hidden_ids: Vec<&str> = Vec::new();
    let mut queued_hidden: HashSet<&str> = HashSet::new();
    let is_hidden_live_task = |id: &str| live_rows.contains_key(id) && !visible_ids.contains(id);

    // Direct dependents of visible items/projects.
    for seed in visible_ids
        .iter()
        .map(String::as_str)
        .chain(project_ids.iter().copied())
    {
        if let Some(deps) = dependents_by_prereq.get(seed) {
            for &dep_id in deps {
                if is_hidden_live_task(dep_id) && queued_hidden.insert(dep_id) {
                    hidden_ids.push(dep_id);
                }
            }
        }
    }
    // Transitive prerequisites of visible items/projects.
    while let Some(current) = queue.pop_front() {
        if let Some(prereqs) = prereqs_by_dependent.get(current) {
            for &prereq_id in prereqs {
                if visited.insert(prereq_id) {
                    queue.push_back(prereq_id);
                }
                if is_hidden_live_task(prereq_id) && queued_hidden.insert(prereq_id) {
                    hidden_ids.push(prereq_id);
                }
            }
        }
    }

    if hidden_ids.is_empty() {
        return Ok(Vec::new());
    }

    let ids_json = serde_json::to_string(&hidden_ids)?;
    let mut stmt = conn.prepare(
        "SELECT id, short_id, name, status, kind, project_id, parent_task_id
         FROM tasks
         WHERE product_id = ?1 AND deleted_at IS NULL AND status != 'archived'
           AND id IN (SELECT value FROM json_each(?2))
         ORDER BY id ASC",
    )?;
    let refs = collect_rows(stmt.query_map(params![product_id, ids_json], |row| {
        let status_raw: String = row.get(3)?;
        let kind_raw: String = row.get(4)?;
        Ok(WorkItemReference {
            id: row.get(0)?,
            short_id: row.get(1)?,
            name: row.get(2)?,
            status: parse_text_column::<TaskStatus>(3, &status_raw)?,
            kind: parse_text_column::<TaskKind>(4, &kind_raw)?,
            project_id: row.get(5)?,
            parent_task_id: row.get(6)?,
        })
    })?)?;
    Ok(refs)
}

fn is_board_folded_revision(kind: &TaskKind, status: &TaskStatus, blocked_reason: Option<&str>) -> bool {
    *kind == TaskKind::Revision
        && (matches!(status, TaskStatus::InReview | TaskStatus::Done)
            || (*status == TaskStatus::Blocked
                && boss_engine_board_gesture::is_review_phase_blocked_reason(blocked_reason)))
}

fn is_chore_meta(kind: &TaskKind, project_id: Option<&str>) -> bool {
    matches!(kind, TaskKind::Chore | TaskKind::Followup) && project_id.is_none()
}

fn is_parked_meta(parked_at: Option<&str>, project_id: Option<&str>, parked_projects: &HashSet<&str>) -> bool {
    parked_at.is_some() || project_id.is_some_and(|pid| parked_projects.contains(pid))
}

fn chain_root_id_indexed<'a>(start: &'a str, rows: &'a HashMap<String, IndexedRow>) -> Option<&'a str> {
    let mut current = start;
    let mut hops = 0usize;
    let mut walked = false;
    while let Some(parent) = rows.get(current).and_then(|r| r.parent_task_id.as_deref()) {
        current = parent;
        walked = true;
        hops += 1;
        if hops > 64 {
            return None;
        }
    }
    walked.then_some(current)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board_caches::BoardCaches;
    use crate::board_projection::{CachedProjection, Refresh};
    use boss_metrics::population_timing::PopulationTrace;
    use boss_protocol::{
        AddDependencyInput, CreateChoreInput, CreateProductInput, CreateProjectInput, DONE_BUCKET_EARLIER,
        DONE_BUCKET_LAST_WEEK, DONE_BUCKET_MERGING, DONE_BUCKET_TODAY, DoneSectionSelection, TaskStatus,
    };

    const TEST_NOW: i64 = 1_775_649_600; // 2026-04-08T12:00:00Z (Wednesday)

    #[test]
    fn parked_chore_counts_preserve_product_task_filters_through_removal() {
        let mut summaries = vec![DoneSectionSummary::builder().id("merging").expanded(false).build()];
        let indexes = HashMap::from([("merging".to_owned(), 0)]);
        let chore = IndexedRow {
            queue_notice: None,
            project_id: None,
            kind: TaskKind::Chore,
            parent_task_id: None,
            placement: RowPlacement::Bucket {
                id: "merging".into(),
                parked_merging: true,
                blocked: true,
            },
        };
        let investigation = IndexedRow {
            kind: TaskKind::Investigation,
            ..chore.clone()
        };
        adjust_summary(&mut summaries, &indexes, &chore, 1);
        adjust_summary(&mut summaries, &indexes, &investigation, 1);
        assert_eq!(summaries[0].parked_product_count, 2);
        assert_eq!(summaries[0].parked_chore_count, 1);
        assert_eq!(summaries[0].blocked_counts.chore_count, 1);
        assert_eq!(summaries[0].blocked_counts.product_task_count, 1);
        assert_eq!(summaries[0].blocked_counts.parked_product_count, 2);
        assert_eq!(summaries[0].product_task_count, 1);
        adjust_summary(&mut summaries, &indexes, &chore, -1);
        assert_eq!(summaries[0].parked_product_count, 1);
        assert_eq!(summaries[0].parked_chore_count, 0);
        assert_eq!(summaries[0].blocked_counts.chore_count, 0);
        assert_eq!(summaries[0].blocked_counts.parked_product_count, 1);
        assert_eq!(summaries[0].product_task_count, 1);
    }

    #[test]
    fn collapsed_merging_keeps_queue_notice_and_removes_it_when_running() {
        let (_dir, db) = open_test_db();
        let product = create_test_product(&db, "Queue notice");
        let task = create_test_chore(&db, &product.id, "Queued");
        let conn = db.connect().unwrap();
        let detail = serde_json::json!({"source": "trunk", "queue_state": "paused", "section_order": 2});
        conn.execute(
            "UPDATE tasks SET status = 'in_review', merge_queue_state = 'queued', merge_queue_detail = ?2 WHERE id = ?1",
            params![task.id, detail.to_string()],
        ).unwrap();
        let selection = DoneSectionSelection::for_local_day(TEST_NOW, 0, 1, []);
        let mut index = classify_board(&conn, &product.id, &HashSet::new(), &selection).unwrap();
        assert!(!index.visible_ids.contains(&task.id));
        let notice = &index.done_sections[0].queue_notices[&task.id];
        assert_eq!(notice.queue_state, "paused");
        assert_eq!(notice.section_order, Some(2));
        assert!(notice.chore);
        conn.execute(
            "UPDATE tasks SET merge_queue_detail = ?2 WHERE id = ?1",
            params![
                task.id,
                serde_json::json!({"source": "trunk", "queue_state": "running"}).to_string()
            ],
        )
        .unwrap();
        index
            .apply_affected(
                &conn,
                &product.id,
                &HashSet::new(),
                &selection,
                &BTreeSet::from([task.id]),
            )
            .unwrap();
        assert_eq!(index.done_sections[0].total_count, 1);
        assert!(index.done_sections[0].queue_notices.is_empty());
    }

    fn open_test_db() -> (tempfile::TempDir, WorkDb) {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::test_support::open_with_cached_schema(dir.path().join("test.db")).unwrap();
        (dir, db)
    }

    fn create_test_product(db: &WorkDb, name: &str) -> Product {
        db.create_product(
            CreateProductInput::builder()
                .name(name)
                .repo_remote_url("git@example.com:o/r.git")
                .build(),
        )
        .unwrap()
    }

    fn create_test_chore(db: &WorkDb, product_id: &str, name: &str) -> Task {
        db.create_chore(CreateChoreInput::builder().product_id(product_id).name(name).build())
            .unwrap()
    }

    fn create_test_revision(db: &WorkDb, product_id: &str, parent_id: &str, name: &str, created_via: &str) -> Task {
        let rev = create_test_chore(db, product_id, name);
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET kind = 'revision', parent_task_id = ?2, created_via = ?3 WHERE id = ?1",
            params![&rev.id, parent_id, created_via],
        )
        .unwrap();
        rev
    }

    fn seed_handed_off_conflict(
        db: &WorkDb,
        product_id: &str,
        pr_url: &str,
        intent_status: &str,
        archive_revision: bool,
        add_newer_failed_attempt: bool,
    ) -> (String, String) {
        let root = create_test_chore(db, product_id, &format!("Conflict Root {pr_url}"));
        let rev = create_test_revision(
            db,
            product_id,
            &root.id,
            &format!("Conflict Revision {pr_url}"),
            "merge_conflict_resolution",
        );
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'in_review', pr_url = ?2, pr_mergeable_state = 'conflicting',
                    merge_queue_state = NULL, blocked_reason = NULL
             WHERE id = ?1",
            params![&root.id, pr_url],
        )
        .unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'active', archived_at = ?2 WHERE id = ?1",
            params![&rev.id, archive_revision.then_some("2026-04-08T11:00:00Z")],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO merge_intents (id, work_item_id, pr_url, status, on_card, created_at)
             VALUES (?1, ?2, ?3, ?4, 1, '100')",
            params![next_id("mi"), &root.id, pr_url, intent_status],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO conflict_resolutions (id, product_id, work_item_id, pr_url, pr_number, head_branch, base_branch, status, revision_task_id, event_source, created_at)
             VALUES (?1, ?2, ?3, ?4, 1, 'feat', 'main', 'running', ?5, 'manual', '200')",
            params![next_id("cr"), product_id, &root.id, pr_url, &rev.id],
        )
        .unwrap();
        if add_newer_failed_attempt {
            conn.execute(
                "INSERT INTO conflict_resolutions (id, product_id, work_item_id, pr_url, pr_number, head_branch, base_branch, status, event_source, created_at)
                 VALUES (?1, ?2, ?3, ?4, 1, 'feat', 'main', 'failed', 'manual', '300')",
                params![next_id("cr"), product_id, &root.id, pr_url],
            )
            .unwrap();
        }
        (root.id, rev.id)
    }

    #[test]
    fn selective_merging_parity_for_archived_revision_superseded_attempt_and_inactive_intent() {
        let (_dir, db) = open_test_db();
        let product = create_test_product(&db, "Parity");

        // Case 1: active intent + live active revision -> Merging in BOTH full and selective.
        let (live_root, _) = seed_handed_off_conflict(
            &db,
            &product.id,
            "https://github.com/o/r/pull/1",
            "active",
            false,
            false,
        );
        // Case 2: archived repair, but the standing request still belongs in Merging.
        let (archived_rev_root, _) =
            seed_handed_off_conflict(&db, &product.id, "https://github.com/o/r/pull/2", "active", true, false);
        // Case 3: failed attempt does not move a still-active standing request.
        let (superseded_root, _) =
            seed_handed_off_conflict(&db, &product.id, "https://github.com/o/r/pull/3", "active", false, true);
        // Case 4: inactive merge intent -> NOT Merging in either full or selective.
        let (inactive_intent_root, _) = seed_handed_off_conflict(
            &db,
            &product.id,
            "https://github.com/o/r/pull/4",
            "cancelled",
            false,
            false,
        );

        let full = db.get_work_tree(&product.id).unwrap();
        let full_merging_ids: HashSet<&str> = full
            .tasks
            .iter()
            .chain(full.chores.iter())
            .filter(|t| t.status == TaskStatus::InReview && t.merge_queue_state.is_some())
            .map(|t| t.id.as_str())
            .collect();
        assert_eq!(
            full_merging_ids,
            HashSet::from([live_root.as_str(), archived_rev_root.as_str(), superseded_root.as_str()])
        );

        // Collapsed Merging hides every active request; the inactive request stays visible.
        let selection = DoneSectionSelection::for_local_day(TEST_NOW, 0, 1, [DONE_BUCKET_TODAY.into()]);
        let caches = BoardCaches::default();
        let mut proj: Option<CachedProjection> = None;
        let (selective, _) = db
            .refresh_board_projection_for_selection(
                &product.id,
                &mut proj,
                &mut PopulationTrace::disabled(),
                &caches,
                TEST_NOW,
                Some(&selection),
            )
            .unwrap();
        let merging_summary = selective
            .done_sections
            .iter()
            .find(|s| s.id == DONE_BUCKET_MERGING)
            .unwrap();
        assert_eq!(merging_summary.total_count, 3);

        let visible_ids: HashSet<&str> = selective
            .tasks
            .iter()
            .chain(selective.chores.iter())
            .map(|t| t.id.as_str())
            .collect();
        assert!(!visible_ids.contains(live_root.as_str()));
        assert!(!visible_ids.contains(archived_rev_root.as_str()));
        assert!(!visible_ids.contains(superseded_root.as_str()));
        assert!(visible_ids.contains(inactive_intent_root.as_str()));
    }

    #[test]
    fn selective_visible_revisions_match_full_tree_when_root_is_collapsed_in_merging_or_done() {
        let (_dir, db) = open_test_db();
        let product = create_test_product(&db, "RevParity");

        // Root 1: in collapsed Merging, with a folded Done predecessor R1 and visible active R2.
        let merging_root = create_test_chore(&db, &product.id, "Merging Root");
        let merging_r1 = create_test_revision(&db, &product.id, &merging_root.id, "Merging R1", "manual");
        let merging_r2 = create_test_revision(&db, &product.id, &merging_root.id, "Merging R2", "manual");

        // Root 2: in collapsed Earlier Done bucket, with folded Done R1 and visible todo R2.
        let done_root = create_test_chore(&db, &product.id, "Earlier Root");
        let done_r1 = create_test_revision(&db, &product.id, &done_root.id, "Done R1", "manual");
        let done_r2 = create_test_revision(&db, &product.id, &done_root.id, "Done R2", "manual");

        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE tasks SET status = 'in_review', merge_queue_state = 'queued',
                        pr_url = 'https://github.com/o/r/pull/10' WHERE id = ?1",
                [&merging_root.id],
            )
            .unwrap();
            conn.execute(
                "UPDATE tasks SET status = 'done', created_at = '2026-04-08T01:00:00Z' WHERE id = ?1",
                [&merging_r1.id],
            )
            .unwrap();
            conn.execute(
                "UPDATE tasks SET status = 'active', created_at = '2026-04-08T02:00:00Z' WHERE id = ?1",
                [&merging_r2.id],
            )
            .unwrap();

            conn.execute(
                "UPDATE tasks SET status = 'done', completed_at = '2026-02-01T12:00:00Z',
                        updated_at = '2026-02-01T12:00:00Z', pr_url = 'https://github.com/o/r/pull/20'
                 WHERE id = ?1",
                [&done_root.id],
            )
            .unwrap();
            conn.execute(
                "UPDATE tasks SET status = 'done', created_at = '2026-02-01T01:00:00Z' WHERE id = ?1",
                [&done_r1.id],
            )
            .unwrap();
            conn.execute(
                "UPDATE tasks SET status = 'todo', created_at = '2026-02-01T02:00:00Z' WHERE id = ?1",
                [&done_r2.id],
            )
            .unwrap();
        }

        let assert_visible_matches_full = |full: &WorkTree, selective: &WorkTree| {
            let full_by_id: HashMap<&str, serde_json::Value> = full
                .tasks
                .iter()
                .chain(full.chores.iter())
                .map(|t| (t.id.as_str(), serde_json::to_value(t).unwrap()))
                .collect();
            for card in selective.tasks.iter().chain(selective.chores.iter()) {
                let expected = full_by_id.get(card.id.as_str()).expect("card in full tree");
                let actual = serde_json::to_value(card).unwrap();
                assert_eq!(&actual, expected, "visible card {} diverged from full tree", card.id);
            }
        };

        // Collapse both Merging and Earlier.
        let selection = DoneSectionSelection::for_local_day(TEST_NOW, 0, 1, [DONE_BUCKET_TODAY.into()]);
        let caches = BoardCaches::default();
        let mut proj: Option<CachedProjection> = None;

        // Cold selective read:
        let (selective_cold, refresh) = db
            .refresh_board_projection_for_selection(
                &product.id,
                &mut proj,
                &mut PopulationTrace::disabled(),
                &caches,
                TEST_NOW,
                Some(&selection),
            )
            .unwrap();
        assert!(matches!(refresh, Refresh::Snapshot(_)));
        let full = db.get_work_tree(&product.id).unwrap();
        assert_visible_matches_full(&full, &selective_cold);

        let rev_m2 = selective_cold.tasks.iter().find(|t| t.id == merging_r2.id).unwrap();
        assert_eq!(rev_m2.revision_seq, Some(2));
        assert_eq!(
            rev_m2.revision_parent_pr_url.as_deref(),
            Some("https://github.com/o/r/pull/10")
        );
        let rev_d2 = selective_cold.tasks.iter().find(|t| t.id == done_r2.id).unwrap();
        assert_eq!(rev_d2.revision_seq, Some(2));
        assert_eq!(
            rev_d2.revision_parent_pr_url.as_deref(),
            Some("https://github.com/o/r/pull/20")
        );

        // Incremental selective read after mutating the visible revision:
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE tasks SET name = 'Merging R2 Updated' WHERE id = ?1",
                [&merging_r2.id],
            )
            .unwrap();
        }
        let (selective_inc, refresh) = db
            .refresh_board_projection_for_selection(
                &product.id,
                &mut proj,
                &mut PopulationTrace::disabled(),
                &caches,
                TEST_NOW,
                Some(&selection),
            )
            .unwrap();
        assert!(matches!(refresh, Refresh::Incremental(1)));
        let full_after = db.get_work_tree(&product.id).unwrap();
        assert_visible_matches_full(&full_after, &selective_inc);
    }

    #[test]
    fn incremental_hidden_rename_and_collapsed_move_do_not_rescan_product() {
        let (_dir, db) = open_test_db();
        let product = db
            .create_product(CreateProductInput::builder().name("Incremental").build())
            .unwrap();

        // Seed 200 hidden Earlier rows and 1 hidden Last Week row.
        let last_week_id = "task_lastweek_000".to_owned();
        let mut earlier_id = String::new();
        {
            let conn = db.connect().unwrap();
            let tx = conn.unchecked_transaction().unwrap();
            for i in 0..200 {
                let id = format!("task_earlier_{i:03}");
                tx.execute(
                    "INSERT INTO tasks (id, product_id, kind, name, status, created_at, updated_at, completed_at,
                                        autostart, last_status_actor, priority, created_via)
                     VALUES (?1, ?2, 'chore', ?3, 'done', '2026-02-01T12:00:00Z', '2026-02-01T12:00:00Z',
                             '2026-02-01T12:00:00Z', 0, 'human', 'medium', 'manual')",
                    params![&id, &product.id, format!("Earlier {i}")],
                )
                .unwrap();
                if i == 0 {
                    earlier_id = id;
                }
            }
            tx.execute(
                "INSERT INTO tasks (id, product_id, kind, name, status, created_at, updated_at, completed_at,
                                    autostart, last_status_actor, priority, created_via)
                 VALUES (?1, ?2, 'chore', 'Last Week 0', 'done', '2026-04-01T12:00:00Z', '2026-04-01T12:00:00Z',
                         '2026-04-01T12:00:00Z', 0, 'human', 'medium', 'manual')",
                params![&last_week_id, &product.id],
            )
            .unwrap();
            tx.commit().unwrap();
        }

        let selection = DoneSectionSelection::for_local_day(TEST_NOW, 0, 1, [DONE_BUCKET_TODAY.into()]);
        let caches = BoardCaches::default();
        let mut proj: Option<CachedProjection> = None;
        let (initial, refresh) = db
            .refresh_board_projection_for_selection(
                &product.id,
                &mut proj,
                &mut PopulationTrace::disabled(),
                &caches,
                TEST_NOW,
                Some(&selection),
            )
            .unwrap();
        assert!(matches!(refresh, Refresh::Snapshot("cold")));
        assert_eq!(
            initial
                .done_sections
                .iter()
                .find(|s| s.id == DONE_BUCKET_EARLIER)
                .unwrap()
                .total_count,
            200
        );
        assert_eq!(
            initial
                .done_sections
                .iter()
                .find(|s| s.id == DONE_BUCKET_LAST_WEEK)
                .unwrap()
                .total_count,
            1
        );

        // 1. Hidden rename: instrument `apply_affected` directly to prove it
        // runs 1 targeted SQL statement (not a full scan) and produces 0 visible
        // card reads on `refresh_board_projection_for_selection`.
        {
            let conn = db.connect().unwrap();
            conn.execute("UPDATE tasks SET name = 'Renamed Earlier' WHERE id = ?1", [&earlier_id])
                .unwrap();
            let mut idx = classify_board(&conn, &product.id, &HashSet::new(), &selection).unwrap();
            let affected = BTreeSet::from([earlier_id.clone()]);
            let (res, stmts) = super::db_diagnostics::count_statements(&conn, || {
                idx.apply_affected(&conn, &product.id, &HashSet::new(), &selection, &affected)
            });
            assert!(!res.unwrap());
            assert_eq!(stmts, 1, "hidden rename should execute 1 targeted SQL statement");
        }
        let (after_rename, refresh) = db
            .refresh_board_projection_for_selection(
                &product.id,
                &mut proj,
                &mut PopulationTrace::disabled(),
                &caches,
                TEST_NOW,
                Some(&selection),
            )
            .unwrap();
        assert_eq!(refresh, Refresh::Incremental(0));
        assert_eq!(after_rename.done_sections, initial.done_sections);

        // 2. Collapsed-to-collapsed bucket move (Last Week -> Earlier):
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE tasks SET completed_at = '2026-01-15T12:00:00Z', updated_at = '2026-01-15T12:00:00Z'
                 WHERE id = ?1",
                [&last_week_id],
            )
            .unwrap();
        }
        let (after_move, refresh) = db
            .refresh_board_projection_for_selection(
                &product.id,
                &mut proj,
                &mut PopulationTrace::disabled(),
                &caches,
                TEST_NOW,
                Some(&selection),
            )
            .unwrap();
        assert_eq!(refresh, Refresh::Incremental(0));
        assert_eq!(
            after_move
                .done_sections
                .iter()
                .find(|s| s.id == DONE_BUCKET_EARLIER)
                .unwrap()
                .total_count,
            201
        );
        assert_eq!(
            after_move
                .done_sections
                .iter()
                .find(|s| s.id == DONE_BUCKET_LAST_WEEK)
                .unwrap()
                .total_count,
            0
        );

        // Must match a cold snapshot byte-for-byte on `done_sections`.
        let mut fresh_proj: Option<CachedProjection> = None;
        let (fresh, _) = db
            .refresh_board_projection_for_selection(
                &product.id,
                &mut fresh_proj,
                &mut PopulationTrace::disabled(),
                &caches,
                TEST_NOW,
                Some(&selection),
            )
            .unwrap();
        assert_eq!(after_move.done_sections, fresh.done_sections);
    }

    #[test]
    fn hidden_dependency_refs_exclude_projects_deleted_archived_and_foreign_rows() {
        let (_dir, db) = open_test_db();
        let prod_a = create_test_product(&db, "Prod A");
        let prod_b = create_test_product(&db, "Prod B");
        let proj_a = db
            .create_project(
                CreateProjectInput::builder()
                    .product_id(&prod_a.id)
                    .name("Project A")
                    .no_design_task(true)
                    .build(),
            )
            .unwrap();

        let visible_open = create_test_chore(&db, &prod_a.id, "Open");
        let hidden_live = create_test_chore(&db, &prod_a.id, "Hidden Live");
        let hidden_deleted = create_test_chore(&db, &prod_a.id, "Hidden Deleted");
        let hidden_archived = create_test_chore(&db, &prod_a.id, "Hidden Archived");
        let foreign_task = create_test_chore(&db, &prod_b.id, "Foreign");

        {
            let conn = db.connect().unwrap();
            for id in [&hidden_live.id, &hidden_deleted.id, &foreign_task.id] {
                conn.execute(
                    "UPDATE tasks SET status = 'done', completed_at = '2026-01-10T12:00:00Z',
                            updated_at = '2026-01-10T12:00:00Z' WHERE id = ?1",
                    [id],
                )
                .unwrap();
            }
            conn.execute(
                "UPDATE tasks SET deleted_at = '2026-04-08T12:00:00Z' WHERE id = ?1",
                [&hidden_deleted.id],
            )
            .unwrap();
            conn.execute(
                "UPDATE tasks SET status = 'archived' WHERE id = ?1",
                [&hidden_archived.id],
            )
            .unwrap();
        }

        db.add_dependency(AddDependencyInput {
            dependent: visible_open.id.clone(),
            prerequisite: hidden_live.id.clone(),
            relation: Some("blocks".into()),
        })
        .unwrap();
        // Insert raw edges for project, deleted, archived, and foreign rows to test defensive filtering.
        {
            let conn = db.connect().unwrap();
            for prereq in [&proj_a.id, &hidden_deleted.id, &hidden_archived.id, &foreign_task.id] {
                conn.execute(
                    "INSERT INTO work_item_dependencies (dependent_id, prerequisite_id, relation, created_at)
                     VALUES (?1, ?2, 'blocks', '2026-04-08T12:00:00Z')",
                    params![&visible_open.id, prereq],
                )
                .unwrap();
            }
        }

        let selection = DoneSectionSelection::for_local_day(TEST_NOW, 0, 1, [DONE_BUCKET_TODAY.into()]);
        let caches = BoardCaches::default();
        let mut proj: Option<CachedProjection> = None;
        let (tree, _) = db
            .refresh_board_projection_for_selection(
                &prod_a.id,
                &mut proj,
                &mut PopulationTrace::disabled(),
                &caches,
                TEST_NOW,
                Some(&selection),
            )
            .unwrap();

        let ref_ids: Vec<&str> = tree.dependency_refs.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ref_ids, vec![hidden_live.id.as_str()]);
    }

    fn insert_open_question(conn: &Connection, task_id: &str, id: &str) {
        conn.execute(
            "INSERT INTO operator_questions (id, work_item_id, question_json, status, created_at)
             VALUES (?1, ?2, '{\"text\":\"Proceed?\",\"answer_type\":{\"kind\":\"yes_no\"},\"explanation\":\"\"}', 'open', '1')",
            params![id, task_id],
        )
        .unwrap();
    }

    fn bucket_total(index: &SelectiveIndex, bucket: &str) -> usize {
        index
            .done_sections
            .iter()
            .find(|summary| summary.id == bucket)
            .unwrap()
            .total_count
    }

    fn place_done_with_folded_revision(
        db: &WorkDb,
        product_id: &str,
        root_name: &str,
        revision_name: &str,
    ) -> (Task, Task) {
        let root = create_test_chore(db, product_id, root_name);
        let revision = create_test_revision(db, product_id, &root.id, revision_name, "manual");
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'done', completed_at = '2026-02-01T12:00:00Z',
                    updated_at = '2026-02-01T12:00:00Z' WHERE id = ?1",
            [&root.id],
        )
        .unwrap();
        conn.execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [&revision.id])
            .unwrap();
        (root, revision)
    }

    #[test]
    fn cold_load_surfaces_open_questions_before_done_bucketing_and_revision_folding() {
        let (_dir, db) = open_test_db();
        let product = create_test_product(&db, "Question cold load");
        let (root, revision) = place_done_with_folded_revision(&db, &product.id, "Done root", "Folded revision");
        let selection = DoneSectionSelection::for_local_day(TEST_NOW, 0, 1, []);
        let conn = db.connect().unwrap();

        let baseline = classify_board(&conn, &product.id, &HashSet::new(), &selection).unwrap();
        assert!(!baseline.visible_ids.contains(&root.id));
        assert!(!baseline.visible_ids.contains(&revision.id));
        assert_eq!(bucket_total(&baseline, DONE_BUCKET_EARLIER), 1);

        insert_open_question(&conn, &root.id, "oq-cold-root");
        insert_open_question(&conn, &revision.id, "oq-cold-revision");
        let loaded = classify_board(&conn, &product.id, &HashSet::new(), &selection).unwrap();
        assert!(loaded.visible_ids.contains(&root.id));
        assert!(loaded.visible_ids.contains(&revision.id));
        assert_eq!(bucket_total(&loaded, DONE_BUCKET_EARLIER), 0);
    }

    #[test]
    fn incremental_reclassification_tracks_open_questions_and_bucket_counts() {
        let (_dir, db) = open_test_db();
        let product = create_test_product(&db, "Question incremental");
        let (root, revision) = place_done_with_folded_revision(&db, &product.id, "Done root", "Folded revision");
        let selection = DoneSectionSelection::for_local_day(TEST_NOW, 0, 1, []);
        let conn = db.connect().unwrap();
        let mut index = classify_board(&conn, &product.id, &HashSet::new(), &selection).unwrap();
        assert_eq!(bucket_total(&index, DONE_BUCKET_EARLIER), 1);

        insert_open_question(&conn, &root.id, "oq-inc-root");
        let affected = BTreeSet::from([root.id.clone()]);
        assert!(
            index
                .apply_affected(&conn, &product.id, &HashSet::new(), &selection, &affected)
                .unwrap()
        );
        assert!(index.visible_ids.contains(&root.id));
        assert_eq!(bucket_total(&index, DONE_BUCKET_EARLIER), 0);

        conn.execute(
            "UPDATE operator_questions SET status = 'answered' WHERE id = 'oq-inc-root'",
            [],
        )
        .unwrap();
        assert!(
            index
                .apply_affected(&conn, &product.id, &HashSet::new(), &selection, &affected)
                .unwrap()
        );
        assert!(!index.visible_ids.contains(&root.id));
        assert_eq!(bucket_total(&index, DONE_BUCKET_EARLIER), 1);

        // A question-bearing folded revision under a collapsed root is loaded
        // on its own; answering hides it again behind the root.
        insert_open_question(&conn, &revision.id, "oq-inc-revision");
        let affected_revision = BTreeSet::from([revision.id.clone()]);
        assert!(
            index
                .apply_affected(&conn, &product.id, &HashSet::new(), &selection, &affected_revision)
                .unwrap()
        );
        assert!(index.visible_ids.contains(&revision.id));
        assert!(!index.visible_ids.contains(&root.id));

        conn.execute(
            "UPDATE operator_questions SET status = 'answered' WHERE id = 'oq-inc-revision'",
            [],
        )
        .unwrap();
        assert!(
            index
                .apply_affected(&conn, &product.id, &HashSet::new(), &selection, &affected_revision)
                .unwrap()
        );
        assert!(!index.visible_ids.contains(&revision.id));
        assert_eq!(bucket_total(&index, DONE_BUCKET_EARLIER), 1);
    }

    #[test]
    fn visible_revisions_bring_their_collapsed_root_only_when_requested() {
        let (_dir, db) = open_test_db();
        let product = create_test_product(&db, "Revision roots");
        let (root, revision) = place_done_with_folded_revision(&db, &product.id, "Old root", "Folded revision");
        let (unrelated, _) = place_done_with_folded_revision(&db, &product.id, "Unrelated root", "Unrelated revision");
        let conn = db.connect().unwrap();
        let without = DoneSectionSelection::for_local_day(TEST_NOW, 0, 1, []);
        let with = DoneSectionSelection {
            visible_revision_roots: true,
            ..without.clone()
        };
        let mut index = classify_board(&conn, &product.id, &HashSet::new(), &with).unwrap();
        assert!(index.visible_ids.is_empty(), "completed history stays out");

        let affected = BTreeSet::from([root.id.clone(), revision.id.clone()]);
        insert_open_question(&conn, &revision.id, "oq-root");
        assert!(
            index
                .apply_affected(&conn, &product.id, &HashSet::new(), &with, &affected)
                .unwrap()
        );
        let expected = HashSet::from([root.id.clone(), revision.id.clone()]);
        assert_eq!(index.visible_ids, expected);
        let cold = classify_board(&conn, &product.id, &HashSet::new(), &with).unwrap();
        assert_eq!(cold.visible_ids, expected);
        assert!(!cold.visible_ids.contains(&unrelated.id));
        assert_eq!(bucket_total(&cold, DONE_BUCKET_EARLIER), 2, "counts are unchanged");
        let kanban = classify_board(&conn, &product.id, &HashSet::new(), &without).unwrap();
        assert_eq!(kanban.visible_ids, HashSet::from([revision.id.clone()]));

        conn.execute(
            "UPDATE operator_questions SET status = 'answered' WHERE id = 'oq-root'",
            [],
        )
        .unwrap();
        assert!(
            index
                .apply_affected(&conn, &product.id, &HashSet::new(), &with, &affected)
                .unwrap()
        );
        assert!(index.visible_ids.is_empty());
    }
}
