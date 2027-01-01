//! Seed the applied-plan snapshot and entry mapping for plans materialized
//! before corrections existed, so they can be corrected too.
//!
//! Identity comes from the design's own planner runs (creation order when the
//! counts match, otherwise the exact name or exact stored description). Other
//! tasks in the project are ignored, even when they share a title. An entry
//! that cannot be identified stays unmapped and is reported when a correction
//! merges.

use std::collections::HashSet;

use anyhow::Result;
use boss_engine_planner_validation::plan_projection::project_entry;
use boss_protocol::{ProjectPlan, ProjectPlanEntry};
use rusqlite::{Connection, params};

use super::mapping_key;

/// Fill `applied_plan_json` and entry mappings for already-materialized plans
/// that predate corrections. Safe to call from the migration and again on the
/// first correction: rows that already have a snapshot are left alone.
pub(super) fn ensure_applied_plans(conn: &Connection) -> Result<()> {
    let rows: Vec<(String, String, String)> = {
        let mut stmt = conn.prepare(
            "SELECT p.design_task_id, t.project_id, p.plan_json
             FROM project_plan_proposals p
             JOIN tasks t ON t.id = p.design_task_id
             WHERE p.applied_plan_json IS NULL AND t.project_id IS NOT NULL
               AND EXISTS (SELECT 1 FROM planner_runs r
                           WHERE r.design_task_id = p.design_task_id AND r.model = 'project_plan_proposal')",
        )?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    for (design_task_id, project_id, plan_json) in rows {
        let Ok(plan) = serde_json::from_str::<ProjectPlan>(&plan_json) else {
            continue;
        };
        let created = created_tasks(conn, &design_task_id, &project_id)?;
        let staged: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM planner_runs WHERE design_task_id = ?1
                 AND model = 'project_plan_proposal' AND outcome = ?2)",
            params![design_task_id, boss_protocol::PLANNER_OUTCOME_STAGED],
            |row| row.get(0),
        )?;
        if created.is_empty() && !staged {
            continue;
        }
        map_materialized_entries(conn, &design_task_id, &created, &plan)?;
        conn.execute(
            "UPDATE project_plan_proposals
             SET applied_plan_json = plan_json, applied_at = updated_at,
                 applied_pr_url = pr_url, applied_pr_sha = pr_head_sha
             WHERE design_task_id = ?1 AND applied_plan_json IS NULL",
            [&design_task_id],
        )?;
    }
    Ok(())
}

/// Bind each entry to the task the planner run created for it. Already-mapped
/// keys are left alone.
pub(super) fn map_materialized_entries(
    conn: &Connection,
    design_task_id: &str,
    created: &[Created],
    plan: &ProjectPlan,
) -> Result<()> {
    let mut used: HashSet<String> = mapped_task_ids(conn, design_task_id)?;
    if created.len() == plan.entries.len() && created.iter().all(|task| !used.contains(&task.id)) {
        for (index, (entry, task)) in plan.entries.iter().zip(created).enumerate() {
            insert_mapping(conn, design_task_id, entry, index, task)?;
        }
        return Ok(());
    }
    for (index, entry) in plan.entries.iter().enumerate() {
        if mapped_key(conn, design_task_id, &mapping_key(entry))? {
            continue;
        }
        let description = projected_description(entry, index);
        let Some(task) = unique(created, &used, |task| task.name == entry.title.trim()).or_else(|| {
            unique(created, &used, |task| description == task.description)
        }) else {
            continue;
        };
        used.insert(task.id.clone());
        insert_mapping(conn, design_task_id, entry, index, task)?;
    }
    Ok(())
}

/// A task created by one of the design's planner runs.
pub(super) struct Created {
    pub id: String,
    name: String,
    description: String,
    rowid: i64,
}

pub(super) fn created_tasks(conn: &Connection, design_task_id: &str, project_id: &str) -> Result<Vec<Created>> {
    let mut created = Vec::new();
    let mut seen = HashSet::new();
    let mut push = |task: Created| {
        if seen.insert(task.id.clone()) {
            created.push(task);
        }
    };
    {
        let mut stmt = conn.prepare(
            "SELECT t.id, t.name, t.description, t.rowid FROM tasks t
             JOIN planner_runs r ON r.id = t.planner_run_id
             WHERE r.design_task_id = ?1 AND r.model = 'project_plan_proposal'
               AND t.project_id = ?2 AND t.deleted_at IS NULL
             ORDER BY t.rowid",
        )?;
        let rows = stmt.query_map(params![design_task_id, project_id], created_row)?;
        for task in rows {
            push(task?);
        }
    }
    if crate::schema_init::table_exists(conn, "work_item_creation_triggers")? {
        let mut stmt = conn.prepare(
            "SELECT t.id, t.name, t.description, t.rowid FROM tasks t
             JOIN work_item_creation_triggers c ON c.work_item_id = t.id
             WHERE t.project_id = ?2 AND t.deleted_at IS NULL
               AND c.kind IN ('approved_design_plan', 'stored_design_plan')
               AND json_extract(c.trigger_json, '$.design_task_id') = ?1
             ORDER BY t.rowid",
        )?;
        let rows = stmt.query_map(params![design_task_id, project_id], created_row)?;
        for task in rows {
            push(task?);
        }
    }
    created.sort_by_key(|task| task.rowid);
    Ok(created)
}

fn created_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Created> {
    Ok(Created {
        id: row.get(0)?,
        name: row.get(1)?,
        description: row.get(2)?,
        rowid: row.get(3)?,
    })
}

fn mapped_task_ids(conn: &Connection, design_task_id: &str) -> Result<HashSet<String>> {
    let mut stmt = conn.prepare("SELECT task_id FROM project_plan_entry_tasks WHERE design_task_id = ?1")?;
    let rows = stmt.query_map([design_task_id], |row| row.get(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn mapped_key(conn: &Connection, design_task_id: &str, key: &str) -> Result<bool> {
    let found: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM project_plan_entry_tasks
             WHERE design_task_id = ?1 AND entry_key = ?2)",
        params![design_task_id, key],
        |row| row.get(0),
    )?;
    Ok(found)
}

fn unique<'a>(
    created: &'a [Created],
    used: &HashSet<String>,
    wanted: impl Fn(&Created) -> bool,
) -> Option<&'a Created> {
    let mut matches = created.iter().filter(|task| !used.contains(&task.id) && wanted(task));
    matches.next().filter(|_| matches.next().is_none())
}

fn projected_description(entry: &ProjectPlanEntry, index: usize) -> String {
    let projected = project_entry(entry, index);
    let (stored, _, _) =
        boss_engine_effort::resolve_effort_provenance_for_create(projected.description, None, None);
    stored.trim().to_owned()
}

fn insert_mapping(
    conn: &Connection,
    design_task_id: &str,
    entry: &ProjectPlanEntry,
    index: usize,
    task: &Created,
) -> Result<()> {
    let mut projected = project_entry(entry, index);
    let (stored, _, _) =
        boss_engine_effort::resolve_effort_provenance_for_create(projected.description, None, None);
    projected.description = stored.trim().to_owned();
    conn.execute(
        "INSERT OR IGNORE INTO project_plan_entry_tasks
             (design_task_id, entry_key, task_id, last_engine_name, last_engine_description,
              last_engine_priority, last_engine_effort)
         VALUES (?1, ?2, ?3, ?4, ?5, 'medium', ?6)",
        params![
            design_task_id,
            mapping_key(entry),
            task.id,
            projected.name.trim(),
            projected.description,
            projected.effort.as_str(),
        ],
    )?;
    Ok(())
}
