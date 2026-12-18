use super::*;

#[test]
fn ci_and_review_fixes_append_new_commits_and_flag_off_restores_rebase_first() {
    let attempt = sample_ci_attempt();
    for ci in [true, false] {
        for enabled in [true, false] {
            let execution = revision_execution(&attempt.pr_url);
            let item = revision_task_with_created_via(None, if ci { "ci-fix:repair" } else { "pr_review:findings" });
            let prompt = compose_execution_prompt(
                ExecutionPromptParams::builder()
                    .review_signal_checks(|_| &[])
                    .execution(&execution)
                    .work_item(&item)
                    .workspace_path(Path::new("/tmp/workspace"))
                    .maybe_ci_attempt(ci.then_some(&attempt))
                    .append_fix_commits(enabled)
                    .pr_template_set(&crate::pr_template::PrTemplateSet::default())
                    .build(),
            );
            assert_eq!(prompt.contains("Append-commit policy"), enabled);
            assert_eq!(prompt.contains("Start every revision by rebasing"), !enabled);
            if enabled {
                assert!(prompt.contains("jj new <published-head-sha>"));
                assert!(prompt.contains("After each push, start another new child"));
                assert!(prompt.contains("--rewrite-reason"));
                assert!(!prompt.contains("jj squash"));
                assert!(!prompt.contains("git commit --amend"));
                assert!(!prompt.contains("cheapest experiment is rebasing"));
            }
        }
    }
}

#[test]
fn conflict_revisions_record_the_unavoidable_rebase() {
    let attempt = sample_conflict_attempt();
    let execution = revision_execution(&attempt.pr_url);
    let item = revision_task_with_created_via(None, "merge-conflict:repair");
    let prompt = compose_execution_prompt(
        ExecutionPromptParams::builder()
            .review_signal_checks(|_| &[])
            .execution(&execution)
            .work_item(&item)
            .workspace_path(Path::new("/tmp/workspace"))
            .conflict_attempt(&attempt)
            .append_fix_commits(true)
            .pr_template_set(&crate::pr_template::PrTemplateSet::default())
            .build(),
    );
    assert!(prompt.contains("Start every revision by rebasing"));
    assert!(prompt.contains("Record the old/new PR heads"));
    assert!(prompt.contains("--rewrite-reason"));
}

#[test]
fn queue_ci_verification_requires_rebase_and_recorded_rewrite_justification() {
    let mut attempt = sample_ci_attempt();
    attempt.failure_kind = Some("merge_queue_rebounce".to_owned());
    let execution = revision_execution(&attempt.pr_url);
    let item = revision_task_with_created_via(None, "ci-fix:queue-verify");
    let prompt = compose_execution_prompt(
        ExecutionPromptParams::builder()
            .review_signal_checks(|_| &[])
            .execution(&execution)
            .work_item(&item)
            .workspace_path(Path::new("/tmp/workspace"))
            .ci_attempt(&attempt)
            .append_fix_commits(true)
            .pr_template_set(&crate::pr_template::PrTemplateSet::default())
            .build(),
    );
    assert!(!prompt.contains("Append-commit policy"));
    assert!(prompt.contains("Start every revision by rebasing"));
    assert!(prompt.contains("Record the old/new PR heads"));
    assert!(prompt.contains("--rewrite-reason"));
    assert!(prompt.contains("## Merge-queue CI verification"));
    assert!(!prompt.contains("### Action: append a CI fix commit"));
}

#[test]
fn resumed_main_red_wait_requires_rebase_and_recorded_rewrite_justification() {
    let attempt = sample_ci_attempt();
    let execution = revision_execution(&attempt.pr_url);
    let item = revision_task_with_created_via(None, "ci-fix:main-red-resume");
    let prompt = compose_execution_prompt(
        ExecutionPromptParams::builder()
            .review_signal_checks(|_| &[])
            .execution(&execution)
            .work_item(&item)
            .workspace_path(Path::new("/tmp/workspace"))
            .ci_attempt(&attempt)
            .append_fix_commits(true)
            .main_red_resume(true)
            .pr_template_set(&crate::pr_template::PrTemplateSet::default())
            .build(),
    );
    assert!(!prompt.contains("Append-commit policy"));
    assert!(prompt.contains("Start every revision by rebasing"));
    assert!(prompt.contains("Record the old/new PR heads"));
    assert!(prompt.contains("--rewrite-reason"));
    assert!(prompt.contains("### Action: rebase first, then fix"));
    assert!(!prompt.contains("### Action: append a CI fix commit"));
}
