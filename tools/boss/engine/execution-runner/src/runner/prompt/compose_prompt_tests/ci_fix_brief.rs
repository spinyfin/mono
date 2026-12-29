use super::*;

#[test]
fn revision_directive_with_ci_fix_provenance_injects_ci_fragment() {
    let work_item = revision_task_with_created_via(None, "ci-fix:crm_frag_01");
    let attempt = sample_ci_attempt();
    let prompt = compose_execution_prompt(
        ExecutionPromptParams::builder()
            .review_signal_checks(|_| &[])
            .execution(&revision_execution("https://github.com/org/repo/pull/77"))
            .work_item(&work_item)
            .workspace_path(std::path::Path::new("/tmp/workspace"))
            .ci_attempt(&attempt)
            .pr_template_set(&crate::pr_template::PrTemplateSet::default())
            .build(),
    );
    assert!(
        prompt.contains("## CI remediation context"),
        "CI fragment must be injected into revision directive:\n{prompt}",
    );
    assert!(
        prompt.contains("`crm_frag_01`"),
        "CI fragment must include the attempt id:\n{prompt}",
    );
    assert!(
        prompt.contains("`ci/test`"),
        "CI fragment must render the failing check list:\n{prompt}",
    );
    assert!(
        prompt.contains("ERROR: test failed at line 42"),
        "CI fragment must include the log excerpt:\n{prompt}",
    );
    assert!(
        prompt.contains("bk build view 1329 --pipeline mypipeline"),
        "CI fragment must include pre-filled bk build view command:\n{prompt}",
    );
    assert!(
        prompt.contains("bk job log --pipeline mypipeline --build-number 1329 job-uuid-456"),
        "CI fragment must include pre-filled bk job log command:\n{prompt}",
    );
    assert!(
        prompt.contains("A revision never opens a new PR."),
        "base revision directive must still be present:\n{prompt}",
    );
    let engine_step = prompt
        .find(&format!("ci log --pr {}", attempt.pr_number))
        .unwrap_or_else(|| panic!("CI fragment must include `boss ci log`:\n{prompt}"));
    assert!(
        engine_step < prompt.find("bk build view").unwrap(),
        "`boss ci log` must precede the bk commands:\n{prompt}",
    );
}

#[test]
fn ordinary_revision_is_pointed_at_boss_ci_log_for_its_parent_pr() {
    let work_item = revision_task_with_created_via(None, "cli");
    let prompt = compose_execution_prompt(
        ExecutionPromptParams::builder()
            .review_signal_checks(|_| &[])
            .execution(&revision_execution("https://github.com/org/repo/pull/77"))
            .work_item(&work_item)
            .workspace_path(std::path::Path::new("/tmp/workspace"))
            .pr_template_set(&crate::pr_template::PrTemplateSet::default())
            .build(),
    );
    assert!(prompt.contains("ci log --pr 77"), "{prompt}");
}

#[test]
fn trunk_eviction_brief_does_not_send_the_worker_to_the_green_head_log() {
    let mut attempt = sample_ci_attempt();
    attempt.failure_kind = Some("trunk_queue_eviction".into());
    let prompt = compose_ci_remediation_fragment(&attempt, Some(true));
    assert!(
        !prompt.contains(&format!("ci log --pr {}", attempt.pr_number)),
        "{prompt}"
    );
}
