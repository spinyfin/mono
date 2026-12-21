//! Persisted reviewer-pair setting, non-substitution of the authored row
//! driver, and the `agy_reviewer` role CHECK migration.
use boss_protocol::{ReviewDrivers, WorkItemPatch};

use super::*;

fn dispatched_leaf_roles(db: &WorkDb, batch_id: &str) -> Vec<(ReviewBatchMemberRole, String)> {
    db.review_batch_members(batch_id)
        .unwrap()
        .into_iter()
        .filter(|member| member.role.leaf_driver_slug().is_some())
        .map(|member| (member.role, member.requested_driver))
        .collect()
}

#[test]
fn review_drivers_default_to_claude_and_codex_and_reject_invalid_pairs() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("review-drivers-validate")).unwrap();
    assert_eq!(db.get_review_drivers().unwrap(), ReviewDrivers::default());
    assert_eq!(
        db.get_metadata("review_drivers").unwrap(),
        None,
        "default must not write a metadata row"
    );

    let stored = db.set_review_drivers(ReviewDrivers::new("codex", "agy")).unwrap();
    assert_eq!(stored.drivers, ["codex".to_owned(), "agy".to_owned()]);
    assert_eq!(db.get_review_drivers().unwrap(), stored);

    for bad in [
        ReviewDrivers::new("claude", "claude"),
        ReviewDrivers::new("claude", "grok"),
        ReviewDrivers::new("unknown", "claude"),
        ReviewDrivers::new("claude", ""),
    ] {
        let err = db.set_review_drivers(bad).unwrap_err();
        assert!(err.to_string().contains("review_drivers"), "unexpected error: {err:#}");
        assert_eq!(db.get_review_drivers().unwrap(), stored);
    }

    db.set_metadata("review_drivers", "{not json").unwrap();
    assert!(db.get_review_drivers().unwrap_err().to_string().contains("unparseable"));
}

#[test]
fn reviewer_pair_is_independent_of_the_authored_row_driver() {
    let pairs = [
        ReviewDrivers::new("claude", "codex"),
        ReviewDrivers::new("claude", "agy"),
        ReviewDrivers::new("codex", "agy"),
    ];
    let authors = ["claude", "codex", "agy"];
    for pair in &pairs {
        let expected: Vec<(ReviewBatchMemberRole, String)> = pair
            .drivers
            .iter()
            .map(|slug| {
                (
                    ReviewBatchMemberRole::from_leaf_driver_slug(slug).expect(slug),
                    slug.clone(),
                )
            })
            .collect();
        for author in authors {
            let db = crate::test_support::open_with_cached_schema(temp_db_path(&format!(
                "pair-{}-{}",
                pair.drivers[0], author
            )))
            .unwrap();
            db.set_review_drivers(pair.clone()).unwrap();
            let product = create_test_product(&db);
            let root = create_test_chore_manual(&db, product.id, format!("{author} authored"));
            db.update_work_item(
                &root.id,
                WorkItemPatch {
                    driver: Some(author.to_owned()),
                    ..Default::default()
                },
            )
            .unwrap();
            let ReviewBatchDispatch::Created { batch, executions } = db
                .create_pre_merge_review_batch(
                    batch_input(root.id, "head-sha", ReviewBatchPhase::PreMerge),
                    "https://github.com/example/repo",
                )
                .unwrap()
            else {
                panic!("expected new batch for {author} + {:?}", pair.drivers)
            };
            assert_eq!(executions.len(), 2);
            let mut members = dispatched_leaf_roles(&db, &batch.id);
            members.sort_by_key(|(role, _)| role.as_str().to_owned());
            let mut expected_sorted = expected.clone();
            expected_sorted.sort_by_key(|(role, _)| role.as_str().to_owned());
            assert_eq!(members, expected_sorted, "author={author} pair={:?}", pair.drivers);
        }
    }
}

#[test]
fn changing_the_reviewer_pair_does_not_rewrite_a_running_batch() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("review-drivers-running-batch")).unwrap();
    let product = create_test_product(&db);
    let first = create_test_chore_manual(&db, product.id.clone(), "first");
    let ReviewBatchDispatch::Created { batch, .. } = db
        .create_pre_merge_review_batch(
            batch_input(first.id, "head-one", ReviewBatchPhase::PreMerge),
            "https://github.com/example/repo",
        )
        .unwrap()
    else {
        panic!("expected first batch")
    };
    let original = dispatched_leaf_roles(&db, &batch.id);
    assert_eq!(
        original.iter().map(|(_, driver)| driver.as_str()).collect::<Vec<_>>(),
        vec!["claude", "codex"]
    );

    db.set_review_drivers(ReviewDrivers::new("claude", "agy")).unwrap();
    assert_eq!(dispatched_leaf_roles(&db, &batch.id), original);

    let second = create_test_chore_manual(&db, product.id, "second");
    let ReviewBatchDispatch::Created { batch: next, .. } = db
        .create_pre_merge_review_batch(
            batch_input(second.id, "head-two", ReviewBatchPhase::PreMerge),
            "https://github.com/example/repo",
        )
        .unwrap()
    else {
        panic!("expected second batch")
    };
    let mut next_members = dispatched_leaf_roles(&db, &next.id);
    next_members.sort_by_key(|(role, _)| role.as_str().to_owned());
    assert_eq!(
        next_members,
        vec![
            (ReviewBatchMemberRole::AgyReviewer, "agy".to_owned()),
            (ReviewBatchMemberRole::ClaudeReviewer, "claude".to_owned()),
        ]
    );
}

#[test]
fn agy_leaf_reports_and_supervisor_verdict_follow_the_same_path() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("agy-review-path")).unwrap();
    db.set_review_drivers(ReviewDrivers::new("claude", "agy")).unwrap();
    let product = create_test_product(&db);
    let root = create_test_chore_manual(&db, product.id, "agy review target");
    db.update_work_item(
        &root.id,
        WorkItemPatch {
            driver: Some("codex".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    let ReviewBatchDispatch::Created { batch, executions } = db
        .create_pre_merge_review_batch(
            batch_input(root.id.clone(), "head-sha", ReviewBatchPhase::PreMerge),
            "https://github.com/example/repo",
        )
        .unwrap()
    else {
        panic!("expected new batch")
    };
    let members = db.review_batch_members(&batch.id).unwrap();
    assert!(
        members
            .iter()
            .any(|member| member.role == ReviewBatchMemberRole::AgyReviewer && member.requested_driver == "agy")
    );
    assert!(members.iter().any(|member| member.resolved_model.contains("gemini")));
    for (index, execution) in executions.iter().enumerate() {
        assert_eq!(
            submit_review_report(&db, &execution.id, &root.id, &batch.id, "head-sha", "report")
                .proposal
                .state,
            ProposalState::Applied
        );
        assert_eq!(
            db.review_batch(&batch.id).unwrap().unwrap().status,
            if index == 0 {
                ReviewBatchStatus::Collecting
            } else {
                ReviewBatchStatus::Supervising
            }
        );
    }
    let supervisor = db
        .review_batch_members(&batch.id)
        .unwrap()
        .into_iter()
        .find(|member| member.role == ReviewBatchMemberRole::Supervisor)
        .unwrap();
    let outcome = db
        .submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id: supervisor.execution_id.as_deref().unwrap(),
            work_item_id: &root.id,
            kind: ProposalKind::ReviewVerdict,
            payload_json: &verdict_payload(&batch.id, "head-sha"),
            idempotency_key: "agy-verdict",
        })
        .unwrap()
        .unwrap();
    assert_eq!(outcome.proposal.state, ProposalState::Proposed);
    assert_eq!(
        db.review_batch(&batch.id).unwrap().unwrap().status,
        ReviewBatchStatus::Applying
    );
}

const OLD_ROLE_CHECK: &str =
    "role IN ('claude_reviewer', 'codex_reviewer', 'grok_reviewer', 'supervisor', 'post_merge_reviewer')";

fn member_role_check_sql(conn: &rusqlite::Connection) -> String {
    conn.query_row(
        "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'pr_review_batch_members'",
        [],
        |row| row.get(0),
    )
    .unwrap()
}

fn count_schema_objects(conn: &rusqlite::Connection, kind: &str, like: &str) -> i64 {
    conn.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type = ?1 AND name LIKE ?2",
        rusqlite::params![kind, like],
        |row| row.get(0),
    )
    .unwrap()
}

/// Rewind `pr_review_batch_members` to the shipped pre-migration shape (old
/// role CHECK, no triggers) and forget that the migration ran.
fn rewind_member_table_to_old_shape(conn: &rusqlite::Connection) {
    let current = member_role_check_sql(conn);
    let old_shape = current.replace(
        "role IN ('agy_reviewer', 'claude_reviewer', 'codex_reviewer', 'grok_reviewer', 'supervisor', 'post_merge_reviewer')",
        OLD_ROLE_CHECK,
    );
    assert_ne!(old_shape, current, "current schema must carry the new role CHECK");
    let index_sql: String = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'index' AND name = 'pr_review_batch_members_batch_idx'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    // Dropping the table drops its index and triggers with it.
    conn.execute_batch("DROP TABLE pr_review_batch_members").unwrap();
    conn.execute_batch(&old_shape).unwrap();
    conn.execute_batch(&index_sql).unwrap();
    conn.execute(
        "DELETE FROM schema_migrations WHERE id = ?1",
        [crate::review_drivers::AGY_REVIEWER_ROLE_MIGRATION_ID],
    )
    .unwrap();
}

#[test]
fn agy_reviewer_role_migration_preserves_populated_rows_and_is_idempotent() {
    let (_dir, path) = disk_db_path("agy-role-migration");
    let (batch_id, batch_root_id, seeded) = {
        let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
        let product = create_test_product(&db);
        let root = create_test_chore_manual(&db, product.id, "migration target");
        let batch_root_id = root.id.clone();
        let ReviewBatchDispatch::Created { batch, .. } = db
            .create_pre_merge_review_batch(
                batch_input(root.id, "head-sha", ReviewBatchPhase::PreMerge),
                "https://github.com/example/repo",
            )
            .unwrap()
        else {
            panic!("expected new batch")
        };
        let supervisor_execution = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(batch_root_id.clone())
                    .kind(ExecutionKind::PrReview)
                    .status(ExecutionStatus::Ready)
                    .build(),
            )
            .unwrap();
        let conn = db.connect().unwrap();
        // Give the members distinct, non-default values in the nullable columns.
        conn.execute(
            "UPDATE pr_review_batch_members SET report_proposal_id = 'prop-' || id, terminal_at = '2026-01-01T00:00:00Z'
              WHERE batch_id = ?1 AND role = 'claude_reviewer'",
            [&batch.id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pr_review_batch_members
                 (id, batch_id, attempt, created_at, provider_effort, requested_driver, resolved_model, role, status,
                  updated_at, execution_id, report_proposal_id, terminal_at)
             VALUES ('rvm-supervisor', ?1, 1, 't0', 'high', 'claude', 'opus', 'supervisor', 'reported',
                     't1', ?2, 'prop-supervisor', 't2')",
            rusqlite::params![batch.id, supervisor_execution.id],
        )
        .unwrap();
        let columns = "id, batch_id, attempt, created_at, provider_effort, requested_driver, resolved_model, role, \
                       status, updated_at, execution_id, report_proposal_id, terminal_at";
        let rows = |conn: &rusqlite::Connection| -> Vec<Vec<rusqlite::types::Value>> {
            let mut stmt = conn
                .prepare(&format!("SELECT {columns} FROM pr_review_batch_members ORDER BY id"))
                .unwrap();
            stmt.query_map([], |row| {
                (0..13)
                    .map(|index| row.get::<_, rusqlite::types::Value>(index))
                    .collect()
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
        };
        let before = rows(&conn);
        assert!(before.len() >= 3, "leaves and supervisor must be seeded: {before:?}");
        assert!(
            before
                .iter()
                .any(|row| row[7] == rusqlite::types::Value::Text("supervisor".into())
                    && row[10] != rusqlite::types::Value::Null),
            "supervisor row with execution_id must be seeded"
        );
        assert!(
            before.iter().any(|row| row[11] != rusqlite::types::Value::Null),
            "a report_proposal_id must be seeded"
        );
        rewind_member_table_to_old_shape(&conn);
        // The rewind keeps no rows (the table was rebuilt); reload them under the old shape.
        for row in &before {
            conn.execute(
                &format!("INSERT INTO pr_review_batch_members ({columns}) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)"),
                rusqlite::params_from_iter(row.iter()),
            )
            .unwrap();
        }
        assert!(member_role_check_sql(&conn).contains(OLD_ROLE_CHECK));
        assert_eq!(
            count_schema_objects(&conn, "trigger", "board_changes_pr_review_batch_members_%"),
            0
        );
        assert!(
            conn.execute(
                "UPDATE pr_review_batch_members SET role = 'agy_reviewer' WHERE role = 'claude_reviewer'",
                []
            )
            .is_err(),
            "the old shape must reject agy_reviewer"
        );
        (batch.id, batch_root_id, before)
    };

    // Reopening runs the migration through the registry over the populated old table.
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let conn = db.connect().unwrap();
    let columns = "id, batch_id, attempt, created_at, provider_effort, requested_driver, resolved_model, role, \
                   status, updated_at, execution_id, report_proposal_id, terminal_at";
    let after: Vec<Vec<rusqlite::types::Value>> = conn
        .prepare(&format!("SELECT {columns} FROM pr_review_batch_members ORDER BY id"))
        .unwrap()
        .query_map([], |row| {
            (0..13)
                .map(|index| row.get::<_, rusqlite::types::Value>(index))
                .collect()
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(after, seeded, "every row and column must survive the rebuild");
    let sql = member_role_check_sql(&conn);
    assert!(sql.contains("agy_reviewer"), "{sql}");
    assert_eq!(
        count_schema_objects(&conn, "index", "pr_review_batch_members_batch_idx"),
        1
    );
    assert_eq!(
        count_schema_objects(&conn, "trigger", "board_changes_pr_review_batch_members_%"),
        3
    );
    let applied: i64 = conn
        .query_row(
            "SELECT count(*) FROM schema_migrations WHERE id = ?1",
            [crate::review_drivers::AGY_REVIEWER_ROLE_MIGRATION_ID],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(applied, 1);

    // agy_reviewer is accepted; an unknown role is still rejected.
    // Bind the agy member to a real execution so all three board_changes
    // triggers (INSERT, UPDATE, DELETE) resolve and journal the work item.
    drop(conn);
    let agy_execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(batch_root_id.clone())
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    let conn = db.connect().unwrap();
    let max_board_seq = |conn: &rusqlite::Connection| -> i64 {
        conn.query_row("SELECT COALESCE(max(sequence), 0) FROM board_changes", [], |row| {
            row.get(0)
        })
        .unwrap()
    };
    let assert_journaled = |conn: &rusqlite::Connection, after_seq: i64, op: &str| -> i64 {
        let mut stmt = conn
            .prepare("SELECT sequence, item_id FROM board_changes WHERE sequence > ?1 ORDER BY sequence")
            .unwrap();
        let rows: Vec<(i64, Option<String>)> = stmt
            .query_map([after_seq], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(
            rows.iter()
                .any(|(_, item_id)| item_id.as_deref() == Some(batch_root_id.as_str())),
            "the recreated board_changes trigger must journal work item {batch_root_id} on {op}; got {rows:?}"
        );
        rows.last().unwrap().0
    };
    let insert = |role: &str, id: &str, attempt: i64, execution_id: Option<&str>| {
        conn.execute(
            "INSERT INTO pr_review_batch_members
                 (id, batch_id, attempt, created_at, provider_effort, requested_driver, resolved_model, role, status, updated_at, execution_id)
             VALUES (?1, ?2, ?3, 't', 'medium', 'agy', 'm', ?4, 'pending', 't', ?5)",
            rusqlite::params![id, batch_id, attempt, role, execution_id],
        )
    };
    let seq = max_board_seq(&conn);
    insert("agy_reviewer", "agy-member", 9, Some(&agy_execution.id)).unwrap();
    let seq = assert_journaled(&conn, seq, "INSERT");
    assert!(insert("unknown_reviewer", "bad-member", 10, None).is_err());

    conn.execute(
        "UPDATE pr_review_batch_members SET role = 'codex_reviewer' WHERE id = 'agy-member'",
        [],
    )
    .unwrap();
    let seq = assert_journaled(&conn, seq, "UPDATE");

    conn.execute("DELETE FROM pr_review_batch_members WHERE id = 'agy-member'", [])
        .unwrap();
    let _ = assert_journaled(&conn, seq, "DELETE");
    drop(conn);
    drop(db);

    // A further reopen is a no-op.
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let conn = db.connect().unwrap();
    assert_eq!(
        count_schema_objects(&conn, "trigger", "board_changes_pr_review_batch_members_%"),
        3
    );
    let member_count: i64 = conn
        .query_row("SELECT count(*) FROM pr_review_batch_members", [], |row| row.get(0))
        .unwrap();
    assert_eq!(member_count as usize, seeded.len());
}

#[test]
fn light_single_reviewer_batch_ignores_stored_pair_and_invalid_metadata() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("review-drivers-light-ignores-pair")).unwrap();
    let product = create_test_product(&db);

    // A non-default (codex, agy) pair must not affect a Light single-reviewer batch.
    db.set_review_drivers(ReviewDrivers::new("codex", "agy")).unwrap();
    let first = create_test_chore_manual(&db, product.id.clone(), "light with pair");
    let mut first_input = batch_input(first.id, "head-sha-1", ReviewBatchPhase::PreMerge);
    first_input.single_reviewer_light = true;
    let ReviewBatchDispatch::Created { batch, executions } = db
        .create_pre_merge_review_batch(first_input, "https://github.com/example/repo")
        .unwrap()
    else {
        panic!("expected new Light review batch when a custom pair is configured")
    };
    assert_eq!(executions.len(), 1);
    assert_eq!(
        dispatched_leaf_roles(&db, &batch.id),
        vec![(ReviewBatchMemberRole::ClaudeReviewer, "claude".to_owned())]
    );

    // Invalid review_drivers metadata must not block Light dispatch either.
    db.set_metadata("review_drivers", "{not json").unwrap();
    assert!(db.get_review_drivers().is_err());
    let second = create_test_chore_manual(&db, product.id, "light with invalid metadata");
    let mut second_input = batch_input(second.id, "head-sha-2", ReviewBatchPhase::PreMerge);
    second_input.single_reviewer_light = true;
    let ReviewBatchDispatch::Created { batch, executions } = db
        .create_pre_merge_review_batch(second_input, "https://github.com/example/repo")
        .unwrap()
    else {
        panic!("expected new Light review batch even when review_drivers metadata is invalid")
    };
    assert_eq!(executions.len(), 1);
    assert_eq!(
        dispatched_leaf_roles(&db, &batch.id),
        vec![(ReviewBatchMemberRole::ClaudeReviewer, "claude".to_owned())]
    );
}
