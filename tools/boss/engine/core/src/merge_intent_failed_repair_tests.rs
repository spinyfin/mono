use super::*;

#[tokio::test]
async fn a_pushed_then_failed_repair_is_still_credited_once_ci_is_green() {
    let f = fixture(APPROVED);
    let id = &f.candidate.work_item_id;
    let requested = f.db.record_merge_intent(id, PR, Some(APPROVED)).unwrap();
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE merge_intents SET created_at = CAST(created_at AS INTEGER) - 2",
            [],
        )
        .unwrap();
    let attempt =
        f.db.insert_ci_remediation(
            CiRemediationInsertInput::builder()
                .product_id(&f.candidate.product_id)
                .work_item_id(id)
                .pr_url(PR)
                .pr_number(42)
                .head_branch("feature")
                .head_sha_at_trigger(APPROVED)
                .attempt_kind("fix")
                .consumes_budget(1)
                .failed_checks("[]")
                .failure_kind("pr_branch_ci")
                .build(),
        )
        .unwrap()
        .unwrap();
    let revision = f.revision(&format!("{CREATED_VIA_CI_FIX_PREFIX}{}", attempt.id));
    f.db.set_ci_remediation_revision_task_id(&attempt.id, &revision.id)
        .unwrap();
    let execution = f.start_running(&revision);
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET pr_head_before = ?1, pr_head_after = ?2 WHERE id = ?3",
            [APPROVED, FIXED, execution.id.as_str()],
        )
        .unwrap();
    f.db.record_worker_failure(&execution.id, "worker died after push")
        .unwrap();
    let failed = f.db.get_ci_remediation(&attempt.id).unwrap().unwrap();
    assert_eq!(failed.status, "failed");
    assert_eq!(failed.head_sha_after.as_deref(), Some(FIXED));
    // The worker is gone; the parent can sit in Ready the way it does after
    // a finished repair. Leaving the revision open keeps settle waiting.
    f.deliver(&revision);
    let standing = f.standing().expect("standing merge request survives the failed run");
    assert_eq!(standing.id, requested.id);
    assert!(
        f.db.merge_intent_repaired_head(&standing, FIXED).unwrap(),
        "a failed attempt that pushed FIXED still accounts for that head"
    );
    assert!(
        !f.db.merge_intent_repair_pending(&standing).unwrap(),
        "the failed attempt is no longer an in-flight repair"
    );
    f.probe(FIXED, "success");
    f.settle().await;
    assert_eq!(
        f.github.merges(),
        [FIXED],
        "green CI on the pushed-then-failed head must rematch the standing request"
    );
    let shown = f.on_card().unwrap();
    assert_eq!(shown.id, requested.id);
    assert_eq!(shown.status, MERGE_INTENT_ACTIVE);
}
