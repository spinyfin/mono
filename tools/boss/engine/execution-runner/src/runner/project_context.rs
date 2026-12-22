//! The project-context treatment is chosen from the launch's recorded arm.

use crate::work::{WorkDb, WorkItem};

pub(super) fn for_launch(db: &WorkDb, item: &WorkItem, slim: bool) -> anyhow::Result<Option<String>> {
    if slim
        && let WorkItem::Task(task) | WorkItem::Chore(task) = item
        && let Some(project_id) = task.project_id.as_deref()
    {
        return db.slim_project_prompt_context(project_id, &task.id).map(Some);
    }
    Ok(None)
}

pub(super) fn without_engine_notes(item: &WorkItem) -> WorkItem {
    let mut item = item.clone();
    let description = match &mut item {
        WorkItem::Task(task) | WorkItem::Chore(task) => &mut task.description,
        WorkItem::Project(project) => &mut project.description,
        WorkItem::Product(product) => &mut product.description,
    };
    *description = boss_engine_storage_values::audit_text::strip_engine_audit_lines(description);
    item
}

#[cfg(test)]
mod tests {
    use crate::feature_flags::{ExperimentArm, ExperimentArmSet};
    use crate::runner::worker_spawn::{WorkerSpawnOpts, compose_worker_spawn};
    use crate::test_support::{create_product, create_ready_chore_execution, open_db};
    use boss_protocol::{CreateProjectInput, CreateTaskInput};
    use boss_work_db_test_support::WorkDbFixtures as _;

    #[tokio::test]
    async fn launch_arm_reaches_worker_context_and_launch_record() {
        let (_dir, db) = open_db();
        let product = create_product(&db);
        let project = db
            .fixture_project(
                CreateProjectInput::builder()
                    .product_id(product.clone())
                    .name("Project context")
                    .goal("Keep the goal")
                    .description("[doc-detector] project audit")
                    .no_design_task(true)
                    .build(),
            )
            .unwrap();
        let task = db
            .fixture_task(
                CreateTaskInput::builder()
                    .product_id(product)
                    .project_id(&project.id)
                    .name("Implement")
                    .description("Human brief.\n[doc-detector] task audit")
                    .build(),
            )
            .unwrap();
        let execution = create_ready_chore_execution(&db, &task.id);
        let item = db.get_work_item(&task.id).unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let mut control = None;
        for arm in [
            None,
            Some(ExperimentArm::Control),
            Some(ExperimentArm::Treatment),
            Some(ExperimentArm::Stopped),
        ] {
            let mut arms = ExperimentArmSet::new();
            if let Some(arm) = arm {
                arms.insert(crate::feature_flags::CONTAINING_PROJECT_SLIM_EXPERIMENT, arm);
            }
            let result = compose_worker_spawn(
                &db,
                "worker",
                &execution,
                &item,
                workspace.path(),
                None,
                WorkerSpawnOpts::builder()
                    .review_signal_checks(|_| &[])
                    .experiment_arms(arms.clone())
                    .build(),
            )
            .await
            .unwrap();
            assert_eq!(
                result.spawn_config.experiment_arms.as_deref(),
                Some(arms.encode().as_str())
            );
            if let Some(arm) = arm {
                let expected = match arm {
                    ExperimentArm::Treatment => crate::work::TreatmentApplication::applied(Some("prompt")),
                    ExperimentArm::Control => crate::work::TreatmentApplication::not_applied("control"),
                    ExperimentArm::Stopped => crate::work::TreatmentApplication::not_applied("stopped"),
                    _ => unreachable!(),
                };
                assert_eq!(
                    result.applications[crate::feature_flags::CONTAINING_PROJECT_SLIM_EXPERIMENT],
                    expected
                );
            }
            if arm == Some(ExperimentArm::Treatment) {
                assert!(result.prompt_text.contains("#### Containing project"));
                assert!(result.prompt_text.contains("- Goal: Keep the goal"));
                assert!(result.prompt_text.contains("0 other items in this project"));
                assert!(result.prompt_text.contains("Human brief."));
                assert!(!result.prompt_text.contains("[doc-detector]"));
                assert!(!result.prompt_text.contains("- parent project:"));
            } else if let Some(control) = &control {
                assert_eq!(&result.prompt_text, control);
            } else {
                assert!(result.prompt_text.contains("- parent project: `Project context`"));
                assert!(result.prompt_text.contains("[doc-detector] task audit"));
                control = Some(result.prompt_text);
            }
        }
    }
}
