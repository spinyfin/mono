use super::ci_repair_status::summary;
use crate::test_support::*;
use crate::*;

fn fixture() -> (tempfile::TempDir, WorkDb, Task) {
    let (dir, db) = open_db();
    let product = create_test_product_with_repo(&db, "CI status", Some("git@github.com:foo/bar.git"));
    let mut task = create_test_chore_manual(&db, product.id, "CI repair");
    db.update_work_item(
        &task.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some("https://github.com/foo/bar/pull/9".into()),
            ..Default::default()
        },
    )
    .unwrap();
    task.blocked_reason = Some("ci_failure".into());
    (dir, db, task)
}

fn label(db: &WorkDb, task: &Task) -> boss_protocol::StatusReasonSummary {
    summary(&db.connect().unwrap(), task).unwrap().unwrap()
}

fn attempt(db: &WorkDb, task: &Task) -> CiRemediation {
    db.insert_ci_remediation(CiRemediationInsertInput {
        product_id: task.product_id.clone(),
        work_item_id: task.id.clone(),
        pr_url: "https://github.com/foo/bar/pull/9".into(),
        pr_number: 9,
        head_branch: "feature".into(),
        head_sha_at_trigger: "head".into(),
        attempt_kind: "fix".into(),
        consumes_budget: 1,
        failed_checks: r#"[{"name":"external/check","target_url":"https://ci.example/check"}]"#.into(),
        failure_kind: "pr_branch_ci".into(),
        before_commit_sha: None,
    })
    .unwrap()
    .unwrap()
}

#[test]
fn revision_repair_progress_and_human_wait_follow_execution_lifecycle() {
    let (_dir, db, task) = fixture();
    let attempt = attempt(&db, &task);
    let revision = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(&task.id)
                .description("repair CI")
                .created_via(format!("ci-fix:{}", attempt.id))
                .build(),
            &FakePrStateChecker::always(PrOpenState::Open),
        )
        .unwrap();
    let execution: String = db.connect().unwrap().query_row(
        "SELECT id FROM work_executions WHERE work_item_id = ?1 AND kind = 'revision_implementation' ORDER BY created_at DESC LIMIT 1",
        [&revision.id], |r| r.get(0),
    ).unwrap();
    for (status, phrase, tone) in [
        ("queued", "in progress", "pending"),
        ("running", "in progress", "pending"),
        ("waiting_human", "waiting for you", "attention"),
        ("completed", "no queued or running execution", "attention"),
        ("failed", "no queued or running execution", "attention"),
    ] {
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = ?2 WHERE id = ?1",
                params![
                    revision.id,
                    if status == "waiting_human" { "blocked" } else { "active" }
                ],
            )
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET status = ?2 WHERE id = ?1",
                params![execution, status],
            )
            .unwrap();
        let current = label(&db, &task);
        assert!(current.summary.contains(phrase), "{}", current.summary);
        assert_eq!(current.tone, tone);
    }
}

#[test]
fn stored_failure_codes_stay_in_details_and_summary_uses_plain_language() {
    let (_dir, db, task) = fixture();
    let attempt = attempt(&db, &task);
    for (code, phrase) in [
        ("no_push_no_classification", "ended without a push"),
        ("superseded_by_conflict", "merge conflict"),
        ("unrecognized_code", "without resolving CI"),
    ] {
        db.connect()
            .unwrap()
            .execute(
                "UPDATE ci_remediations SET status = 'failed', failure_reason = ?2 WHERE id = ?1",
                params![attempt.id, code],
            )
            .unwrap();
        let current = label(&db, &task);
        assert!(current.summary.contains(phrase));
        assert!(!current.summary.contains(code));
        assert!(current.detail.unwrap().contains(code));
    }
}

#[test]
fn unchanged_url_retry_becomes_attention_and_classified_failure_is_not_waiting() {
    let (_dir, db, task) = fixture();
    let attempt = attempt(&db, &task);
    db.mark_ci_remediation_retriggered(&attempt.id).unwrap();
    let checks = &attempt.failed_checks;
    assert!(!db.ci_retry_has_failed_again(&task.id, "head", checks).unwrap());
    assert!(label(&db, &task).summary.contains("Waiting for CI"));
    db.connect()
        .unwrap()
        .execute(
            "UPDATE ci_remediations SET finished_at = CAST(strftime('%s', 'now') AS INTEGER) - 1801 WHERE id = ?1",
            [&attempt.id],
        )
        .unwrap();
    let current = label(&db, &task);
    assert!(current.summary.contains("overdue"));
    assert_eq!(current.tone, "attention");
    db.record_ci_failure_classification(
        CiFailureClassificationInsertInput::builder()
            .product_id(&task.product_id)
            .work_item_id(&task.id)
            .pr_url("https://github.com/foo/bar/pull/9")
            .head_sha("head")
            .check_name("external/check")
            .job_id("failed-retry")
            .verdict("code")
            .decision("dispatch_fix")
            .build(),
    )
    .unwrap();
    assert!(label(&db, &task).summary.contains("retry failed; no repair queued"));
}

#[test]
fn absent_attempt_explains_suppression_and_maintenance_opt_out() {
    let (_dir, db, task) = fixture();
    for (reason, phrase) in [
        ("suppressed", "paused for this commit"),
        ("opt_out_label", "PR label disables"),
        ("maintenance_disabled", "maintenance is disabled"),
    ] {
        db.set_ci_repair_withheld_reason(&task.id, Some(reason)).unwrap();
        assert!(label(&db, &task).summary.contains(phrase));
    }
    db.set_ci_repair_withheld_reason(&task.id, None).unwrap();
    assert!(label(&db, &task).summary.contains("no repair queued"));
    db.set_ci_repair_withheld_reason(&task.id, Some("opt_out_label"))
        .unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_head_sha = 'new-head' WHERE id = ?1", [&task.id])
        .unwrap();
    assert!(label(&db, &task).summary.contains("no repair queued"));
}
