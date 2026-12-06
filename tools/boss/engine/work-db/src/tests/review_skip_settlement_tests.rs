use super::*;

fn fixture() -> (WorkDb, String, String, String) {
    let db = WorkDb::open(temp_db_path("skip-settlement")).unwrap();
    let product = create_test_product(&db);
    let task = create_test_chore(&db, &product.id, "Skipped review");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/test/repo/pull/7',
         pr_head_sha = 'new', last_reviewed_sha = 'old', review_cycle = 3,
         ci_required_state = 'success', pr_mergeable_state = 'mergeable' WHERE id = ?1",
            [&task.id],
        )
        .unwrap();
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&task.id)
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Completed)
                .build(),
        )
        .unwrap();
    (db, product.id, task.id, execution.id)
}

fn verdict(db: &WorkDb, id: &str, outcome: &'static str) {
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(id)
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Completed)
                .build(),
        )
        .unwrap();
    let mut conn = db.connect().unwrap();
    let tx = conn.transaction().unwrap();
    WorkDb::insert_review_verdict_in_tx(
        &tx,
        &execution.id,
        id,
        &ReviewVerdictInput {
            head_sha: Some("old".into()),
            findings_count: 0,
            revision_warranted: false,
            gate_outcome: outcome,
        },
    )
    .unwrap();
    tx.commit().unwrap();
}

fn card(db: &WorkDb, product: &str, id: &str) -> Task {
    let tree = db.get_work_tree(product).unwrap();
    tree.tasks
        .into_iter()
        .chain(tree.chores)
        .find(|task| task.id == id)
        .unwrap()
}

#[test]
fn clean_noop_settles_capacity_wait_and_preserves_review_baseline() {
    let (db, product, id, execution) = fixture();
    verdict(&db, &id, REVIEW_GATE_OUTCOME_COMPLETED_CLEAN);
    db.file_admission_deferred_attention(&id, "https://github.com/test/repo/pull/7")
        .unwrap();
    assert_eq!(
        db.get_task_runtime(&id).unwrap().dispatch_wait_reason.as_deref(),
        Some("review_reservation")
    );

    db.record_settled_review_skip(
        &execution,
        &id,
        Some("new"),
        REVIEW_GATE_OUTCOME_SKIPPED_NOOP,
        Some("old"),
    )
    .unwrap();
    let task = card(&db, &product, &id);
    assert_eq!(task.ai_review_state.as_deref(), Some("reviewed_all_clear"));
    assert_eq!(task.ai_review_badge.unwrap().label, "AI review: clean (unchanged)");
    assert_eq!(db.get_task_review_cycle_state(&id).unwrap(), (3, Some("old".into())));
    assert_eq!(
        db.get_task_runtime(&id).unwrap().dispatch_wait_reason.as_deref(),
        Some("review_complete")
    );
    assert!(db.list_tasks_awaiting_pre_merge_review_admission().unwrap().is_empty());
    assert_eq!(
        db.merge_intent_review_clearance(&id, None).unwrap(),
        MergeIntentReviewClearance::NothingToReview
    );
}

#[test]
fn capped_and_unproven_noop_skips_are_actionable_without_automatic_readmission() {
    for (outcome, label) in [
        (REVIEW_GATE_OUTCOME_SKIPPED_CYCLE_CAP, "AI review: cycle limit reached"),
        (REVIEW_GATE_OUTCOME_SKIPPED_NOOP, "AI review: skipped no-op"),
    ] {
        let (db, product, id, execution) = fixture();
        verdict(&db, &id, REVIEW_GATE_OUTCOME_SKIPPED_CYCLE_CAP);
        db.file_admission_deferred_attention(&id, "https://github.com/test/repo/pull/7")
            .unwrap();
        db.record_settled_review_skip(&execution, &id, Some("new"), outcome, Some("old"))
            .unwrap();
        let task = card(&db, &product, &id);
        assert_eq!(task.ai_review_badge.unwrap().label, label);
        let runtime = db.get_task_runtime(&id).unwrap();
        assert_eq!(runtime.dispatch_wait_reason.as_deref(), Some("human_review"));
        assert!(
            runtime
                .dispatch_wait_label
                .unwrap()
                .contains("start a review explicitly")
        );
        assert!(db.list_tasks_awaiting_pre_merge_review_admission().unwrap().is_empty());
        assert_eq!(
            db.merge_intent_review_clearance(&id, None).unwrap(),
            MergeIntentReviewClearance::NotCleared
        );
    }
}

#[test]
fn no_scheduled_review_does_not_claim_a_reservation() {
    let (db, product, id, _) = fixture();
    let runtime = db.get_task_runtime(&id).unwrap();
    assert_ne!(runtime.dispatch_wait_reason.as_deref(), Some("review_reservation"));
    assert_eq!(
        card(&db, &product, &id).ai_review_badge.unwrap().label,
        "No AI review scheduled"
    );
}

#[test]
fn live_review_takes_precedence_over_previous_skip_and_cycle_attention() {
    let (db, _, id, execution) = fixture();
    db.record_settled_review_skip(
        &execution,
        &id,
        Some("new"),
        REVIEW_GATE_OUTCOME_SKIPPED_CYCLE_CAP,
        None,
    )
    .unwrap();
    let review = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&id)
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET pr_head_before = 'new' WHERE id = ?1",
            [&review.id],
        )
        .unwrap();
    db.create_attention_item(
        CreateAttentionItemInput::builder()
            .work_item_id(&id)
            .kind("pr_review_cycle_bound")
            .title("cycle limit")
            .body_markdown("Review must be started explicitly")
            .build(),
    )
    .unwrap();
    assert_eq!(
        db.get_task_runtime(&id).unwrap().dispatch_wait_reason.as_deref(),
        Some("review_batch")
    );
}
