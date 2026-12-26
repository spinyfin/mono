//! Treated CI-fix brief: detailed failure section vs today's control excerpt.

use super::*;

#[test]
fn durable_flake_brief_requires_a_real_fix_and_names_the_test() {
    let mut attempt = sample_ci_attempt();
    attempt.failed_checks = r#"[{"name":"flaky-changed-test: //example:race_test","conclusion":"FAILURE","target_url":"https://buildkite.com/org/repo/builds/7","provider":"buildkite"}]"#.into();
    let prompt = treated_prompt(&attempt);
    assert!(prompt.contains("//example:race_test"));
    assert!(prompt.contains("Re-running the same commit cannot help"));
    assert!(prompt.contains("An empty commit or weakening the check is not a fix"));
    assert!(prompt.contains("already fixed on `main`"));
    attempt.failed_checks = attempt.failed_checks.replace("FAILURE", "ERROR");
    assert!(!treated_prompt(&attempt).contains("### A new commit is required"));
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

fn treated_prompt_with_bazel(attempt: &crate::work::CiRemediation, bazel_workspace: Option<bool>) -> String {
    let work_item = revision_task_with_created_via(None, "ci-fix:crm_frag_01");
    compose_execution_prompt(
        ExecutionPromptParams::builder()
            .review_signal_checks(|_| &[])
            .execution(&revision_execution("https://github.com/org/repo/pull/77"))
            .work_item(&work_item)
            .workspace_path(std::path::Path::new("/tmp/workspace"))
            .maybe_bazel_workspace(bazel_workspace)
            .ci_attempt(attempt)
            .ci_fix_detailed_brief(true)
            .pr_template_set(&crate::pr_template::PrTemplateSet::default())
            .build(),
    )
}

fn treated_prompt(attempt: &crate::work::CiRemediation) -> String {
    treated_prompt_with_bazel(attempt, None)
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
fn excerpt_of_failing_tests_is_not_introduced_as_a_log_tail() {
    let mut attempt = sample_ci_attempt();
    attempt.failure_detail = None;
    attempt.log_excerpt = Some(format!(
        "{}\n\ntest tests::sums ... FAILED",
        crate::ci_log_reader::FAILING_TESTS_HEADING
    ));

    let prompt = treated_prompt(&attempt);

    assert!(prompt.contains("test tests::sums ... FAILED"), "{prompt}");
    assert!(prompt.contains("The engine read the full logs"), "{prompt}");
    assert!(!prompt.contains("(failing job tail)"), "{prompt}");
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
fn treated_queue_ci_keeps_job_specific_step3_for_non_bazel_contract_and_empty_snapshot() {
    // 1. Non-Bazel workspace (Some(false)) must never get the Bazel-only step 3.
    let mut non_bazel = sample_ci_attempt();
    non_bazel.failure_kind = Some("merge_queue_rebounce".into());
    non_bazel.failure_detail = Some(ok_detail_json());
    let prompt = treated_prompt_with_bazel(&non_bazel, Some(false));
    assert!(prompt.contains("### Detailed failure"));
    assert!(
        prompt.contains("re-run each failing job's own documented invocation in full"),
        "non-Bazel workspace must keep non-Bazel step 3:\n{prompt}"
    );
    assert!(
        !prompt.contains("reproduce only the failing targets named in Detailed failure"),
        "non-Bazel workspace must not use Bazel-only narrow step 3:\n{prompt}"
    );

    // 2. A job with a declared BOSS_CI_VERIFICATION.json contract must keep the
    //    per-build-system step 3 requiring its contract commands.
    let mut contract = sample_ci_attempt();
    contract.failure_kind = Some("merge_queue_rebounce".into());
    contract.failed_checks = serde_json::json!([{
        "name": "buildkite/web",
        "conclusion": "FAILURE",
        "target_url": "https://buildkite.com/org/pipe/builds/42#job-1",
        "provider": "buildkite",
        "provider_job_id": "job-1",
        "verification": [{
            "kind": "test",
            "tool": "project",
            "command": "npm ci && npm run build && npm test"
        }]
    }])
    .to_string();
    contract.failure_detail = Some(ok_detail_json());
    let prompt = treated_prompt_with_bazel(&contract, Some(true));
    assert!(
        !prompt.contains("reproduce only the failing targets named in Detailed failure"),
        "contract job must not be overridden by Bazel-only step 3:\n{prompt}"
    );
    assert!(
        prompt.contains("npm ci && npm run build && npm test"),
        "contract command must remain visible:\n{prompt}"
    );

    // 3. An empty fallback snapshot names no Bazel targets, so it must keep the
    //    per-build-system step 3.
    let mut empty_snapshot = sample_ci_attempt();
    empty_snapshot.failure_kind = Some("merge_queue_rebounce".into());
    empty_snapshot.failure_detail = Some(crate::ci_log_reader::FailureDetail::fallback("gather_timeout").to_json());
    let prompt = treated_prompt_with_bazel(&empty_snapshot, Some(true));
    assert!(prompt.contains("CI log collection incomplete: gather_timeout"));
    assert!(
        !prompt.contains("reproduce only the failing targets named in Detailed failure"),
        "empty fallback snapshot must not use Bazel-only narrow step 3:\n{prompt}"
    );
    assert!(
        prompt.contains("A fast whole-job failure requires"),
        "empty fallback snapshot must keep Bazel per-build-system step 3:\n{prompt}"
    );
}

#[test]
fn treated_ci_fix_brief_reports_collection_failure_and_keeps_stored_log_tail() {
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
        assert!(
            prompt.contains("ERROR: test failed at line 42"),
            "fallback with no job evidence must keep the stored log_excerpt ({reason}):\n{prompt}",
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
    // Reading the log through the engine comes before the raw `bk` fallback.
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
    let prompt = compose_ci_remediation_fragment(&attempt, Some(true), false);
    assert!(
        !prompt.contains(&format!("ci log --pr {}", attempt.pr_number)),
        "{prompt}"
    );
}
