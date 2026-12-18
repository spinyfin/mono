use super::*;

#[tokio::test]
async fn appended_ci_fix_is_accounted_by_its_produced_head_and_preserves_merge_request() {
    let f = fixture(APPROVED);
    let intent = f.request_accepted(APPROVED);
    f.attempt_ended();
    let attempt = ci_attempt(&f, APPROVED);
    let revision = f.revision(&format!("{CREATED_VIA_CI_FIX_PREFIX}{attempt}"));
    f.db.set_ci_remediation_revision_task_id(&attempt, &revision.id)
        .unwrap();
    let execution = f.start_running(&revision);
    f.db.set_execution_pr_head_before(&execution.id, APPROVED).unwrap();
    f.finish_pushing(&execution, &revision, FIXED);
    f.probe(FIXED, "success");
    f.db.clear_resolved_pr_signal(&f.candidate.work_item_id, PR, true)
        .unwrap();

    assert!(f.db.merge_intent_repaired_head(&intent, FIXED).unwrap());
    assert!(!f.db.merge_intent_repaired_head(&intent, OUTSIDE).unwrap());
    f.settle().await;
    assert_eq!(f.github.merges(), [FIXED]);
    assert_eq!(f.standing().unwrap().approved_head_sha.as_deref(), Some(APPROVED));
}

#[test]
fn appended_review_fix_is_accounted_only_at_the_completed_execution_head() {
    let f = fixture(APPROVED);
    let intent = f.request_accepted(APPROVED);
    let revision = f.revision("pr_review:findings");
    let execution = f.start_running(&revision);
    f.db.set_execution_pr_head_before(&execution.id, APPROVED).unwrap();
    assert!(!f.db.merge_intent_review_fix_head_accounted(&intent, FIXED).unwrap());
    f.finish_pushing(&execution, &revision, FIXED);
    assert!(f.db.merge_intent_review_fix_head_accounted(&intent, FIXED).unwrap());
    assert!(!f.db.merge_intent_review_fix_head_accounted(&intent, OUTSIDE).unwrap());
}
