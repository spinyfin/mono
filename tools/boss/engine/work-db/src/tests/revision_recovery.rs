use super::*;

#[test]
fn completed_revision_is_not_redispatched_while_new_head_review_is_running() {
    // PR #143: implementation completed at 04:04:14Z, review started at
    // 04:04:21Z, then another implementation started at 04:06:24Z.
    // Cover reviews attached to either the PR owner or the revision itself.
    for review_on_root in [true, false] {
        let db = WorkDb::open_in_memory().unwrap();
        let product = make_revision_product(&db, "review-running");
        let root = make_in_review_chore(&db, &product, "https://github.com/brianduff/appoint/pull/143");
        let revision = insert_revision_row(&db, &product, &root);
        db.reconcile_product_executions(&product).unwrap();
        let original = executions_for(&db, &revision)[0].0.clone();
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
            [&original],
        )
        .unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'active', autostart = 1 WHERE id = ?1",
            [&revision],
        )
        .unwrap();
        drop(conn);
        let review = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(if review_on_root { root } else { revision.clone() })
                    .kind(ExecutionKind::PrReview)
                    .status(ExecutionStatus::Running)
                    .build(),
            )
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET created_at = '9999999999' WHERE id = ?1",
                [&review.id],
            )
            .unwrap();
        for _ in 0..3 {
            db.reconcile_product_executions(&product).unwrap();
            assert!(db.reconcile_active_dispatch(|id| id == review.id).unwrap().is_empty());
            assert!(db.rescan_active_dispatch().unwrap().is_empty());
            assert!(
                !db.list_orphan_active_candidates(0).unwrap().contains(&revision),
                "the orphan sweep must not offer a completed revision for redispatch"
            );
            let implementations: Vec<_> = db
                .list_executions(Some(&revision))
                .unwrap()
                .into_iter()
                .filter(|e| e.kind == ExecutionKind::RevisionImplementation)
                .collect();
            assert_eq!(implementations.len(), 1);
            assert_eq!(implementations[0].id, original);
            assert_eq!(implementations[0].status, ExecutionStatus::Completed);
            assert_eq!(db.get_execution(&review.id).unwrap().status, ExecutionStatus::Running);
        }
    }
}

#[test]
fn upgrade_rearms_legacy_pr_anchor_failure_once_without_releasing_the_chain() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("work.db");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = make_revision_product(&db, "upgrade");
    let root = make_in_review_chore(&db, &product, "https://github.com/spinyfin/mono/pull/42");
    let revision = insert_revision_row(&db, &product, &root);
    db.reconcile_product_executions(&product).unwrap();
    let before = executions_for(&db, &revision);
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE work_executions SET status = 'failed' WHERE id = ?1",
        [&before[0].0],
    )
    .unwrap();
    conn.execute("UPDATE tasks SET status = 'blocked', autostart = 0, blocked_reason = 'execution_recovery_failed', blocked_detail = 'PR head bookmark pr/42 must resolve to exactly one change; it is conflicted' WHERE id = ?1", [&revision]).unwrap();
    conn.execute_batch(
        "DROP TABLE dispatch_start_failures; DROP TRIGGER review_driver_execution_wait_epoch; ALTER TABLE work_executions DROP COLUMN dispatch_not_before_source; DROP TABLE schema_migrations; INSERT OR REPLACE INTO metadata VALUES ('schema_version', '58');",
    )
    .unwrap();
    drop(conn);
    drop(db);
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    assert_eq!(task_status(&db, &revision), "todo");
    let after = executions_for(&db, &revision);
    assert_eq!(after.len(), 2);
    assert!(
        after
            .iter()
            .any(|(id, status)| id == &before[0].0 && status == "failed")
    );
    assert!(after.iter().any(|(_, status)| status == "waiting_dependency"));
    drop(db);
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    assert_eq!(executions_for(&db, &revision).len(), 2);
}

#[test]
fn completed_revision_is_not_redispatched_while_completion_is_being_consumed() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("revision-completed")).unwrap();
    let product = make_revision_product(&db, "completed");
    let root = make_in_review_chore(&db, &product, "https://github.com/spinyfin/mono/pull/42");
    let revision = insert_revision_row(&db, &product, &root);
    db.reconcile_product_executions(&product).unwrap();
    let before = executions_for(&db, &revision);
    assert_eq!(before.len(), 1);
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
        [&before[0].0],
    )
    .unwrap();
    conn.execute("UPDATE tasks SET status = 'active' WHERE id = ?1", [&revision])
        .unwrap();
    drop(conn);
    for _ in 0..3 {
        db.reconcile_product_executions(&product).unwrap();
        assert_eq!(
            executions_for(&db, &revision),
            vec![(before[0].0.clone(), "completed".into())]
        );
    }
    // A finished review is a later execution of another kind, not permission
    // to run the already-completed implementation again.
    let review = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(revision.clone())
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Completed)
                .build(),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET created_at = '9999999999' WHERE id = ?1",
            [&review.id],
        )
        .unwrap();
    for _ in 0..3 {
        db.reconcile_product_executions(&product).unwrap();
        assert_eq!(executions_for(&db, &revision).len(), 2);
    }
}

#[test]
fn archived_revision_records_an_informational_note_without_blocking_the_chain() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("revision-recovery-note")).unwrap();
    let product = make_revision_product(&db, "archive");
    let root = make_in_review_chore(&db, &product, "https://github.com/spinyfin/mono/pull/42");
    let revision = insert_revision_row(&db, &product, &root);
    db.reconcile_product_executions(&product).unwrap();
    let execution = db.get_execution(&executions_for(&db, &revision)[0].0).unwrap();
    db.record_recovery_fresh_start(
        &execution,
        "exec_next",
        "preserved work is not contained",
        &[("preserved/exec_prior/abc".into(), "abc".into())],
    )
    .unwrap();
    assert!(
        db.list_open_attention_items_of_kind(
            boss_engine_storage_values::attention_kinds::REVISION_CHAIN_RECOVERY_BLOCKED_ATTENTION_KIND
        )
        .unwrap()
        .is_empty()
    );
    let notes = db.list_attention_items_for_work_item(&execution.work_item_id).unwrap();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].status, "resolved");
    assert!(notes[0].body_markdown.contains("preserved/exec_prior/abc"));
    assert!(notes[0].body_markdown.contains("exec_next"));
    assert_eq!(task_status(&db, &revision), "todo");
}
