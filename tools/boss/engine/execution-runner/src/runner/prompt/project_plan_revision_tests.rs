use super::*;

#[test]
fn design_revision_prompt_requires_resubmission_of_unapproved_or_missing_plans() {
    let mut execution = base_execution();
    execution.kind = ExecutionKind::RevisionImplementation;
    let work_item = chore_with_pr("https://github.com/org/repo/pull/42");
    let prompt = compose_execution_prompt(
        ExecutionPromptParams::builder()
            .review_signal_checks(|_| &[])
            .execution(&execution)
            .work_item(&work_item)
            .workspace_path(Path::new("/tmp/workspace"))
            .revision_parent_is_design(true)
            .project_plan_keep_approved_entries(true)
            .pr_template_set(&crate::pr_template::PrTemplateSet::default())
            .build(),
    );
    assert!(prompt.contains("skip resubmission only for an approved, unchanged plan"));
    assert!(prompt.contains("If the plan is pending, changes-requested or missing, publish the revised document and submit the plan as above even when its entries are unchanged"));
    assert!(prompt.contains("If the plan is escalated, wait for the owner's decision before resubmitting"));
    assert!(!prompt.contains("The design task already has a stored plan."));
}

#[test]
fn project_plan_value_requirements_follow_the_kill_switch() {
    for (kind, work_item) in [
        (ExecutionKind::ProjectDesign, design_task()),
        (
            ExecutionKind::RevisionImplementation,
            chore_with_pr("https://github.com/org/repo/pull/42"),
        ),
    ] {
        for enabled in [true, false] {
            let mut execution = base_execution();
            execution.kind = kind.clone();
            let prompt = compose_execution_prompt(
                ExecutionPromptParams::builder()
                    .review_signal_checks(|_| &[])
                    .execution(&execution)
                    .work_item(&work_item)
                    .workspace_path(Path::new("/tmp/workspace"))
                    .revision_parent_is_design(kind == ExecutionKind::RevisionImplementation)
                    .project_plan_value_review(enabled)
                    .project_plan_scope_review(enabled)
                    .project_plan_keep_approved_entries(enabled)
                    .pr_template_set(&crate::pr_template::PrTemplateSet::default())
                    .build(),
            );
            assert_eq!(
                prompt.contains(super::super::design::PROJECT_PLAN_VALUE_REQUIREMENTS),
                enabled
            );
            assert_eq!(
                prompt.contains(&super::super::design::project_plan_revision_unchanged_entries()),
                enabled && kind == ExecutionKind::RevisionImplementation
            );
            if kind == ExecutionKind::ProjectDesign {
                assert_eq!(
                    prompt.contains(super::super::design::SCOPE_VS_ASK_SECTION_REQUIREMENT),
                    enabled
                );
            } else {
                assert_eq!(
                    prompt.contains(super::super::design::PROJECT_PLAN_SCOPE_REQUIREMENTS),
                    enabled
                );
            }
        }
    }
}
