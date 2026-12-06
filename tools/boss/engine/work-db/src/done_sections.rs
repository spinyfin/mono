//! Selective Done-section classification, scoped counts, and compact
//! dependency references for `GetWorkTree`.
//!
//! Runs one lightweight scalar scan over live rows in a product (omitting
//! `description`, `completion_summary`, and per-card runtime/review/navigator
//! projections) so collapsed Done buckets never project, serialize, or retain
//! their full card rows.

use super::*;
use boss_protocol::{
    DONE_BUCKET_MERGING, DoneSectionSelection, DoneSectionSummary, TaskKind, TaskStatus, WorkItemDependency,
    WorkItemReference, parse_done_timestamp_secs,
};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

/// Classification result for one product under a [`DoneSectionSelection`].
pub(super) struct SelectiveBoardPlan {
    /// Live row ids whose full cards should be projected and returned
    /// (all non-Done cards, all cards in expanded Done buckets, and any
    /// folded revisions whose chain root is visible).
    pub(super) visible_ids: HashSet<String>,
    /// Per-bucket summaries in authoritative order: `"merging"` followed by
    /// each recency bucket in `selection.recency_buckets`.
    pub(super) done_sections: Vec<DoneSectionSummary>,
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct LightRow {
    id: String,
    project_id: Option<String>,
    kind: TaskKind,
    status: TaskStatus,
    parent_task_id: Option<String>,
    completed_at: Option<String>,
    updated_at: String,
    merge_queue_state: Option<String>,
    blocked_reason: Option<String>,
    parked_at: Option<String>,
    pr_url: Option<String>,
    pr_mergeable_state: Option<String>,
}

/// Classify every live board row of `product_id` under `selection` using a
/// single lightweight scalar query (no descriptions, no runtimes, no reviews).
pub(super) fn classify_board(
    conn: &Connection,
    product_id: &str,
    parked_projects: &HashSet<&str>,
    selection: &DoneSectionSelection,
) -> Result<SelectiveBoardPlan> {
    let mut stmt = conn.prepare(
        "SELECT id, project_id, kind, status, parent_task_id, completed_at, updated_at,
                merge_queue_state, blocked_reason, parked_at, pr_url, pr_mergeable_state
         FROM tasks
         WHERE product_id = ?1 AND deleted_at IS NULL AND status != 'archived'",
    )?;
    let rows: Vec<LightRow> = collect_rows(stmt.query_map([product_id], |row| {
        let kind_raw: String = row.get(2)?;
        let status_raw: String = row.get(3)?;
        Ok(LightRow {
            id: row.get(0)?,
            project_id: row.get(1)?,
            kind: parse_text_column::<TaskKind>(2, &kind_raw)?,
            status: parse_text_column::<TaskStatus>(3, &status_raw)?,
            parent_task_id: row.get(4)?,
            completed_at: row.get(5)?,
            updated_at: row.get(6)?,
            merge_queue_state: row.get(7)?,
            blocked_reason: row.get(8)?,
            parked_at: row.get(9)?,
            pr_url: row.get(10)?,
            pr_mergeable_state: row.get(11)?,
        })
    })?)?;

    // Build parent index so folded revisions can walk to their chain root.
    let parent_by_id: HashMap<&str, &str> = rows
        .iter()
        .filter_map(|row| row.parent_task_id.as_deref().map(|p| (row.id.as_str(), p)))
        .collect();

    // Pre-allocate summaries in deterministic order: "merging" first, then
    // each recency bucket from `selection.recency_buckets`.
    let mut summary_index: HashMap<&str, usize> = HashMap::with_capacity(selection.recency_buckets.len() + 1);
    let mut summaries = Vec::with_capacity(selection.recency_buckets.len() + 1);
    summary_index.insert(DONE_BUCKET_MERGING, 0);
    summaries.push(DoneSectionSummary {
        id: DONE_BUCKET_MERGING.into(),
        expanded: selection.is_expanded(DONE_BUCKET_MERGING),
        total_count: 0,
        chore_count: 0,
        product_task_count: 0,
        project_counts: BTreeMap::new(),
        parked_project_counts: BTreeMap::new(),
        parked_product_count: 0,
    });
    for bucket in &selection.recency_buckets {
        summary_index.insert(bucket.id.as_str(), summaries.len());
        summaries.push(DoneSectionSummary {
            id: bucket.id.clone(),
            expanded: selection.is_expanded(&bucket.id),
            total_count: 0,
            chore_count: 0,
            product_task_count: 0,
            project_counts: BTreeMap::new(),
            parked_project_counts: BTreeMap::new(),
            parked_product_count: 0,
        });
    }

    let mut visible_ids = HashSet::new();
    let mut folded_revisions: Vec<&LightRow> = Vec::new();

    for row in &rows {
        if is_board_folded_revision(&row.kind, &row.status, row.blocked_reason.as_deref()) {
            folded_revisions.push(row);
            continue;
        }
        let bucket_id: Option<&str> = if is_merging_row(conn, row) {
            Some(DONE_BUCKET_MERGING)
        } else if row.status == TaskStatus::Done {
            let ts = parse_done_timestamp_secs(row.completed_at.as_deref().unwrap_or(&row.updated_at));
            Some(selection.classify_completed_timestamp(ts))
        } else {
            None
        };

        if let Some(bucket) = bucket_id {
            if let Some(&idx) = summary_index.get(bucket) {
                let summary = &mut summaries[idx];
                summary.total_count += 1;
                if let Some(project_id) = &row.project_id {
                    *summary.project_counts.entry(project_id.clone()).or_default() += 1;
                } else if is_chore_meta(&row.kind, row.project_id.as_deref()) {
                    summary.chore_count += 1;
                } else {
                    summary.product_task_count += 1;
                }
                if bucket == DONE_BUCKET_MERGING
                    && row.kind != TaskKind::Revision
                    && is_parked_meta(row.parked_at.as_deref(), row.project_id.as_deref(), parked_projects)
                {
                    if let Some(project_id) = &row.project_id {
                        *summary.parked_project_counts.entry(project_id.clone()).or_default() += 1;
                    } else {
                        summary.parked_product_count += 1;
                    }
                }
            }
            if selection.is_expanded(bucket) {
                visible_ids.insert(row.id.clone());
            }
        } else {
            visible_ids.insert(row.id.clone());
        }
    }

    // Include folded revisions whose chain root is visible so expanded/open
    // cards keep complete revision rollups and `revision_seq` numbering.
    for rev in folded_revisions {
        if let Some(root) = chain_root_id(&rev.id, &parent_by_id)
            && visible_ids.contains(root)
        {
            visible_ids.insert(rev.id.clone());
        }
    }

    Ok(SelectiveBoardPlan {
        visible_ids,
        done_sections: summaries,
    })
}

/// Resolve compact [`WorkItemReference`] metadata for every omitted task/chore
/// referenced by a `dependencies` edge reachable from any visible card or
/// project.
pub(super) fn collect_hidden_dependency_refs(
    conn: &Connection,
    visible_ids: &HashSet<String>,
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
    // Direct dependents of visible items/projects.
    for seed in visible_ids
        .iter()
        .map(String::as_str)
        .chain(project_ids.iter().copied())
    {
        if let Some(deps) = dependents_by_prereq.get(seed) {
            for &dep_id in deps {
                if !visible_ids.contains(dep_id)
                    && !project_ids.contains(dep_id)
                    && !dep_id.starts_with("proj_")
                    && queued_hidden.insert(dep_id)
                {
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
                if !visible_ids.contains(prereq_id)
                    && !project_ids.contains(prereq_id)
                    && !prereq_id.starts_with("proj_")
                    && queued_hidden.insert(prereq_id)
                {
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
         WHERE id IN (SELECT value FROM json_each(?1))
         ORDER BY id ASC",
    )?;
    let refs = collect_rows(stmt.query_map([ids_json], |row| {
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

fn chain_root_id<'a>(start: &'a str, parents: &HashMap<&'a str, &'a str>) -> Option<&'a str> {
    let mut current = start;
    let mut hops = 0usize;
    let mut walked = false;
    while let Some(&parent) = parents.get(current) {
        current = parent;
        walked = true;
        hops += 1;
        if hops > 64 {
            return None;
        }
    }
    walked.then_some(current)
}

/// Mirror `WorkTask.isInMergingSection` + `merge_conflict_merging::project`
/// without loading full card rows.
fn is_merging_row(conn: &Connection, row: &LightRow) -> bool {
    if row.status == TaskStatus::InReview && row.merge_queue_state.is_some() {
        return true;
    }
    let conflict_blocked = row.status == TaskStatus::Blocked && row.blocked_reason.as_deref() == Some("merge_conflict");
    if conflict_blocked
        && row.merge_queue_state.as_deref() == Some(crate::merge_conflict_merging::RESOLVING_MERGE_CONFLICT)
    {
        return true;
    }
    if row.merge_queue_state.is_none()
        && (conflict_blocked || (row.status == TaskStatus::InReview && row.blocked_reason.is_none()))
        && let Some(pr_url) = row.pr_url.as_deref()
    {
        return has_handed_off_conflict_intent(conn, row, pr_url, conflict_blocked);
    }
    false
}

fn has_handed_off_conflict_intent(conn: &Connection, row: &LightRow, pr_url: &str, conflict_blocked: bool) -> bool {
    let pr_mergeable = row.pr_mergeable_state.as_deref() == Some("mergeable");
    let has_github_conflict_eviction = conn
        .query_row(
            "SELECT COALESCE(github_dequeue_reason = 'merge_conflict', 0)
             FROM tasks WHERE id = ?1 AND (github_dequeue_pr_url IS NULL OR github_dequeue_pr_url = ?2)",
            params![row.id, pr_url],
            |r| r.get::<_, bool>(0),
        )
        .optional()
        .ok()
        .flatten()
        .unwrap_or(false);
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM conflict_resolutions a
         JOIN merge_intents i ON i.work_item_id = a.work_item_id AND i.pr_url = a.pr_url AND i.status = 'active'
         JOIN tasks rt ON rt.id = a.revision_task_id
         WHERE a.work_item_id = ?1 AND a.pr_url = ?2
           AND a.revision_task_id IS NOT NULL AND a.revision_task_id != ''
           AND a.status IN ('pending', 'running')
           AND rt.deleted_at IS NULL AND rt.status IN ('todo', 'active')
           AND (?3 = 0
                OR ?4 != 0
                OR a.event_source = 'trunk_queue_eviction'
                OR EXISTS(SELECT 1 FROM trunk_merge_intents ti
                          WHERE ti.work_item_id = a.work_item_id AND ti.pr_url = a.pr_url
                            AND ti.status = 'active'
                            AND ti.last_trunk_state = 'boss:superseded_by_conflict')
                OR i.last_dequeue_reason = 'merge_conflict')
           AND CAST(a.created_at AS INTEGER) >= CAST(i.created_at AS INTEGER))",
        params![
            row.id,
            pr_url,
            i32::from(pr_mergeable && !conflict_blocked),
            i32::from(has_github_conflict_eviction),
        ],
        |r| r.get(0),
    )
    .unwrap_or(false)
}
