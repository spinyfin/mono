use super::*;
use crate::task_status_audit;

#[test]
fn ledger_is_atomic_for_bulk_updates_and_failed_statements() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("audit-atomic")).unwrap();
    let product = create_test_product_named(&db, "Atomic");
    let a = create_test_chore_manual(&db, &product.id, "First");
    let b = create_test_chore_manual(&db, &product.id, "Second");
    let mut conn = db.connect().unwrap();
    let count = |c: &Connection| {
        c.query_row("SELECT COUNT(*) FROM task_status_audit", [], |r| r.get::<_, i64>(0))
            .unwrap()
    };
    let before = count(&conn);
    {
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        task_status_audit::execute(
            &tx,
            "bulk_test",
            "human",
            "UPDATE tasks SET autostart = 1 WHERE id IN (?1, ?2)",
            params![a.id, b.id],
        )
        .unwrap();
        assert_eq!(count(&tx), before + 2);
        tx.rollback().unwrap();
    }
    assert_eq!(count(&conn), before);
    assert!(
        task_status_audit::execute(
            &conn,
            "bad_test",
            "engine",
            "UPDATE tasks SET status = 'invalid' WHERE id = ?1",
            [&a.id]
        )
        .is_err()
    );
    assert_eq!(count(&conn), before);
    let context: i64 = conn
        .query_row("SELECT COUNT(*) FROM task_status_audit_context", [], |r| r.get(0))
        .unwrap();
    assert_eq!(context, 0);
    // FAIL retains changes made before the trigger error unless the helper
    // rolls back its savepoint (SQLite's ordinary ABORT already undoes them).
    conn.execute_batch(
        "CREATE TRIGGER fail_after_write AFTER UPDATE OF autostart ON tasks
        BEGIN SELECT RAISE(FAIL, 'failed after row update'); END;",
    )
    .unwrap();
    assert!(
        task_status_audit::execute(
            &conn,
            "partial_failure",
            "engine",
            "UPDATE tasks SET autostart = 1 WHERE id = ?1",
            [&a.id],
        )
        .is_err()
    );
    assert_eq!(count(&conn), before);
    let autostart: bool = conn
        .query_row("SELECT autostart FROM tasks WHERE id = ?1", [&a.id], |r| r.get(0))
        .unwrap();
    assert!(!autostart);
    conn.execute_batch("DROP TRIGGER fail_after_write").unwrap();
    assert_eq!(
        task_status_audit::execute(
            &conn,
            "bulk_test",
            "human",
            "UPDATE tasks SET autostart = 1 WHERE id IN (?1, ?2)",
            params![a.id, b.id],
        )
        .unwrap(),
        2
    );
    let recorded: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM task_status_audit WHERE property = 'autostart'
         AND old_value = '0' AND new_value = '1' AND actor = 'human' AND basis = 'bulk_test'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(recorded, 2);
    assert_eq!(count(&conn), before + 2);
}

#[test]
fn raw_sql_writes_are_recorded_and_unchanged_values_do_not_reset_age() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("audit-raw")).unwrap();
    let product = create_test_product_named(&db, "Raw SQL");
    let task = create_test_chore_manual(&db, &product.id, "Raw write");
    let conn = db.connect().unwrap();
    let initial: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM task_status_audit WHERE work_item_id = ?1 AND old_value IS NULL
         AND basis = 'insert_chore_with_project_in_tx_as_actor' AND actor = 'engine' AND age_is_lower_bound = 0",
            params![task.id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        initial, 7,
        "insert records each tracked property, including NULL reasons"
    );
    conn.execute(
        "UPDATE tasks SET status = 'active', last_status_actor = 'engine' WHERE id = ?1",
        [&task.id],
    )
    .unwrap();
    let (old, new, actor, basis, at): (String, String, String, String, String) = conn
        .query_row(
            "SELECT old_value, new_value, actor, basis, changed_at FROM task_status_audit
         WHERE work_item_id = ?1 AND property = 'status' ORDER BY id DESC LIMIT 1",
            [&task.id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .unwrap();
    assert_eq!((old.as_str(), new.as_str()), ("todo", "active"));
    assert_eq!((actor.as_str(), basis.as_str()), ("engine", "unattributed_write"));
    assert!(at.parse::<i64>().unwrap() > 0);
    conn.execute(
        "UPDATE tasks SET status = status, blocked_reason = blocked_reason,
         dispatch_failed_reason = dispatch_failed_reason, autostart = autostart, description = 'edited'
         WHERE id = ?1",
        [&task.id],
    )
    .unwrap();
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM task_status_audit WHERE work_item_id = ?1",
            [&task.id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 8);
}

#[test]
fn repeated_failure_and_clear_then_fail_do_not_reuse_old_provenance() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("audit-repeated")).unwrap();
    let product = create_test_product_named(&db, "Repeated failures");
    let task = create_test_chore_manual(&db, &product.id, "Retry");
    let conn = db.connect().unwrap();
    for (basis, reason) in [
        ("declared_blocked", Some("worker_failed")),
        ("nudge_breaker", Some("worker_failed")),
        ("explicit_start_failure_clear", None),
        ("foreign_pr_binding", Some("worker_failed")),
    ] {
        task_status_audit::execute(
            &conn,
            basis,
            "engine",
            "UPDATE tasks SET blocked_reason = ?2 WHERE id = ?1",
            params![task.id, reason],
        )
        .unwrap();
    }
    task_status_audit::execute(
        &conn,
        "unrelated",
        "human",
        "UPDATE tasks SET autostart = 1 WHERE id = ?1",
        [&task.id],
    )
    .unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT basis FROM task_status_audit WHERE work_item_id = ?1 AND property = 'blocked_reason' ORDER BY id",
        )
        .unwrap();
    let bases = stmt
        .query_map([&task.id], |r| r.get::<_, String>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(
        bases,
        [
            "insert_chore_with_project_in_tx_as_actor",
            "declared_blocked",
            "nudge_breaker",
            "explicit_start_failure_clear",
            "foreign_pr_binding"
        ]
    );
    for at in ["100", "200", "200"] {
        conn.execute(
            "UPDATE tasks SET dispatch_failed_reason = 'lease_failed', dispatch_failed_at = ?2 WHERE id = ?1",
            params![task.id, at],
        )
        .unwrap();
    }
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM task_status_audit WHERE work_item_id = ?1 AND property = 'dispatch_failed_reason'",
            [&task.id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 3, "insert plus two distinct failure observations");
}

// ── `deferred` / `autostart` history ───────────────────────────────────────
//
// Every writer of the two flags must leave a ledger row naming the actor and
// the code path. These tests drive one writer from each category through its
// public entry point and read the result back the way `boss task show` does.

/// `(old, new, actor, basis)` for each recorded change to `property`, oldest first.
fn flag_history(db: &WorkDb, id: &str, property: &str) -> Vec<(Option<String>, Option<String>, String, String)> {
    db.list_task_field_audit(id)
        .unwrap()
        .into_iter()
        .filter(|row| row.property == property)
        .map(|row| (row.old_value, row.new_value, row.actor, row.basis))
        .collect()
}

fn history_row(
    old: Option<&str>,
    new: &str,
    actor: &str,
    basis: &str,
) -> (Option<String>, Option<String>, String, String) {
    (
        old.map(str::to_owned),
        Some(new.to_owned()),
        actor.to_owned(),
        basis.to_owned(),
    )
}

#[test]
fn creation_paths_record_both_flags_with_the_creating_actor_and_path() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("flag-audit-create")).unwrap();
    let product = create_test_product_named(&db, "Flag create");
    let chore = db
        .create_chore_with_attribution(
            CreateChoreInput::builder()
                .product_id(product.id.clone())
                .name("Deferred chore")
                .autostart(false)
                .deferred(true)
                .build(),
            task_status_audit::WriteAttribution {
                actor: "boss",
                provenance: None,
            },
        )
        .unwrap();
    let basis = "insert_chore_with_project_in_tx_as_actor";
    assert_eq!(
        flag_history(&db, &chore.id, "deferred"),
        [history_row(None, "1", "boss", basis)]
    );
    assert_eq!(
        flag_history(&db, &chore.id, "autostart"),
        [history_row(None, "0", "boss", basis)]
    );

    let project = db
        .create_project(
            CreateProjectInput::builder()
                .product_id(product.id.clone())
                .name("Flag project")
                .goal("Hold a task")
                .build(),
        )
        .unwrap();
    let task = db
        .create_task_with_attribution(
            CreateTaskInput::builder()
                .product_id(product.id.clone())
                .project_id(project.id.clone())
                .name("Deferred task")
                .deferred(true)
                .build(),
            task_status_audit::WriteAttribution {
                actor: "human",
                provenance: None,
            },
        )
        .unwrap();
    let basis = "insert_task_in_tx_as_actor";
    assert_eq!(
        flag_history(&db, &task.id, "deferred"),
        [history_row(None, "1", "human", basis)]
    );
    assert_eq!(
        flag_history(&db, &task.id, "autostart"),
        [history_row(None, "1", "human", basis)]
    );
}

#[test]
fn patch_writes_record_the_callers_actor_and_named_or_default_basis() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("flag-audit-patch")).unwrap();
    let product = create_test_product_named(&db, "Flag patch");
    let chore = create_test_chore_manual(&db, &product.id, "Patched");
    let patch = |deferred: Option<bool>, autostart: Option<bool>| WorkItemPatch {
        deferred,
        autostart,
        ..Default::default()
    };

    // A socket request names the handler and the calling process.
    let socket_basis = "rpc:update_work_item peer=socket_client pid=4242 session=s1 request=r1";
    db.update_work_item_with_basis(&chore.id, patch(Some(true), Some(true)), "human", socket_basis)
        .unwrap();
    // A caller that does not name itself gets the default path name.
    db.update_work_item_as_actor(&chore.id, patch(Some(false), None), "boss")
        .unwrap();
    db.update_work_item(&chore.id, patch(Some(true), Some(false))).unwrap();
    // Re-asserting the current value is not a change and records nothing.
    db.update_work_item(&chore.id, patch(Some(true), Some(false))).unwrap();

    assert_eq!(
        flag_history(&db, &chore.id, "deferred"),
        [
            history_row(None, "0", "engine", "insert_chore_with_project_in_tx_as_actor"),
            history_row(Some("0"), "1", "human", socket_basis),
            history_row(Some("1"), "0", "boss", "update_task"),
            history_row(Some("0"), "1", "human", "update_task"),
        ]
    );
    assert_eq!(
        flag_history(&db, &chore.id, "autostart"),
        [
            history_row(None, "0", "engine", "insert_chore_with_project_in_tx_as_actor"),
            history_row(Some("0"), "1", "human", socket_basis),
            history_row(Some("1"), "0", "human", "update_task"),
        ]
    );
}

#[test]
fn explicit_start_records_the_deferred_clear() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("flag-audit-start")).unwrap();
    let product = create_test_product_named(&db, "Flag start");
    let defer = |db: &WorkDb, id: &str| {
        db.update_work_item(
            id,
            WorkItemPatch {
                deferred: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
    };

    let automatic = create_test_chore(&db, &product.id, "Automatic start");
    defer(&db, &automatic.id);
    db.request_execution(
        RequestExecutionInput::builder()
            .work_item_id(automatic.id.clone())
            .build(),
    )
    .unwrap();
    assert_eq!(
        flag_history(&db, &automatic.id, "deferred").last(),
        Some(&history_row(Some("1"), "0", "engine", "explicit_start_clears_deferred"))
    );

    let human = create_test_chore(&db, &product.id, "Human start");
    defer(&db, &human.id);
    let provenance = "rpc:request_execution peer=socket_client pid=4242 session=s1 request=r1";
    db.request_execution(
        RequestExecutionInput::builder()
            .work_item_id(human.id.clone())
            .audit_actor("human")
            .audit_basis(provenance)
            .build(),
    )
    .unwrap();
    assert_eq!(
        flag_history(&db, &human.id, "deferred").last(),
        Some(&history_row(
            Some("1"),
            "0",
            "human",
            &format!("explicit_start_clears_deferred {provenance}")
        ))
    );
}

#[test]
fn reconcile_active_dispatch_names_itself_when_clearing_deferred() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("flag-audit-reconcile-deferred")).unwrap();
    let product = create_test_product_named(&db, "Flag reconcile deferred");
    let chore = create_test_chore(&db, &product.id, "Active and deferred");
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some("active".to_owned()),
            deferred: Some(true),
            ..Default::default()
        },
    )
    .unwrap();

    let redispatched = db.reconcile_active_dispatch(|_| true).unwrap();
    assert_eq!(redispatched, vec![chore.id.clone()]);
    assert_eq!(
        flag_history(&db, &chore.id, "deferred").last(),
        Some(&history_row(
            Some("1"),
            "0",
            "engine",
            "explicit_start_clears_deferred reconcile_active_dispatch"
        ))
    );
}

#[test]
fn engine_dispatch_paths_record_their_autostart_changes() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("flag-audit-engine")).unwrap();
    let product = create_test_product_named(&db, "Flag engine");

    // A dispatch failure parks the item, then the recovery sweep re-arms it.
    let bounced = create_test_chore(&db, &product.id, "Bounced");
    assert!(
        db.bounce_dispatch_failed_to_backlog(&bounced.id, "lease_failed", "no workspace")
            .unwrap()
    );
    db.reenable_and_request_execution_with_live_check(
        &bounced.id,
        RequestExecutionInput::builder()
            .work_item_id(bounced.id.clone())
            .build(),
        |_| true,
    )
    .unwrap();
    assert_eq!(
        flag_history(&db, &bounced.id, "autostart")[1..],
        [
            history_row(Some("1"), "0", "engine", "lease_failed"),
            history_row(
                Some("0"),
                "1",
                "engine",
                "reenable_autostart_after_dispatch_failure_in_tx"
            ),
        ]
    );

    // Starting a run consumes the one-shot autostart.
    let started = create_test_chore(&db, &product.id, "Started");
    let execution = create_ready_chore_execution(&db, started.id.clone());
    db.start_execution_run(&execution.id, "worker-1", "mono", "lease-1", "ws-1", "/tmp/ws")
        .unwrap();
    assert_eq!(
        flag_history(&db, &started.id, "autostart").last(),
        Some(&history_row(
            Some("1"),
            "0",
            "engine",
            task_status_audit::START_EXECUTION_RUN_BASIS
        ))
    );

    // Progression parking an item behind a question clears it under its own actor.
    let asked = create_test_chore(&db, &product.id, "Asked");
    {
        let conn = db.connect().unwrap();
        crate::progression_done::park_awaiting_answer(&conn, &asked.id, "Which way?", "progression_question").unwrap();
    }
    assert_eq!(
        flag_history(&db, &asked.id, "autostart").last(),
        Some(&history_row(Some("1"), "0", "progression", "progression_question"))
    );
}

#[test]
fn a_write_that_bypasses_the_helper_is_still_recorded_as_unattributed() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("flag-audit-raw")).unwrap();
    let product = create_test_product_named(&db, "Flag raw");
    let chore = create_test_chore_manual(&db, &product.id, "Raw");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET deferred = 1, autostart = 1 WHERE id = ?1",
            [&chore.id],
        )
        .unwrap();
    assert_eq!(
        flag_history(&db, &chore.id, "deferred").last(),
        Some(&history_row(Some("0"), "1", "engine", "unattributed_write"))
    );
    assert_eq!(
        flag_history(&db, &chore.id, "autostart").last(),
        Some(&history_row(Some("0"), "1", "engine", "unattributed_write"))
    );
}

#[test]
fn field_audit_listing_reports_flags_and_correlated_status_oldest_first() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("flag-audit-list")).unwrap();
    let product = create_test_product_named(&db, "Flag list");
    let chore = create_test_chore_manual(&db, &product.id, "Listed");
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            deferred: Some(true),
            status: Some("active".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    let rows = db.list_task_field_audit(&chore.id).unwrap();
    // The status move rode in the same operation as the deferral, so it is
    // reported with it; the item's earlier, unrelated writes are not.
    assert!(
        rows.iter()
            .all(|row| matches!(row.property.as_str(), "deferred" | "autostart" | "status"))
    );
    assert_eq!(
        rows.len(),
        5,
        "creation rows for both flags and the status, the deferral and its status move"
    );
    let deferral = rows.iter().rfind(|row| row.property == "deferred").unwrap();
    assert_eq!(deferral.new_value.as_deref(), Some("1"));
    let status = rows.iter().rfind(|row| row.property == "status").unwrap();
    assert_eq!(status.operation_id, deferral.operation_id);
    assert!(deferral.operation_id.is_some());
    let last = deferral;
    assert!(!last.age_is_lower_bound);
    assert!(last.changed_at.parse::<i64>().unwrap() > 0);
    assert!(db.list_task_field_audit("task_missing").unwrap().is_empty());
}

fn insert_trigger_rows(db: &WorkDb, id: &str) -> Vec<(String, Option<String>, String, String)> {
    let conn = db.connect().unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT property, new_value, actor, basis FROM task_status_audit
             WHERE work_item_id = ?1 AND old_value IS NULL
             ORDER BY property",
        )
        .unwrap();
    stmt.query_map([id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
}

#[test]
fn production_creates_record_insert_trigger_rows_with_creator_basis() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("audit-insert-creators")).unwrap();
    let product = create_test_product_named(&db, "Insert creators");
    let project = db
        .create_project(
            CreateProjectInput::builder()
                .product_id(product.id.clone())
                .name("Alpha")
                .build(),
        )
        .unwrap();
    let design_id: String = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT id FROM tasks WHERE project_id = ?1 AND kind = 'design'",
            [&project.id],
            |row| row.get(0),
        )
        .unwrap();
    let task = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(product.id.clone())
                .project_id(project.id.clone())
                .name("Project task")
                .build(),
        )
        .unwrap();
    let investigation = db
        .create_investigation(
            boss_protocol::CreateInvestigationInput::builder()
                .product_id(product.id.clone())
                .name("Investigate")
                .build(),
        )
        .unwrap();
    let postmortem = db
        .create_design_postmortem(&product.id, &project.id, &project.name, "review merged PRs".to_owned())
        .unwrap();

    let expected_properties = [
        "autostart",
        "blocked_reason",
        "ci_required_state",
        "deferred",
        "dispatch_failed_reason",
        "pr_mergeable_state",
        "status",
    ];
    for (id, basis) in [
        (design_id.as_str(), "insert_design_task_for_project_in_tx"),
        (task.id.as_str(), "insert_task_in_tx_as_actor"),
        (investigation.id.as_str(), "insert_investigation_in_tx_as_actor"),
        (postmortem.id.as_str(), "insert_design_postmortem_in_tx"),
    ] {
        let rows = insert_trigger_rows(&db, id);
        let properties: Vec<&str> = rows.iter().map(|row| row.0.as_str()).collect();
        assert_eq!(properties, expected_properties, "creator {basis}");
        assert!(
            rows.iter().all(|row| row.2 == "engine" && row.3 == basis),
            "creator {basis} rows: {rows:?}"
        );
        let status = rows.iter().find(|row| row.0 == "status").unwrap();
        assert_eq!(status.1.as_deref(), Some("todo"));
    }
}

// ── Execution abandonment history ──────────────────────────────────────────
//
// Every engine write that moves an execution to `abandoned` must leave a
// ledger row with a stable reason code, the previous status, and snapshots
// that stay true after the execution is pruned or the item moves on.

type AbandonRow = boss_protocol::TaskFieldAuditRow;

fn abandonments(db: &WorkDb, work_item_id: &str) -> Vec<AbandonRow> {
    db.list_task_field_audit(work_item_id)
        .unwrap()
        .into_iter()
        .filter(|row| row.property == task_status_audit::EXECUTION_ABANDONED_PROPERTY)
        .collect()
}

fn the_abandonment(db: &WorkDb, work_item_id: &str, code: &str) -> AbandonRow {
    let rows = abandonments(db, work_item_id);
    assert_eq!(rows.len(), 1, "exactly one abandonment expected, got {rows:?}");
    let row = rows.into_iter().next().unwrap();
    assert_eq!(row.reason_code.as_deref(), Some(code));
    assert_eq!(row.new_value.as_deref(), Some("abandoned"));
    assert!(row.execution_id.is_some());
    assert!(row.detail.as_deref().is_some_and(|detail| !detail.is_empty()));
    assert_ne!(row.basis, task_status_audit::UNATTRIBUTED_WRITE);
    row
}

fn execution_with_status(db: &WorkDb, work_item_id: &str, status: ExecutionStatus) -> WorkExecution {
    db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(work_item_id)
            .kind(ExecutionKind::ChoreImplementation)
            .status(status)
            .repo_remote_url("git@github.com:foo/bar.git")
            .build(),
    )
    .unwrap()
}

#[test]
fn redundant_duplicate_records_code_previous_status_and_never_ran_snapshots() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("abandon-redundant")).unwrap();
    let product = create_test_product_named(&db, "Abandon redundant");
    let chore = create_test_chore_manual(&db, &product.id, "Duplicate");
    let execution = execution_with_status(&db, &chore.id, ExecutionStatus::Ready);
    db.mark_execution_redundant(&execution.id).unwrap();

    let row = the_abandonment(&db, &chore.id, "redundant_duplicate");
    assert_eq!(row.old_value.as_deref(), Some("ready"));
    assert_eq!(row.execution_id.as_deref(), Some(execution.id.as_str()));
    assert_eq!(row.actor, "engine");
    assert_eq!(row.basis, "mark_execution_redundant");
    assert_eq!((row.execution_ever_ran, row.item_ever_ran), (Some(false), Some(false)));
    assert!(row.operation_id.is_some());
    assert!(row.changed_at.parse::<i64>().unwrap() > 0);
}

#[test]
fn ghost_active_heal_abandons_and_demotes_in_one_operation() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("abandon-ghost")).unwrap();
    let product = create_test_product_named(&db, "Abandon ghost");
    let chore = create_test_chore_manual(&db, &product.id, "Ghost");
    db.update_work_item_as_actor(
        &chore.id,
        WorkItemPatch {
            status: Some("active".to_owned()),
            ..WorkItemPatch::default()
        },
        "human",
    )
    .unwrap();
    let execution = execution_with_status(&db, &chore.id, ExecutionStatus::Ready);
    assert_eq!(db.heal_ghost_active_chores().unwrap().len(), 1);

    let row = the_abandonment(&db, &chore.id, "ghost_active_demoted");
    assert_eq!(row.execution_id.as_deref(), Some(execution.id.as_str()));
    let rows = db.list_task_field_audit(&chore.id).unwrap();
    let demotion = rows
        .iter()
        .find(|r| r.property == "status" && r.old_value.as_deref() == Some("active"))
        .expect("the demotion shares an operation with the abandonment, so it is listed");
    assert_eq!(demotion.new_value.as_deref(), Some("todo"));
    assert_eq!(demotion.operation_id, row.operation_id);
    assert_eq!(demotion.reason_code.as_deref(), Some("heal_ghost_active_chores"));
    assert_eq!(demotion.item_ever_ran, Some(false));
    assert!(
        !rows.iter().any(|r| r.property == "status"
            && r.old_value.as_deref() == Some("todo")
            && r.new_value.as_deref() == Some("active")),
        "the human's earlier todo -> active write is a different operation and is not listed"
    );
}

#[test]
fn stranded_execution_on_a_closed_item_is_attributed_to_the_sweep() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("abandon-stranded")).unwrap();
    let product = create_test_product_named(&db, "Abandon stranded");
    let chore = create_test_chore_manual(&db, &product.id, "Closed");
    let execution = execution_with_status(&db, &chore.id, ExecutionStatus::WaitingDependency);
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&chore.id])
        .unwrap();
    assert_eq!(db.abandon_stranded_executions_on_closed_work_items().unwrap().len(), 1);
    let row = the_abandonment(&db, &chore.id, "closed_item_stranded");
    assert_eq!(row.old_value.as_deref(), Some("waiting_dependency"));
    assert_eq!(row.execution_id.as_deref(), Some(execution.id.as_str()));
}

#[test]
fn stale_revision_retirement_abandons_and_moves_to_review_together() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("abandon-stale-revision")).unwrap();
    let product = create_test_product_named(&db, "Abandon stale revision");
    let chore = create_test_chore_manual(&db, &product.id, "Stale");
    let execution = execution_with_status(&db, &chore.id, ExecutionStatus::Ready);
    assert!(
        db.retire_stale_revision_before_dispatch(&execution.id, &chore.id)
            .unwrap()
    );
    let row = the_abandonment(&db, &chore.id, "stale_revision_retired");
    let status = db
        .list_task_field_audit(&chore.id)
        .unwrap()
        .into_iter()
        .rfind(|r| r.property == "status")
        .unwrap();
    assert_eq!(status.new_value.as_deref(), Some("in_review"));
    assert_eq!(status.operation_id, row.operation_id);
}

#[test]
fn stale_governing_execution_redispatch_is_attributed_and_knows_it_ran() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("abandon-redispatch")).unwrap();
    let product = create_test_product_named(&db, "Abandon redispatch");
    let chore = create_test_chore_manual(&db, &product.id, "Redispatch");
    let stale = execution_with_status(&db, &chore.id, ExecutionStatus::WaitingHuman);
    db.request_execution_with_live_check(
        RequestExecutionInput::builder()
            .explicit_start(true)
            .work_item_id(chore.id.clone())
            .audit_actor("human")
            .build(),
        |_| false,
    )
    .unwrap();
    let row = the_abandonment(&db, &chore.id, "stale_governing_redispatch");
    assert_eq!(row.old_value.as_deref(), Some("waiting_human"));
    assert_eq!(row.execution_id.as_deref(), Some(stale.id.as_str()));
    assert_eq!(row.actor, "human");
}

#[test]
fn deferral_with_autostart_off_is_one_correlated_operation_by_the_callers_actor() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("abandon-deferral")).unwrap();
    let product = create_test_product_named(&db, "Abandon deferral");
    let chore = create_test_chore(&db, &product.id, "Defer me");
    // An autostart chore may already carry its pending execution.
    let execution = db
        .list_executions(Some(&chore.id))
        .unwrap()
        .into_iter()
        .next()
        .unwrap_or_else(|| execution_with_status(&db, &chore.id, ExecutionStatus::Ready));
    db.update_work_item_as_actor(
        &chore.id,
        WorkItemPatch {
            deferred: Some(true),
            autostart: Some(false),
            ..WorkItemPatch::default()
        },
        "boss",
    )
    .unwrap();
    // An unrelated write in the same second must not share the operation.
    db.update_work_item_as_actor(
        &chore.id,
        WorkItemPatch {
            status: Some("blocked".to_owned()),
            ..WorkItemPatch::default()
        },
        "human",
    )
    .unwrap();

    let row = the_abandonment(&db, &chore.id, "deferred");
    assert_eq!(row.actor, "boss");
    assert_eq!(row.old_value.as_deref(), Some(execution.status.as_str()));
    assert_eq!(row.execution_id.as_deref(), Some(execution.id.as_str()));
    let rows = db.list_task_field_audit(&chore.id).unwrap();
    let in_operation = |property: &str| {
        rows.iter()
            .rfind(|r| r.property == property && r.operation_id == row.operation_id)
            .unwrap_or_else(|| panic!("{property} missing from the deferral operation: {rows:?}"))
    };
    assert_eq!(in_operation("deferred").new_value.as_deref(), Some("1"));
    assert_eq!(in_operation("autostart").new_value.as_deref(), Some("0"));
    let unrelated = rows.iter().rfind(|r| r.property == "status").unwrap();
    assert_ne!(unrelated.operation_id, row.operation_id);
    assert!(unrelated.operation_id.is_some());
}

#[test]
fn finishing_a_run_as_abandoned_is_recorded_with_the_run_snapshot() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("abandon-finish-run")).unwrap();
    let product = create_test_product_named(&db, "Abandon finish");
    let chore = create_test_chore_manual(&db, &product.id, "Finish");
    let execution = request_manual_execution(&db, &chore.id);
    let (execution, run) = db
        .start_execution_run(&execution.id, "worker-1", "mono", "lease-1", "ws-1", "/tmp/ws")
        .unwrap();
    db.finish_execution_run(
        FinishExecutionRunInput::builder()
            .execution_id(&execution.id)
            .run_id(&run.id)
            .execution_status(ExecutionStatus::Abandoned)
            .run_status("abandoned")
            .build(),
    )
    .unwrap();
    let row = the_abandonment(&db, &chore.id, "run_finished_abandoned");
    assert_eq!(row.old_value.as_deref(), Some("running"));
    assert_eq!((row.execution_ever_ran, row.item_ever_ran), (Some(true), Some(true)));
}

#[test]
fn finishing_a_run_as_abandoned_parks_worker_failure_in_the_same_operation() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("abandon-finish-run-park")).unwrap();
    let product = create_test_product_named(&db, "Abandon finish park");
    let chore = create_test_chore_manual(&db, &product.id, "Finish park");
    let execution = request_manual_execution(&db, &chore.id);
    let (execution, run) = db
        .start_execution_run(&execution.id, "worker-1", "mono", "lease-1", "ws-1", "/tmp/ws")
        .unwrap();
    db.finish_execution_run(
        FinishExecutionRunInput::builder()
            .execution_id(&execution.id)
            .run_id(&run.id)
            .execution_status(ExecutionStatus::Abandoned)
            .run_status("abandoned")
            .error_text("pane refused input")
            .record_last_error(true)
            .worker_failure_basis(WorkerFailureBasis::BlockingDialogOnScreen)
            .build(),
    )
    .unwrap();
    let row = the_abandonment(&db, &chore.id, "run_finished_abandoned");
    let status = db
        .list_task_field_audit(&chore.id)
        .unwrap()
        .into_iter()
        .rfind(|r| r.property == "status" && r.new_value.as_deref() == Some("blocked"))
        .expect("worker-failure park shares an operation with the abandonment");
    assert_eq!(status.operation_id, row.operation_id);
    assert!(row.operation_id.is_some());
}

#[test]
fn dispatch_failure_history_keeps_the_error_text_after_the_stamp_is_cleared() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("abandon-failure-error")).unwrap();
    let product = create_test_product_named(&db, "Abandon failure error");
    let chore = create_test_chore(&db, &product.id, "Failed start");
    assert!(
        db.bounce_dispatch_failed_to_backlog(&chore.id, "lease_failed", "cube refused the lease")
            .unwrap()
    );
    let task = match db.get_work_item(&chore.id).unwrap() {
        WorkItem::Chore(task) | WorkItem::Task(task) => task,
        other => panic!("expected chore, got {other:?}"),
    };
    assert_eq!(task.dispatch_failed_reason.as_deref(), Some("lease_failed"));
    assert_eq!(task.dispatch_failed_error.as_deref(), Some("cube refused the lease"));
    let stamp = task
        .dispatch_failed_at
        .clone()
        .expect("bounce stamps dispatch_failed_at");

    let parked = db
        .list_task_field_audit(&chore.id)
        .unwrap()
        .into_iter()
        .rfind(|row| row.property == "autostart" && row.new_value.as_deref() == Some("0"))
        .unwrap();
    assert_eq!(parked.failure_error.as_deref(), Some("cube refused the lease"));
    assert_ne!(parked.failure_error.as_deref(), Some("lease_failed"));
    assert_eq!(parked.failure_stamp.as_deref(), Some(stamp.as_str()));

    let execution = db
        .list_executions(Some(&chore.id))
        .unwrap()
        .into_iter()
        .next()
        .unwrap_or_else(|| execution_with_status(&db, &chore.id, ExecutionStatus::Ready));
    db.mark_execution_redundant(&execution.id).unwrap();
    let abandonment = the_abandonment(&db, &chore.id, "redundant_duplicate");
    assert_eq!(abandonment.failure_error.as_deref(), Some("cube refused the lease"));
    assert_eq!(abandonment.failure_stamp.as_deref(), Some(stamp.as_str()));

    request_manual_execution(&db, chore.id.clone());
    let task = match db.get_work_item(&chore.id).unwrap() {
        WorkItem::Chore(task) | WorkItem::Task(task) => task,
        other => panic!("expected chore, got {other:?}"),
    };
    assert!(task.dispatch_failed_reason.is_none());
    assert!(task.dispatch_failed_error.is_none());
    assert!(task.dispatch_failed_at.is_none());

    let after = db.list_task_field_audit(&chore.id).unwrap();
    let abandonment = after
        .iter()
        .find(|row| row.reason_code.as_deref() == Some("redundant_duplicate"))
        .unwrap();
    assert_eq!(abandonment.failure_error.as_deref(), Some("cube refused the lease"));
    assert_eq!(abandonment.failure_stamp.as_deref(), Some(stamp.as_str()));
    let parked = after
        .iter()
        .rfind(|row| row.property == "autostart" && row.new_value.as_deref() == Some("0"))
        .unwrap();
    assert_eq!(parked.failure_error.as_deref(), Some("cube refused the lease"));
    assert_eq!(parked.failure_stamp.as_deref(), Some(stamp.as_str()));
}

#[test]
fn item_ever_ran_matches_execution_ever_ran_when_started_without_a_run_row() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("abandon-started-no-run")).unwrap();
    let product = create_test_product_named(&db, "Abandon started");
    let chore = create_test_chore_manual(&db, &product.id, "Started");
    let execution = execution_with_status(&db, &chore.id, ExecutionStatus::Ready);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET started_at = '1700000000' WHERE id = ?1",
            [&execution.id],
        )
        .unwrap();
    db.mark_execution_redundant(&execution.id).unwrap();
    let row = the_abandonment(&db, &chore.id, "redundant_duplicate");
    assert_eq!((row.execution_ever_ran, row.item_ever_ran), (Some(true), Some(true)));
}

#[test]
fn dropping_an_operation_without_end_does_not_correlate_later_writes() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("abandon-drop-op")).unwrap();
    let product = create_test_product_named(&db, "Abandon drop");
    let chore = create_test_chore_manual(&db, &product.id, "Drop");
    let execution = execution_with_status(&db, &chore.id, ExecutionStatus::Ready);
    let mut conn = db.connect().unwrap();
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    {
        let _operation = task_status_audit::begin_operation(&tx).unwrap();
        task_status_audit::abandon(
            &tx,
            task_status_audit::abandon_cause::REDUNDANT_DUPLICATE,
            "UPDATE work_executions SET status = 'abandoned' WHERE id = ?1",
            [&execution.id],
        )
        .unwrap();
    }
    task_status_audit::execute(
        &tx,
        "unrelated_status",
        "human",
        "UPDATE tasks SET status = 'blocked', last_status_actor = 'human' WHERE id = ?1",
        [&chore.id],
    )
    .unwrap();
    tx.commit().unwrap();
    drop(conn);
    let row = the_abandonment(&db, &chore.id, "redundant_duplicate");
    let later: (Option<String>,) = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT operation_id FROM task_status_audit
             WHERE work_item_id = ?1 AND property = 'status' AND new_value = 'blocked'
             ORDER BY id DESC LIMIT 1",
            [&chore.id],
            |r| Ok((r.get(0)?,)),
        )
        .unwrap();
    assert_ne!(later.0, row.operation_id);
    assert!(row.operation_id.is_some());
    assert!(later.0.is_some());
}

#[test]
fn starting_a_run_records_status_and_autostart_in_one_operation() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("abandon-run-start-op")).unwrap();
    let product = create_test_product_named(&db, "Run start op");
    let chore = create_test_chore(&db, &product.id, "Start");
    let execution = db
        .list_executions(Some(&chore.id))
        .unwrap()
        .into_iter()
        .next()
        .unwrap_or_else(|| execution_with_status(&db, &chore.id, ExecutionStatus::Ready));
    db.force_last_status_actor_for_test(&chore.id, "human").unwrap();
    db.start_execution_run(&execution.id, "worker-1", "mono", "lease-1", "ws-1", "/tmp/ws")
        .unwrap();
    let rows = db.list_task_field_audit(&chore.id).unwrap();
    let autostart = rows
        .iter()
        .rfind(|row| row.property == "autostart" && row.new_value.as_deref() == Some("0"))
        .unwrap();
    let status = rows
        .iter()
        .rfind(|row| row.property == "status" && row.new_value.as_deref() == Some("active"))
        .expect("status move shares an operation with the autostart clear");
    assert_eq!(status.actor, "engine");
    let stored = query_task(&db.connect().unwrap(), &chore.id).unwrap().unwrap();
    assert_eq!(stored.last_status_actor, status.actor);
    assert_eq!(status.operation_id, autostart.operation_id);
    assert!(autostart.operation_id.is_some());
}

#[test]
fn a_write_that_bypasses_the_helper_is_recorded_as_an_unattributed_abandonment() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("abandon-unattributed")).unwrap();
    let product = create_test_product_named(&db, "Abandon raw");
    let chore = create_test_chore_manual(&db, &product.id, "Raw");
    let execution = execution_with_status(&db, &chore.id, ExecutionStatus::Ready);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'abandoned' WHERE id = ?1",
            [&execution.id],
        )
        .unwrap();
    let rows = abandonments(&db, &chore.id);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].reason_code.as_deref(), Some("unattributed_write"));
    assert_eq!(rows[0].basis, "unattributed_write");
    assert_eq!(rows[0].operation_id, None);
}

#[test]
fn abandon_history_rolls_back_with_its_transaction_and_leaves_no_context_behind() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("abandon-rollback")).unwrap();
    let product = create_test_product_named(&db, "Abandon rollback");
    let chore = create_test_chore_manual(&db, &product.id, "Rollback");
    let execution = execution_with_status(&db, &chore.id, ExecutionStatus::Ready);
    let mut conn = db.connect().unwrap();
    {
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        let operation = task_status_audit::begin_operation(&tx).unwrap();
        task_status_audit::abandon(
            &tx,
            task_status_audit::abandon_cause::REDUNDANT_DUPLICATE,
            "UPDATE work_executions SET status = 'abandoned' WHERE id = ?1",
            [&execution.id],
        )
        .unwrap();
        operation.end().unwrap();
        // Dropping the transaction rolls the state change and its history back.
    }
    drop(conn);
    assert!(abandonments(&db, &chore.id).is_empty());
    assert_eq!(db.get_execution(&execution.id).unwrap().status, ExecutionStatus::Ready);

    // A statement that fails inside the helper is undone by its savepoint,
    // leaving neither the cause context nor the operation behind.
    let conn = db.connect().unwrap();
    let failed = task_status_audit::abandon(
        &conn,
        task_status_audit::abandon_cause::REDUNDANT_DUPLICATE,
        "UPDATE no_such_table SET status = 'abandoned'",
        [],
    );
    assert!(failed.is_err());
    for table in ["task_status_audit_context", "task_status_audit_operation"] {
        let rows: i64 = conn
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 0, "{table} must be empty after a failed write");
    }
}

#[test]
fn abandon_history_survives_later_status_changes_and_pruning_of_the_execution() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("abandon-retained")).unwrap();
    let product = create_test_product_named(&db, "Abandon retained");
    let chore = create_test_chore_manual(&db, &product.id, "Retained");
    let execution = execution_with_status(&db, &chore.id, ExecutionStatus::Ready);
    db.mark_execution_redundant(&execution.id).unwrap();
    let before = the_abandonment(&db, &chore.id, "redundant_duplicate");

    // A later status change, and the execution row disappearing as retention
    // does for a never-started terminal row, leave the history as it was.
    db.update_work_item_as_actor(
        &chore.id,
        WorkItemPatch {
            status: Some("active".to_owned()),
            ..WorkItemPatch::default()
        },
        "human",
    )
    .unwrap();
    db.connect()
        .unwrap()
        .execute("DELETE FROM work_executions WHERE id = ?1", [&execution.id])
        .unwrap();
    assert!(db.list_executions(Some(&chore.id)).unwrap().is_empty());
    let after = the_abandonment(&db, &chore.id, "redundant_duplicate");
    assert_eq!(after, before);
}

#[test]
fn delete_and_restore_record_the_real_actor_and_a_mapped_reason() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("audit-delete-restore")).unwrap();
    let product = create_test_product_named(&db, "DeleteRestore");
    let chore = create_test_chore_manual(&db, &product.id, "Doomed");
    db.delete_work_item_as_actor(&chore.id, "engine").unwrap();
    db.restore_work_item_as_actor(&chore.id, "human").unwrap();
    let conn = db.connect().unwrap();
    type DeletedAtRow = (Option<String>, Option<String>, String, Option<String>);
    let rows: Vec<DeletedAtRow> = conn
        .prepare(
            "SELECT old_value, new_value, actor, reason_code FROM task_status_audit
             WHERE work_item_id = ?1 AND property = 'deleted_at' ORDER BY id",
        )
        .unwrap()
        .query_map([&chore.id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert!(rows[0].0.is_none() && rows[0].1.is_some());
    assert_eq!(
        (rows[0].2.as_str(), rows[0].3.as_deref()),
        ("engine", Some("task_deleted"))
    );
    assert!(rows[1].0.is_some() && rows[1].1.is_none());
    assert_eq!(
        (rows[1].2.as_str(), rows[1].3.as_deref()),
        ("human", Some("restore_task"))
    );
}

#[test]
fn write_attribution_records_each_actor_and_provenance_combination() {
    use crate::task_status_audit::WriteAttribution;
    use boss_protocol::{CreateIdeaInput, IdeaGraduationKind};

    let db = crate::test_support::open_with_cached_schema(temp_db_path("write-attribution-combos")).unwrap();
    let product = create_test_product_named(&db, "Attribution");
    let project = db
        .create_project(
            CreateProjectInput::builder()
                .product_id(&product.id)
                .name("Attribution project")
                .goal("Verify ledger rows")
                .build(),
        )
        .unwrap();
    let cases = [
        ("engine", None, ""),
        ("human", None, ""),
        ("boss", None, ""),
        ("human", Some("rpc:call peer=cli pid=1"), " rpc:call peer=cli pid=1"),
        ("boss", Some("rpc:call peer=cli pid=2"), " rpc:call peer=cli pid=2"),
        ("human", Some("   "), ""),
    ];

    let status_row = |work_item_id: &str| -> (String, String) {
        db.connect()
            .unwrap()
            .query_row(
                "SELECT actor, basis FROM task_status_audit
                 WHERE work_item_id = ?1 AND property = 'status' AND old_value IS NULL
                 ORDER BY id LIMIT 1",
                [work_item_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
    };
    let latest_status_row = |work_item_id: &str| -> (String, String) {
        db.connect()
            .unwrap()
            .query_row(
                "SELECT actor, basis FROM task_status_audit
                 WHERE work_item_id = ?1 AND property = 'status'
                 ORDER BY id DESC LIMIT 1",
                [work_item_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
    };
    let checker = FakePrStateChecker::always(PrOpenState::Open);

    for (idx, (actor, provenance, suffix)) in cases.into_iter().enumerate() {
        let attr = WriteAttribution { actor, provenance };
        let expected = |path: &str| (actor.to_owned(), format!("{path}{suffix}"));

        // create_project_with_attribution (seed design task ledger row).
        let proj = db
            .create_project_with_attribution(
                CreateProjectInput::builder()
                    .product_id(&product.id)
                    .name(format!("Proj {idx}"))
                    .autostart(false)
                    .build(),
                attr,
                crate::insert_helpers::RowTrigger::fixture(),
            )
            .unwrap();
        let design_id: String = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT id FROM tasks WHERE project_id = ?1 AND kind = 'design'",
                [&proj.id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(status_row(&design_id), expected("insert_design_task_for_project_in_tx"));

        // create_task_with_attribution / create_chore_with_attribution / create_investigation_with_attribution.
        let task = db
            .create_task_with_attribution(
                CreateTaskInput::builder()
                    .product_id(&product.id)
                    .project_id(&project.id)
                    .name(format!("Task {idx}"))
                    .autostart(false)
                    .deferred(true)
                    .build(),
                attr,
            )
            .unwrap();
        assert_eq!(status_row(&task.id), expected("insert_task_in_tx_as_actor"));

        let chore = db
            .create_chore_with_attribution(
                CreateChoreInput::builder()
                    .product_id(&product.id)
                    .name(format!("Chore {idx}"))
                    .autostart(false)
                    .build(),
                attr,
            )
            .unwrap();
        assert_eq!(
            status_row(&chore.id),
            expected("insert_chore_with_project_in_tx_as_actor")
        );

        let investigation = db
            .create_investigation_with_attribution(
                boss_protocol::CreateInvestigationInput::builder()
                    .product_id(&product.id)
                    .name(format!("Inv {idx}"))
                    .autostart(false)
                    .build(),
                attr,
            )
            .unwrap();
        assert_eq!(
            status_row(&investigation.id),
            expected("insert_investigation_in_tx_as_actor")
        );

        // create_revision_with_attribution (records actor + provenance on insert_revision_in_tx).
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = 'in_review', pr_url = ?2 WHERE id = ?1",
                params![
                    chore.id,
                    format!("https://github.com/spinyfin/mono/pull/{}", 9000 + idx)
                ],
            )
            .unwrap();
        let revision = db
            .create_revision_with_attribution(
                CreateRevisionInput::builder()
                    .parent_task_id(&chore.id)
                    .description(format!("Rev {idx}"))
                    .autostart(false)
                    .build(),
                &checker,
                attr,
            )
            .unwrap();
        assert_eq!(status_row(&revision.id), expected("insert_revision_in_tx"));

        // graduate_idea_with_attribution (chore + project).
        let chore_idea = db
            .create_idea(
                CreateIdeaInput::builder()
                    .product_id(&product.id)
                    .name(format!("Idea chore {idx}"))
                    .body("body")
                    .created_via("test")
                    .build(),
            )
            .unwrap();
        let (_, grad_chore, _) = db
            .graduate_idea_with_attribution(&chore_idea.id, IdeaGraduationKind::Chore, None, None, None, attr)
            .unwrap();
        assert_eq!(
            status_row(&grad_chore.unwrap().id),
            expected("insert_chore_with_project_in_tx_as_actor")
        );
        let proj_idea = db
            .create_idea(
                CreateIdeaInput::builder()
                    .product_id(&product.id)
                    .name(format!("Idea proj {idx}"))
                    .body("body")
                    .created_via("test")
                    .build(),
            )
            .unwrap();
        let (_, _, grad_proj) = db
            .graduate_idea_with_attribution(&proj_idea.id, IdeaGraduationKind::Project, None, None, None, attr)
            .unwrap();
        let grad_design_id: String = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT id FROM tasks WHERE project_id = ?1 AND kind = 'design'",
                [&grad_proj.unwrap().id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            status_row(&grad_design_id),
            expected("insert_design_task_for_project_in_tx")
        );

        // answer_attention_with_attribution / dismiss_attention_with_attribution record actor only.
        let (q_member, q_group) = db
            .create_attention(
                CreateAttentionInput::builder()
                    .kind("question")
                    .association_task_id(&chore.id)
                    .group_key(format!("attr-q-{idx}"))
                    .source_kind("design_doc")
                    .source_task_id(&chore.id)
                    .question_type("prompt")
                    .prompt_text(format!("Prompt {idx}?"))
                    .build(),
            )
            .unwrap();
        db.answer_attention_with_attribution(&q_member.id, Some("yes".into()), false, false, attr)
            .unwrap();
        let answer_actor: String = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT answer_actor FROM attentions WHERE id = ?1",
                [&q_member.id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(answer_actor, actor);

        // action_attention_group_with_attribution records actor + provenance on the created revision.
        let actioned = db
            .action_attention_group_with_attribution(&q_group.id, false, &Default::default(), &checker, attr)
            .unwrap();
        assert_eq!(
            status_row(&actioned.produced_work_item_ids[0]),
            expected("insert_revision_in_tx")
        );

        let (d_member, _) = db
            .create_attention(
                CreateAttentionInput::builder()
                    .kind("question")
                    .association_task_id(&chore.id)
                    .group_key(format!("attr-d-{idx}"))
                    .source_kind("design_doc")
                    .source_task_id(&chore.id)
                    .question_type("prompt")
                    .prompt_text(format!("Dismiss {idx}?"))
                    .build(),
            )
            .unwrap();
        db.dismiss_attention_with_attribution(&d_member.id, Some("skip".into()), attr)
            .unwrap();
        let dismiss_actor: String = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT answer_actor FROM attentions WHERE id = ?1",
                [&d_member.id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(dismiss_actor, actor);

        // add_dependency_edge_in_tx / maybe_engine_block / maybe_engine_unblock record actor and fixed basis.
        let dep_prereq = db
            .create_chore_with_attribution(
                CreateChoreInput::builder()
                    .product_id(&product.id)
                    .name(format!("Prereq {idx}"))
                    .autostart(false)
                    .build(),
                WriteAttribution {
                    actor: "engine",
                    provenance: None,
                },
            )
            .unwrap();
        let dep_target = db
            .create_chore_with_attribution(
                CreateChoreInput::builder()
                    .product_id(&product.id)
                    .name(format!("Dependent {idx}"))
                    .autostart(false)
                    .build(),
                WriteAttribution {
                    actor: "engine",
                    provenance: None,
                },
            )
            .unwrap();
        let mut pending = crate::event_publish::PendingEvents::new();
        let conn = db.connect().unwrap();
        crate::dep_helpers::add_dependency_edge_in_tx_with_attribution(
            &mut pending,
            &conn,
            &dep_target.id,
            &dep_prereq.id,
            crate::work_dependencies::RELATION_BLOCKS,
            "1000",
            attr,
        )
        .unwrap();
        let blocked_row: (String, String) = conn
            .query_row(
                "SELECT actor, basis FROM task_status_audit
                 WHERE work_item_id = ?1 AND property = 'status'
                 ORDER BY id DESC LIMIT 1",
                [&dep_target.id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            blocked_row,
            (actor.to_owned(), "maybe_engine_block_dependent".to_owned())
        );
        crate::work_dependencies::delete_edge(
            &conn,
            &dep_target.id,
            &dep_prereq.id,
            crate::work_dependencies::RELATION_BLOCKS,
        )
        .unwrap();
        crate::dep_helpers::maybe_engine_unblock_dependent_with_attribution(
            &mut pending,
            &conn,
            &dep_target.id,
            "1001",
            attr,
        )
        .unwrap();
        drop(conn);
        assert_eq!(
            latest_status_row(&dep_target.id),
            (actor.to_owned(), "maybe_engine_unblock_dependent".to_owned())
        );

        // insert_task_in_tx_with_attribution / insert_chore_in_tx_with_attribution / assert_parent_revisable_and_insert_with_attribution.
        let conn = db.connect().unwrap();
        let tx_task = crate::insert_helpers::insert_task_in_tx_with_attribution(
            &conn,
            CreateTaskInput::builder()
                .product_id(&product.id)
                .project_id(&project.id)
                .name(format!("TxTask {idx}"))
                .autostart(false)
                .build(),
            attr,
            crate::insert_helpers::RowTrigger::fixture(),
        )
        .unwrap();
        let tx_chore = crate::insert_helpers::insert_chore_in_tx_with_attribution(
            &conn,
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name(format!("TxChore {idx}"))
                .autostart(false)
                .build(),
            attr,
            crate::insert_helpers::RowTrigger::fixture(),
        )
        .unwrap();
        let mut rev_pending = crate::event_publish::PendingEvents::new();
        let tx_rev = crate::revision_helpers::assert_parent_revisable_and_insert_with_attribution(
            &mut rev_pending,
            &conn,
            CreateRevisionInput::builder()
                .parent_task_id(&chore.id)
                .description(format!("TxRev {idx}"))
                .autostart(false)
                .build(),
            &checker,
            attr,
            crate::insert_helpers::RowTrigger::fixture(),
        )
        .unwrap();
        drop(conn);
        assert_eq!(status_row(&tx_task.id), expected("insert_task_in_tx_as_actor"));
        assert_eq!(
            status_row(&tx_chore.id),
            expected("insert_chore_with_project_in_tx_as_actor")
        );
        assert_eq!(status_row(&tx_rev.id), expected("insert_revision_in_tx"));

        // request_execution_in_tx_with_attribution records actor without provenance on explicit start.
        let mut conn = db.connect().unwrap();
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        let exec = crate::dispatch_helpers::request_execution_in_tx_with_attribution(
            &mut pending,
            &tx,
            RequestExecutionInput::builder()
                .work_item_id(&task.id)
                .explicit_start(true)
                .build(),
            |_| true,
            attr,
        )
        .unwrap();
        assert_eq!(exec.work_item_id, task.id);
        let cleared_deferred: (String, String) = tx
            .query_row(
                "SELECT actor, basis FROM task_status_audit
                 WHERE work_item_id = ?1 AND property = 'deferred'
                 ORDER BY id DESC LIMIT 1",
                [&task.id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        tx.commit().unwrap();
        assert_eq!(
            cleared_deferred,
            (actor.to_owned(), "explicit_start_clears_deferred".to_owned())
        );
    }
}
