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

fn brief_prompt(attempt: &crate::work::CiRemediation) -> String {
    let work_item = revision_task_with_created_via(None, "ci-fix:crm_frag_01");
    compose_execution_prompt(
        ExecutionPromptParams::builder()
            .review_signal_checks(|_| &[])
            .execution(&revision_execution("https://github.com/org/repo/pull/77"))
            .work_item(&work_item)
            .workspace_path(std::path::Path::new("/tmp/workspace"))
            .ci_attempt(attempt)
            .pr_template_set(&crate::pr_template::PrTemplateSet::default())
            .build(),
    )
}

#[test]
fn durable_flake_brief_requires_a_real_fix_and_names_the_test() {
    let mut attempt = sample_ci_attempt();
    attempt.failed_checks = r#"[{"name":"flaky-changed-test: //example:race_test","conclusion":"FAILURE","target_url":"https://buildkite.com/org/repo/builds/7","provider":"buildkite"}]"#.into();
    let prompt = brief_prompt(&attempt);
    assert!(prompt.contains("//example:race_test"));
    assert!(prompt.contains("Re-running the same commit cannot help"));
    assert!(prompt.contains("An empty commit or weakening the check is not a fix"));
    assert!(prompt.contains("already fixed on `main`"));
    attempt.failed_checks = attempt.failed_checks.replace("FAILURE", "ERROR");
    assert!(!brief_prompt(&attempt).contains("### A new commit is required"));
}

#[test]
fn disabled_retry_repair_switch_omits_durable_flake_instruction() {
    let mut attempt = sample_ci_attempt();
    attempt.failed_checks = r#"[{"name":"flaky-changed-test: //example:race_test","conclusion":"FAILURE"}]"#.into();
    let work_item = revision_task_with_created_via(None, "ci-fix:crm_frag_01");
    let prompt = compose_execution_prompt(
        ExecutionPromptParams::builder()
            .review_signal_checks(|_| &[])
            .execution(&revision_execution("https://github.com/org/repo/pull/77"))
            .work_item(&work_item)
            .workspace_path(std::path::Path::new("/tmp/workspace"))
            .ci_attempt(&attempt)
            .ci_retry_requires_repair(false)
            .pr_template_set(&crate::pr_template::PrTemplateSet::default())
            .build(),
    );
    assert!(!prompt.contains("### A new commit is required"));
    assert!(!prompt.contains("Re-running the same commit cannot help"));
}

#[test]
fn excerpt_of_failing_tests_is_not_introduced_as_a_log_tail() {
    let mut attempt = sample_ci_attempt();
    attempt.log_excerpt = Some(format!(
        "{}\n\ntest tests::sums ... FAILED",
        crate::ci_log_reader::FAILING_TESTS_HEADING
    ));

    let prompt = brief_prompt(&attempt);

    assert!(prompt.contains("test tests::sums ... FAILED"), "{prompt}");
    assert!(prompt.contains("The engine read the full logs"), "{prompt}");
    assert!(!prompt.contains("(failing job tail)"), "{prompt}");
}

#[test]
fn ci_fix_brief_stays_short_when_a_row_has_historical_failure_detail() {
    let mut attempt = sample_ci_attempt();
    attempt.failure_detail = Some(
        r#"{"ok":true,"jobs":[{"name":"buildkite/stored-job","conclusion":"FAILURE","url":"https://buildkite.com/org/pipe/builds/42","provider":"buildkite","log_tail":"stored detail tail"}]}"#
            .into(),
    );
    let prompt = brief_prompt(&attempt);
    assert!(prompt.contains("### Failing required checks"));
    assert!(prompt.contains("ERROR: test failed at line 42"));
    assert!(!prompt.contains("### Detailed failure"));
    assert!(!prompt.contains("### Guardrails"));
    assert!(!prompt.contains("stored detail tail"));
    assert!(!prompt.contains("buildkite/stored-job"));
}
