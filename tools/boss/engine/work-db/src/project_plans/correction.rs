//! Update planned tasks when a later PR corrects an approved design plan.
//!
//! A follow-up or revision that changes the implementation breakdown must
//! submit the updated plan. Unstarted tasks the correction touches wait until
//! the correcting PR merges, is closed, or turns out not to change the plan.
//! Merge applies the update once; work already under way is left alone and
//! raised as an owner decision.

mod apply;
mod backfill;
pub(crate) mod decisions;
pub use decisions::CorrectionAgentNote;
pub(crate) use decisions::{answer_in_tx as answer_correction_in_tx, is_open_question as is_open_correction_question};
mod lifecycle;

pub(crate) use lifecycle::{
    apply_deferred_correction_in_tx, apply_merged_correction_in_tx, open_correction_in_tx, plan_identity_in_tx,
    plan_source_item_in_tx, reconcile_open_corrections_in_tx, refuse_second_correction_in_tx,
    reject_merged_correction_in_tx, restore_closed_correction_in_tx, restore_unsubmitted_corrections_for_in_tx,
};

pub(crate) fn settle_keep_gating_holds_in_tx(
    tx: &Transaction<'_>,
    pending: &mut PendingEvents,
    now: &str,
    design_task_id: Option<&str>,
    held_task_id: Option<&str>,
    skip_dependent: Option<&str>,
) -> Result<()> {
    apply::settle_keep_gating_holds_in_tx(tx, pending, now, design_task_id, held_task_id, skip_dependent)
}

use std::collections::{HashMap, HashSet};

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, Transaction, params};

use super::keep_approved::same_plan_entries;
use super::{non_blank, query_task, stage_task_board_change};

pub(crate) const PROJECT_PLAN_CORRECTION_METADATA_KEY: &str = "project_plan_correction";
use crate::chain_helpers::chain_root;
use crate::event_publish::PendingEvents;
use crate::schema_init::table_has_column;
use boss_protocol::{
    PlanEntryContinuation, ProjectPlan, ProjectPlanEntry, ProjectPlanProposalPayload, Task, TaskKind, TaskStatus,
};

pub(crate) const CORRECTION_MIGRATION_ID: &str = "20261231_1800_project_plan_correction";

/// Statuses meaning an agent has actually started. A pending execution with no
/// agent leaves its task unstarted.
const LIVE_EXECUTION_STATUSES: &str = "'claimed', 'running', 'waiting_human', 'waiting_review', 'waiting_merge'";

const CREATED_VIA_ENGINE_AUTO: &str = "engine_auto";

/// The mirrored kill switch; absent metadata means on (the flag's default).
pub(crate) fn correction_enabled(conn: &Connection) -> Result<bool> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            [PROJECT_PLAN_CORRECTION_METADATA_KEY],
            |row| row.get(0),
        )
        .optional()?;
    Ok(!matches!(raw.as_deref(), Some("false" | "0" | "off")))
}

pub(crate) fn migrate_correction(conn: &Connection) -> Result<()> {
    super::migrate_review_attempts(conn)?;
    for (name, ddl) in [
        ("applied_plan_json", "applied_plan_json TEXT"),
        ("applied_at", "applied_at TEXT"),
        ("applied_pr_url", "applied_pr_url TEXT"),
        ("applied_pr_sha", "applied_pr_sha TEXT"),
        ("correction_work_item_id", "correction_work_item_id TEXT"),
        ("correction_pr_url", "correction_pr_url TEXT"),
        ("correction_summary", "correction_summary TEXT"),
        ("continues_json", "continues_json TEXT NOT NULL DEFAULT '[]'"),
    ] {
        if !table_has_column(conn, "project_plan_proposals", name)? {
            conn.execute_batch(&format!("ALTER TABLE project_plan_proposals ADD COLUMN {ddl}"))?;
        }
    }
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS project_plan_entry_tasks (
             design_task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
             entry_key TEXT NOT NULL,
             task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
             last_engine_name TEXT NOT NULL,
             last_engine_description TEXT NOT NULL,
             last_engine_priority TEXT NOT NULL,
             last_engine_effort TEXT,
             PRIMARY KEY (design_task_id, entry_key)
         );
         CREATE INDEX IF NOT EXISTS project_plan_entry_tasks_task_idx
             ON project_plan_entry_tasks(task_id);
         CREATE TABLE IF NOT EXISTS project_plan_holds (
             task_id TEXT PRIMARY KEY NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
             design_task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
             correction_work_item_id TEXT NOT NULL,
             pr_url TEXT,
             reason TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS project_plan_holds_design_idx
             ON project_plan_holds(design_task_id);",
    )?;
    for (name, ddl) in [
        ("correction_merged_pr_url", "correction_merged_pr_url TEXT"),
        ("correction_merged_pr_sha", "correction_merged_pr_sha TEXT"),
        ("correction_ended", "correction_ended TEXT"),
    ] {
        if !table_has_column(conn, "project_plan_proposals", name)? {
            conn.execute_batch(&format!("ALTER TABLE project_plan_proposals ADD COLUMN {ddl}"))?;
        }
    }
    // A follow-up that came from a design (or names its PR) opens a correction
    // as soon as its agent starts, so affected tasks wait while it is written.
    conn.execute_batch(
        "CREATE TRIGGER IF NOT EXISTS project_plan_correction_opens
         AFTER UPDATE OF status ON work_executions
         WHEN NEW.status IN ('claimed', 'running') AND OLD.status NOT IN ('claimed', 'running')
           AND NOT EXISTS (SELECT 1 FROM metadata
                           WHERE key = 'project_plan_correction' AND value = 'false')
         BEGIN
             UPDATE project_plan_proposals
             SET correction_work_item_id = NEW.work_item_id
             WHERE correction_work_item_id IS NULL AND applied_plan_json IS NOT NULL
               AND design_task_id IN (
                   SELECT d.id FROM tasks d
                   JOIN tasks f ON f.id = NEW.work_item_id AND f.project_id = d.project_id
                   WHERE d.kind = 'design' AND f.id != d.id AND f.kind NOT IN ('design', 'revision')
                     AND f.id NOT IN (SELECT task_id FROM project_plan_entry_tasks)
                     AND ((d.pr_url IS NOT NULL AND d.pr_url != '' AND instr(f.description, d.pr_url) > 0)
                          OR EXISTS (SELECT 1 FROM candidate_tasks c
                                     JOIN candidate_origins co ON co.candidate_id = c.id
                                     WHERE c.accepted_task_id = f.id AND co.chain_root_id = d.id))
               );
             INSERT OR IGNORE INTO project_plan_holds
                 (task_id, design_task_id, correction_work_item_id, pr_url, reason)
             SELECT t.id, m.design_task_id, NEW.work_item_id, NULL, 'Waiting for an open plan correction'
             FROM project_plan_entry_tasks m
             JOIN project_plan_proposals p ON p.design_task_id = m.design_task_id
             JOIN tasks t ON t.id = m.task_id
             WHERE p.correction_work_item_id = NEW.work_item_id AND p.correction_summary IS NULL
               AND t.status IN ('todo', 'blocked') AND t.deleted_at IS NULL
               AND (t.pr_url IS NULL OR t.pr_url = '') AND t.completed_at IS NULL
               AND NOT EXISTS (SELECT 1 FROM work_executions e
                               WHERE e.work_item_id = t.id
                                 AND e.status IN ('claimed', 'running', 'waiting_human',
                                                  'waiting_review', 'waiting_merge'));
         END;",
    )?;
    decisions::migrate(conn)?;
    backfill::ensure_applied_plans(conn)
}

#[derive(bon::Builder, Debug, Clone, PartialEq, Eq)]
#[builder(on(String, into))]
pub(crate) struct AppliedPlanSnapshot {
    pub plan: ProjectPlan,
    pub applied_at: Option<String>,
    pub applied_pr_url: Option<String>,
    pub applied_pr_sha: Option<String>,
    pub correction_work_item_id: Option<String>,
    pub correction_pr_url: Option<String>,
    pub correction_summary: Option<String>,
}

/// The seven stored columns behind an [`AppliedPlanSnapshot`], in select order.
type AppliedPlanRow = (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

pub(crate) fn load_applied_plan(conn: &Connection, design_task_id: &str) -> Result<Option<AppliedPlanSnapshot>> {
    let row: Option<AppliedPlanRow> = conn
        .query_row(
            "SELECT applied_plan_json, applied_at, applied_pr_url, applied_pr_sha,
                    correction_work_item_id, correction_pr_url, correction_summary
             FROM project_plan_proposals WHERE design_task_id = ?1",
            [design_task_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            },
        )
        .optional()?;
    let Some((
        json,
        applied_at,
        applied_pr_url,
        applied_pr_sha,
        correction_work_item_id,
        correction_pr_url,
        correction_summary,
    )) = row
    else {
        return Ok(None);
    };
    let Some(json) = json.filter(|value| !value.trim().is_empty()) else {
        return Ok(None);
    };
    let plan: ProjectPlan = serde_json::from_str(&json)?;
    Ok(Some(AppliedPlanSnapshot {
        plan,
        applied_at,
        applied_pr_url: non_blank(applied_pr_url),
        applied_pr_sha: non_blank(applied_pr_sha),
        correction_work_item_id: non_blank(correction_work_item_id),
        correction_pr_url: non_blank(correction_pr_url),
        correction_summary: non_blank(correction_summary),
    }))
}

/// How one new entry relates to one old entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EntryFate {
    Unchanged,
    Changed,
    Added,
    Dropped,
}

#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub(crate) struct MatchedEntry {
    pub key: String,
    pub fate: EntryFate,
    pub old_index: Option<usize>,
    pub new_index: Option<usize>,
    pub edges_changed: bool,
    /// Mapping key of the new entry. It differs from `key` when a plan
    /// without ids is corrected into one with ids.
    pub new_key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlanDiff {
    pub matched: Vec<MatchedEntry>,
}

impl PlanDiff {
    pub fn summary(&self) -> String {
        let mut updates = 0usize;
        let mut adds = 0usize;
        let mut archives = 0usize;
        for entry in &self.matched {
            match entry.fate {
                EntryFate::Changed => updates += 1,
                EntryFate::Added => adds += 1,
                EntryFate::Dropped => archives += 1,
                EntryFate::Unchanged => {}
            }
        }
        format_correction_summary(updates, adds, archives)
    }
}

pub(crate) fn format_correction_summary(updates: usize, adds: usize, archives: usize) -> String {
    let mut parts = Vec::new();
    if updates > 0 {
        parts.push(format!(
            "updates {updates} {}",
            if updates == 1 { "task" } else { "tasks" }
        ));
    }
    if adds > 0 {
        parts.push(format!("adds {adds}"));
    }
    if archives > 0 {
        parts.push(format!("archives {archives}"));
    }
    if parts.is_empty() {
        "does not change planned tasks".to_owned()
    } else {
        parts.join(", ")
    }
}

fn trimmed(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

fn entry_id(entry: &ProjectPlanEntry) -> Option<&str> {
    trimmed(entry.id.as_deref())
}

fn new_identity(entry: &ProjectPlanEntry) -> String {
    if let Some(id) = entry_id(entry) {
        return id.to_owned();
    }
    if let Some(handle) = trimmed(entry.handle.as_deref()) {
        return handle.to_owned();
    }
    entry.title.trim().to_owned()
}

fn mapping_key(entry: &ProjectPlanEntry) -> String {
    if let Some(id) = entry_id(entry) {
        return format!("id:{id}");
    }
    if let Some(handle) = trimmed(entry.handle.as_deref()) {
        return format!("handle:{handle}");
    }
    format!("title:{}", entry.title.trim())
}

fn old_lookup_keys(entry: &ProjectPlanEntry) -> Vec<String> {
    let mut keys = Vec::new();
    if let Some(handle) = trimmed(entry.handle.as_deref()) {
        keys.push(handle.to_owned());
    }
    let title = entry.title.trim();
    if !title.is_empty() && !keys.iter().any(|key| key == title) {
        keys.push(title.to_owned());
    }
    keys
}

fn resolve_edge_key(endpoint: &str, entries: &[ProjectPlanEntry], keys: &[String]) -> String {
    let endpoint = endpoint.trim();
    for (index, entry) in entries.iter().enumerate() {
        if entry.edge_aliases().any(|alias| alias == endpoint) || entry_id(entry) == Some(endpoint) {
            return keys[index].clone();
        }
    }
    format!("ext:{endpoint}")
}

/// Whether two matched entries describe the same work. `id` and `handle` are
/// identity, not content: adding them to an old plan changes nothing.
fn entry_content_eq(left: &ProjectPlanEntry, right: &ProjectPlanEntry) -> bool {
    left.target_repo_remote_url == right.target_repo_remote_url
        && left.title == right.title
        && left.kind == right.kind
        && left.deliverables == right.deliverables
        && left.likely_changed_files == right.likely_changed_files
        && left.estimated_changed_files == right.estimated_changed_files
        && left.estimated_changed_lines == right.estimated_changed_lines
        && left.generated_deletions == right.generated_deletions
        && left.effort == right.effort
        && left.reasoning == right.reasoning
        && left.description == right.description
        && left.ordinal == right.ordinal
        && left.deferred == right.deferred
        && left.human_step == right.human_step
}

/// An old entry index, the new entry index it continues as, and the mapping key.
pub(crate) type EntryPair = (Option<usize>, Option<usize>, String);

/// Match new entries onto old ones by stable id, or by a worker-stated
/// `continues` mapping when any old entry has no id. Never guesses titles.
pub(crate) fn match_plan_entries(
    old: &ProjectPlan,
    new: &ProjectPlan,
    continues: &[PlanEntryContinuation],
) -> Result<Vec<EntryPair>, String> {
    let all_old_have_ids = !old.entries.is_empty() && old.entries.iter().all(|entry| entry_id(entry).is_some());
    if all_old_have_ids {
        if !continues.is_empty() {
            return Err(
                "the stored plan already has entry ids; omit continues and keep those ids on the updated entries"
                    .to_owned(),
            );
        }
        let mut old_by_id: HashMap<&str, usize> = HashMap::new();
        for (index, entry) in old.entries.iter().enumerate() {
            let id = entry_id(entry).expect("checked");
            if old_by_id.insert(id, index).is_some() {
                return Err(format!("stored plan has duplicate entry id `{id}`"));
            }
        }
        let mut matched_old = HashSet::new();
        let mut pairs = Vec::new();
        for (new_index, entry) in new.entries.iter().enumerate() {
            match entry_id(entry) {
                Some(id) => {
                    if let Some(&old_index) = old_by_id.get(id) {
                        matched_old.insert(old_index);
                        pairs.push((Some(old_index), Some(new_index), mapping_key(entry)));
                    } else {
                        pairs.push((None, Some(new_index), mapping_key(entry)));
                    }
                }
                None => {
                    return Err(
                        "the stored plan has entry ids; keep those ids on updated entries and assign a new id to each added entry"
                            .to_owned(),
                    );
                }
            }
        }
        for (old_index, entry) in old.entries.iter().enumerate() {
            if !matched_old.contains(&old_index) {
                pairs.push((Some(old_index), None, mapping_key(entry)));
            }
        }
        return Ok(pairs);
    }

    if continues.is_empty() {
        return Err(
            "this plan updates entries that have no stable id; state which old entry each new one continues \
             in `continues` (handle or exact title). The engine does not guess from similar titles."
                .to_owned(),
        );
    }

    let mut old_by_label: HashMap<String, usize> = HashMap::new();
    for (index, entry) in old.entries.iter().enumerate() {
        for label in old_lookup_keys(entry) {
            if let Some(previous) = old_by_label.insert(label.clone(), index)
                && previous != index
            {
                return Err(format!(
                    "old plan entry `{label}` is not unique; give entries ids instead of matching by title"
                ));
            }
        }
    }
    let mut used_old = HashSet::new();
    let mut used_new: HashSet<String> = HashSet::new();
    let mut new_to_old: HashMap<usize, usize> = HashMap::new();
    let new_by_identity: HashMap<String, usize> = new
        .entries
        .iter()
        .enumerate()
        .map(|(index, entry)| (new_identity(entry), index))
        .collect();

    for (index, link) in continues.iter().enumerate() {
        let previous = link.previous.trim();
        let new_label = link.new.trim();
        if previous.is_empty() || new_label.is_empty() {
            return Err(format!("continues[{index}] needs both `new` and `previous`"));
        }
        let Some(&old_index) = old_by_label.get(previous) else {
            return Err(format!(
                "continues[{index}].previous `{previous}` does not match a stored entry handle or exact title"
            ));
        };
        if !used_old.insert(old_index) {
            return Err(format!(
                "continues[{index}].previous `{previous}` continues more than one new entry"
            ));
        }
        let Some(&new_index) = new_by_identity.get(new_label) else {
            return Err(format!(
                "continues[{index}].new `{new_label}` does not match a new entry id, handle, or exact title"
            ));
        };
        if !used_new.insert(new_label.to_owned()) {
            return Err(format!("continues[{index}].new `{new_label}` is listed more than once"));
        }
        new_to_old.insert(new_index, old_index);
    }

    for (old_index, old_entry) in old.entries.iter().enumerate() {
        if used_old.contains(&old_index) {
            continue;
        }
        for (new_index, new_entry) in new.entries.iter().enumerate() {
            if new_to_old.contains_key(&new_index) {
                continue;
            }
            let same_handle = match (
                trimmed(old_entry.handle.as_deref()),
                trimmed(new_entry.handle.as_deref()),
            ) {
                (Some(left), Some(right)) => left == right,
                _ => false,
            };
            let same_title = old_entry.title.trim() == new_entry.title.trim() && !old_entry.title.trim().is_empty();
            if same_handle || same_title {
                let label = trimmed(old_entry.handle.as_deref()).unwrap_or(old_entry.title.trim());
                return Err(format!(
                    "old entry `{label}` and a new entry share a handle or exact title but neither is listed in `continues`; state the continuation explicitly"
                ));
            }
        }
    }

    let mut pairs = Vec::new();
    for (new_index, entry) in new.entries.iter().enumerate() {
        if let Some(&old_index) = new_to_old.get(&new_index) {
            let key = mapping_key(&old.entries[old_index]);
            pairs.push((Some(old_index), Some(new_index), key));
        } else {
            pairs.push((None, Some(new_index), mapping_key(entry)));
        }
    }
    for (old_index, entry) in old.entries.iter().enumerate() {
        if !used_old.contains(&old_index) {
            pairs.push((Some(old_index), None, mapping_key(entry)));
        }
    }
    Ok(pairs)
}

pub(crate) fn diff_plan(
    old: &ProjectPlan,
    new: &ProjectPlan,
    continues: &[PlanEntryContinuation],
) -> Result<PlanDiff, String> {
    let pairs = match_plan_entries(old, new, continues)?;
    // Both edge sets are compared in one key space: a matched entry keeps its
    // old key, and only an added entry uses its own.
    let old_keys: Vec<String> = old.entries.iter().map(mapping_key).collect();
    let mut new_keys: Vec<String> = new.entries.iter().map(mapping_key).collect();
    for (old_index, new_index, _) in &pairs {
        match (old_index, new_index) {
            (Some(old_i), Some(new_i)) => new_keys[*new_i] = old_keys[*old_i].clone(),
            (None, Some(new_i)) if old_keys.contains(&new_keys[*new_i]) => {
                new_keys[*new_i] = format!("added:{}", new_keys[*new_i]);
            }
            _ => {}
        }
    }
    let mut old_edges: HashSet<(String, String)> = HashSet::new();
    for edge in &old.edges {
        old_edges.insert((
            resolve_edge_key(&edge.dependent, &old.entries, &old_keys),
            resolve_edge_key(&edge.prerequisite, &old.entries, &old_keys),
        ));
    }
    let mut new_edges: HashSet<(String, String)> = HashSet::new();
    for edge in &new.edges {
        new_edges.insert((
            resolve_edge_key(&edge.dependent, &new.entries, &new_keys),
            resolve_edge_key(&edge.prerequisite, &new.entries, &new_keys),
        ));
    }
    let mut matched = Vec::new();
    for (old_index, new_index, key) in pairs {
        let fate = match (old_index, new_index) {
            (Some(old_i), Some(new_i)) => {
                if entry_content_eq(&old.entries[old_i], &new.entries[new_i]) {
                    EntryFate::Unchanged
                } else {
                    EntryFate::Changed
                }
            }
            (None, Some(_)) => EntryFate::Added,
            (Some(_), None) => EntryFate::Dropped,
            (None, None) => continue,
        };
        let key = match (old_index, new_index) {
            (Some(old_i), _) => old_keys[old_i].clone(),
            (None, Some(new_i)) => new_keys[new_i].clone(),
            (None, None) => key,
        };
        // Incoming edges only: a successor being split or renamed does not
        // hold an otherwise unchanged prerequisite.
        let edges_changed = {
            let incoming = |edges: &HashSet<(String, String)>| -> HashSet<(String, String)> {
                edges
                    .iter()
                    .filter(|(dependent, _)| dependent == &key)
                    .cloned()
                    .collect()
            };
            incoming(&old_edges) != incoming(&new_edges)
        };
        matched.push(MatchedEntry {
            key,
            fate,
            old_index,
            new_index,
            edges_changed,
            new_key: new_index.map(|index| mapping_key(&new.entries[index])),
        });
    }
    Ok(PlanDiff { matched })
}

/// Drop tasks already created from this design's materialized plan so a
/// correction can keep those titles without failing the duplicate-title rule.
pub(crate) fn exclude_mapped_plan_tasks(
    conn: &Connection,
    design_task_id: &str,
    existing: &mut Vec<boss_protocol::ProjectPlanExistingTask>,
) -> Result<()> {
    let mapped: HashSet<String> = {
        let mut stmt = conn.prepare("SELECT task_id FROM project_plan_entry_tasks WHERE design_task_id = ?1")?;
        let rows = stmt.query_map([design_task_id], |row| row.get(0))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    if mapped.is_empty() {
        return Ok(());
    }
    existing.retain(|task| !mapped.contains(&task.id));
    Ok(())
}

/// Add tasks outside the project that depend, directly or transitively, on
/// this plan's tasks, so a corrected plan's cycle check sees their edges. A
/// prerequisite on a mapped task is named by its entry, which the plan resolves.
pub(super) fn include_external_dependents(
    conn: &Connection,
    design_task_id: &str,
    project_id: &str,
    existing: &mut Vec<boss_protocol::ProjectPlanExistingTask>,
) -> Result<()> {
    let applied: Option<ProjectPlan> = conn
        .query_row(
            "SELECT applied_plan_json FROM project_plan_proposals WHERE design_task_id = ?1",
            [design_task_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten()
        .and_then(|raw| serde_json::from_str(&raw).ok());
    let mut entry_names: HashMap<String, Vec<String>> = HashMap::new();
    {
        let mut stmt =
            conn.prepare("SELECT task_id, entry_key FROM project_plan_entry_tasks WHERE design_task_id = ?1")?;
        let rows = stmt.query_map([design_task_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (task_id, key) = row?;
            let mut names = Vec::new();
            if let Some(entry) = applied
                .iter()
                .flat_map(|plan| &plan.entries)
                .find(|entry| mapping_key(entry) == key)
            {
                names.push(entry.title.trim().to_owned());
            }
            if let Some((_, bare)) = key.split_once(':') {
                names.push(bare.to_owned());
            }
            entry_names.insert(task_id, names);
        }
    }
    if entry_names.is_empty() {
        return Ok(());
    }
    let mut stmt = conn.prepare(
        "WITH RECURSIVE outside(id) AS (
             SELECT d.dependent_id FROM work_item_dependencies d
             JOIN project_plan_entry_tasks m ON m.task_id = d.prerequisite_id
             WHERE m.design_task_id = ?1 AND d.relation = 'blocks'
             UNION
             SELECT d.dependent_id FROM outside o
             JOIN work_item_dependencies d ON d.prerequisite_id = o.id
             WHERE d.relation = 'blocks'
         )
         SELECT t.id, t.name, d.prerequisite_id FROM outside o
         JOIN tasks t ON t.id = o.id AND t.deleted_at IS NULL AND COALESCE(t.project_id, '') != ?2
         JOIN work_item_dependencies d ON d.dependent_id = t.id AND d.relation = 'blocks'
         ORDER BY t.id",
    )?;
    let rows = stmt.query_map([design_task_id, project_id], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    for row in rows {
        let (id, name, prerequisite) = row?;
        let names = entry_names
            .get(&prerequisite)
            .cloned()
            .unwrap_or_else(|| vec![prerequisite]);
        match existing.iter_mut().find(|task| task.id == id) {
            Some(task) => task.prerequisite_task_ids.extend(names),
            None => existing.push(boss_protocol::ProjectPlanExistingTask {
                id,
                name,
                prerequisite_task_ids: names,
            }),
        }
    }
    Ok(())
}

/// The PR of the correction `work_item_id` has open on a design.
pub(super) fn open_correction_pr_url(
    conn: &Connection,
    design_task_id: &str,
    work_item_id: &str,
) -> Result<Option<String>> {
    let root = chain_root(conn, work_item_id)?;
    let url = conn
        .query_row(
            "SELECT correction_pr_url FROM project_plan_proposals
             WHERE design_task_id = ?1 AND correction_work_item_id = ?2",
            [design_task_id, &root],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten();
    Ok(url.and_then(|url| non_blank(Some(url))))
}

pub(crate) fn submitting_work_item_id(conn: &Connection, execution_id: &str) -> Result<String> {
    conn.query_row(
        "SELECT work_item_id FROM work_executions WHERE id = ?1",
        [execution_id],
        |row| row.get(0),
    )
    .map_err(Into::into)
}

/// Whether the submitter works outside the design's own revision chain.
pub(super) fn is_correcting_submission(conn: &Connection, design_task_id: &str, execution_id: &str) -> Result<bool> {
    let submitter = submitting_work_item_id(conn, execution_id)?;
    Ok(crate::chain_helpers::chain_root(conn, &submitter)? != design_task_id)
}

fn live_execution_exists(conn: &Connection, task_id: &str) -> Result<bool> {
    conn.query_row(
        format!("SELECT EXISTS(SELECT 1 FROM work_executions WHERE work_item_id = ?1 AND status IN ({LIVE_EXECUTION_STATUSES}))").as_str(),
        [task_id],
        |row| row.get(0),
    )
    .map_err(Into::into)
}

fn task_is_underway(conn: &Connection, task: &Task) -> Result<bool> {
    if task.pr_url.as_deref().map(str::trim).is_some_and(|url| !url.is_empty()) {
        return Ok(true);
    }
    if matches!(
        task.status,
        TaskStatus::Done | TaskStatus::InReview | TaskStatus::Active
    ) || task.completed_at.is_some()
    {
        return Ok(true);
    }
    live_execution_exists(conn, &task.id)
}

fn task_is_unstarted(conn: &Connection, task: &Task) -> Result<bool> {
    if task_is_underway(conn, task)? {
        return Ok(false);
    }
    Ok(matches!(task.status, TaskStatus::Todo | TaskStatus::Blocked))
}

fn hand_edited(task: &Task, last_name: &str, last_description: &str, last_priority: &str) -> bool {
    task.name.trim() != last_name.trim()
        || task.description.trim() != last_description.trim()
        || task.priority.trim() != last_priority.trim()
}

pub(crate) fn hold_reason_for_task(conn: &Connection, task_id: &str) -> Result<Option<String>> {
    conn.query_row(
        "SELECT reason FROM project_plan_holds WHERE task_id = ?1",
        [task_id],
        |row| row.get(0),
    )
    .optional()
    .map_err(Into::into)
}

/// Work items carrying a submitted correction. Best-effort: board projections
/// must not fail on a database that predates corrections.
pub(super) fn correcting_item_ids(conn: &Connection) -> std::collections::HashSet<String> {
    let query = || -> Result<std::collections::HashSet<String>> {
        let mut stmt = conn.prepare(
            "SELECT correction_work_item_id FROM project_plan_proposals
             WHERE correction_summary IS NOT NULL AND correction_work_item_id IS NOT NULL",
        )?;
        let rows = stmt.query_map([], |row| row.get(0))?;
        rows.collect::<rusqlite::Result<_>>().map_err(Into::into)
    };
    query().unwrap_or_default()
}

pub(crate) fn correction_summary_for_work_item(conn: &Connection, work_item_id: &str) -> Result<Option<String>> {
    let root = chain_root(conn, work_item_id)?;
    conn.query_row(
        "SELECT correction_summary FROM project_plan_proposals
         WHERE correction_work_item_id = ?1 AND correction_summary IS NOT NULL",
        [root],
        |row| row.get(0),
    )
    .optional()
    .map_err(Into::into)
}

fn pr_label(pr_url: Option<&str>) -> String {
    let Some(url) = pr_url.map(str::trim).filter(|url| !url.is_empty()) else {
        return "an open pull request".to_owned();
    };
    if let Some((_, number)) = url.rsplit_once('/')
        && number.chars().all(|c| c.is_ascii_digit())
    {
        return format!("PR #{number}");
    }
    url.to_owned()
}

fn hold_reason(pr_url: Option<&str>) -> String {
    format!("Waiting for a plan correction on {}", pr_label(pr_url))
}

fn clear_holds_for_design(tx: &Transaction<'_>, design_task_id: &str) -> Result<()> {
    tx.execute(
        "DELETE FROM project_plan_holds
         WHERE design_task_id = ?1 AND correction_work_item_id != design_task_id",
        [design_task_id],
    )?;
    Ok(())
}

fn mapped_task(
    conn: &Connection,
    design_task_id: &str,
    entry_key: &str,
) -> Result<Option<(String, String, String, String)>> {
    conn.query_row(
        "SELECT task_id, last_engine_name, last_engine_description, last_engine_priority
         FROM project_plan_entry_tasks
         WHERE design_task_id = ?1 AND entry_key = ?2",
        params![design_task_id, entry_key],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )
    .optional()
    .map_err(Into::into)
}

fn upsert_mapping(tx: &Transaction<'_>, design_task_id: &str, entry_key: &str, task: &Task) -> Result<()> {
    tx.execute(
        "INSERT INTO project_plan_entry_tasks
             (design_task_id, entry_key, task_id, last_engine_name, last_engine_description,
              last_engine_priority, last_engine_effort)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(design_task_id, entry_key) DO UPDATE SET
             task_id = excluded.task_id,
             last_engine_name = excluded.last_engine_name,
             last_engine_description = excluded.last_engine_description,
             last_engine_priority = excluded.last_engine_priority,
             last_engine_effort = excluded.last_engine_effort",
        params![
            design_task_id,
            entry_key,
            task.id,
            task.name,
            task.description,
            task.priority,
            task.effort_level.as_ref().map(ToString::to_string),
        ],
    )?;
    Ok(())
}

/// Persist the snapshot of the plan the tasks now reflect and end any open
/// correction.
fn persist_applied_snapshot(
    tx: &Transaction<'_>,
    pending: &mut PendingEvents,
    design_task_id: &str,
    plan: &ProjectPlan,
    pr_url: Option<&str>,
    pr_sha: Option<&str>,
    now: &str,
) -> Result<()> {
    let plan_json = serde_json::to_string(plan)?;
    tx.execute(
        "UPDATE project_plan_proposals
         SET applied_plan_json = ?2,
             applied_at = ?3,
             applied_pr_url = ?4,
             applied_pr_sha = ?5,
             correction_work_item_id = NULL,
             correction_pr_url = NULL,
             correction_summary = NULL,
             correction_merged_pr_url = NULL,
             correction_merged_pr_sha = NULL,
             correction_ended = NULL,
             continues_json = '[]'
         WHERE design_task_id = ?1",
        params![design_task_id, plan_json, now, pr_url, pr_sha],
    )?;
    clear_holds_for_design_with_events(tx, design_task_id, pending)
}

fn place_holds(
    tx: &Transaction<'_>,
    design_task_id: &str,
    correction_work_item_id: &str,
    pr_url: Option<&str>,
    diff: Option<&PlanDiff>,
    pending: &mut PendingEvents,
) -> Result<()> {
    clear_holds_for_design_with_events(tx, design_task_id, pending)?;
    let reason = hold_reason(pr_url);
    // Before a plan is submitted every mapped task may be affected.
    let keys: Vec<String> = match diff {
        Some(diff) => diff
            .matched
            .iter()
            .filter(|entry| entry.fate != EntryFate::Added)
            .filter(|entry| entry.fate != EntryFate::Unchanged || entry.edges_changed)
            .map(|entry| entry.key.clone())
            .collect(),
        None => {
            let mut stmt = tx.prepare("SELECT entry_key FROM project_plan_entry_tasks WHERE design_task_id = ?1")?;
            stmt.query_map([design_task_id], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?
        }
    };
    for key in keys {
        if key.starts_with("dropped:") {
            continue;
        }
        let Some((task_id, _, _, _)) = mapped_task(tx, design_task_id, &key)? else {
            continue;
        };
        let Some(task) = query_task(tx, &task_id)? else {
            continue;
        };
        if !task_is_unstarted(tx, &task)? || task.is_parked() {
            continue;
        }
        let changed = tx.execute(
            "INSERT INTO project_plan_holds
                 (task_id, design_task_id, correction_work_item_id, pr_url, reason)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(task_id) DO UPDATE SET
                 design_task_id = excluded.design_task_id,
                 correction_work_item_id = excluded.correction_work_item_id,
                 pr_url = excluded.pr_url,
                 reason = excluded.reason
             WHERE project_plan_holds.correction_work_item_id != project_plan_holds.design_task_id",
            params![task.id, design_task_id, correction_work_item_id, pr_url, reason],
        )?;
        if changed > 0 {
            stage_task_board_change(pending, tx, &task.id)?;
        }
    }
    Ok(())
}

fn clear_holds_for_design_with_events(
    tx: &Transaction<'_>,
    design_task_id: &str,
    pending: &mut PendingEvents,
) -> Result<()> {
    let held: Vec<String> = {
        let mut stmt = tx.prepare(
            "SELECT task_id FROM project_plan_holds
             WHERE design_task_id = ?1 AND correction_work_item_id != design_task_id",
        )?;
        let rows = stmt.query_map([design_task_id], |row| row.get(0))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    clear_holds_for_design(tx, design_task_id)?;
    for task_id in held {
        stage_task_board_change(pending, tx, &task_id)?;
    }
    Ok(())
}

/// After a changed plan is stored for a design that already has a
/// materialized snapshot, hold unstarted touched tasks and record the
/// correction source. Returns the human summary, or `None` when this is
/// not a correction (no applied snapshot, or the plan is unchanged).
pub(crate) fn on_correction_submitted_in_tx(
    tx: &Transaction<'_>,
    design_task_id: &str,
    payload: &ProjectPlanProposalPayload,
    execution_id: &str,
    pending: &mut PendingEvents,
) -> Result<Option<String>> {
    if !correction_enabled(tx)? {
        return Ok(None);
    }
    backfill::ensure_applied_plans(tx)?;
    let Some(applied) = load_applied_plan(tx, design_task_id)? else {
        return Ok(None);
    };
    if same_plan_entries(&applied.plan, &payload.plan) {
        clear_holds_for_design_with_events(tx, design_task_id, pending)?;
        tx.execute(
            "UPDATE project_plan_proposals
             SET correction_work_item_id = NULL,
                 correction_pr_url = NULL,
                 correction_summary = NULL,
                 continues_json = '[]',
                 plan_json = applied_plan_json
             WHERE design_task_id = ?1",
            [design_task_id],
        )?;
        return Ok(None);
    }
    let diff = diff_plan(&applied.plan, &payload.plan, &payload.continues).map_err(anyhow::Error::msg)?;
    let work_item_id = chain_root(tx, &submitting_work_item_id(tx, execution_id)?)?;
    let summary = diff.summary();
    let continues_json = serde_json::to_string(&payload.continues)?;
    tx.execute(
        "UPDATE project_plan_proposals
         SET correction_work_item_id = ?2,
             correction_pr_url = ?3,
             correction_summary = ?4,
             continues_json = ?5,
             correction_merged_pr_url = NULL,
             correction_merged_pr_sha = NULL,
             correction_ended = NULL
         WHERE design_task_id = ?1",
        params![
            design_task_id,
            work_item_id,
            payload.pr_url.as_deref(),
            summary,
            continues_json
        ],
    )?;
    place_holds(
        tx,
        design_task_id,
        &work_item_id,
        payload.pr_url.as_deref(),
        Some(&diff),
        pending,
    )?;
    Ok(Some(summary))
}

fn open_correction_design_id(conn: &Connection, work_item_id: &str, pr_url: &str) -> Result<Option<String>> {
    let root = chain_root(conn, work_item_id)?;
    let by_item: Option<String> = conn
        .query_row(
            "SELECT design_task_id FROM project_plan_proposals
             WHERE correction_work_item_id = ?1",
            [root],
            |row| row.get(0),
        )
        .optional()?;
    if by_item.is_some() {
        return Ok(by_item);
    }
    let mut stmt = conn.prepare(
        "SELECT design_task_id, correction_pr_url FROM project_plan_proposals
         WHERE correction_pr_url IS NOT NULL AND TRIM(correction_pr_url) != ''",
    )?;
    let rows = stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?;
    for row in rows {
        let (design_task_id, bound) = row?;
        if crate::merge_evidence::same_binding(&bound, pr_url) {
            return Ok(Some(design_task_id));
        }
    }
    Ok(None)
}

fn archive_reason(pr_url: &str) -> String {
    format!("Dropped from the implementation plan on {}", pr_label(Some(pr_url)))
}

fn correction_basis(pr_url: &str) -> String {
    format!("plan_correction {pr_url}")
}

fn record_correction_history(tx: &Transaction<'_>, task_id: &str, title: &str, pr_url: &str, now: &str) -> Result<()> {
    tx.execute(
        "INSERT INTO task_status_audit
            (work_item_id, property, new_value, actor, changed_at, basis, detail)
         VALUES (?1, 'plan_correction', ?2, 'engine', ?3, ?4, ?5)",
        params![
            task_id,
            title,
            now,
            correction_basis(pr_url),
            format!("Updated from the plan on {}", pr_label(Some(pr_url))),
        ],
    )?;
    Ok(())
}

/// A design-document breakdown that a PR changed, as it read before and after.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedBreakdown {
    pub base: String,
    pub head: String,
}

struct PopulatedDesign {
    id: String,
    pr_url: Option<String>,
    doc_path: Option<String>,
    plan: Option<ProjectPlan>,
    correction_work_item_id: Option<String>,
}

fn populated_designs(conn: &Connection, project_id: &str) -> Result<Vec<PopulatedDesign>> {
    let mut stmt = conn.prepare(
        "SELECT d.id, COALESCE(p.applied_pr_url, d.pr_url), pr.design_doc_path,
                p.applied_plan_json, p.correction_work_item_id
         FROM tasks d
         JOIN project_plan_proposals p ON p.design_task_id = d.id
         JOIN projects pr ON pr.id = d.project_id
         WHERE d.project_id = ?1 AND d.kind = 'design' AND d.deleted_at IS NULL
           AND p.applied_plan_json IS NOT NULL AND TRIM(p.applied_plan_json) != ''
         ORDER BY d.created_at, d.id",
    )?;
    let rows = stmt.query_map([project_id], |row| {
        Ok(PopulatedDesign {
            id: row.get(0)?,
            pr_url: row.get(1)?,
            doc_path: row.get(2)?,
            plan: serde_json::from_str(&row.get::<_, String>(3)?).ok(),
            correction_work_item_id: row.get(4)?,
        })
    })?;
    rows.collect::<rusqlite::Result<_>>().map_err(Into::into)
}

/// The one design of a project a follow-up corrects: the only populated one,
/// else the one it already has a correction open on, else the one it came from,
/// else the one its text references. `None` when that does not single one out.
fn resolve_design<'a>(
    conn: &Connection,
    designs: &'a [PopulatedDesign],
    owner_task_id: &str,
) -> Result<Option<&'a PopulatedDesign>> {
    fn only(designs: &[PopulatedDesign], matches: impl Fn(&PopulatedDesign) -> bool) -> Option<&PopulatedDesign> {
        let mut found = designs.iter().filter(|design| matches(design));
        let first = found.next()?;
        found.next().is_none().then_some(first)
    }
    if designs.len() <= 1 {
        return Ok(designs.first());
    }
    let root = chain_root(conn, owner_task_id)?;
    if let Some(design) = only(designs, |design| {
        design.correction_work_item_id.as_deref() == Some(root.as_str())
    }) {
        return Ok(Some(design));
    }
    let origins: Vec<String> = {
        let mut stmt = conn.prepare(
            "SELECT co.chain_root_id FROM candidate_tasks c
             JOIN candidate_origins co ON co.candidate_id = c.id
             WHERE c.accepted_task_id = ?1",
        )?;
        let rows = stmt.query_map([&root], |row| row.get(0))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    if let Some(design) = only(designs, |design| origins.contains(&design.id)) {
        return Ok(Some(design));
    }
    let Some(task) = query_task(conn, &root)? else {
        return Ok(None);
    };
    let text = format!("{}\n{}", task.name, task.description);
    let referenced = |value: &Option<String>| value.as_deref().is_some_and(|v| !v.is_empty() && text.contains(v));
    Ok(only(designs, |design| referenced(&design.pr_url))
        .or_else(|| only(designs, |design| referenced(&design.doc_path))))
}

/// The design whose plan lists the most of a breakdown section's headings.
fn design_for_breakdown<'a>(designs: &'a [PopulatedDesign], section: &str) -> Option<&'a PopulatedDesign> {
    let headings: Vec<&str> = section
        .lines()
        .filter(|line| line.trim_start().starts_with("###"))
        .collect();
    let scores: Vec<usize> = designs
        .iter()
        .map(|design| {
            design.plan.as_ref().map_or(0, |plan| {
                plan.entries
                    .iter()
                    .filter(|entry| headings.iter().any(|heading| heading.contains(entry.title.trim())))
                    .count()
            })
        })
        .collect();
    let best = scores.iter().copied().max().filter(|score| *score > 0)?;
    let mut matching = designs.iter().zip(&scores).filter(|(_, score)| **score == best);
    let (design, _) = matching.next()?;
    matching.next().is_none().then_some(design)
}

/// Resolve the design whose stored plan a project-plan submission binds to.
/// Design executions bind to themselves; follow-ups bind to the populated
/// design they correct.
pub(crate) fn design_task_id_for_plan_submission(
    conn: &Connection,
    owner_task_id: String,
    kind: &str,
    project_id: &str,
) -> Result<String> {
    if kind == TaskKind::Design.as_str() {
        return Ok(owner_task_id);
    }
    if !correction_enabled(conn)? {
        anyhow::bail!("project-plan proposals require a design task execution, got `{kind}`");
    }
    backfill::ensure_applied_plans(conn)?;
    let designs = populated_designs(conn, project_id)?;
    if designs.is_empty() {
        anyhow::bail!(
            "project-plan proposals require a design task execution, or a follow-up in a project \
             whose design already has a materialized plan; this execution owns `{kind}`"
        );
    }
    match resolve_design(conn, &designs, &owner_task_id)? {
        Some(design) => Ok(design.id.clone()),
        None => anyhow::bail!(
            "this project has {} designs with plans and this follow-up does not identify one; \
             name the design document or design PR in the task description",
            designs.len()
        ),
    }
}

/// The production breakdown gate: a PR that changes an approved design's
/// implementation breakdown needs an updated plan submitted for that PR and
/// head. A refusal opens the correction so affected tasks wait.
fn gate_changed_breakdowns(
    tx: &rusqlite::Transaction<'_>,
    pending: &mut PendingEvents,
    execution_id: &str,
    pr_url: &str,
    head_sha: &str,
    changed: &[ChangedBreakdown],
) -> Result<Option<String>> {
    if !correction_enabled(tx)? {
        return Ok(None);
    }
    backfill::ensure_applied_plans(tx)?;
    let owner = submitting_work_item_id(tx, execution_id)?;
    let Some(task) = query_task(tx, &owner)? else {
        return Ok(None);
    };
    let Some(project_id) = task.project_id.clone() else {
        return Ok(None);
    };
    if task.kind == TaskKind::Design {
        return Ok(None);
    }
    let designs = populated_designs(tx, &project_id)?;
    if designs.is_empty() {
        return Ok(None);
    }
    if changed.is_empty() {
        restore_unsubmitted_corrections_for_in_tx(tx, pending, &owner)?;
        return Ok(None);
    }
    for section in changed {
        let base = if section.base.is_empty() {
            &section.head
        } else {
            &section.base
        };
        let design = match design_for_breakdown(&designs, base) {
            Some(design) => design,
            None => match resolve_design(tx, &designs, &owner)? {
                Some(design) => design,
                None => {
                    return Ok(Some(
                        "This PR changes an implementation breakdown, but it does not identify which approved \
                         design plan it belongs to. Name the design document or design PR in the task, then \
                         submit the updated plan with `boss propose project-plan --file <plan.json>`."
                            .to_owned(),
                    ));
                }
            },
        };
        let submitted: bool = {
            let mut stmt = tx.prepare(
                "SELECT pr_url, pr_head_sha, submitted_execution_id FROM project_plan_proposals
                 WHERE design_task_id = ?1",
            )?;
            let (url, head, execution): (Option<String>, Option<String>, String) =
                stmt.query_row([&design.id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
            url.is_some_and(|url| crate::merge_evidence::same_binding(&url, pr_url))
                && match head {
                    Some(head) => head == head_sha,
                    None => execution == execution_id,
                }
        };
        if submitted {
            continue;
        }
        open_correction_in_tx(tx, pending, &design.id, &owner, Some(pr_url))?;
        return Ok(Some(
            "This change updates the implementation breakdown of a design whose plan is already approved. \
             Submit the updated plan for this PR and head with `boss propose project-plan --file <plan.json>` \
             (the same rules as the first plan). A breakdown change without an updated plan is refused."
                .to_owned(),
        ));
    }
    Ok(None)
}

impl crate::WorkDb {
    /// Mirror the `project_plan_correction` kill switch into metadata.
    pub fn set_project_plan_correction(&self, enabled: bool) -> Result<()> {
        self.set_metadata(PROJECT_PLAN_CORRECTION_METADATA_KEY, &enabled.to_string())
    }

    /// Read the mirrored `project_plan_correction` kill switch (defaults to
    /// `true` when absent).
    pub fn project_plan_correction_enabled(&self) -> Result<bool> {
        let conn = self.connect()?;
        correction_enabled(&conn)
    }

    /// Persist the materialized plan snapshot and entry-to-task mapping after
    /// the first populate. An established mapping is never re-derived from
    /// titles, so a re-populate cannot adopt an owner's edit as the engine's
    /// baseline.
    pub fn record_applied_project_plan(
        &self,
        design_task_id: &str,
        project_id: &str,
        plan: &ProjectPlan,
        pr_url: Option<&str>,
        pr_sha: Option<&str>,
    ) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = crate::now_string();
        let mut pending = PendingEvents::new();
        persist_applied_snapshot(&tx, &mut pending, design_task_id, plan, pr_url, pr_sha, &now)?;
        let created = backfill::created_tasks(&tx, design_task_id, project_id)?;
        backfill::map_materialized_entries(&tx, design_task_id, &created, plan)?;
        // Deduped rows keep their original task and are not tagged with this
        // planner run; bind them only by the name materialization just used.
        for entry in &plan.entries {
            let key = mapping_key(entry);
            if mapped_task(&tx, design_task_id, &key)?.is_some() {
                continue;
            }
            let task_id: Option<String> = tx
                .query_row(
                    "SELECT id FROM tasks
                     WHERE project_id = ?1 AND deleted_at IS NULL AND name = ?2
                       AND id NOT IN (SELECT task_id FROM project_plan_entry_tasks WHERE design_task_id = ?3)
                     ORDER BY created_at, id LIMIT 1",
                    params![project_id, entry.title.trim(), design_task_id],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(task_id) = task_id else {
                continue;
            };
            let Some(task) = query_task(&tx, &task_id)? else {
                continue;
            };
            upsert_mapping(&tx, design_task_id, &key, &task)?;
        }
        crate::event_publish::commit_and_publish(tx, pending, &self.event_bus)?;
        Ok(())
    }

    /// Settle open corrections whose work item ended, or that waited for the
    /// kill switch to come back on. Safe to call on every sweep.
    pub fn reconcile_open_project_plan_corrections(&self, background_coordinator_enabled: bool) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut pending = PendingEvents::new();
        reconcile_open_corrections_in_tx(&tx, &mut pending, background_coordinator_enabled, &crate::now_string())?;
        Ok(crate::event_publish::commit_and_publish(tx, pending, &self.event_bus)?)
    }

    /// Whether `execution_id` works in a project with a materialized plan, so
    /// its PR needs the breakdown gate.
    pub fn project_plan_breakdown_gate_applies(&self, execution_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        if !correction_enabled(&conn)? {
            return Ok(false);
        }
        backfill::ensure_applied_plans(&conn)?;
        conn.query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM work_executions we
                 JOIN tasks owner ON owner.id = we.work_item_id
                 JOIN tasks d ON d.project_id = owner.project_id AND d.kind = 'design'
                 JOIN project_plan_proposals p ON p.design_task_id = d.id
                 WHERE we.id = ?1 AND owner.kind != 'design' AND p.applied_plan_json IS NOT NULL
             )",
            [execution_id],
            |row| row.get(0),
        )
        .map_err(Into::into)
    }

    /// Run the breakdown gate for a PR at `head_sha`; returns the refusal text.
    pub fn refuse_project_plan_breakdown_without_plan(
        &self,
        execution_id: &str,
        pr_url: &str,
        head_sha: &str,
        changed: &[ChangedBreakdown],
    ) -> Result<Option<String>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut pending = PendingEvents::new();
        let refusal = gate_changed_breakdowns(&tx, &mut pending, execution_id, pr_url, head_sha, changed)?;
        crate::event_publish::commit_and_publish(tx, pending, &self.event_bus)?;
        Ok(refusal)
    }
}

#[cfg(test)]
mod match_tests {
    use super::*;
    use boss_protocol::{EffortLevel, ProposedEdge, TaskKind};

    fn entry(id: Option<&str>, handle: Option<&str>, title: &str) -> ProjectPlanEntry {
        ProjectPlanEntry {
            target_repo_remote_url: None,
            handle: handle.map(str::to_owned),
            id: id.map(str::to_owned),
            title: title.to_owned(),
            kind: TaskKind::ProjectTask,
            deliverables: vec!["Ship it".to_owned()],
            likely_changed_files: vec!["src/lib.rs".to_owned()],
            estimated_changed_files: 1,
            estimated_changed_lines: 100,
            generated_deletions: None,
            effort: EffortLevel::Small,
            reasoning: "One reviewable unit.".to_owned(),
            description: format!("Implement {title}."),
            ordinal: None,
            deferred: false,
            human_step: None,
        }
    }

    fn plan(entries: Vec<ProjectPlanEntry>) -> ProjectPlan {
        ProjectPlan {
            entries,
            edges: vec![],
            merge_order_hints: vec![],
            confidence: Default::default(),
            notes: "One bounded unit per entry.".to_owned(),
        }
    }

    #[test]
    fn matches_by_id_and_treats_unknown_ids_as_adds() {
        let old = plan(vec![
            entry(Some("storage"), Some("storage"), "Add storage"),
            entry(Some("cli"), Some("cli"), "Wire the CLI"),
        ]);
        let mut new_entries = vec![
            entry(Some("storage"), Some("storage"), "Add storage"),
            entry(Some("cli"), Some("cli"), "Wire the CLI (fixed)"),
            entry(Some("docs"), Some("docs"), "Document the plan"),
        ];
        new_entries[1].description = "Fixed CLI.".to_owned();
        let new = plan(new_entries);
        let diff = diff_plan(&old, &new, &[]).unwrap();
        assert_eq!(diff.summary(), "updates 1 task, adds 1");
        assert!(
            diff.matched
                .iter()
                .any(|entry| entry.fate == EntryFate::Changed && entry.key == "id:cli")
        );
    }

    #[test]
    fn refuses_to_guess_titles_when_old_entries_lack_ids() {
        let old = plan(vec![entry(None, Some("storage"), "Add storage")]);
        let new = plan(vec![entry(None, Some("storage"), "Add storage layer")]);
        let err = diff_plan(&old, &new, &[]).unwrap_err();
        assert!(err.contains("does not guess"), "{err}");
    }

    #[test]
    fn extra_continues_are_refused_when_every_old_entry_has_an_id() {
        let old = plan(vec![entry(Some("storage"), Some("storage"), "Add storage")]);
        let new = plan(vec![entry(Some("storage"), Some("storage"), "Add storage")]);
        let err = match_plan_entries(
            &old,
            &new,
            &[PlanEntryContinuation {
                new: "storage".to_owned(),
                previous: "storage".to_owned(),
            }],
        )
        .unwrap_err();
        assert!(err.contains("omit continues"), "{err}");
    }

    #[test]
    fn refuses_a_new_entry_without_an_id_when_the_stored_plan_has_ids() {
        let old = plan(vec![entry(Some("storage"), Some("storage"), "Add storage")]);
        let new = plan(vec![entry(None, Some("storage"), "Add storage")]);
        let err = match_plan_entries(&old, &new, &[]).unwrap_err();
        assert!(err.contains("keep those ids"), "{err}");
    }

    #[test]
    fn refuses_an_unlisted_same_handle_when_continues_is_partial() {
        let old = plan(vec![
            entry(None, Some("cleanup"), "Clean flags"),
            entry(None, Some("docs"), "Tidy the docs"),
        ]);
        let new = plan(vec![
            entry(Some("cleanup-core"), Some("cleanup-core"), "Clean core flags"),
            entry(None, Some("docs"), "Rewrite the docs"),
        ]);
        let err = match_plan_entries(
            &old,
            &new,
            &[PlanEntryContinuation {
                new: "cleanup-core".to_owned(),
                previous: "cleanup".to_owned(),
            }],
        )
        .unwrap_err();
        assert!(err.contains("state the continuation explicitly"), "{err}");
    }

    #[test]
    fn continues_maps_handle_or_exact_title() {
        let old = plan(vec![
            entry(None, Some("cleanup-a"), "Clean flags A"),
            entry(None, None, "Remove leftover files"),
        ]);
        let new = plan(vec![
            entry(Some("cleanup-core"), Some("cleanup-core"), "Clean core flags"),
            entry(Some("remove-files"), None, "Remove leftover generated files"),
        ]);
        let continues = vec![
            PlanEntryContinuation {
                new: "cleanup-core".to_owned(),
                previous: "cleanup-a".to_owned(),
            },
            PlanEntryContinuation {
                new: "remove-files".to_owned(),
                previous: "Remove leftover files".to_owned(),
            },
        ];
        let diff = diff_plan(&old, &new, &continues).unwrap();
        assert_eq!(diff.matched.len(), 2);
        assert!(diff.matched.iter().all(|entry| entry.fate == EntryFate::Changed));
    }

    #[test]
    fn edge_change_marks_an_otherwise_identical_entry_touched() {
        let mut old = plan(vec![entry(Some("a"), Some("a"), "A"), entry(Some("b"), Some("b"), "B")]);
        old.edges = vec![ProposedEdge {
            dependent: "b".to_owned(),
            prerequisite: "a".to_owned(),
        }];
        let new = plan(vec![entry(Some("a"), Some("a"), "A"), entry(Some("b"), Some("b"), "B")]);
        let diff = diff_plan(&old, &new, &[]).unwrap();
        assert!(
            diff.matched
                .iter()
                .any(|entry| entry.key == "id:b" && entry.edges_changed)
        );
    }

    #[test]
    fn human_step_alone_counts_as_a_content_change() {
        let old = plan(vec![entry(Some("setup"), Some("setup"), "Create the app record")]);
        let mut added = entry(Some("setup"), Some("setup"), "Create the app record");
        added.human_step = Some(boss_protocol::ProjectPlanHumanStep {
            action: "Create the App Store Connect app record.".to_owned(),
            why_required: "Uploads cannot run without the app record.".to_owned(),
            why_human: "Requires App Store Connect sign-in.".to_owned(),
            done_when: "The app record exists.".to_owned(),
        });
        let new = plan(vec![added]);
        let diff = diff_plan(&old, &new, &[]).unwrap();
        assert_eq!(diff.summary(), "updates 1 task");
        assert!(
            diff.matched
                .iter()
                .any(|entry| entry.fate == EntryFate::Changed && entry.key == "id:setup")
        );
    }
}
