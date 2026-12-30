//! Durable completion signals and the shared, serialized scheduling decision.
use super::*;

/// Project-scoped reads pin `tasks_project_idx` so `tasks_status_idx` cannot
/// take over a `status = 'done'` filter and seek every done task.
pub(crate) const POSTMORTEM_LATEST_SQL: &str = "SELECT id, status,
                        COALESCE(CAST(NULLIF(completed_at, '') AS INTEGER), CAST(created_at AS INTEGER), 0),
                        deleted_at IS NOT NULL
                 FROM tasks INDEXED BY tasks_project_idx
                 WHERE project_id = ?1 AND kind = 'design_postmortem'
                   AND (?2 OR deleted_at IS NULL)
                 ORDER BY created_at DESC, id DESC LIMIT 1";

pub(crate) const POSTMORTEM_LIVE_OPEN_SQL: &str = "SELECT id FROM tasks INDEXED BY tasks_project_idx
                 WHERE project_id = ?1 AND kind = 'design_postmortem'
                   AND deleted_at IS NULL AND status NOT IN ('done', 'archived')
                 ORDER BY created_at DESC, id DESC LIMIT 1";

pub(crate) const POSTMORTEM_OPEN_COUNT_SQL: &str = "SELECT COUNT(*) FROM tasks INDEXED BY tasks_project_idx
             WHERE project_id = ?1 AND deleted_at IS NULL
             AND kind != 'design_postmortem' AND status NOT IN ('done', 'archived')";

pub(crate) const POSTMORTEM_DONE_WORK_SQL: &str = "SELECT name, pr_url FROM tasks INDEXED BY tasks_project_idx
             WHERE project_id = ?1 AND deleted_at IS NULL
             AND kind IN ('project_task', 'investigation') AND status = 'done'
             AND CAST(NULLIF(completed_at, '') AS INTEGER) > ?2
             ORDER BY created_at, id";

/// The EXISTS the `project_postmortem_task_changed` trigger uses. Exposed so
/// the plan test can `EXPLAIN` it; `OLD.project_id` is bound as `?1`.
#[cfg(test)]
pub(crate) const POSTMORTEM_TRIGGER_DONE_EXISTS_SQL: &str = "SELECT 1 FROM tasks INDEXED BY tasks_project_idx
                WHERE project_id = ?1
                AND kind IN ('project_task', 'investigation')
                AND status = 'done' AND deleted_at IS NULL";

#[work_db_boundary::instrument]
impl WorkDb {
    pub fn has_project_postmortem_signal(&self, project_id: &str) -> Result<bool> {
        Ok(self.connect()?.query_row(
            "SELECT EXISTS(SELECT 1 FROM project_postmortem_signals WHERE project_id = ?1)",
            [project_id],
            |row| row.get(0),
        )?)
    }

    /// Start a postmortem for `boss project postmortem` / the
    /// `StartProjectPostmortem` RPC. Deleted postmortems are ignored, so the
    /// command can recover a project whose postmortem was removed.
    pub fn start_project_postmortem(&self, project_id: &str) -> Result<(Task, bool)> {
        self.start_postmortem(project_id, false)
    }

    /// Start a postmortem for the sweep. A deleted postmortem still anchors
    /// the "work completed since" cutoff, so deleting one dismisses the work
    /// it covered without blocking a later wave.
    pub fn schedule_project_postmortem(&self, project_id: &str) -> Result<(Task, bool)> {
        self.start_postmortem(project_id, true)
    }

    /// Return (postmortem, created). The immediate transaction serializes
    /// the sweep and the `StartProjectPostmortem` RPC across connections, and
    /// rechecks open work at the insertion boundary. A live, non-terminal
    /// postmortem is returned as-is; otherwise a new one needs a done
    /// `project_task`/`investigation` completed after the latest
    /// postmortem's cutoff (or any, if there has been none).
    fn start_postmortem(&self, project_id: &str, tombstones_anchor: bool) -> Result<(Task, bool)> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let project = query_project(&tx, project_id).require("project", project_id)?;
        let latest: Option<(String, String, i64, bool)> = tx
            .query_row(
                POSTMORTEM_LATEST_SQL,
                rusqlite::params![project_id, tombstones_anchor],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        let live_open: Option<String> = tx
            .query_row(POSTMORTEM_LIVE_OPEN_SQL, [project_id], |row| row.get(0))
            .optional()?;
        if let Some(id) = live_open {
            return Ok((query_task(&tx, &id).require("task", &id)?, false));
        }
        let cutoff = latest.as_ref().map(|(_, _, cutoff, _)| *cutoff);
        let open: i64 = tx.query_row(POSTMORTEM_OPEN_COUNT_SQL, [project_id], |row| row.get(0))?;
        anyhow::ensure!(open == 0, "cannot start project postmortem: {open} open task(s) remain");
        let planning: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM planner_runs WHERE project_id = ?1
             AND outcome IN ('running', 'staged'))",
            [project_id],
            |row| row.get(0),
        )?;
        anyhow::ensure!(
            !planning,
            "cannot start project postmortem: planning or staged work remains"
        );
        anyhow::ensure!(
            project.status != ProjectStatus::Archived,
            "cannot start postmortem for an archived project"
        );
        anyhow::ensure!(
            project.design_doc_path.as_deref().is_some_and(|path| !path.is_empty()),
            "cannot start project postmortem: no design doc is set"
        );
        let mut stmt = tx.prepare(POSTMORTEM_DONE_WORK_SQL)?;
        let done = stmt
            .query_map(rusqlite::params![project_id, cutoff.unwrap_or(-1)], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);
        if done.is_empty() {
            if let Some((id, _, _, false)) = &latest {
                return Ok((query_task(&tx, id).require("task", id)?, false));
            }
            anyhow::bail!(
                "cannot start project postmortem: no implementation work completed since the last postmortem"
            );
        }
        let prs = done
            .into_iter()
            .filter_map(|(name, url)| url.filter(|u| !u.is_empty()).map(|u| (name, u)))
            .collect::<Vec<_>>();
        let refs = prs
            .iter()
            .map(|(name, url)| (name.as_str(), url.as_str()))
            .collect::<Vec<_>>();
        let description = boss_engine_storage_values::postmortem_brief::compose_postmortem_brief(&project, &refs);
        let task = design_postmortem::insert_design_postmortem_in_tx(
            &tx,
            &project.product_id,
            project_id,
            &project.name,
            description,
        )?;
        tx.commit()?;
        Ok((task, true))
    }
}
