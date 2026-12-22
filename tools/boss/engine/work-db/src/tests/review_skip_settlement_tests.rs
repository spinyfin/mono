use super::*;

fn fixture() -> (WorkDb, String, String, String) {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("skip-settlement")).unwrap();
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
        None,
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
        (REVIEW_GATE_OUTCOME_SKIPPED_NOOP, "AI review: not verified clean"),
    ] {
        let (db, product, id, execution) = fixture();
        verdict(&db, &id, REVIEW_GATE_OUTCOME_SKIPPED_CYCLE_CAP);
        db.file_admission_deferred_attention(&id, "https://github.com/test/repo/pull/7")
            .unwrap();
        db.record_settled_review_skip(&execution, &id, Some("new"), outcome, Some("old"), None)
            .unwrap();
        let task = card(&db, &product, &id);
        assert_eq!(task.ai_review_badge.unwrap().label, label);
        let runtime = db.get_task_runtime(&id).unwrap();
        assert_eq!(runtime.dispatch_wait_reason.as_deref(), Some("human_review"));
        assert!(
            runtime
                .dispatch_wait_label
                .unwrap()
                .contains("Start a review explicitly")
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
    db.set_review_skip_settlement(false).unwrap();
    assert_eq!(
        db.get_task_runtime(&id).unwrap().dispatch_wait_reason.as_deref(),
        Some("human_review")
    );
    db.set_review_skip_settlement(true).unwrap();
    assert_eq!(
        db.get_task_runtime(&id).unwrap().dispatch_wait_reason.as_deref(),
        Some("review_batch")
    );
}

fn skip_batch_input(root_id: &str, target_sha: &str) -> crate::ReviewBatchCreateInput {
    crate::ReviewBatchCreateInput::builder()
        .cycle_root_id(root_id)
        .base_sha("base-sha")
        .classification(
            boss_protocol::ReviewClassification::builder()
                .changed_files(vec!["src/lib.rs".to_owned()])
                .complexity_flags(vec![])
                .has_production_code(true)
                .metadata_missing(vec![])
                .production_languages(vec![boss_protocol::ReviewLanguageBucket::Rust])
                .profile(boss_protocol::ReviewProfile::Light)
                .subsystem_buckets(vec!["src".to_owned()])
                .build(),
        )
        .phase(boss_protocol::ReviewBatchPhase::PreMerge)
        .pr_number(7)
        .pr_url("https://github.com/test/repo/pull/7")
        .target_sha(target_sha)
        .build()
}

fn fail_newest_batch(db: &WorkDb, root_id: &str, target_sha: &str) {
    let (batch, executions) = match db
        .create_pre_merge_review_batch(skip_batch_input(root_id, target_sha), "https://github.com/test/repo")
        .unwrap()
    {
        crate::ReviewBatchDispatch::Created { batch, executions } => (batch, executions),
        other => panic!("expected a new batch, got {other:?}"),
    };
    for execution in &executions {
        db.mark_execution_redundant(&execution.id).unwrap();
    }
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE pr_review_batch_members SET status = 'failed' WHERE batch_id = ?1",
        rusqlite::params![batch.id],
    )
    .unwrap();
    conn.execute(
        "UPDATE pr_review_batches SET status = 'failed' WHERE id = ?1",
        rusqlite::params![batch.id],
    )
    .unwrap();
}

fn complete_stale_head_batch(db: &WorkDb, root_id: &str, reviewed_sha: &str) {
    let (batch, executions) = match db
        .create_pre_merge_review_batch(skip_batch_input(root_id, reviewed_sha), "https://github.com/test/repo")
        .unwrap()
    {
        crate::ReviewBatchDispatch::Created { batch, executions } => (batch, executions),
        other => panic!("expected a new batch, got {other:?}"),
    };
    let conn = db.connect().unwrap();
    for execution in &executions {
        conn.execute(
            "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
            rusqlite::params![execution.id],
        )
        .unwrap();
    }
    conn.execute(
        "UPDATE pr_review_batches SET status = 'completed' WHERE id = ?1",
        rusqlite::params![batch.id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO pr_review_verdicts (
            id, execution_id, work_item_id, head_sha, findings_count,
            revision_warranted, gate_outcome, revision_task_id, created_at, batch_id, proposal_id
         ) VALUES (?1, ?2, ?3, ?4, 0, 0, ?5, NULL, '1', ?6, ?7)",
        rusqlite::params![
            format!("rvv_stale_{reviewed_sha}"),
            executions[0].id,
            root_id,
            reviewed_sha,
            crate::REVIEW_GATE_OUTCOME_STALE_HEAD,
            batch.id,
            format!("prop_stale_{reviewed_sha}"),
        ],
    )
    .unwrap();
}

fn assert_skip_blocks_automatic_admission(db: &WorkDb, id: &str, head: &str) {
    assert!(
        db.list_tasks_awaiting_pre_merge_review_admission().unwrap().is_empty(),
        "a settled current-head skip must not be an automatic admission candidate"
    );
    match db
        .create_pre_merge_review_batch(skip_batch_input(id, head), "https://github.com/test/repo")
        .unwrap()
    {
        crate::ReviewBatchDispatch::AlreadyReviewed => {}
        other => panic!("automatic admission must not mint a batch after a skip, got {other:?}"),
    }
    match db
        .request_pre_merge_review_batch_for_pool(
            skip_batch_input(id, head),
            boss_engine_storage_values::pool_policy::DEFAULT_REVIEW_POOL_SIZE,
        )
        .unwrap()
    {
        crate::ReviewBatchDispatch::Created { .. } => {}
        other => panic!("an explicit start must still mint after a skip, got {other:?}"),
    }
}

#[test]
fn settled_skip_blocks_readmission_after_failed_or_stale_head_batch() {
    for prior in ["failed", "stale_head"] {
        for outcome in [
            REVIEW_GATE_OUTCOME_SKIPPED_NOOP,
            REVIEW_GATE_OUTCOME_SKIPPED_CYCLE_CAP,
            REVIEW_GATE_OUTCOME_SKIPPED_NOOP_CLEAN,
        ] {
            let (db, _, id, execution) = fixture();
            if prior == "failed" {
                fail_newest_batch(&db, &id, "new");
            } else {
                complete_stale_head_batch(&db, &id, "old");
            }
            assert_eq!(
                db.list_tasks_awaiting_pre_merge_review_admission().unwrap().len(),
                1,
                "{prior} / {outcome} should be readmitted before the skip"
            );
            if outcome == REVIEW_GATE_OUTCOME_SKIPPED_NOOP_CLEAN {
                verdict(&db, &id, REVIEW_GATE_OUTCOME_COMPLETED_CLEAN);
                db.record_settled_review_skip(
                    &execution,
                    &id,
                    Some("new"),
                    REVIEW_GATE_OUTCOME_SKIPPED_NOOP,
                    Some("old"),
                    None,
                )
                .unwrap();
            } else {
                db.record_settled_review_skip(&execution, &id, Some("new"), outcome, None, None)
                    .unwrap();
            }
            assert_skip_blocks_automatic_admission(&db, &id, "new");
        }
    }
}

#[test]
fn stale_capacity_marker_without_admission_is_not_a_reservation() {
    let (db, _, id, _) = fixture();
    db.file_admission_deferred_attention(&id, "https://github.com/test/repo/pull/7")
        .unwrap();
    let live = match db
        .create_pre_merge_review_batch(skip_batch_input(&id, "other"), "https://github.com/test/repo")
        .unwrap()
    {
        crate::ReviewBatchDispatch::Created { batch, .. } => batch,
        other => panic!("expected a live batch at another head, got {other:?}"),
    };
    assert!(
        db.list_tasks_awaiting_pre_merge_review_admission().unwrap().is_empty(),
        "a live batch at another head must not be an admission candidate"
    );
    // Stale batch members are terminal, so queued-execution waits cannot mask
    // the review reservation classification on the current head.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed' WHERE id IN
         (SELECT execution_id FROM pr_review_batch_members WHERE batch_id = ?1)",
            [&live.id],
        )
        .unwrap();
    // Admission consumes the old marker; model a stale marker filed afterward.
    db.file_admission_deferred_attention(&id, "https://github.com/test/repo/pull/7")
        .unwrap();
    db.set_review_skip_settlement(false).unwrap();
    assert_eq!(
        db.get_task_runtime(&id).unwrap().dispatch_wait_reason.as_deref(),
        Some("review_reservation")
    );
    db.set_review_skip_settlement(true).unwrap();
    let runtime = db.get_task_runtime(&id).unwrap();
    assert_ne!(runtime.dispatch_wait_reason.as_deref(), Some("review_reservation"));
    assert!(
        runtime
            .dispatch_wait_label
            .as_deref()
            .is_none_or(|label| !label.contains("review pool full")),
        "{}",
        runtime.dispatch_wait_label.unwrap_or_default()
    );
}

#[test]
fn cycle_bound_attention_outranks_live_review_without_a_skip() {
    let (db, _, id, _) = fixture();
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
        Some("human_review")
    );
}

#[test]
fn skipped_noop_chain_clearance_does_not_claim_verified_clean() {
    let (db, product, id, execution) = fixture();
    db.record_settled_review_skip(
        &execution,
        &id,
        Some("new"),
        REVIEW_GATE_OUTCOME_SKIPPED_NOOP,
        None,
        None,
    )
    .unwrap();
    let chain = vec!["old".to_owned(), "new".to_owned()];
    assert_eq!(
        db.merge_intent_review_clearance(&id, Some(&chain)).unwrap(),
        MergeIntentReviewClearance::NothingToReview
    );
    assert!(
        db.get_task_runtime(&id)
            .unwrap()
            .dispatch_wait_label
            .unwrap()
            .contains("Merge may proceed")
    );
    let task = card(&db, &product, &id);
    assert_eq!(
        task.ai_review_badge.as_ref().unwrap().label,
        "AI review: not verified clean"
    );
    assert_eq!(
        task.ai_review_badge.as_ref().unwrap().skip_gate_outcome.as_deref(),
        Some(REVIEW_GATE_OUTCOME_SKIPPED_NOOP)
    );
}

#[test]
fn approved_owner_with_a_skipped_head_awaits_merge() {
    for outcome in [REVIEW_GATE_OUTCOME_SKIPPED_CYCLE_CAP, REVIEW_GATE_OUTCOME_SKIPPED_NOOP] {
        let (db, product, id, execution) = fixture();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET review_required_state = 'approved' WHERE id = ?1",
                [&id],
            )
            .unwrap();
        db.record_settled_review_skip(&execution, &id, Some("new"), outcome, None, None)
            .unwrap();
        assert_eq!(
            db.get_task_runtime(&id).unwrap().dispatch_wait_reason.as_deref(),
            Some("awaiting_merge")
        );
        assert_eq!(
            card(&db, &product, &id)
                .ai_review_badge
                .unwrap()
                .skip_gate_outcome
                .as_deref(),
            Some(outcome)
        );
    }
}

#[test]
fn disabling_settlement_restores_admission_for_skipped_heads() {
    for enabled in [true, false] {
        let (db, _, id, execution) = fixture();
        fail_newest_batch(&db, &id, "new");
        db.record_settled_review_skip(
            &execution,
            &id,
            Some("new"),
            REVIEW_GATE_OUTCOME_SKIPPED_NOOP,
            None,
            None,
        )
        .unwrap();
        db.set_review_skip_settlement(enabled).unwrap();
        assert_eq!(
            db.list_tasks_awaiting_pre_merge_review_admission().unwrap().len(),
            usize::from(!enabled)
        );
        let dispatch = db
            .create_pre_merge_review_batch(skip_batch_input(&id, "new"), "https://github.com/test/repo")
            .unwrap();
        assert_eq!(matches!(dispatch, crate::ReviewBatchDispatch::AlreadyReviewed), enabled);
    }
}

#[test]
fn active_merge_request_authorizes_review_across_cycle_cap_and_stale_head() {
    let pr_url = "https://github.com/test/repo/pull/7";
    for with_stale_head_batch in [false, true] {
        let (db, product, id, execution) = fixture();
        if with_stale_head_batch {
            complete_stale_head_batch(&db, &id, "old");
        } else {
            verdict(&db, &id, REVIEW_GATE_OUTCOME_COMPLETED_CLEAN);
        }
        db.record_settled_review_skip(
            &execution,
            &id,
            Some("new"),
            REVIEW_GATE_OUTCOME_SKIPPED_CYCLE_CAP,
            Some("old"),
            None,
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

        // Without an active merge request, the cycle-cap skip stays settled and hands back to a human.
        assert!(db.list_tasks_awaiting_pre_merge_review_admission().unwrap().is_empty());
        assert_eq!(
            db.get_task_runtime(&id).unwrap().dispatch_wait_reason.as_deref(),
            Some("human_review")
        );
        assert!(matches!(
            db.create_pre_merge_review_batch(skip_batch_input(&id, "new"), "https://github.com/test/repo")
                .unwrap(),
            crate::ReviewBatchDispatch::AlreadyReviewed
        ));

        // Recording an active merge request authorises pre-merge AI review of the current head.
        db.record_merge_intent(&id, pr_url, Some("old")).unwrap();
        assert_eq!(
            db.list_tasks_awaiting_pre_merge_review_admission()
                .unwrap()
                .into_iter()
                .map(|c| c.task_id)
                .collect::<Vec<_>>(),
            vec![id.clone()]
        );
        let waiting_card = card(&db, &product, &id);
        assert_eq!(waiting_card.ai_review_state.as_deref(), Some("not_reviewed"));
        let popover = waiting_card
            .merge_popover_status
            .expect("active merge request carries merge popover status");
        assert_eq!(popover.next_actor.as_deref(), Some("boss"), "{popover:?}");
        assert_ne!(popover.action.as_deref(), Some("start_review"), "{popover:?}");

        // Disabling `merge_request_current_head_review` restores the cycle-cap suppression.
        db.set_merge_request_current_head_review(false).unwrap();
        assert!(db.list_tasks_awaiting_pre_merge_review_admission().unwrap().is_empty());
        assert_eq!(
            db.get_task_runtime(&id).unwrap().dispatch_wait_reason.as_deref(),
            Some("human_review")
        );
        assert!(matches!(
            db.create_pre_merge_review_batch(skip_batch_input(&id, "new"), "https://github.com/test/repo")
                .unwrap(),
            crate::ReviewBatchDispatch::AlreadyReviewed
        ));

        // Re-enabling admits the pre-merge batch, surfaces `review_reservation` while deferred,
        // and resolves the open cycle-bound attention item on batch creation.
        db.set_merge_request_current_head_review(true).unwrap();
        db.file_admission_deferred_attention(&id, pr_url).unwrap();
        assert_eq!(
            db.get_task_runtime(&id).unwrap().dispatch_wait_reason.as_deref(),
            Some("review_reservation")
        );
        let dispatch = db
            .create_pre_merge_review_batch(skip_batch_input(&id, "new"), "https://github.com/test/repo")
            .unwrap();
        assert!(
            matches!(dispatch, crate::ReviewBatchDispatch::Created { .. }),
            "expected Created, got {dispatch:?}"
        );
        assert!(
            db.list_open_attention_items_of_kind("pr_review_cycle_bound")
                .unwrap()
                .is_empty(),
            "admitting an authorised merge-request review must resolve stale cycle-bound attention"
        );
    }
}

#[test]
fn owner_override_waiting_for_checks_and_noop_skip_do_not_force_review() {
    let pr_url = "https://github.com/test/repo/pull/7";

    // An owner-override Merge press on an unreviewed head while checks run records
    // `reason = 'waiting_for_checks'` with `approved_head_sha = 'new'`. That press
    // intentionally overrides AI review on `'new'` and must not trigger review there,
    // unless a newer head `'newer'` is pushed afterward.
    let (db, _, id, execution) = fixture();
    verdict(&db, &id, REVIEW_GATE_OUTCOME_COMPLETED_CLEAN);
    db.record_settled_review_skip(
        &execution,
        &id,
        Some("new"),
        REVIEW_GATE_OUTCOME_SKIPPED_CYCLE_CAP,
        Some("old"),
        None,
    )
    .unwrap();
    db.record_waiting_merge_intent(&id, pr_url, "new").unwrap();
    assert!(db.list_tasks_awaiting_pre_merge_review_admission().unwrap().is_empty());
    assert!(matches!(
        db.create_pre_merge_review_batch(skip_batch_input(&id, "new"), "https://github.com/test/repo")
            .unwrap(),
        crate::ReviewBatchDispatch::AlreadyReviewed
    ));

    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_head_sha = 'newer' WHERE id = ?1", [&id])
        .unwrap();
    db.record_settled_review_skip(
        &execution,
        &id,
        Some("newer"),
        REVIEW_GATE_OUTCOME_SKIPPED_CYCLE_CAP,
        Some("old"),
        None,
    )
    .unwrap();
    assert_eq!(
        db.list_tasks_awaiting_pre_merge_review_admission().unwrap().len(),
        1,
        "a head pushed after the owner-approved head still requires review"
    );

    // An equivalent-patch noop skip remains settled even under an active merge request.
    let (db, _, id, execution) = fixture();
    verdict(&db, &id, REVIEW_GATE_OUTCOME_COMPLETED_CLEAN);
    db.record_settled_review_skip(
        &execution,
        &id,
        Some("new"),
        REVIEW_GATE_OUTCOME_SKIPPED_NOOP_CLEAN,
        Some("old"),
        None,
    )
    .unwrap();
    db.record_merge_intent(&id, pr_url, Some("old")).unwrap();
    assert!(db.list_tasks_awaiting_pre_merge_review_admission().unwrap().is_empty());
    assert!(matches!(
        db.create_pre_merge_review_batch(skip_batch_input(&id, "new"), "https://github.com/test/repo")
            .unwrap(),
        crate::ReviewBatchDispatch::AlreadyReviewed
    ));
}

#[test]
fn standing_request_readmission_still_admits_waiting_for_checks_head_without_batch_or_verdict() {
    let pr_url = "https://github.com/test/repo/pull/7";
    let (db, _, id, _) = fixture();
    verdict(&db, &id, REVIEW_GATE_OUTCOME_COMPLETED_CLEAN);
    // A merge-flow rebase accepted with `waiting_for_checks` pins `approved_head_sha = 'new'`
    // with no batch or verdict on `'new'`. Standing-request readmission must still cover it
    // even when `merge_request_current_head_review` is enabled.
    db.record_waiting_merge_intent(&id, pr_url, "new").unwrap();
    assert_eq!(
        db.list_tasks_awaiting_pre_merge_review_admission()
            .unwrap()
            .into_iter()
            .map(|c| c.task_id)
            .collect::<Vec<_>>(),
        vec![id.clone()]
    );

    db.set_merge_review_standing_request_readmission(false).unwrap();
    assert!(db.list_tasks_awaiting_pre_merge_review_admission().unwrap().is_empty());
}

#[test]
fn skip_evidence_is_recorded_without_a_merge_request_or_enabled_settlement() {
    let (db, _, id, execution) = fixture();
    db.set_merge_intent_review_fix_settlement(false).unwrap();
    db.record_settled_review_skip(
        &execution,
        &id,
        Some("new"),
        REVIEW_GATE_OUTCOME_SKIPPED_NOOP,
        None,
        Some("trivial_diff"),
    )
    .unwrap();
    assert_eq!(
        db.review_skip_reason(&id, "new").unwrap().as_deref(),
        Some("trivial_diff")
    );
    db.set_merge_intent_review_fix_settlement(true).unwrap();
    assert_eq!(
        db.review_skip_reason(&id, "new").unwrap().as_deref(),
        Some("trivial_diff")
    );
    assert_eq!(db.review_skip_reason(&id, "other").unwrap(), None);
    db.record_skip_review_verdict_with_reason(
        &execution,
        &id,
        Some("legacy"),
        REVIEW_GATE_OUTCOME_SKIPPED_NOOP,
        "pure_rebase",
    )
    .unwrap();
    assert_eq!(
        db.review_skip_reason(&id, "legacy").unwrap().as_deref(),
        Some("pure_rebase")
    );
}

#[test]
fn skip_evidence_lives_and_expires_with_its_verdict() {
    let (db, _, id, execution) = fixture();
    db.record_settled_review_skip(
        &execution,
        &id,
        Some("new"),
        REVIEW_GATE_OUTCOME_SKIPPED_NOOP,
        None,
        Some("trivial_diff"),
    )
    .unwrap();
    assert_eq!(
        db.review_skip_reason(&id, "new").unwrap().as_deref(),
        Some("trivial_diff")
    );
    let conn = db.connect().unwrap();
    assert!(
        !conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM metadata WHERE key GLOB 'review_fix_skip:*')",
                [],
                |r| r.get::<_, bool>(0)
            )
            .unwrap()
    );
    conn.execute("DELETE FROM pr_review_verdicts WHERE execution_id = ?1", [&execution])
        .unwrap();
    drop(conn);
    assert_eq!(db.review_skip_reason(&id, "new").unwrap(), None);
}

#[test]
fn legacy_skip_metadata_migrates_without_losing_head_evidence() {
    let (db, _, id, execution) = fixture();
    db.record_skip_review_verdict(&execution, &id, Some("new"), REVIEW_GATE_OUTCOME_SKIPPED_NOOP)
        .unwrap();
    let conn = db.connect().unwrap();
    conn.execute_batch("ALTER TABLE pr_review_verdicts DROP COLUMN skip_reason")
        .unwrap();
    conn.execute(
        "INSERT INTO metadata(key, value) VALUES (?1, 'trivial_diff')",
        [format!("review_fix_skip:{id}:new")],
    )
    .unwrap();
    crate::review_skip_policy::migrate_verdict_skip_reason(&conn).unwrap();
    crate::review_skip_policy::migrate_verdict_skip_reason(&conn).unwrap();
    assert_eq!(
        crate::review_skip_policy::reason_at_head(&conn, &id, "new")
            .unwrap()
            .as_deref(),
        Some("trivial_diff")
    );
    assert!(
        !conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM metadata WHERE key GLOB 'review_fix_skip:*')",
                [],
                |r| r.get::<_, bool>(0)
            )
            .unwrap()
    );
}

#[test]
fn unknown_skip_reason_rolls_back_instead_of_granting_a_cycle_cap_verdict() {
    let (db, _, id, execution) = fixture();
    assert!(
        db.record_settled_review_skip(
            &execution,
            &id,
            Some("new"),
            REVIEW_GATE_OUTCOME_SKIPPED_NOOP,
            None,
            Some("trival_diff")
        )
        .is_err()
    );
    assert!(db.review_verdicts_for_work_item(&id).unwrap().is_empty());
}
