use super::*;

/// Historical follow-ups do not require a classified marker.
#[test]
fn historical_followup_has_no_classification_parse_warning() {
    let (_dir, db) = open_db();
    let (execution_id, _) = execution_for_new_chore(&db, "Verify historical followup");
    let conn = db.connect().unwrap();
    let task = crate::deferred_scope::create_followup_in_tx(
        &conn,
        None,
        &execution_id,
        "historical-proposal",
        "[deferred-scope] summary=\"Additional verification\" reason=\"Needs access\"",
    )
    .unwrap();
    assert!(task.description.contains("Additional verification"));
    assert!(!task.description.contains("Parse warning"), "{}", task.description);
}

#[test]
fn classified_deferred_scope_cannot_create_an_unclassified_followup() {
    let (_dir, db) = open_db();
    let (execution_id, chore_id) = execution_for_new_chore(&db, "Cleanup");
    let result = db.submit_worker_proposal(SubmitWorkerProposalInput {
        execution_id: &execution_id,
        work_item_id: &chore_id,
        kind: ProposalKind::DeferredScope,
        payload_json: r#"{"summary":"remaining parser tests","reason":"separate pass","finding":"C1"}"#,
        idempotency_key: "missing-category",
    });
    assert!(format!("{:#}", result.unwrap_err()).contains("requires category"));
    assert!(
        db.find_worker_proposal_by_idempotency_key(&execution_id, "missing-category")
            .unwrap()
            .is_none()
    );
}

#[test]
fn auto_apply_deferred_scope_later_creates_candidate_and_appends_audit_line_without_creating_task() {
    let (_dir, db) = open_db();
    let (execution_id, chore_id) = execution_for_new_chore(&db, "Cleanup");
    let product_id = match db.get_work_item(&chore_id).unwrap() {
        boss_protocol::WorkItem::Chore(t) | boss_protocol::WorkItem::Task(t) => t.product_id,
        other => panic!("expected chore/task, got {other:?}"),
    };

    let outcome = submit(
        &db,
        &execution_id,
        &chore_id,
        ProposalKind::DeferredScope,
        r#"{"category":"later","summary":"third data source wiring","reason":"needs a new ingestion pipeline"}"#,
        "key-1",
    )
    .unwrap();

    assert_eq!(outcome.proposal.state, ProposalState::Applied);
    let applied_ref = outcome.proposal.applied_ref.unwrap();
    let candidate = db
        .get_candidate(&applied_ref)
        .unwrap()
        .expect("later deferred_scope must create a stored candidate");
    assert_eq!(candidate.state, "unreviewed");
    let notice: String = db.connect().unwrap().query_row(
        "SELECT body_markdown FROM work_attention_items WHERE work_item_id = ?1 AND kind = 'deferred_scope_candidate_notice' AND status = 'open'",
        [&chore_id], |row| row.get(0),
    ).unwrap();
    assert!(notice.contains("third data source wiring"));
    assert!(notice.contains("no task is scheduled"));
    let tree = db.get_work_tree(&product_id).unwrap();
    assert!(
        tree.attention_items
            .iter()
            .any(|item| { item.work_item_id.as_deref() == Some(chore_id.as_str()) && item.body_markdown == notice }),
        "the origin notice must reach the product snapshot without a separate details fetch"
    );
    assert!(candidate.name.contains("third data source wiring"));
    assert!(candidate.rationale.contains("needs a new ingestion pipeline"));
    assert_eq!(
        db.list_tasks(&product_id, None, None, false).unwrap().len(),
        1,
        "deferred_scope must never auto-create a task"
    );

    let work_item = db.get_work_item(&chore_id).unwrap();
    let description = match &work_item {
        boss_protocol::WorkItem::Task(t) | boss_protocol::WorkItem::Chore(t) => t.description.clone(),
        other => panic!("expected a task/chore work item, got {other:?}"),
    };
    assert!(description.contains("[deferred-scope] epoch"), "{description}");
    assert!(description.contains(r#"category="later""#), "{description}");
    assert!(
        description.contains(r#"summary="third data source wiring""#),
        "{description}"
    );
}

#[test]
fn a_failed_post_commit_audit_append_leaves_the_committed_proposal_standing() {
    let (_dir, db) = open_db();
    let (execution_id, _chore_id) = execution_for_new_chore(&db, "Cleanup");

    let outcome = submit(
        &db,
        &execution_id,
        "task_that_does_not_exist",
        ProposalKind::DeferredScope,
        r#"{"category":"later","summary":"third data source wiring","reason":"needs a new ingestion pipeline"}"#,
        "key-1",
    )
    .unwrap();

    assert_eq!(outcome.proposal.state, ProposalState::Applied);
    let applied_ref = outcome.proposal.applied_ref.unwrap();
    assert!(
        db.get_candidate(&applied_ref).unwrap().is_some(),
        "the candidate committed with the proposal row"
    );
    assert!(
        db.find_worker_proposal_by_idempotency_key(&execution_id, "key-1")
            .unwrap()
            .is_some(),
        "the proposal row is durable"
    );
}

/// Storage owns description-trail appends:
/// it adds the line verbatim after the existing text.
#[test]
fn append_work_item_description_line_adds_the_line_verbatim_to_the_description() {
    let (_dir, db) = open_db();
    let (_execution_id, chore_id) = execution_for_new_chore(&db, "Cleanup");
    let description = |db: &WorkDb| match db.get_work_item(&chore_id).unwrap() {
        boss_protocol::WorkItem::Task(t) | boss_protocol::WorkItem::Chore(t) => t.description,
        other => panic!("expected a task/chore work item, got {other:?}"),
    };
    let before = description(&db);

    db.append_work_item_description_line(&chore_id, "\n[doc-detector] first line")
        .unwrap();
    db.append_work_item_description_line(&chore_id, "\n[doc-detector] second line")
        .unwrap();

    assert_eq!(
        description(&db),
        format!("{before}\n[doc-detector] first line\n[doc-detector] second line")
    );
    assert!(
        db.append_work_item_description_line("task_that_does_not_exist", "\nx")
            .is_err()
    );
}

#[test]
fn concurrent_description_appends_preserve_every_line() {
    let (_dir, db) = open_db();
    let (_execution_id, chore_id) = execution_for_new_chore(&db, "Cleanup");
    let barrier = std::sync::Barrier::new(8);
    std::thread::scope(|scope| {
        for writer in 0..8 {
            let db = &db;
            let chore_id = &chore_id;
            let barrier = &barrier;
            scope.spawn(move || {
                barrier.wait();
                for line in 0..10 {
                    db.append_work_item_description_line(chore_id, &format!("\nwriter {writer} line {line}"))
                        .unwrap();
                }
            });
        }
    });
    let WorkItem::Chore(task) = db.get_work_item(&chore_id).unwrap() else {
        panic!("expected a chore");
    };
    for writer in 0..8 {
        for line in 0..10 {
            let expected = format!("writer {writer} line {line}");
            assert_eq!(task.description.lines().filter(|text| *text == expected).count(), 1);
        }
    }
}

#[test]
fn auto_apply_deferred_scope_blocked_records_origin_gap_without_creating_task_or_candidate() {
    let (_dir, db) = open_db();
    let (execution_id, chore_id) = execution_for_new_chore(&db, "Cleanup");
    let product_id = match db.get_work_item(&chore_id).unwrap() {
        boss_protocol::WorkItem::Chore(t) | boss_protocol::WorkItem::Task(t) => t.product_id,
        other => panic!("expected chore/task, got {other:?}"),
    };

    let outcome = submit(
        &db,
        &execution_id,
        &chore_id,
        ProposalKind::DeferredScope,
        r#"{"category":"blocked","blocker_kind":"access","unblock_condition":"Grant Buildkite read access","summary":"live pipeline verification","reason":"worker has no Buildkite credentials"}"#,
        "key-blocked-1",
    )
    .unwrap();
    let gap_id = outcome.proposal.applied_ref.unwrap();
    let gap = db.origin_gap(&gap_id).unwrap().expect("origin gap recorded");
    assert_eq!(gap.blocker_kind, crate::origin_gaps::BlockerKind::Access);
    assert_eq!(gap.unblock_condition, "Grant Buildkite read access");
    assert!(db.list_candidates(&product_id).unwrap().is_empty());
    assert_eq!(db.list_tasks(&product_id, None, None, false).unwrap().len(), 1);
}
