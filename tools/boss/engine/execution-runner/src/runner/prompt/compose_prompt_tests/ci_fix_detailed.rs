//! Treated CI-fix brief: detailed failure section vs today's control excerpt.

use super::*;

fn treated_prompt(attempt: &crate::work::CiRemediation) -> String {
    let work_item = revision_task_with_created_via(None, "ci-fix:crm_frag_01");
    compose_execution_prompt(
        ExecutionPromptParams::builder()
            .review_signal_checks(|_| &[])
            .execution(&revision_execution("https://github.com/org/repo/pull/77"))
            .work_item(&work_item)
            .workspace_path(std::path::Path::new("/tmp/workspace"))
            .ci_attempt(attempt)
            .ci_fix_detailed_brief(true)
            .pr_template_set(&crate::pr_template::PrTemplateSet::default())
            .build(),
    )
}

fn ok_detail_json() -> String {
    crate::ci_log_reader::FailureDetail {
        ok: true,
        reason: None,
        jobs: vec![crate::ci_log_reader::JobDetail {
            name: "buildkite/flunge-ci".into(),
            conclusion: "FAILURE".into(),
            url: "https://buildkite.com/flunge/mono/builds/42".into(),
            job_id: Some("job-1".into()),
            provider: "buildkite".into(),
            agent: Some("bk-agent-7".into()),
            os: Some("macos".into()),
            targets: vec![crate::ci_log_reader::TargetDetail {
                label: "//tools/boss/engine/core:memory_budget_test".into(),
                status: "FAIL".into(),
                error: Some(
                    "FAIL: //tools/boss/engine/core:memory_budget_test (Exit 1)\nassertion failed: rss < budget".into(),
                ),
            }],
            log_tail: None,
            context: Default::default(),
        }],
        recent_same_target: vec![crate::ci_log_reader::RecentTargetFailure {
            label: "//tools/boss/engine/core:memory_budget_test".into(),
            url: "https://buildkite.com/flunge/mono/builds/40".into(),
            branch: "main".into(),
        }],
        target_history: Some(crate::ci_log_reader::TargetHistoryStatus::Found),
    }
    .to_json()
}

#[test]
fn treated_ci_fix_brief_renders_jobs_targets_and_guardrails() {
    let mut attempt = sample_ci_attempt();
    attempt.failure_detail = Some(ok_detail_json());
    let prompt = treated_prompt(&attempt);
    for required in [
        "### Detailed failure",
        "`buildkite/flunge-ci`",
        "https://buildkite.com/flunge/mono/builds/42",
        "host/agent: `bk-agent-7`",
        "OS: `macos`",
        "`//tools/boss/engine/core:memory_budget_test` **FAIL**",
        "assertion failed: rss < budget",
        "### Guardrails",
        "Do not raise budgets, thresholds or timeouts",
        "stop and report the evidence",
        "The gathered failure detail is in **Detailed failure** above",
        "failed on `main`",
        "https://buildkite.com/flunge/mono/builds/40",
    ] {
        assert!(prompt.contains(required), "missing {required}:\n{prompt}");
    }
    assert!(
        !prompt.contains("ERROR: test failed at line 42"),
        "treated brief must not dump the control 100-line tail:\n{prompt}",
    );
    assert!(
        prompt.contains("### Failing required checks"),
        "treated brief retains the complete check list:\n{prompt}",
    );
    assert!(
        prompt.contains("A revision never opens a new PR."),
        "playbook spine must remain:\n{prompt}",
    );
    for hidden in ["treatment", "control arm", "ci_fix_detailed_brief"] {
        assert!(!prompt.contains(hidden), "prompt must not name {hidden}:\n{prompt}",);
    }
}

#[test]
fn treated_queue_ci_reproduces_named_targets_without_whole_job_sweeps() {
    let mut attempt = sample_ci_attempt();
    attempt.failure_kind = Some("merge_queue_rebounce".into());
    attempt.failure_detail = Some(ok_detail_json());
    let prompt = treated_prompt(&attempt);
    assert!(prompt.contains("### Detailed failure"));
    assert!(prompt.contains("reproduce only the failing targets named in Detailed failure"));
    assert!(!prompt.contains("A fast whole-job failure requires"));
    assert!(!prompt.contains("a fast whole-job failure requires"));
}

#[test]
fn treated_ci_fix_brief_reports_collection_failure() {
    for reason in [
        "log_fetch_failed",
        "host_fetch_failed",
        "gather_timeout",
        "not_gathered_on_path",
    ] {
        let mut attempt = sample_ci_attempt();
        attempt.failure_detail = Some(format!(r#"{{"ok":false,"reason":"{reason}"}}"#));
        let prompt = treated_prompt(&attempt);
        assert!(
            prompt.contains("### Failing required checks"),
            "fallback must keep today's check list:\n{prompt}",
        );
        assert!(
            prompt.contains(reason),
            "collection failure reason must be visible:\n{prompt}",
        );
        assert!(
            prompt.contains("CI log collection incomplete"),
            "collection failure must be explicit:\n{prompt}",
        );
    }
}

#[test]
fn untreated_ci_fix_brief_keeps_control_even_when_detail_json_is_present() {
    let mut attempt = sample_ci_attempt();
    attempt.failure_detail = Some(ok_detail_json());
    let work_item = revision_task_with_created_via(None, "ci-fix:crm_frag_01");
    let prompt = compose_execution_prompt(
        ExecutionPromptParams::builder()
            .review_signal_checks(|_| &[])
            .execution(&revision_execution("https://github.com/org/repo/pull/77"))
            .work_item(&work_item)
            .workspace_path(std::path::Path::new("/tmp/workspace"))
            .ci_attempt(&attempt)
            .ci_fix_detailed_brief(false)
            .pr_template_set(&crate::pr_template::PrTemplateSet::default())
            .build(),
    );
    assert!(prompt.contains("### Failing required checks"));
    assert!(prompt.contains("ERROR: test failed at line 42"));
    assert!(!prompt.contains("### Detailed failure"));
    assert!(!prompt.contains("### Guardrails"));
}

#[test]
fn treated_retry_launch_renders_the_minted_snapshot_and_ignores_a_later_log_tail() {
    let mut attempt = sample_ci_attempt();
    attempt.failure_detail = Some(ok_detail_json());
    attempt.log_excerpt = Some("RETRY FETCHED LOG that must not replace mint evidence".into());
    let first = treated_prompt(&attempt);
    attempt.log_excerpt = Some("second retry fetched a different tail".into());
    let second = treated_prompt(&attempt);
    assert_eq!(
        first, second,
        "launch rendering must not refetch or rewrite mint evidence"
    );
    assert!(first.contains("memory_budget_test"));
    assert!(first.contains("failed on `main`"));
    assert!(!first.contains("RETRY FETCHED LOG"));
    assert!(!first.contains("second retry"));
}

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
    // Must contain the CI remediation section header.
    assert!(
        prompt.contains("## CI remediation context"),
        "CI fragment must be injected into revision directive:\n{prompt}",
    );
    // Must embed the attempt id.
    assert!(
        prompt.contains("`crm_frag_01`"),
        "CI fragment must include the attempt id:\n{prompt}",
    );
    // Must embed the failing check name.
    assert!(
        prompt.contains("`ci/test`"),
        "CI fragment must render the failing check list:\n{prompt}",
    );
    // Must embed the log excerpt.
    assert!(
        prompt.contains("ERROR: test failed at line 42"),
        "CI fragment must include the log excerpt:\n{prompt}",
    );
    // Must contain the pre-filled bk commands block.
    assert!(
        prompt.contains("bk build view 1329 --pipeline mypipeline"),
        "CI fragment must include pre-filled bk build view command:\n{prompt}",
    );
    assert!(
        prompt.contains("bk job log --pipeline mypipeline --build-number 1329 job-uuid-456"),
        "CI fragment must include pre-filled bk job log command:\n{prompt}",
    );
    // Must still contain the base revision directive spine.
    assert!(
        prompt.contains("A revision never opens a new PR."),
        "base revision directive must still be present:\n{prompt}",
    );
}
