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
mod resolution;
use resolution::{clear_gate_target_in_tx, populated_designs, record_gate_target_in_tx};
pub(crate) use resolution::{design_task_id_for_plan_submission, open_execution_correction_in_tx};

pub(crate) use lifecycle::{
    apply_deferred_correction_in_tx, apply_merged_correction_in_tx, open_correction_in_tx, plan_identities_in_tx,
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
use boss_protocol::{ProjectPlan, ProjectPlanProposalPayload, Task, TaskStatus};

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

pub(crate) const CORRECTION_OPENING_MIGRATION_ID: &str = "20270102_0434_project_plan_correction_rust_opening";

/// Retire the shipped SQL trigger; execution claim/start uses the Rust hold rules.
pub(crate) fn migrate_rust_correction_opening(conn: &Connection) -> Result<()> {
    conn.execute_batch("DROP TRIGGER IF EXISTS project_plan_correction_opens")?;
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

pub(crate) use boss_engine_plan_diff::match_plan_entries;
use boss_engine_plan_diff::{EntryFate, MatchedEntry, PlanDiff, diff_plan, entry_id, mapping_key};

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
    clear_gate_target_in_tx(tx, &work_item_id)?;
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

fn open_correction_design_ids(conn: &Connection, work_item_id: &str, pr_url: &str) -> Result<Vec<String>> {
    let root = chain_root(conn, work_item_id)?;
    let mut ids = Vec::new();
    let mut stmt = conn.prepare(
        "SELECT design_task_id FROM project_plan_proposals
         WHERE correction_work_item_id = ?1
         ORDER BY design_task_id",
    )?;
    for row in stmt.query_map([&root], |row| row.get::<_, String>(0))? {
        ids.push(row?);
    }
    let mut stmt = conn.prepare(
        "SELECT design_task_id, correction_pr_url FROM project_plan_proposals
         WHERE correction_pr_url IS NOT NULL AND TRIM(correction_pr_url) != ''
         ORDER BY design_task_id",
    )?;
    for row in stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))? {
        let (design_task_id, bound) = row?;
        if crate::merge_evidence::same_binding(&bound, pr_url) && !ids.contains(&design_task_id) {
            ids.push(design_task_id);
        }
    }
    Ok(ids)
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
    pub path: String,
    pub base: String,
    pub head: String,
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
    let designs = populated_designs(tx)?;
    if designs.is_empty() {
        return Ok(None);
    }
    if changed.is_empty() {
        restore_unsubmitted_corrections_for_in_tx(tx, pending, &owner)?;
        return Ok(None);
    }
    let mut unmatched_section = false;
    for section in changed {
        let matching = designs.iter().filter(|design| {
            design.doc_path.as_deref() == Some(section.path.as_str())
                && design.in_repository(pr_url)
                && design.id != task.id
        });
        let mut matched = false;
        for design in matching {
            matched = true;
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
            record_gate_target_in_tx(tx, &owner, &design.id)?;
            open_correction_in_tx(tx, pending, &design.id, &owner, Some(pr_url))?;
            return Ok(Some(format!(
                "This change updates the implementation breakdown of `{}` (design `{}`) whose plan is already approved. \
                 Submit the updated plan for this PR and head with `boss propose project-plan --file <plan.json>` \
                 (the same rules as the first plan). A breakdown change without an updated plan is refused.",
                section.path, design.id
            )));
        }
        if !matched {
            unmatched_section = true;
        }
    }
    // A missing path on an unrelated approved design must not refuse a PR
    // whose changed sections already matched known documents.
    if unmatched_section {
        let unknown_paths: Vec<&str> = designs
            .iter()
            .filter(|design| design.id != task.id && design.in_repository(pr_url) && design.doc_path.is_none())
            .map(|design| design.id.as_str())
            .collect();
        if !unknown_paths.is_empty() {
            return Ok(Some(format!(
                "This change updates an implementation breakdown ({}) in a repository with approved \
                 design(s) whose document path is not recorded ({}). Record the design document path \
                 before completing this PR.",
                changed.iter().map(|s| s.path.as_str()).collect::<Vec<_>>().join(", "),
                unknown_paths.join(", "),
            )));
        }
    }
    restore_unsubmitted_corrections_for_in_tx(tx, pending, &owner)?;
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
        for (index, entry) in plan.entries.iter().enumerate() {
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
            backfill::insert_mapping(&tx, design_task_id, entry, index, &task_id)?;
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

    /// Whether an approved plan exists that this execution could change. The
    /// gate resolves the actual design by the PR repository and changed path.
    pub fn project_plan_breakdown_gate_applies(&self, execution_id: &str, pr_url: &str) -> Result<bool> {
        let conn = self.connect()?;
        if !correction_enabled(&conn)? {
            return Ok(false);
        }
        backfill::ensure_applied_plans(&conn)?;
        let owner: Option<String> = conn
            .query_row(
                "SELECT work_item_id FROM work_executions WHERE id = ?1",
                [execution_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(owner) = owner else {
            return Ok(false);
        };
        Ok(populated_designs(&conn)?
            .iter()
            .any(|design| design.id != owner && design.in_repository(pr_url)))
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
