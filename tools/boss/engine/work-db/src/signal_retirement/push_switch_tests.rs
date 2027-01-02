use super::*;
#[test]
fn disabled_push_evidence_preserves_moot_revision_and_ci_budget_on_a_noop_probe() {
    use crate::test_support::*;
    let db = open_with_cached_schema(std::path::PathBuf::from(":memory:")).unwrap();
    let product = create_test_product(&db);
    let parent = create_test_chore_manual(&db, product.id.clone(), "Parent");
    let pr = "https://github.com/example/repo/pull/42";
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review', pr_url = ?2, ci_attempts_used = 2 WHERE id = ?1",
            params![parent.id, pr],
        )
        .unwrap();
    let rev = create_test_chore_manual(&db, product.id.clone(), "Repair");
    db.connect().unwrap().execute("UPDATE tasks SET kind = 'revision', parent_task_id = ?2, created_via = 'ci-fix:ended', status = 'blocked', blocked_reason = 'worker_failed' WHERE id = ?1", params![rev.id, parent.id]).unwrap();
    let run = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&rev.id)
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    db.set_execution_pr_head_before(&run.id, "old").unwrap();
    db.record_verified_execution_ref_update(&run.id, pr, "old", "new")
        .unwrap()
        .unwrap();
    let attempt = db
        .insert_ci_remediation(CiRemediationInsertInput {
            product_id: product.id.clone(),
            work_item_id: parent.id.clone(),
            pr_url: pr.into(),
            pr_number: 42,
            head_branch: "feature".into(),
            head_sha_at_trigger: "old".into(),
            attempt_kind: "fix".into(),
            consumes_budget: 1,
            failed_checks: "[]".into(),
            failure_kind: "pr_branch_ci".into(),
            before_commit_sha: None,
        })
        .unwrap()
        .unwrap();
    db.mark_ci_remediation_failed(&attempt.id, "failed").unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE ci_remediations SET revision_task_id = ?2 WHERE id = ?1",
            params![attempt.id, rev.id],
        )
        .unwrap();
    db.record_worker_failure(&run.id, "failed after publication").unwrap();
    db.set_merge_intent_failed_repair_push_evidence(false).unwrap();
    assert_eq!(
        db.clear_resolved_pr_signal(&parent.id, pr, true).unwrap(),
        ClearResolvedSignal::Nothing
    );
    let conn = db.connect().unwrap();
    let budget: i64 = conn
        .query_row("SELECT ci_attempts_used FROM tasks WHERE id = ?1", [&parent.id], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(budget, 2);
    assert!(query_task(&conn, &rev.id).unwrap().unwrap().deleted_at.is_none());
    drop(conn);
    db.set_merge_intent_failed_repair_push_evidence(true).unwrap();
    assert!(matches!(
        db.clear_resolved_pr_signal(&parent.id, pr, true).unwrap(),
        ClearResolvedSignal::Applied(_)
    ));
    assert!(
        query_task(&db.connect().unwrap(), &rev.id)
            .unwrap()
            .unwrap()
            .deleted_at
            .is_some()
    );
}
