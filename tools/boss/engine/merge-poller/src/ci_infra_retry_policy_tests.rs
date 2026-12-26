use super::*;

#[tokio::test]
async fn worker_retry_failed_child_at_original_url_dispatches_a_fix() {
    let (_dir, db) = open_temp_db();
    let pr = "https://github.com/spinyfin/mono/pull/5593";
    let candidate = setup_in_review_chore(&db, pr, "head");
    let mock = install_mock(MockBuildkiteState::default());
    let (probe, failures) = failing_probe(pr, "head", bk_failure(32156, "job-1"));
    let checker = StaticPrStateChecker(PrOpenState::Open);
    on_ci_failure_detected(
        &db,
        &FlagPublisher::infra(false),
        &checker,
        &candidate,
        &probe,
        &failures,
    )
    .await;
    let old = db
        .active_ci_remediation_for_work_item(&candidate.work_item_id)
        .unwrap()
        .unwrap();
    db.record_ci_failure_classification(
        CiFailureClassificationInsertInput::builder()
            .product_id(&candidate.product_id)
            .work_item_id(&candidate.work_item_id)
            .pr_url(pr)
            .head_sha("head")
            .check_name(&failures[0].name)
            .job_id("job-1")
            .verdict("code")
            .decision("dispatch_fix")
            .build(),
    )
    .unwrap();
    db.mark_ci_remediation_retriggered(&old.id).unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'done' WHERE id = ?1",
            [old.revision_task_id.as_deref().unwrap()],
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed' WHERE work_item_id = ?1",
            [old.revision_task_id.as_deref().unwrap()],
        )
        .unwrap();
    let mut parent = failed_job("job-1", "bazel-build-test", "agent");
    parent.retry.superseded = true;
    let mut child = failed_job("job-2", "bazel-build-test", "agent");
    child.retry.source_job_id = Some("job-1".into());
    {
        let mut state = mock.lock().unwrap();
        state.build = Some(BuildkiteBuild {
            commit: "head".into(),
            number: 32156,
            state: "failed".into(),
            jobs: vec![parent, child],
            ..Default::default()
        });
        state.logs.insert("job-2".into(), DISK_FULL_LOG.into());
    }
    on_ci_failure_detected(
        &db,
        &FlagPublisher::infra(true),
        &checker,
        &candidate,
        &probe,
        &failures,
    )
    .await;
    crate::ci_watch::ci_log_reader_hooks::reset();
    assert!(mock.lock().unwrap().retried_jobs.is_empty());
    let fix = db
        .active_ci_remediation_for_work_item(&candidate.work_item_id)
        .unwrap()
        .unwrap();
    assert_ne!(fix.id, old.id);
    assert!(fix.revision_task_id.is_some());
    assert_eq!(db.get_ci_attempts_used(&candidate.work_item_id).unwrap(), 2);
    // A settled retry child takes precedence even if the original receipt was
    // an automatic retry or its original classification was indeterminate.
    db.connect().unwrap().execute(
        "UPDATE ci_failure_classifications SET decision = 'retried', verdict = 'indeterminate' WHERE work_item_id = ?1 AND job_id = 'job-1'",
        [&candidate.work_item_id],
    ).unwrap();
    let reads = mock.lock().unwrap().build_reads;
    for _ in 0..3 {
        triage_infra_failures_before_dispatch(
            &db,
            &FlagPublisher::infra(true),
            &candidate,
            "head",
            &failures,
            mock_factory,
        )
        .await;
    }
    assert_eq!(
        mock.lock().unwrap().build_reads,
        reads,
        "settled retry child must not reread the provider"
    );
}

#[tokio::test]
async fn durable_flake_status_prevents_retry_even_when_build_log_is_infrastructure_failure() {
    let (_dir, db) = open_temp_db();
    let pr = "https://github.com/spinyfin/mono/pull/5592";
    let candidate = setup_in_review_chore(&db, pr, "head");
    let mock = install_mock(MockBuildkiteState {
        build: Some(BuildkiteBuild {
            commit: "head".into(),
            state: "failed".into(),
            number: 32156,
            jobs: vec![failed_job("job-1", "bazel-build-test", "agent")],
            ..Default::default()
        }),
        logs: HashMap::from([("job-1".into(), DISK_FULL_LOG.into())]),
        ..Default::default()
    });
    let (probe, failures) = failing_probe_many(
        pr,
        "head",
        vec![
            bk_failure(32156, "job-1"),
            bk_failure_named("flaky-changed-test: //example:race_test", 32156, "job-1"),
        ],
    );
    on_ci_failure_detected(
        &db,
        &FlagPublisher::infra(true),
        &StaticPrStateChecker(PrOpenState::Open),
        &candidate,
        &probe,
        &failures,
    )
    .await;
    crate::ci_watch::ci_log_reader_hooks::reset();
    assert!(mock.lock().unwrap().retried_jobs.is_empty());
    let attempt = db
        .active_ci_remediation_for_work_item(&candidate.work_item_id)
        .unwrap()
        .unwrap();
    assert_eq!(attempt.attempt_kind, "fix");
    assert!(attempt.failed_checks.contains("//example:race_test"));
    assert!(attempt.revision_task_id.is_some());
}

#[tokio::test]
async fn worker_retry_does_not_spend_another_checks_infrastructure_retry() {
    let (_dir, db) = open_temp_db();
    let pr = "https://github.com/spinyfin/mono/pull/5593";
    let candidate = setup_in_review_chore(&db, pr, "head");
    let prior = db
        .insert_ci_remediation(CiRemediationInsertInput {
            product_id: candidate.product_id.clone(),
            work_item_id: candidate.work_item_id.clone(),
            pr_url: pr.into(),
            pr_number: 5593,
            head_branch: "feature".into(),
            head_sha_at_trigger: "head".into(),
            attempt_kind: "fix".into(),
            consumes_budget: 1,
            failed_checks: r#"[{"name":"other-check","target_url":"https://ci.example/old"}]"#.into(),
            failure_kind: "pr_branch_ci".into(),
            before_commit_sha: None,
        })
        .unwrap()
        .unwrap();
    db.mark_ci_remediation_retriggered(&prior.id).unwrap();
    let mock = install_mock(MockBuildkiteState {
        build: Some(BuildkiteBuild {
            commit: "head".into(),
            state: "failed".into(),
            number: 32156,
            jobs: vec![failed_job("job-1", "bazel-build-test", "agent")],
            ..Default::default()
        }),
        logs: HashMap::from([("job-1".into(), DISK_FULL_LOG.into())]),
        ..Default::default()
    });
    let failures = [bk_failure(32156, "job-1")];
    assert_eq!(
        triage_infra_failures_before_dispatch(
            &db,
            &FlagPublisher::infra(true),
            &candidate,
            "head",
            &failures,
            mock_factory
        )
        .await,
        InfraTriageOutcome::HandledByInfraRetry
    );
    crate::ci_watch::ci_log_reader_hooks::reset();
    assert_eq!(mock.lock().unwrap().retried_jobs, ["job-1"]);
}
