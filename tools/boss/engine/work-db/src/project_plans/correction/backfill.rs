//! Seed the applied-plan snapshot and entry mapping for plans materialized
//! before corrections existed, so they can be corrected too.

use anyhow::Result;
use boss_engine_planner_validation::plan_projection::{ProjectedEntry, project_entry};
use boss_protocol::{ProjectPlan, ProjectPlanEntry};
use rusqlite::{Connection, OptionalExtension, params};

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
        let mut matched = false;
        for (index, entry) in plan.entries.iter().enumerate() {
            matched |= map_entry(conn, &design_task_id, &project_id, entry, index)?;
        }
        // No task matches: the plan was never materialized.
        if matched {
            conn.execute(
                "UPDATE project_plan_proposals
                 SET applied_plan_json = plan_json, applied_at = updated_at,
                     applied_pr_url = pr_url, applied_pr_sha = pr_head_sha
                 WHERE design_task_id = ?1",
                [&design_task_id],
            )?;
        }
    }
    Ok(())
}

/// Map one entry to its task by title. The baseline is what materialization
/// wrote, so an owner's later edit still reads as an edit.
fn map_entry(
    conn: &Connection,
    design_task_id: &str,
    project_id: &str,
    entry: &ProjectPlanEntry,
    index: usize,
) -> Result<bool> {
    let found: Option<(String, String)> = conn
        .query_row(
            "SELECT id, description FROM tasks
             WHERE project_id = ?1 AND deleted_at IS NULL AND name = ?2 AND kind != 'design'
               AND id NOT IN (SELECT task_id FROM project_plan_entry_tasks)
             ORDER BY created_at, id LIMIT 1",
            params![project_id, entry.title.trim()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((task_id, _description)) = found else {
        return Ok(false);
    };
    let projected = project_entry(entry, index);
    conn.execute(
        "INSERT OR IGNORE INTO project_plan_entry_tasks
             (design_task_id, entry_key, task_id, last_engine_name, last_engine_description,
              last_engine_priority, last_engine_effort)
         VALUES (?1, ?2, ?3, ?4, ?5, 'medium', ?6)",
        params![
            design_task_id,
            mapping_key(entry),
            task_id,
            projected.name,
            projected.description,
            projected.effort.as_str(),
        ],
    )?;
    Ok(true)
}
