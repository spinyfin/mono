use super::helpers::*;

const FLAG: &str = boss_feature_flags::CI_RETRY_REQUIRES_REPAIR_FLAG;
const FLAKE: &str = "flaky-changed-test: //tools/boss/engine/app:app_test";

#[tokio::test]
async fn durable_flake_classification_overrides_infra_and_refuses_worker_retry() {
    let (_dir, db) = open_db();
    let pr = "https://github.com/foo/bar/pull/5592";
    let (product, chore) = make_in_review(&db, "durable flake", pr);
    let failures = [failure("buildkite/test", "STARTUP_FAILURE")];
    let mut observed = probe(pr, "head");
    observed.pr_checks.push(
        boss_observation_contracts::PrHeadCheck::builder()
            .name(FLAKE)
            .state("failed")
            .status_label("failed")
            .conclusion("FAILURE")
            .target_url("https://buildkite.com/foo/bar/builds/1#x")
            .is_required(false)
            .build(),
    );
    let mut second_flake = observed.pr_checks[0].clone();
    second_flake.name = "flaky-changed-test: //example:another_test".into();
    observed.pr_checks.push(second_flake);
    on_ci_failure_detected(
        &db,
        &RecordingPublisher::default(),
        &fix_checker(),
        &candidate(&product, &chore, pr),
        &observed,
        &failures,
    )
    .await;
    let attempt = db.active_ci_remediation_for_work_item(&chore).unwrap().unwrap();
    assert_eq!(attempt.attempt_kind, "fix");
    assert!(attempt.failed_checks.contains(FLAKE));
    assert!(attempt.failed_checks.contains("//example:another_test"));
    assert!(attempt.revision_task_id.is_some());
    let classification = db
        .find_ci_failure_classification_by_job(&chore, "head", &format!("commit-status:{FLAKE}"))
        .unwrap()
        .unwrap();
    assert_eq!(classification.verdict, "code");
    assert_eq!(classification.decision, "dispatch_fix");
    assert!(
        db.set_ci_remediation_triage_class(&attempt.id, "flaky_or_infra")
            .is_err()
    );
    let error = db.mark_ci_remediation_retriggered(&attempt.id).unwrap_err().to_string();
    assert!(error.contains(FLAKE));
    assert!(error.contains("empty commit"));
    assert_eq!(db.get_ci_remediation(&attempt.id).unwrap().unwrap().status, "pending");
}

#[tokio::test]
async fn legacy_flake_retry_failed_rebuild_and_second_classification_dispatch_exactly_one_fix() {
    let (_dir, db) = open_db();
    let pr = "https://github.com/foo/bar/pull/5592";
    let (product, chore) = make_in_review(&db, "legacy retry", pr);
    let candidate = candidate(&product, &chore, pr);
    let publisher = RecordingPublisher::default();
    let mut failures = [failure("required/test", "FAILURE")];
    let mut observed = probe(pr, "head");
    observed.pr_checks.push(
        boss_observation_contracts::PrHeadCheck::builder()
            .name(FLAKE)
            .state("failed")
            .status_label("failed")
            .conclusion("FAILURE")
            .target_url("https://buildkite.com/foo/bar/builds/1#x")
            .is_required(false)
            .build(),
    );
    // Reproduce the old worker's first classification and no-op retry, then
    // enable the repair policy as an engine upgrade would.
    db.set_metadata(FLAG, "false").unwrap();
    on_ci_failure_detected(&db, &publisher, &fix_checker(), &candidate, &observed, &failures).await;
    let retried = db.active_ci_remediation_for_work_item(&chore).unwrap().unwrap();
    db.set_ci_remediation_triage_class(&retried.id, "flaky_or_infra")
        .unwrap();
    db.mark_ci_remediation_retriggered(&retried.id).unwrap().unwrap();
    close_superseded_moot_revision(
        &db,
        &chore,
        retried.revision_task_id.as_deref(),
        "worker retried without a commit",
    );
    failures[0].target_url = "https://buildkite.com/foo/bar/builds/2#rebuild".into();
    failures[0].provider_job_id = Some("rebuild".into());
    db.set_metadata(FLAG, "true").unwrap();
    assert!(on_ci_failure_detected(&db, &publisher, &fix_checker(), &candidate, &observed, &failures).await);
    let fix = db.active_ci_remediation_for_work_item(&chore).unwrap().unwrap();
    assert_ne!(fix.id, retried.id);
    assert_ne!(fix.revision_task_id, retried.revision_task_id);
    assert_eq!(fix.attempt_kind, "fix");
    let classification = db
        .find_ci_failure_classification_by_job(&chore, "head", &format!("commit-status:{FLAKE}"))
        .unwrap()
        .unwrap();
    assert_eq!(classification.verdict, "code");
    assert_eq!(classification.decision, "dispatch_fix");
    db.reconcile_product_executions(&product).unwrap();
    for _ in 0..3 {
        on_ci_failure_detected(&db, &publisher, &fix_checker(), &candidate, &observed, &failures).await;
    }
    let conn = db.connect().unwrap();
    let fixes: i64 = conn
        .query_row(
            "SELECT count(*) FROM ci_remediations WHERE work_item_id = ?1 AND id != ?2",
            rusqlite::params![chore, retried.id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(fixes, 1);
    let runs: i64 = conn
        .query_row(
            "SELECT count(*) FROM work_executions WHERE work_item_id = ?1 AND kind = 'revision_implementation'",
            [fix.revision_task_id.as_deref().unwrap()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(runs, 1);
    drop(conn);
    assert_eq!(db.get_ci_attempts_used(&chore).unwrap(), 2);
    assert_eq!(
        db.get_ci_remediation(&retried.id).unwrap().unwrap().status,
        "retriggered"
    );
}

#[tokio::test]
async fn infrastructure_retry_waits_for_new_failure_then_fixes_within_budget() {
    for budget in [0, 3] {
        let (_dir, db) = open_db();
        let pr = "https://github.com/foo/bar/pull/5593";
        let (product, chore) = make_in_review(&db, "infra retry", pr);
        let candidate = candidate(&product, &chore, pr);
        let publisher = RecordingPublisher::default();
        let mut failures = [failure("ci/test", "STARTUP_FAILURE")];
        on_ci_failure_detected(
            &db,
            &publisher,
            &fix_checker(),
            &candidate,
            &probe(pr, "head"),
            &failures,
        )
        .await;
        let retry = db.active_ci_remediation_for_work_item(&chore).unwrap().unwrap();
        assert_eq!(retry.attempt_kind, "retrigger");
        assert_eq!(db.get_ci_attempts_used(&chore).unwrap(), 0);
        db.mark_ci_remediation_retriggered(&retry.id).unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET status = 'completed' WHERE work_item_id = ?1",
                [&chore],
            )
            .unwrap();
        on_ci_failure_detected(
            &db,
            &publisher,
            &fix_checker(),
            &candidate,
            &probe(pr, "head"),
            &failures,
        )
        .await;
        assert!(db.active_ci_remediation_for_work_item(&chore).unwrap().is_none());
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET ci_attempt_budget = ?2 WHERE id = ?1",
                rusqlite::params![chore, budget],
            )
            .unwrap();
        failures[0].target_url = "https://buildkite.com/foo/bar/builds/2#failed-retry".into();
        failures[0].provider_job_id = Some("failed-retry".into());
        on_ci_failure_detected(
            &db,
            &publisher,
            &fix_checker(),
            &candidate,
            &probe(pr, "head"),
            &failures,
        )
        .await;
        let fix = db.active_ci_remediation_for_work_item(&chore).unwrap();
        if budget == 0 {
            assert!(fix.is_none());
            let tree = db.get_work_tree(&product).unwrap();
            let summary = tree
                .chores
                .iter()
                .find(|t| t.id == chore)
                .unwrap()
                .blocked_status_summary
                .as_ref()
                .unwrap();
            assert!(summary.summary.contains("attempts used up"), "{}", summary.summary);
            assert!(!summary.summary.contains("in progress"));
        } else {
            let fix = fix.unwrap();
            assert_eq!(fix.attempt_kind, "fix");
            assert!(fix.revision_task_id.is_some());
            assert_eq!(db.get_ci_attempts_used(&chore).unwrap(), 1);
        }
    }
}

#[tokio::test]
async fn retry_wait_ignores_another_check_that_was_already_red() {
    let (_dir, db) = open_db();
    let pr = "https://github.com/foo/bar/pull/5594";
    let (product, chore) = make_in_review(&db, "two red checks", pr);
    let candidate = candidate(&product, &chore, pr);
    let failures = [failure("ci/first", "FAILURE"), failure("ci/second", "FAILURE")];
    let publisher = RecordingPublisher::default();
    on_ci_failure_detected(
        &db,
        &publisher,
        &fix_checker(),
        &candidate,
        &probe(pr, "head"),
        &failures,
    )
    .await;
    let attempt = db.active_ci_remediation_for_work_item(&chore).unwrap().unwrap();
    assert!(attempt.failed_checks.contains("ci/first"));
    assert!(!attempt.failed_checks.contains("ci/second"));
    db.mark_ci_remediation_retriggered(&attempt.id).unwrap();
    assert!(db.ci_check_was_retried(&chore, "head", "ci/first").unwrap());
    assert!(!db.ci_check_was_retried(&chore, "head", "ci/second").unwrap());
    assert!(
        !db.ci_retry_has_failed_again(&chore, "head", &encode_failed_checks(&failures))
            .unwrap()
    );
    let mut second = failures[1].clone();
    second.target_url = "https://ci.example/another-result".into();
    assert!(
        !db.ci_retry_has_failed_again(&chore, "head", &encode_failed_checks(&[second]))
            .unwrap()
    );
    let mut first = failures[0].clone();
    first.target_url = "https://ci.example/retried-result".into();
    assert!(
        db.ci_retry_has_failed_again(&chore, "head", &encode_failed_checks(&[first]))
            .unwrap()
    );
    assert!(
        !db.ci_retry_has_failed_again(&chore, "head", "malformed legacy json")
            .unwrap()
    );
    db.connect()
        .unwrap()
        .execute(
            "UPDATE ci_remediations SET failed_checks = 'malformed' WHERE id = ?1",
            [&attempt.id],
        )
        .unwrap();
    assert!(
        !db.ci_retry_has_failed_again(&chore, "head", &encode_failed_checks(&failures))
            .unwrap()
    );
}

#[tokio::test]
async fn external_retry_with_unchanged_or_empty_url_surfaces_attention_after_wait_bound() {
    for url in ["https://ci.example/check", ""] {
        let (_dir, db) = open_db();
        let pr = "https://github.com/foo/bar/pull/5595";
        let (product, chore) = make_in_review(&db, "external retry", pr);
        let candidate = candidate(&product, &chore, pr);
        let publisher = RecordingPublisher::default();
        let mut check = failure("external/check", "STARTUP_FAILURE");
        check.target_url = url.into();
        check.provider = CiProvider::Other;
        check.provider_job_id = None;
        let failures = [check];
        on_ci_failure_detected(
            &db,
            &publisher,
            &fix_checker(),
            &candidate,
            &probe(pr, "head"),
            &failures,
        )
        .await;
        let attempt = db.active_ci_remediation_for_work_item(&chore).unwrap().unwrap();
        db.mark_ci_remediation_retriggered(&attempt.id).unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET status = 'completed' WHERE work_item_id = ?1",
                [&chore],
            )
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE ci_remediations SET finished_at = CAST(strftime('%s', 'now') AS INTEGER) - 1801 WHERE id = ?1",
                [&attempt.id],
            )
            .unwrap();
        on_ci_failure_detected(
            &db,
            &publisher,
            &fix_checker(),
            &candidate,
            &probe(pr, "head"),
            &failures,
        )
        .await;
        let note = db
            .get_metadata(&format!("ci_repair_withheld:{chore}"))
            .unwrap()
            .unwrap();
        let note: serde_json::Value = serde_json::from_str(&note).unwrap();
        assert_eq!(note["reason"], "retry_result_overdue");
        let tree = db.get_work_tree(&product).unwrap();
        let summary = tree
            .chores
            .iter()
            .find(|t| t.id == chore)
            .unwrap()
            .blocked_status_summary
            .as_ref()
            .unwrap();
        assert_eq!(summary.tone, "attention");
        assert!(
            summary.summary.contains("retry result is overdue"),
            "{}",
            summary.summary
        );
        assert!(db.active_ci_remediation_for_work_item(&chore).unwrap().is_none());
    }
}
