//! Seed the applied-plan snapshot and entry mapping for plans materialized
//! before corrections existed, so they can be corrected too.

use anyhow::Result;
use boss_engine_planner_validation::plan_projection::project_entry;
use boss_protocol::{ProjectPlan, ProjectPlanEntry};
use rusqlite::{Connection, params};

use super::mapping_key;

pub(super) fn backfill_applied_plans(conn: &Connection) -> Result<()> {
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
        // Only tasks this plan's own planner runs created can stand for an
        // entry. With neither such tasks nor a staged run (one whose tasks all
        // deduplicated onto existing rows), it was never materialized.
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
        for (index, entry) in plan.entries.iter().enumerate() {
            map_entry(conn, &design_task_id, &created, entry, index)?;
        }
        // An entry left unmapped is reported when a correction merges.
        conn.execute(
            "UPDATE project_plan_proposals
             SET applied_plan_json = plan_json, applied_at = updated_at,
                 applied_pr_url = pr_url, applied_pr_sha = pr_head_sha
             WHERE design_task_id = ?1",
            [&design_task_id],
        )?;
    }
    Ok(())
}

/// A task created by one of the design's planner runs.
struct Created {
    id: String,
    name: String,
    description: String,
}

fn created_tasks(conn: &Connection, design_task_id: &str, project_id: &str) -> Result<Vec<Created>> {
    let mut stmt = conn.prepare(
        "SELECT t.id, t.name, t.description FROM tasks t
         JOIN planner_runs r ON r.id = t.planner_run_id
         WHERE r.design_task_id = ?1 AND r.model = 'project_plan_proposal'
           AND t.project_id = ?2 AND t.deleted_at IS NULL",
    )?;
    let rows = stmt.query_map(params![design_task_id, project_id], |row| {
        Ok(Created {
            id: row.get(0)?,
            name: row.get(1)?,
            description: row.get(2)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// The one task matching `wanted`; `None` when there is none or several.
fn only(created: &[Created], wanted: impl Fn(&Created) -> bool) -> Option<&Created> {
    let mut matches = created.iter().filter(|task| wanted(task));
    matches.next().filter(|_| matches.next().is_none())
}

/// Map one entry to the task materialized from it: the exact name, else the
/// exact description (an owner may have renamed it). Anything ambiguous stays
/// unmapped. The baseline is what materialization wrote, so an owner's later
/// edit still reads as an edit.
fn map_entry(
    conn: &Connection,
    design_task_id: &str,
    created: &[Created],
    entry: &ProjectPlanEntry,
    index: usize,
) -> Result<()> {
    // Materialization stores the description with its effort tag lifted out.
    let mut projected = project_entry(entry, index);
    let (stored, _, _) =
        boss_engine_effort::resolve_effort_provenance_for_create(projected.description, None, None);
    projected.description = stored.trim().to_owned();
    let found = only(created, |task| task.name == entry.title.trim()).or_else(|| {
        only(created, |task| projected.description == task.description.trim())
    });
    let Some(task) = found else {
        return Ok(());
    };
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
