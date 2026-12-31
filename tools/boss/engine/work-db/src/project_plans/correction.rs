//! Update planned tasks when a later PR corrects an approved design plan.
//!
//! A follow-up or revision that changes the implementation breakdown must
//! submit the updated plan. Unstarted tasks the correction touches wait until
//! the correcting PR merges, is closed, or turns out not to change the plan.
//! Merge applies the update once; work already under way is left alone and
//! raised as an owner decision.

use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, Transaction, params};

use super::cards::PlanOwnerCard;
use super::keep_approved::same_plan_entries;
use super::{load_project_plan_in_tx, non_blank, query_task, raise_plan_owner_card_in_tx, stage_task_board_change};

pub(crate) const PROJECT_PLAN_CORRECTION_METADATA_KEY: &str = "project_plan_correction";
use crate::add_dependency_edge_in_tx;
use crate::event_publish::PendingEvents;
use crate::insert_helpers::insert_task_in_tx;
use crate::schema_init::table_has_column;
use crate::work_dependencies::{RELATION_BLOCKS, delete_edge};
use boss_protocol::{
    ChoiceDisposition, CreateTaskInput, CreationTrigger, OperatorAnswerType, OperatorChoiceOption, OperatorQuestion,
    PlanEntryContinuation, ProjectPlan, ProjectPlanEntry, ProjectPlanProposalPayload, Task, TaskKind, TaskStatus,
};

pub(crate) const CORRECTION_MIGRATION_ID: &str = "20261231_1800_project_plan_correction";

const LIVE_EXECUTION_STATUSES: &str = "'queued', 'ready', 'waiting_dependency', 'claimed', \
     'running', 'waiting_human', 'waiting_review', 'waiting_merge'";

const CREATED_VIA_ENGINE_AUTO: &str = "engine_auto";

const OWNER_CHOICES: [&str; 4] = ["Tell the agent", "Revise the PR", "Add a follow-up", "Nothing"];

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
    Ok(())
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

pub(crate) fn load_applied_plan(conn: &Connection, design_task_id: &str) -> Result<Option<AppliedPlanSnapshot>> {
    let row: Option<(
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    )> = conn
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MatchedEntry {
    pub key: String,
    pub fate: EntryFate,
    pub old_index: Option<usize>,
    pub new_index: Option<usize>,
    pub edges_changed: bool,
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

fn entry_content_eq(left: &ProjectPlanEntry, right: &ProjectPlanEntry) -> bool {
    left.target_repo_remote_url == right.target_repo_remote_url
        && left.handle == right.handle
        && left.id == right.id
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
}

/// Match new entries onto old ones by stable id, or by a worker-stated
/// `continues` mapping when any old entry has no id. Never guesses titles.
pub(crate) fn match_plan_entries(
    old: &ProjectPlan,
    new: &ProjectPlan,
    continues: &[PlanEntryContinuation],
) -> Result<Vec<(Option<usize>, Option<usize>, String)>, String> {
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
                None => pairs.push((None, Some(new_index), mapping_key(entry))),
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
            if let Some(previous) = old_by_label.insert(label.clone(), index) {
                if previous != index {
                    return Err(format!(
                        "old plan entry `{label}` is not unique; give entries ids instead of matching by title"
                    ));
                }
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
    let old_keys: Vec<String> = old.entries.iter().map(mapping_key).collect();
    let new_keys: Vec<String> = new.entries.iter().map(mapping_key).collect();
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

pub(crate) fn submitting_work_item_id(conn: &Connection, execution_id: &str) -> Result<String> {
    conn.query_row(
        "SELECT work_item_id FROM work_executions WHERE id = ?1",
        [execution_id],
        |row| row.get(0),
    )
    .map_err(Into::into)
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
    if matches!(task.status, TaskStatus::Done | TaskStatus::InReview) || task.completed_at.is_some() {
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

pub(crate) fn correction_summary_for_work_item(conn: &Connection, work_item_id: &str) -> Result<Option<String>> {
    conn.query_row(
        "SELECT correction_summary FROM project_plan_proposals
         WHERE correction_work_item_id = ?1 AND correction_summary IS NOT NULL",
        [work_item_id],
        |row| row.get(0),
    )
    .optional()
    .map_err(Into::into)
}

fn pr_label(pr_url: Option<&str>) -> String {
    let Some(url) = pr_url.map(str::trim).filter(|url| !url.is_empty()) else {
        return "an open pull request".to_owned();
    };
    if let Some((_, number)) = url.rsplit_once('/') {
        if number.chars().all(|c| c.is_ascii_digit()) {
            return format!("PR #{number}");
        }
    }
    url.to_owned()
}

fn hold_reason(pr_url: Option<&str>) -> String {
    format!("Waiting for a plan correction on {}", pr_label(pr_url))
}

fn clear_holds_for_design(tx: &Transaction<'_>, design_task_id: &str) -> Result<()> {
    tx.execute(
        "DELETE FROM project_plan_holds WHERE design_task_id = ?1",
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

/// Persist the materialized plan snapshot and entry-to-task mapping after
/// the first populate (or after a correction apply).
pub(crate) fn record_applied_plan_in_tx(
    tx: &Transaction<'_>,
    design_task_id: &str,
    project_id: &str,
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
             continues_json = '[]',
             updated_at = ?3
         WHERE design_task_id = ?1",
        params![design_task_id, plan_json, now, pr_url, pr_sha],
    )?;
    clear_holds_for_design(tx, design_task_id)?;
    for entry in &plan.entries {
        let key = mapping_key(entry);
        let title = entry.title.trim();
        let task_id: Option<String> = tx
            .query_row(
                "SELECT id FROM tasks
                 WHERE project_id = ?1 AND deleted_at IS NULL AND name = ?2
                 ORDER BY created_at, id LIMIT 1",
                params![project_id, title],
                |row| row.get(0),
            )
            .optional()?;
        let Some(task_id) = task_id else {
            continue;
        };
        let Some(task) = query_task(tx, &task_id)? else {
            continue;
        };
        upsert_mapping(tx, design_task_id, &key, &task)?;
    }
    Ok(())
}

fn place_holds(
    tx: &Transaction<'_>,
    design_task_id: &str,
    correction_work_item_id: &str,
    pr_url: Option<&str>,
    diff: &PlanDiff,
) -> Result<()> {
    clear_holds_for_design(tx, design_task_id)?;
    let reason = hold_reason(pr_url);
    for entry in &diff.matched {
        if entry.fate == EntryFate::Unchanged && !entry.edges_changed {
            continue;
        }
        if entry.fate == EntryFate::Added {
            continue;
        }
        let Some((task_id, _, _, _)) = mapped_task(tx, design_task_id, &entry.key)? else {
            continue;
        };
        let Some(task) = query_task(tx, &task_id)? else {
            continue;
        };
        if !task_is_unstarted(tx, &task)? {
            continue;
        }
        if task.is_parked() {
            continue;
        }
        tx.execute(
            "INSERT OR REPLACE INTO project_plan_holds
                 (task_id, design_task_id, correction_work_item_id, pr_url, reason)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![task.id, design_task_id, correction_work_item_id, pr_url, reason],
        )?;
        stage_task_board_change(&mut PendingEvents::new(), tx, &task.id)?;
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
) -> Result<Option<String>> {
    if !correction_enabled(tx)? {
        return Ok(None);
    }
    let Some(applied) = load_applied_plan(tx, design_task_id)? else {
        return Ok(None);
    };
    if same_plan_entries(&applied.plan, &payload.plan) {
        clear_holds_for_design(tx, design_task_id)?;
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
    let work_item_id = submitting_work_item_id(tx, execution_id)?;
    let summary = diff.summary();
    let continues_json = serde_json::to_string(&payload.continues)?;
    tx.execute(
        "UPDATE project_plan_proposals
         SET correction_work_item_id = ?2,
             correction_pr_url = ?3,
             correction_summary = ?4,
             continues_json = ?5
         WHERE design_task_id = ?1",
        params![
            design_task_id,
            work_item_id,
            payload.pr_url.as_deref(),
            summary,
            continues_json
        ],
    )?;
    place_holds(tx, design_task_id, &work_item_id, payload.pr_url.as_deref(), &diff)?;
    Ok(Some(summary))
}

fn open_correction_design_id(conn: &Connection, work_item_id: &str, pr_url: &str) -> Result<Option<String>> {
    let by_item: Option<String> = conn
        .query_row(
            "SELECT design_task_id FROM project_plan_proposals
             WHERE correction_work_item_id = ?1",
            [work_item_id],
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

pub(crate) fn restore_closed_correction_in_tx(tx: &Transaction<'_>, work_item_id: &str, pr_url: &str) -> Result<bool> {
    if !correction_enabled(tx)? {
        return Ok(false);
    }
    let Some(design_task_id) = open_correction_design_id(tx, work_item_id, pr_url)? else {
        return Ok(false);
    };
    let Some(applied) = load_applied_plan(tx, &design_task_id)? else {
        return Ok(false);
    };
    if applied
        .correction_pr_url
        .as_deref()
        .is_some_and(|bound| !crate::merge_evidence::same_binding(bound, pr_url))
        && applied.correction_work_item_id.as_deref() != Some(work_item_id)
    {
        return Ok(false);
    }
    let applied_json = serde_json::to_string(&applied.plan)?;
    tx.execute(
        "UPDATE project_plan_proposals
         SET plan_json = ?2,
             review_status = 'approved',
             correction_work_item_id = NULL,
             correction_pr_url = NULL,
             correction_summary = NULL,
             continues_json = '[]',
             merge_disclosures_json = NULL,
             merge_approval_json = NULL
         WHERE design_task_id = ?1",
        params![design_task_id, applied_json],
    )?;
    clear_holds_for_design(tx, &design_task_id)?;
    Ok(true)
}

struct OwnerDecisionItem {
    title: String,
    detail: String,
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

fn apply_entry_fields(
    tx: &Transaction<'_>,
    task_id: &str,
    entry: &ProjectPlanEntry,
    pr_url: &str,
    now: &str,
) -> Result<()> {
    crate::task_status_audit::execute(
        tx,
        &correction_basis(pr_url),
        "engine",
        "UPDATE tasks
         SET name = ?2,
             description = ?3,
             effort_level = ?4,
             updated_at = ?5,
             last_status_actor = 'engine'
         WHERE id = ?1",
        params![
            task_id,
            entry.title.trim(),
            entry.description.trim(),
            entry.effort.as_str(),
            now
        ],
    )?;
    record_correction_history(tx, task_id, entry.title.trim(), pr_url, now)
}

fn archive_unstarted(tx: &Transaction<'_>, task_id: &str, pr_url: &str, now: &str) -> Result<()> {
    crate::task_status_audit::execute(
        tx,
        &correction_basis(pr_url),
        "engine",
        "UPDATE tasks
         SET status = 'archived',
             archived_reason = ?2,
             archived_at = ?3,
             archived_by = 'engine_status_change',
             autostart = 0,
             last_status_actor = 'engine',
             updated_at = ?3
         WHERE id = ?1",
        params![task_id, archive_reason(pr_url), now],
    )?;
    Ok(())
}

fn create_from_entry(
    tx: &Transaction<'_>,
    pending: &mut PendingEvents,
    design: &Task,
    entry: &ProjectPlanEntry,
    pr_url: &str,
    now: &str,
) -> Result<Task> {
    let project_id = design
        .project_id
        .as_deref()
        .context("design task is not attached to a project")?;
    let trigger = CreationTrigger::ApprovedDesignPlan {
        design_task_id: design.id.clone(),
        plan_proposal_id: None,
        approved_by: None,
        approved_at: Some(now.to_owned()),
        design_doc: None,
        planner_run_id: None,
    };
    let created = insert_task_in_tx(
        tx,
        CreateTaskInput::builder()
            .product_id(design.product_id.clone())
            .project_id(project_id.to_owned())
            .name(entry.title.trim())
            .description(entry.description.trim())
            .effort_level(entry.effort)
            .autostart(false)
            .deferred(entry.deferred)
            .force_duplicate(true)
            .created_via(CREATED_VIA_ENGINE_AUTO)
            .maybe_repo_remote_url(trimmed(entry.target_repo_remote_url.as_deref()).map(str::to_owned))
            .build(),
        trigger,
    )?;
    if created.kind != entry.kind && entry.kind == TaskKind::Investigation {
        tx.execute("UPDATE tasks SET kind = 'investigation' WHERE id = ?1", [&created.id])?;
    }
    let _ = crate::project_plans::repositories::apply_plan_repository_in_tx(
        tx,
        pending,
        &created.id,
        entry.target_repo_remote_url.as_deref(),
        true,
    );
    record_correction_history(tx, &created.id, entry.title.trim(), pr_url, now)?;
    query_task(tx, &created.id)?.context("created plan-correction task disappeared")
}

fn rewire_edges(
    tx: &Transaction<'_>,
    pending: &mut PendingEvents,
    old: &ProjectPlan,
    new: &ProjectPlan,
    key_to_task: &HashMap<String, String>,
    now: &str,
) -> Result<()> {
    let old_keys: Vec<String> = old.entries.iter().map(mapping_key).collect();
    let new_keys: Vec<String> = new.entries.iter().map(mapping_key).collect();
    let resolve = |endpoint: &str, entries: &[ProjectPlanEntry], keys: &[String]| -> Option<String> {
        let key = resolve_edge_key(endpoint, entries, keys);
        if let Some(task_id) = key_to_task.get(&key) {
            return Some(task_id.clone());
        }
        if let Some(ext) = key.strip_prefix("ext:") {
            return Some(ext.to_owned());
        }
        None
    };
    let mut old_pairs: HashSet<(String, String)> = HashSet::new();
    for edge in &old.edges {
        if let (Some(dependent), Some(prerequisite)) = (
            resolve(&edge.dependent, &old.entries, &old_keys),
            resolve(&edge.prerequisite, &old.entries, &old_keys),
        ) {
            old_pairs.insert((dependent, prerequisite));
        }
    }
    let mut new_pairs: HashSet<(String, String)> = HashSet::new();
    for edge in &new.edges {
        if let (Some(dependent), Some(prerequisite)) = (
            resolve(&edge.dependent, &new.entries, &new_keys),
            resolve(&edge.prerequisite, &new.entries, &new_keys),
        ) {
            new_pairs.insert((dependent, prerequisite));
        }
    }
    for (dependent, prerequisite) in old_pairs.difference(&new_pairs) {
        let _ = delete_edge(tx, dependent, prerequisite, RELATION_BLOCKS)?;
    }
    for (dependent, prerequisite) in new_pairs.difference(&old_pairs) {
        add_dependency_edge_in_tx(pending, tx, dependent, prerequisite, RELATION_BLOCKS, now)?;
    }
    Ok(())
}

fn raise_in_progress_decision(
    tx: &Transaction<'_>,
    pending: &mut PendingEvents,
    target_work_item_id: &str,
    pr_url: &str,
    items: &[OwnerDecisionItem],
    now: &str,
) -> Result<()> {
    if items.is_empty() {
        return Ok(());
    }
    let mut explanation = String::from(
        "Context:\n\
         A merged plan correction changes work that is already under way or that a person edited. Those tasks were left as they are.\n",
    );
    for item in items {
        explanation.push_str(&format!("- {}: {}\n", item.title, item.detail));
    }
    explanation.push_str(
        "Tell the agent:\n\
         Leave a note on the running work so the agent uses the corrected plan.\n\
         Revise the PR:\n\
         Open a revision on the pull request that already exists so it matches the corrected plan.\n\
         Add a follow-up:\n\
         File a follow-up task for the remaining plan change.\n\
         Nothing:\n\
         Leave the existing work as it is.\n\
         Recommendation:\n\
         I recommend Tell the agent when a worker is still running, and Revise the PR when the pull request is already open.",
    );
    let options: Vec<OperatorChoiceOption> = OWNER_CHOICES
        .iter()
        .map(|label| OperatorChoiceOption::new(*label, ChoiceDisposition::Resume))
        .collect();
    let question = OperatorQuestion {
        text: format!(
            "A plan correction on {} changes work that is already under way. What should happen to that work?",
            pr_label(Some(pr_url))
        ),
        explanation,
        answer_type: OperatorAnswerType::MultipleChoice {
            choices: OWNER_CHOICES.iter().map(|label| (*label).to_owned()).collect(),
            options,
            scope_deferral: None,
        },
    };
    let _ = raise_plan_owner_card_in_tx(tx, pending, target_work_item_id, &PlanOwnerCard::from(question), now)?;
    Ok(())
}

/// Apply a merged plan correction once. Idempotent on the correcting PR URL
/// and head SHA. The owner's merge is the approval.
pub(crate) fn apply_merged_correction_in_tx(
    tx: &Transaction<'_>,
    pending: &mut PendingEvents,
    work_item_id: &str,
    pr_url: &str,
    merged_head_sha: Option<&str>,
    now: &str,
) -> Result<bool> {
    if !correction_enabled(tx)? {
        return Ok(false);
    }
    let Some(design_task_id) = open_correction_design_id(tx, work_item_id, pr_url)? else {
        return Ok(false);
    };
    let Some(applied) = load_applied_plan(tx, &design_task_id)? else {
        return Ok(false);
    };
    if applied
        .applied_pr_url
        .as_deref()
        .is_some_and(|url| crate::merge_evidence::same_binding(url, pr_url))
    {
        return Ok(false);
    }
    let Some(stored) = load_project_plan_in_tx(tx, &design_task_id)? else {
        return Ok(false);
    };
    let continues: Vec<PlanEntryContinuation> = tx
        .query_row(
            "SELECT continues_json FROM project_plan_proposals WHERE design_task_id = ?1",
            [&design_task_id],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .map(|json| serde_json::from_str(&json))
        .transpose()?
        .unwrap_or_default();
    let diff = match diff_plan(&applied.plan, &stored.plan, &continues) {
        Ok(diff) => diff,
        Err(err) => {
            tracing::warn!(%err, %design_task_id, "plan correction match failed at merge; leaving tasks unchanged");
            return Ok(false);
        }
    };
    let Some(design) = query_task(tx, &design_task_id)? else {
        return Ok(false);
    };
    let project_id = design
        .project_id
        .as_deref()
        .context("design task is not attached to a project")?;
    let mut key_to_task: HashMap<String, String> = HashMap::new();
    let mut owner_items = Vec::new();
    for entry in &diff.matched {
        match entry.fate {
            EntryFate::Unchanged => {
                if let Some((task_id, _, _, _)) = mapped_task(tx, &design_task_id, &entry.key)? {
                    key_to_task.insert(entry.key.clone(), task_id);
                }
            }
            EntryFate::Changed => {
                let Some(new_index) = entry.new_index else {
                    continue;
                };
                let new_entry = &stored.plan.entries[new_index];
                let Some((task_id, last_name, last_description, last_priority)) =
                    mapped_task(tx, &design_task_id, &entry.key)?
                else {
                    continue;
                };
                let Some(task) = query_task(tx, &task_id)? else {
                    continue;
                };
                key_to_task.insert(entry.key.clone(), task_id.clone());
                let underway = task_is_underway(tx, &task)?;
                let edited = hand_edited(&task, &last_name, &last_description, &last_priority);
                if underway || edited {
                    let mut detail = format!("Plan now says: {}.", new_entry.title.trim());
                    if edited {
                        detail.push_str(&format!(
                            " A person edited the task (board title `{}`).",
                            task.name.trim()
                        ));
                    }
                    if underway {
                        detail.push_str(" Work is already under way.");
                    }
                    owner_items.push(OwnerDecisionItem {
                        title: task.name.clone(),
                        detail,
                    });
                    continue;
                }
                apply_entry_fields(tx, &task_id, new_entry, pr_url, now)?;
                let Some(updated) = query_task(tx, &task_id)? else {
                    continue;
                };
                let new_key = mapping_key(new_entry);
                if new_key != entry.key {
                    tx.execute(
                        "DELETE FROM project_plan_entry_tasks WHERE design_task_id = ?1 AND entry_key = ?2",
                        params![design_task_id, entry.key],
                    )?;
                }
                upsert_mapping(tx, &design_task_id, &new_key, &updated)?;
                key_to_task.insert(new_key, task_id);
            }
            EntryFate::Added => {
                let Some(new_index) = entry.new_index else {
                    continue;
                };
                let new_entry = &stored.plan.entries[new_index];
                let created = create_from_entry(tx, pending, &design, new_entry, pr_url, now)?;
                let key = mapping_key(new_entry);
                upsert_mapping(tx, &design_task_id, &key, &created)?;
                key_to_task.insert(key, created.id);
            }
            EntryFate::Dropped => {
                let Some((task_id, last_name, last_description, last_priority)) =
                    mapped_task(tx, &design_task_id, &entry.key)?
                else {
                    continue;
                };
                let Some(task) = query_task(tx, &task_id)? else {
                    continue;
                };
                let underway = task_is_underway(tx, &task)?;
                let edited = hand_edited(&task, &last_name, &last_description, &last_priority);
                if underway || edited || task.is_parked() {
                    owner_items.push(OwnerDecisionItem {
                        title: task.name.clone(),
                        detail: "This entry is no longer in the plan.".to_owned(),
                    });
                    continue;
                }
                archive_unstarted(tx, &task_id, pr_url, now)?;
                tx.execute(
                    "DELETE FROM project_plan_entry_tasks WHERE design_task_id = ?1 AND entry_key = ?2",
                    params![design_task_id, entry.key],
                )?;
            }
        }
    }
    rewire_edges(tx, pending, &applied.plan, &stored.plan, &key_to_task, now)?;
    record_applied_plan_in_tx(
        tx,
        &design_task_id,
        project_id,
        &stored.plan,
        Some(pr_url),
        merged_head_sha,
        now,
    )?;
    tx.execute(
        "UPDATE project_plan_proposals
         SET review_status = CASE WHEN review_status IN ('pending', 'changes_requested', 'escalated', 'awaiting_merge_approval')
                                  THEN 'approved' ELSE review_status END,
             correction_work_item_id = NULL,
             correction_pr_url = NULL
         WHERE design_task_id = ?1",
        [&design_task_id],
    )?;
    raise_in_progress_decision(tx, pending, work_item_id, pr_url, &owner_items, now)?;
    Ok(true)
}

/// Refuse a follow-up that changes the stored breakdown without submitting
/// an updated plan. `breakdown_markdown` is the design doc's
/// `## Proposed implementation task breakdown` section when the caller has it.
pub(crate) fn refuse_breakdown_change_without_plan(
    conn: &Connection,
    execution_id: &str,
    breakdown_markdown: Option<&str>,
) -> Result<Option<String>> {
    if !correction_enabled(conn)? {
        return Ok(None);
    }
    let Some(markdown) = breakdown_markdown.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    let design_task_id: Option<String> = conn
        .query_row(
            "SELECT p.design_task_id
             FROM work_executions we
             JOIN tasks owner ON owner.id = we.work_item_id
             JOIN tasks t ON t.id = CASE WHEN owner.kind = 'revision' THEN owner.parent_task_id ELSE owner.id END
             JOIN project_plan_proposals p ON p.design_task_id IN (
                 SELECT d.id FROM tasks d
                 WHERE d.project_id = t.project_id AND d.kind = 'design' AND d.deleted_at IS NULL
             )
             WHERE we.id = ?1 AND p.applied_plan_json IS NOT NULL
             LIMIT 1",
            [execution_id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(design_task_id) = design_task_id else {
        return Ok(None);
    };
    let Some(applied) = load_applied_plan(conn, &design_task_id)? else {
        return Ok(None);
    };
    let expected = applied.plan.render_markdown();
    if normalize_markdown(&expected) == normalize_markdown(markdown) {
        return Ok(None);
    }
    let submitted_by_this: bool = conn.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM project_plan_proposals p
             WHERE p.design_task_id = ?1 AND p.submitted_execution_id = ?2
         )",
        params![design_task_id, execution_id],
        |row| row.get(0),
    )?;
    if submitted_by_this {
        return Ok(None);
    }
    Ok(Some(
        "This change updates the implementation breakdown of a design whose plan is already approved. \
         Submit the updated plan with `boss propose project-plan --file <plan.json>` (the same rules as the first plan). \
         A breakdown change without an updated plan is refused."
            .to_owned(),
    ))
}

fn normalize_markdown(value: &str) -> String {
    value
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Resolve the design whose stored plan a project-plan submission binds to.
/// Design executions bind to themselves; follow-ups bind to the project's
/// design that already has a materialized plan.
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
    let design: Option<String> = conn
        .query_row(
            "SELECT d.id FROM tasks d
             JOIN project_plan_proposals p ON p.design_task_id = d.id
             WHERE d.project_id = ?1 AND d.kind = 'design' AND d.deleted_at IS NULL
               AND p.applied_plan_json IS NOT NULL AND TRIM(p.applied_plan_json) != ''
             ORDER BY d.created_at, d.id
             LIMIT 1",
            [project_id],
            |row| row.get(0),
        )
        .optional()?;
    design.ok_or_else(|| {
        anyhow::anyhow!(
            "project-plan proposals require a design task execution, or a follow-up in a project \
             whose design already has a materialized plan; this execution owns `{kind}`"
        )
    })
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
    /// the first populate.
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
        record_applied_plan_in_tx(&tx, design_task_id, project_id, plan, pr_url, pr_sha, &now)?;
        tx.commit()?;
        Ok(())
    }

    /// Refuse a follow-up whose design-doc breakdown no longer matches the
    /// materialized plan and that has not submitted an updated plan.
    pub fn refuse_project_plan_breakdown_without_plan(
        &self,
        execution_id: &str,
        breakdown_markdown: Option<&str>,
    ) -> Result<Option<String>> {
        let conn = self.connect()?;
        refuse_breakdown_change_without_plan(&conn, execution_id, breakdown_markdown)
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
}
