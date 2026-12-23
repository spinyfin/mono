use boss_protocol::ProjectPlanReviewStatus;

use super::{Populator, PopulatorSteps, WorkDb};

impl Populator {
    /// Whether the stored plan may be added to existing implementation tasks:
    /// it is approved, or its design task was requested by a forced recovery.
    pub(super) fn plan_allows_existing(
        db: &WorkDb,
        steps: &dyn PopulatorSteps,
        project_id: &str,
        design_task_id: Option<&str>,
    ) -> anyhow::Result<bool> {
        let stored = match design_task_id {
            Some(id) => db.project_plan_for_design_task(id)?,
            None => db.project_plan_for_project(project_id)?,
        };
        let Some(record) = stored else {
            return Ok(false);
        };
        Ok(record.review.status == ProjectPlanReviewStatus::Approved
            || (steps.project_plan_worker_recovery_enabled()
                && db.project_plan_recovery_allows_existing(&record.design_task_id)?))
    }

    pub(super) fn pre_seed_task_names(tasks: &[(String, String, String)]) -> Vec<String> {
        tasks
            .iter()
            .filter(|(_, _, kind)| Self::is_pre_seed_kind(kind))
            .map(|(id, name, _)| format!("{name} ({id})"))
            .collect()
    }
}
