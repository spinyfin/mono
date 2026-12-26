//! Requested recovery for projects whose designs have no submitted plan.

use super::*;

/// The design task that owns a project's plan recovery.
#[derive(Debug)]
pub struct ProjectPlanRecovery {
    pub task: Task,
    /// What has to happen before a worker runs for `task`, phrased to follow
    /// "until you". `None` when a worker is running or will be scheduled.
    pub hold: Option<String>,
}

/// Metadata key recording that `task_id`'s plan was requested on top of
/// existing implementation tasks.
fn additive_key(task_id: &str) -> String {
    format!("project_plan_recovery_additive:{task_id}")
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Reuse an unfinished design, or seed a fresh design worker for a finished
    /// project. An immediate transaction makes repeated requests safe.
    /// `allow_existing` records that the recovered plan may be added to the
    /// project's existing tasks, so the design merge does not refuse it.
    /// Returns None if a plan arrived before the request acquired the lock.
    pub fn request_project_plan_worker(
        &self,
        project_id: &str,
        allow_existing: bool,
    ) -> Result<Option<ProjectPlanRecovery>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let project = query_project(&tx, project_id).require("project", project_id)?;
        anyhow::ensure!(
            project.status != ProjectStatus::Archived,
            "cannot plan an archived project"
        );
        let has_plan: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM project_plan_proposals WHERE design_task_id IN
             (SELECT id FROM tasks WHERE project_id = ?1 AND kind = 'design' AND deleted_at IS NULL))",
            [project_id],
            |row| row.get(0),
        )?;
        if has_plan {
            return Ok(None);
        }
        let open_design: Option<String> = tx
            .query_row(
                "SELECT id FROM tasks WHERE project_id = ?1 AND kind = 'design'
             AND deleted_at IS NULL AND status NOT IN ('done', 'archived')
             ORDER BY created_at DESC, id DESC LIMIT 1",
                [project_id],
                |row| row.get(0),
            )
            .optional()?;
        let mut pending = PendingEvents::new();
        let task = match open_design {
            Some(id) => query_task(&tx, &id).require("task", &id)?,
            None => {
                let description = format!(
                    "Prepare a validated implementation plan for {}. Read the existing design document {} \
                     and inspect the repository and current project tasks. Reuse existing work instead of duplicating it. \
                     Submit the plan with `boss propose project-plan`; do not create implementation tasks directly. \
                     Update the design document as needed and publish a design PR so the submitted plan follows normal review and materialisation.\n\nProject goal: {}",
                    project.name,
                    project.design_doc_path.as_deref().unwrap_or("(no document recorded)"),
                    project.goal,
                );
                let task = crate::attentions::insert_seeded_design_task_in_tx(
                    &tx,
                    &project.product_id,
                    project_id,
                    &format!("Design plan for {}", project.name),
                    &description,
                    (
                        CREATED_VIA_PLAN_RECOVERY,
                        LAST_STATUS_ACTOR_HUMAN,
                        Some("project_plan_recovery"),
                    ),
                    boss_protocol::CreationTrigger::ProjectPlanRecovery {
                        project_id: project_id.to_owned(),
                    },
                )?;
                stage_task_board_change(&mut pending, &tx, &task.id)?;
                task
            }
        };
        if allow_existing {
            tx.execute(
                "INSERT OR REPLACE INTO metadata (key, value) VALUES (?1, 'true')",
                [additive_key(&task.id)],
            )?;
        }
        let hold = recovery_hold(&tx, &task)?;
        commit_and_publish(tx, pending, &self.event_bus)?;
        Ok(Some(ProjectPlanRecovery { task, hold }))
    }

    /// Whether plan recovery was requested for this design task on top of
    /// existing implementation tasks.
    pub fn project_plan_recovery_allows_existing(&self, design_task_id: &str) -> Result<bool> {
        Ok(self.connect()?.query_row(
            "SELECT EXISTS(SELECT 1 FROM metadata WHERE key = ?1)",
            [additive_key(design_task_id)],
            |row| row.get(0),
        )?)
    }
}

/// Why no worker will run for `task` without someone acting, if so.
fn recovery_hold(conn: &Connection, task: &Task) -> Result<Option<String>> {
    let id = task.id.as_str();
    let hold = if task.status == TaskStatus::InReview {
        Some("merge its open design PR and run `boss project plan` again".to_owned())
    } else if task.is_parked() || !crate::parking::upkeep_eligible(conn, id)? {
        Some("un-park it".to_owned())
    } else if crate::exec_status_helpers::work_item_is_human_driven(conn, id)? {
        Some("hand it back to a worker (it is marked human-driven)".to_owned())
    } else if crate::exec_status_helpers::work_item_is_deferred(conn, id)? {
        Some("approve it (it is deferred)".to_owned())
    } else if !task.autostart && task.status == TaskStatus::Todo {
        Some("start it (autostart is off)".to_owned())
    } else if !crate::exec_status_helpers::task_accepts_execution(task)
        || crate::dispatch_helpers::positioning_hold_active(conn, id)?
    {
        let reason = task.blocked_reason.as_deref().unwrap_or("see the task");
        Some(format!("unblock it ({reason})"))
    } else if let prereqs = crate::work_dependencies::gating_prereqs_for(conn, id)?
        && !prereqs.is_empty()
    {
        Some(format!("finish its prerequisites ({})", prereqs.join(", ")))
    } else if let Some(earlier) = crate::queued_wait::project_order_head(conn, task)? {
        Some(format!("finish the earlier project task {earlier}"))
    } else if crate::dispatch_admission::work_item_is_deliberately_parked(conn, id)?
        || (task.status == TaskStatus::Active
            && query_latest_execution_for_work_item(conn, id)?.is_none_or(|execution| execution.status.is_terminal()))
    {
        Some("start it again (drag the card to Doing or run `bossctl work start`)".to_owned())
    } else {
        None
    };
    Ok(hold)
}
