//! Storage for each work item's [`CreationTrigger`].
//!
//! One row per work item id. There is deliberately no foreign key to `tasks`,
//! so project rows can be recorded too. Both reading and writing follow the
//! `work_item_provenance` kill switch.

use std::collections::HashMap;

use boss_protocol::{CreationTrigger, TriggerDoc};
use rusqlite::{Connection, OptionalExtension, params};

use crate::schema_init::table_exists;
use crate::work_provenance::{is_enabled, to_rusqlite_error};
use crate::{Result, WorkDb, query_product, query_project};

pub(crate) const MIGRATION_ID: &str = "20261217_1200_work_item_creation_triggers";

const TABLE: &str = "work_item_creation_triggers";

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS work_item_creation_triggers (
             work_item_id TEXT PRIMARY KEY,
             kind         TEXT NOT NULL,
             trigger_json TEXT NOT NULL,
             recorded_at  TEXT NOT NULL
         );",
    )?;
    Ok(())
}

impl WorkDb {
    /// What causes the rows made by materializing planner run `planner_run_id`
    /// into `project_id`. A run whose model is `stored_plan_model` applies the
    /// project's stored plan; any other run asked the design-doc planner.
    pub fn materialization_trigger(
        &self,
        project_id: &str,
        planner_run_id: &str,
        stored_plan_model: &str,
    ) -> Result<CreationTrigger> {
        let run = self.get_planner_run(planner_run_id)?;
        let run_design_task_id = run.as_ref().and_then(|run| run.design_task_id.clone());
        // Each query below releases its connection before the next `WorkDb`
        // call, which opens its own.
        let design_doc = {
            let conn = self.connect()?;
            match query_project(&conn, project_id)? {
                Some(project) => match project.design_doc_path.clone().filter(|path| !path.is_empty()) {
                    Some(path) => Some(TriggerDoc {
                        repo_remote_url: match project.design_doc_repo_remote_url.clone() {
                            Some(url) => Some(url),
                            None => {
                                query_product(&conn, &project.product_id)?.and_then(|product| product.repo_remote_url)
                            }
                        },
                        path,
                        git_ref: project.design_doc_branch.clone(),
                    }),
                    None => None,
                },
                None => None,
            }
        };

        if run.and_then(|run| run.model).as_deref() == Some(stored_plan_model) {
            let record = match &run_design_task_id {
                Some(id) => self.project_plan_for_design_task(id)?,
                None => self.project_plan_for_project(project_id)?,
            };
            if let Some(record) = record {
                let plan_proposal_id = self
                    .connect()?
                    .query_row(
                        "SELECT proposal_id FROM project_plan_proposals WHERE design_task_id = ?1",
                        [&record.design_task_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                let approved = record.review.status == boss_protocol::ProjectPlanReviewStatus::Approved;
                if !approved {
                    return Ok(CreationTrigger::StoredDesignPlan {
                        design_task_id: record.design_task_id,
                        plan_proposal_id,
                        design_doc,
                        planner_run_id: planner_run_id.to_owned(),
                    });
                }
                return Ok(CreationTrigger::ApprovedDesignPlan {
                    design_task_id: record.design_task_id,
                    plan_proposal_id,
                    approved_by: record.review.reviewed_by,
                    approved_at: record.review.reviewed_at,
                    design_doc,
                    planner_run_id: Some(planner_run_id.to_owned()),
                });
            }
        }

        let design_task_id = match run_design_task_id {
            Some(id) => Some(id),
            None => self
                .connect()?
                .query_row(
                    "SELECT id FROM tasks
                     WHERE project_id = ?1 AND kind = 'design' AND deleted_at IS NULL
                     ORDER BY ordinal, id LIMIT 1",
                    [project_id],
                    |row| row.get(0),
                )
                .optional()?,
        };
        Ok(CreationTrigger::DesignPlanner {
            design_task_id,
            planner_run_id: Some(planner_run_id.to_owned()),
            design_doc,
        })
    }
}

/// The pull request behind a trigger, identified from its URL.
pub fn trigger_pull_request(url: &str) -> boss_protocol::TriggerPullRequest {
    boss_protocol::TriggerPullRequest {
        url: Some(url.to_owned()),
        number: crate::stored_pr_number(url),
        repo: boss_github::pr_url::repo_from_pr_url_lenient(url).map(str::to_owned),
    }
}

/// Record `trigger` inside the transaction that inserts the work item.
pub(crate) fn record_in_tx(
    conn: &Connection,
    work_item_id: &str,
    trigger: Option<&CreationTrigger>,
    recorded_at: &str,
) -> rusqlite::Result<()> {
    let Some(trigger) = trigger else {
        return Ok(());
    };
    if !table_exists(conn, TABLE).map_err(to_rusqlite_error)? || !is_enabled(conn).map_err(to_rusqlite_error)? {
        return Ok(());
    }
    conn.execute(
        "INSERT INTO work_item_creation_triggers (work_item_id, kind, trigger_json, recorded_at)
         VALUES (?1, ?2, ?3, ?4)",
        params![
            work_item_id,
            trigger.kind(),
            serde_json::to_string(trigger).map_err(|err| rusqlite::Error::ToSqlConversionFailure(err.into()))?,
            recorded_at
        ],
    )?;
    #[cfg(any(test, feature = "test-support"))]
    assert_recorded_trigger(conn, work_item_id, trigger);
    Ok(())
}

/// Check every real creation path exercised by the test suite at the shared
/// write boundary. Trigger-less legacy fixtures deliberately skip this check.
#[cfg(any(test, feature = "test-support"))]
fn assert_recorded_trigger(conn: &Connection, id: &str, trigger: &CreationTrigger) {
    let ids = serde_json::to_string(&[id]).unwrap();
    assert_eq!(load(conn, &ids).unwrap().get(id), Some(trigger));
    if let Some(mut task) = crate::query_task(conn, id).unwrap() {
        crate::work_provenance_assembler::attach_many(conn, std::slice::from_mut(&mut task), &mut []).unwrap();
        let provenance = task.provenance.expect("a newly recorded trigger must have provenance");
        assert_eq!(provenance.trigger.as_ref(), Some(trigger));
        assert!(!provenance.summary.is_empty(), "empty summary for {trigger:?}");
        assert_ne!(
            provenance.summary, "Created automatically by Boss engine",
            "creation path recorded generic provenance for {trigger:?}"
        );
    }
}

/// Swap the trigger a row was just inserted with for a more specific one, in
/// the same transaction.
pub(crate) fn replace_in_tx(conn: &Connection, work_item_id: &str, trigger: &CreationTrigger) -> rusqlite::Result<()> {
    if !table_exists(conn, TABLE).map_err(to_rusqlite_error)? || !is_enabled(conn).map_err(to_rusqlite_error)? {
        return Ok(());
    }
    conn.execute(
        "UPDATE work_item_creation_triggers SET kind = ?2, trigger_json = ?3 WHERE work_item_id = ?1",
        params![
            work_item_id,
            trigger.kind(),
            serde_json::to_string(trigger).map_err(|err| rusqlite::Error::ToSqlConversionFailure(err.into()))?,
        ],
    )?;
    Ok(())
}

/// Recorded triggers for the ids in `ids_json` (a JSON array), in one query.
/// A row this build cannot parse is skipped, so the item reads as untriggered.
pub(crate) fn load(conn: &Connection, ids_json: &str) -> Result<HashMap<String, CreationTrigger>> {
    // Read-only and open-existing connections skip migrations, so the table
    // may be absent. Board reads are held to a fixed statement count, so this
    // is detected from the preparation error rather than probed for.
    // The one-row outer loop is empty until a trigger exists, so a board with
    // none never walks its id list; otherwise each id is a primary-key probe.
    let mut out = HashMap::new();
    let prepared = conn.prepare_cached(
        "SELECT t.work_item_id, t.trigger_json
         FROM (SELECT 1 FROM work_item_creation_triggers LIMIT 1) AS recorded
         CROSS JOIN json_each(?1) AS ids
         CROSS JOIN work_item_creation_triggers AS t ON t.work_item_id = ids.value",
    );
    let mut stmt = match prepared {
        Ok(stmt) => stmt,
        Err(err) if err.to_string().contains(&format!("no such table: {TABLE}")) => return Ok(out),
        Err(err) => return Err(err.into()),
    };
    for row in stmt.query_map([ids_json], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
        let (id, json) = row?;
        match serde_json::from_str(&json) {
            Ok(trigger) => {
                out.insert(id, trigger);
            }
            Err(err) => tracing::warn!(?err, work_item_id = %id, "ignoring unreadable creation trigger"),
        }
    }
    Ok(out)
}
