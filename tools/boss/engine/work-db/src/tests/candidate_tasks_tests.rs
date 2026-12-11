use super::*;

fn input(origin: &Task, key: &str) -> CandidateIntake {
    CandidateIntake::builder()
        .source_key(key)
        .work_item_id(&origin.id)
        .name("Repair widget parser")
        .description("Widget parser drops the final record")
        .rationale("Reproduced a dropped record")
        .build()
}

fn created(outcome: CandidateIntakeOutcome) -> String {
    match outcome {
        CandidateIntakeOutcome::Created(id) => id,
        other => panic!("expected new candidate, got {other:?}"),
    }
}

#[test]
fn candidate_intake_merges_origins_without_creating_work() {
    let db = WorkDb::open(temp_db_path("candidates")).unwrap();
    let product = create_test_product(&db);
    let first = create_test_chore_manual(&db, product.id.clone(), "Investigate records");

    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = 'https://github.com/spinyfin/mono/pull/1' WHERE id = ?1",
            [&first.id],
        )
        .unwrap();
    let second = db
        .create_revision(
            revision_input(&first.id),
            &FakePrStateChecker::always(PrOpenState::Open),
        )
        .unwrap();
    assert!(second.pr_url.is_none());
    let before = db.list_tasks(&product.id, None, None, false).unwrap();
    let id = created(db.intake_candidate(&input(&first, "first")).unwrap());
    assert_eq!(
        db.intake_candidate(&input(&first, "first")).unwrap(),
        CandidateIntakeOutcome::Merged(id.clone())
    );
    assert_eq!(
        db.intake_candidate(&input(&second, "second")).unwrap(),
        CandidateIntakeOutcome::Merged(id.clone())
    );
    let origins = db.candidate_origins(&id).unwrap();
    assert_eq!(origins.len(), 2);
    assert_eq!(origins[0].work_item_id, first.id);
    assert_eq!(origins[0].chain_root_id, first.id);
    assert_eq!(
        origins[0].pr_url.as_deref(),
        Some("https://github.com/spinyfin/mono/pull/1")
    );
    assert_eq!(origins[1].work_item_id, second.id);
    assert_eq!(origins[1].chain_root_id, first.id);
    assert_eq!(
        origins[1].pr_url.as_deref(),
        Some("https://github.com/spinyfin/mono/pull/1")
    );
    assert_eq!(origins[1].rationale, "Reproduced a dropped record");
    assert_eq!(
        db.list_tasks(&product.id, None, None, false).unwrap().len(),
        before.len()
    );
    assert_eq!(db.get_candidate(&id).unwrap().unwrap().state, "unreviewed");
    assert!(db.review_candidate(&id, true, None).unwrap());
    assert_eq!(db.get_candidate(&id).unwrap().unwrap().state, "kept");
}

#[test]
fn candidate_intake_suppresses_open_tasks_and_recent_rejections() {
    let db = WorkDb::open(temp_db_path("candidate-suppression")).unwrap();
    let product = create_test_product(&db);
    let origin = create_test_chore_manual(&db, product.id.clone(), "Investigate records");
    let duplicate = create_test_chore_manual(&db, product.id.clone(), "Repair widget parser");
    assert_eq!(
        db.intake_candidate(&input(&origin, "duplicate")).unwrap(),
        CandidateIntakeOutcome::DuplicateTask(duplicate.id.clone())
    );
    assert!(db.list_candidates(&product.id).unwrap().is_empty());
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&duplicate.id])
        .unwrap();
    let id = created(db.intake_candidate(&input(&origin, "new")).unwrap());
    assert!(db.review_candidate(&id, false, Some("No longer needed")).unwrap());
    assert_eq!(
        db.get_candidate(&id).unwrap().unwrap().rejection_reason.as_deref(),
        Some("No longer needed")
    );
    assert_eq!(
        db.intake_candidate(&input(&origin, "retry")).unwrap(),
        CandidateIntakeOutcome::PreviouslyRejected(id.clone())
    );
    db.connect()
        .unwrap()
        .execute(
            "UPDATE candidate_tasks SET rejected_at = unixepoch() - 91 * 86400 WHERE id = ?1",
            [&id],
        )
        .unwrap();
    assert_ne!(created(db.intake_candidate(&input(&origin, "expired")).unwrap()), id);
}

#[test]
fn candidate_proposal_flag_preserves_legacy_intake_when_off() {
    for enabled in [false, true] {
        let db = WorkDb::open(temp_db_path("candidate-flag")).unwrap();
        let product = create_test_product(&db);
        let origin = create_test_chore_manual(&db, product.id.clone(), "Investigate records");
        let execution = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&origin.id)
                    .kind(ExecutionKind::ChoreImplementation)
                    .repo_remote_url(TEST_REPO_REMOTE_URL)
                    .build(),
            )
            .unwrap();
        let submit = || {
            db.submit_worker_proposal_with_apply_flags(
            SubmitWorkerProposalInput {
                execution_id: &execution.id,
                work_item_id: &origin.id,
                kind: boss_protocol::ProposalKind::FollowupTask,
                payload_json: r#"{"proposed_name":"Repair widget parser","proposed_description":"Drops final record","rationale":"Reproduced data loss"}"#,
                idempotency_key: "followup",
            },
            ProposalApplyFlags { candidate_tasks: enabled, ..Default::default() },
        ).unwrap().unwrap()
        };
        let outcome = submit();
        assert_eq!(outcome.staged_followup.is_none(), enabled);
        let candidates = db.list_candidates(&product.id).unwrap();
        assert_eq!(candidates.is_empty(), !enabled);
        if enabled {
            assert_eq!(outcome.proposal.applied_ref.as_deref(), Some(candidates[0].id.as_str()));
            assert_eq!(candidates[0].state, "unreviewed");
            assert_eq!(
                db.candidate_origins(&candidates[0].id).unwrap()[0].work_item_id,
                origin.id
            );
        }
        assert!(submit().already_submitted);
        assert_eq!(db.list_tasks(&product.id, None, None, false).unwrap().len(), 1);
    }
}

#[test]
fn candidate_schema_upgrades_existing_database_without_changing_tasks() {
    let (_dir, path) = disk_db_path("candidate-upgrade");
    let db = WorkDb::open(path.clone()).unwrap();
    let product = create_test_product(&db);
    let origin = create_test_chore_manual(&db, product.id.clone(), "Investigate records");
    db.connect()
        .unwrap()
        .execute_batch(&format!(
            "DROP TRIGGER candidate_origin_deleted; DROP TRIGGER candidate_product_archived;
             DROP TABLE candidate_origins; DROP TABLE candidate_tasks;
             DELETE FROM schema_migrations WHERE id IN ('{}', '{}');",
            schema_init::candidate_tasks::MIGRATION_ID,
            schema_init::candidate_closures::MIGRATION_ID
        ))
        .unwrap();
    drop(db);
    let db = WorkDb::open(path).unwrap();
    let id = created(db.intake_candidate(&input(&origin, "upgraded")).unwrap());
    db.init().unwrap();
    assert!(db.get_candidate(&id).unwrap().is_some());
    assert_eq!(db.list_tasks(&product.id, None, None, false).unwrap().len(), 1);
}

#[test]
fn candidate_intake_and_acceptance_rollback_with_the_callers_transaction() {
    let db = WorkDb::open(temp_db_path("candidate-atomic")).unwrap();
    let product = create_test_product(&db);
    let origin = create_test_chore_manual(&db, product.id.clone(), "Investigate records");
    {
        let mut conn = db.connect().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).unwrap();
        candidate_tasks::intake_candidate_in_transaction(&tx, &input(&origin, "rollback")).unwrap();
    }
    assert!(db.list_candidates(&product.id).unwrap().is_empty());
    let id = created(db.intake_candidate(&input(&origin, "committed")).unwrap());
    let task = create_test_chore_manual(&db, product.id.clone(), "Repair widget parser");
    {
        let mut conn = db.connect().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).unwrap();
        assert!(candidate_tasks::accept_candidate_in_transaction(&tx, &id, &task.id).unwrap());
    }
    let closed = db.get_candidate(&id).unwrap().unwrap();
    assert_eq!(closed.state, "unreviewed");
    assert_eq!(closed.closure_reason.as_deref(), Some("duplicate_task"));
    let mut conn = db.connect().unwrap();
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).unwrap();
    assert!(candidate_tasks::accept_candidate_in_transaction(&tx, &id, &task.id).unwrap());
    tx.commit().unwrap();
    drop(conn);
    let candidate = db.get_candidate(&id).unwrap().unwrap();
    assert_eq!(candidate.state, "accepted");
    assert!(candidate.closure_reason.is_none());
    assert!(candidate.duplicate_task_id.is_none());
    assert_eq!(candidate.accepted_task_id.as_deref(), Some(task.id.as_str()));
    assert!(!db.review_candidate(&id, false, Some("Too late")).unwrap());
}

#[test]
fn candidate_origin_resolves_pr_bound_after_intake_and_preserves_snapshot() {
    let db = WorkDb::open(temp_db_path("candidate-late-pr")).unwrap();
    let product = create_test_product(&db);
    let origin = create_test_chore_manual(&db, product.id.clone(), "Investigate records");
    let id = created(db.intake_candidate(&input(&origin, "late")).unwrap());
    assert!(db.candidate_origins(&id).unwrap()[0].pr_url.is_none());
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE tasks SET pr_url = ?2 WHERE id = ?1",
        params![origin.id, "https://github.com/spinyfin/mono/pull/2"],
    )
    .unwrap();
    drop(conn);
    assert_eq!(
        db.candidate_origins(&id).unwrap()[0].pr_url.as_deref(),
        Some("https://github.com/spinyfin/mono/pull/2")
    );
    db.intake_candidate(&input(&origin, "snapshot")).unwrap();
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE tasks SET pr_url = ?2 WHERE id = ?1",
        params![origin.id, "https://github.com/spinyfin/mono/pull/3"],
    )
    .unwrap();
    drop(conn);
    let origins = db.candidate_origins(&id).unwrap();
    assert_eq!(
        origins[1].pr_url.as_deref(),
        Some("https://github.com/spinyfin/mono/pull/2")
    );
}

#[test]
fn candidate_closes_atomically_when_matching_task_is_created() {
    let db = WorkDb::open(temp_db_path("candidate-task-closure")).unwrap();
    let product = create_test_product(&db);
    let origin = create_test_chore_manual(&db, product.id.clone(), "Investigate records");
    let id = created(db.intake_candidate(&input(&origin, "new")).unwrap());
    db.review_candidate(&id, true, None).unwrap();
    {
        let mut conn = db.connect().unwrap();
        let tx = conn.transaction().unwrap();
        insert_chore_with_project_in_tx(
            &tx,
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("Repair widget parser")
                .build(),
            None,
        )
        .unwrap();
        let reason: String = tx
            .query_row(
                "SELECT closure_reason FROM candidate_tasks WHERE id = ?1",
                [&id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(reason, "duplicate_task");
    }
    assert!(db.get_candidate(&id).unwrap().unwrap().closure_reason.is_none());
    let task = create_test_chore_manual(&db, product.id.clone(), "Repair widget parser");
    let closed = db.get_candidate(&id).unwrap().unwrap();
    assert_eq!(closed.closure_reason.as_deref(), Some("duplicate_task"));
    assert_eq!(closed.duplicate_task_id.as_deref(), Some(task.id.as_str()));
    assert!(closed.rejected_at.is_none());
    assert!(!db.review_candidate(&id, false, Some("Too late")).unwrap());
    db.delete_work_item(&task.id).unwrap();
    assert_ne!(created(db.intake_candidate(&input(&origin, "again")).unwrap()), id);
}

#[test]
fn candidate_closes_only_after_all_origins_are_deleted() {
    let db = WorkDb::open(temp_db_path("candidate-origin-closure")).unwrap();
    let product = create_test_product(&db);
    let first = create_test_chore_manual(&db, product.id.clone(), "Investigate records");
    let second = create_test_chore_manual(&db, product.id.clone(), "Audit persistence");
    let id = created(db.intake_candidate(&input(&first, "first")).unwrap());
    db.intake_candidate(&input(&second, "second")).unwrap();
    db.delete_work_item(&first.id).unwrap();
    assert!(db.get_candidate(&id).unwrap().unwrap().closure_reason.is_none());
    db.delete_work_item(&second.id).unwrap();
    let closed = db.get_candidate(&id).unwrap().unwrap();
    assert_eq!(closed.closure_reason.as_deref(), Some("origins_deleted"));
    assert!(closed.rejected_at.is_none());
    assert_eq!(db.candidate_origins(&id).unwrap().len(), 2);
}

#[test]
fn candidate_closes_when_product_is_archived_without_changing_rejections() {
    let db = WorkDb::open(temp_db_path("candidate-archive-closure")).unwrap();
    let product = create_test_product(&db);
    let origin = create_test_chore_manual(&db, product.id.clone(), "Investigate records");
    let rejected = created(db.intake_candidate(&input(&origin, "rejected")).unwrap());
    db.review_candidate(&rejected, false, Some("Unnecessary")).unwrap();
    let mut different = input(&origin, "open");
    different.name = "Improve screenshot scaling".into();
    different.description = "Render screenshots at native resolution".into();
    let open = created(db.intake_candidate(&different).unwrap());
    db.update_product(
        &product.id,
        WorkItemPatch {
            status: Some("archived".into()),
            ..Default::default()
        },
        LAST_STATUS_ACTOR_HUMAN,
    )
    .unwrap();
    assert_eq!(
        db.get_candidate(&open).unwrap().unwrap().closure_reason.as_deref(),
        Some("product_archived")
    );
    let rejected = db.get_candidate(&rejected).unwrap().unwrap();
    assert_eq!(rejected.state, "rejected");
    assert!(rejected.closure_reason.is_none());
    assert_eq!(rejected.rejection_reason.as_deref(), Some("Unnecessary"));
}

#[test]
fn candidate_closure_migration_preserves_existing_candidates() {
    let (_dir, path) = disk_db_path("candidate-closure-upgrade");
    let db = WorkDb::open(path.clone()).unwrap();
    let product = create_test_product(&db);
    let origin = create_test_chore_manual(&db, product.id.clone(), "Investigate records");
    let id = created(db.intake_candidate(&input(&origin, "existing")).unwrap());
    let conn = db.connect().unwrap();
    conn.execute_batch(
        "DROP TRIGGER candidate_origin_deleted; DROP TRIGGER candidate_product_archived;
        ALTER TABLE candidate_tasks DROP COLUMN duplicate_task_id;
        ALTER TABLE candidate_tasks DROP COLUMN closure_reason;",
    )
    .unwrap();
    conn.execute(
        "DELETE FROM schema_migrations WHERE id = ?1",
        [schema_init::candidate_closures::MIGRATION_ID],
    )
    .unwrap();
    drop(conn);
    drop(db);
    let db = WorkDb::open(path).unwrap();
    assert_eq!(db.get_candidate(&id).unwrap().unwrap().state, "unreviewed");
    db.delete_work_item(&origin.id).unwrap();
    assert_eq!(
        db.get_candidate(&id).unwrap().unwrap().closure_reason.as_deref(),
        Some("origins_deleted")
    );
}
