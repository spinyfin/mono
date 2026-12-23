//! Manual recovery for projects whose designs have no submitted plan.

use super::*;

#[work_db_boundary::instrument]
impl WorkDb {
    /// Reuse an unfinished design, or seed a fresh design worker for a finished
    /// project. An immediate transaction makes repeated operator requests safe.
    /// Returns None if a plan arrived before the request acquired the lock.
    pub fn request_project_plan_worker(&self, project_id: &str) -> Result<Option<Task>> {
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
        if let Some(id) = open_design {
            return Ok(Some(query_task(&tx, &id).require("task", &id)?));
        }
        let description = format!(
            "Prepare a validated implementation plan for {}. Read the existing design document {} \
             and inspect the repository and current project tasks. Reuse existing work instead of duplicating it. \
             Submit the plan with `boss propose project-plan`; do not create implementation tasks directly. \
             Update the design document as needed and publish a design PR so the submitted plan follows normal review and materialisation.\n\nProject goal: {}",
            project.name,
            project.design_doc_path.as_deref().unwrap_or("(no document recorded)"),
            project.goal,
        );
        let task = insert_design_task_for_project_in_tx(
            &tx,
            project_id,
            &CreateProjectInput::builder()
                .product_id(&project.product_id)
                .name(format!("plan for {}", project.name))
                .build(),
            &description,
            LAST_STATUS_ACTOR_HUMAN,
            Some("project_plan_recovery"),
        )?;
        let mut pending = PendingEvents::new();
        stage_task_board_change(&mut pending, &tx, &task.id)?;
        commit_and_publish(tx, pending, &self.event_bus)?;
        Ok(Some(task))
    }
}
