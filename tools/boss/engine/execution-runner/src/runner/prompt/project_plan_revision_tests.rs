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
            .pr_template_set(&crate::pr_template::PrTemplateSet::default())
            .build(),
    );
    assert!(prompt.contains("skip resubmission only for an approved, unchanged plan"));
    assert!(prompt.contains("If the plan is pending, changes-requested or missing, publish the revised document and submit the plan as above even when its entries are unchanged"));
    assert!(prompt.contains("If the plan is escalated, wait for the owner's decision before resubmitting"));
    assert!(!prompt.contains("The design task already has a stored plan."));
}

#[test]
fn follow_up_prompt_requires_an_updated_plan_when_the_correction_flag_is_on() {
    let mut execution = base_execution();
    execution.kind = ExecutionKind::ChoreImplementation;
    let work_item = chore_with_pr("https://github.com/org/repo/pull/42");
    let on = compose_execution_prompt(
        ExecutionPromptParams::builder()
            .review_signal_checks(|_| &[])
            .execution(&execution)
            .work_item(&work_item)
            .workspace_path(Path::new("/tmp/workspace"))
            .project_plan_correction(true)
            .pr_template_set(&crate::pr_template::PrTemplateSet::default())
            .build(),
    );
    assert!(on.contains("implementation breakdown of a design whose plan is already approved"));
    assert!(on.contains("The engine does not guess from similar titles"));
    let off = compose_execution_prompt(
        ExecutionPromptParams::builder()
            .review_signal_checks(|_| &[])
            .execution(&execution)
            .work_item(&work_item)
            .workspace_path(Path::new("/tmp/workspace"))
            .project_plan_correction(false)
            .pr_template_set(&crate::pr_template::PrTemplateSet::default())
            .build(),
    );
    assert!(!off.contains("implementation breakdown of a design whose plan is already approved"));
}

#[test]
fn project_plan_value_and_scope_requirements_are_always_present() {
    for (kind, work_item) in [
        (ExecutionKind::ProjectDesign, design_task()),
        (
            ExecutionKind::RevisionImplementation,
            chore_with_pr("https://github.com/org/repo/pull/42"),
        ),
    ] {
        let mut execution = base_execution();
        execution.kind = kind.clone();
        let prompt = compose_execution_prompt(
            ExecutionPromptParams::builder()
                .review_signal_checks(|_| &[])
                .execution(&execution)
                .work_item(&work_item)
                .workspace_path(Path::new("/tmp/workspace"))
                .revision_parent_is_design(kind == ExecutionKind::RevisionImplementation)
                .pr_template_set(&crate::pr_template::PrTemplateSet::default())
                .build(),
        );
        assert!(prompt.contains(super::super::design::PROJECT_PLAN_VALUE_REQUIREMENTS));
        assert_eq!(
            prompt.contains(&super::super::design::project_plan_revision_unchanged_entries()),
            kind == ExecutionKind::RevisionImplementation
        );
        if kind == ExecutionKind::ProjectDesign {
            assert!(prompt.contains(super::super::design::SCOPE_VS_ASK_SECTION_REQUIREMENT_WITH_UNREQUESTED_CHECK));
            assert!(!prompt.contains(super::super::design::SCOPE_VS_ASK_SECTION_REQUIREMENT));
        } else {
            assert!(prompt.contains(super::super::design::PROJECT_PLAN_SCOPE_REQUIREMENTS_WITH_UNREQUESTED_CHECK));
            assert!(!prompt.contains(super::super::design::PROJECT_PLAN_SCOPE_REQUIREMENTS));
        }
    }
}

#[test]
fn unrequested_scope_review_flag_restores_previous_scope_instructions() {
    for (kind, work_item) in [
        (ExecutionKind::ProjectDesign, design_task()),
        (
            ExecutionKind::RevisionImplementation,
            chore_with_pr("https://github.com/org/repo/pull/42"),
        ),
    ] {
        for unrequested_enabled in [true, false] {
            let mut execution = base_execution();
            execution.kind = kind.clone();
            let prompt = compose_execution_prompt(
                ExecutionPromptParams::builder()
                    .review_signal_checks(|_| &[])
                    .execution(&execution)
                    .work_item(&work_item)
                    .workspace_path(Path::new("/tmp/workspace"))
                    .revision_parent_is_design(kind == ExecutionKind::RevisionImplementation)
                    .project_plan_unrequested_scope_review(unrequested_enabled)
                    .pr_template_set(&crate::pr_template::PrTemplateSet::default())
                    .build(),
            );
            assert_eq!(prompt.contains("A question in the original ask"), unrequested_enabled);
            assert_eq!(
                prompt.contains(
                    "Removing something the user never asked for from an earlier draft is not a scope change"
                ),
                unrequested_enabled
            );
            assert_eq!(
                prompt.contains("removing something the user did ask for still is"),
                unrequested_enabled
            );
            assert_eq!(
                prompt.contains(
                    "Do not ask the user whether to add it, either in the questions manifest or under Risks / open questions"
                ),
                unrequested_enabled
            );
            assert_eq!(
                prompt.contains(
                    "Something the user asked for later (quoted in the doc with where they asked) is not unrequested and is not removed by this rule"
                ),
                unrequested_enabled
            );
            assert_eq!(
                prompt.contains("That later ask is not itself approval"),
                unrequested_enabled
            );
            if kind == ExecutionKind::ProjectDesign {
                assert_eq!(
                    prompt.contains(super::super::design::SCOPE_VS_ASK_SECTION_REQUIREMENT_WITH_UNREQUESTED_CHECK),
                    unrequested_enabled
                );
                assert_eq!(
                    prompt.contains(super::super::design::SCOPE_VS_ASK_SECTION_REQUIREMENT),
                    !unrequested_enabled
                );
            } else {
                assert_eq!(
                    prompt.contains(super::super::design::PROJECT_PLAN_SCOPE_REQUIREMENTS_WITH_UNREQUESTED_CHECK),
                    unrequested_enabled
                );
                assert_eq!(
                    prompt.contains(super::super::design::PROJECT_PLAN_SCOPE_REQUIREMENTS),
                    !unrequested_enabled
                );
            }
        }
    }
}
