use boss_protocol::ProjectPlanReviewStatus;

use super::{Populator, PopulatorSteps, WorkDb};

impl Populator {
    pub(super) fn approved_plan_allows_existing(
        db: &WorkDb,
        steps: &dyn PopulatorSteps,
        project_id: &str,
        design_task_id: Option<&str>,
    ) -> anyhow::Result<bool> {
        if !steps.approved_plan_existing_tasks_enabled() {
            return Ok(false);
        }
        let stored = match design_task_id {
            Some(id) => db.project_plan_for_design_task(id)?,
            None => db.project_plan_for_project(project_id)?,
        };
        Ok(stored.is_some_and(|record| record.review.status == ProjectPlanReviewStatus::Approved))
    }

    pub(super) fn pre_seed_task_names(tasks: &[(String, String, String)]) -> Vec<String> {
        tasks
            .iter()
            .filter(|(_, _, kind)| Self::is_pre_seed_kind(kind))
            .map(|(id, name, _)| format!("{name} ({id})"))
            .collect()
    }
}
