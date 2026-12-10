use super::*;

#[test]
fn todo_roots_requiring_a_person_do_not_claim_boss_progress() {
    for reason in ["run_ended", "repo_unresolved", "pr_open", "unclassified"] {
        let db = WorkDb::open_in_memory().unwrap();
        let product_id = product(&db, reason);
        let waiting = chore(&db, &product_id, "Waiting");
        let root = chore(&db, &product_id, "Prerequisite");
        block_on(&db, &waiting.id, &root.id);
        if reason == "run_ended" {
            db.create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&root.id)
                    .kind(ExecutionKind::ChoreImplementation)
                    .status(ExecutionStatus::Completed)
                    .build(),
            )
            .unwrap();
        }
        let conn = db.connect().unwrap();
        conn.execute("UPDATE tasks SET autostart = 1 WHERE id = ?1", [&root.id])
            .unwrap();
        if reason == "repo_unresolved" {
            conn.execute(
                "UPDATE products SET repo_remote_url = NULL WHERE id = ?1",
                [&product_id],
            )
            .unwrap();
        }
        if reason == "pr_open" {
            conn.execute(
                "UPDATE tasks SET pr_url = 'https://github.com/spinyfin/mono/pull/4354' WHERE id = ?1",
                [&root.id],
            )
            .unwrap();
        }
        let resolved = wait_root::resolve(&conn, &waiting.id).unwrap();
        let hop = resolved.roots.first().unwrap();
        assert_eq!(
            hop.state_label,
            boss_engine_storage_values::dispatch_wait::dispatch_wait_phrase(reason)
        );
        assert_eq!(
            hop.next_actor.as_deref(),
            if reason == "unclassified" {
                None
            } else {
                Some(NEXT_ACTOR_HUMAN)
            }
        );
    }
}

#[test]
fn walking_live_and_pending_roots_does_not_report_unclassified_waits() {
    for status in ["running", "ready", "waiting_dependency"] {
        let db = WorkDb::open_in_memory().unwrap();
        let product_id = product(&db, status);
        let waiting = chore(&db, &product_id, "Waiting");
        let root = chore(&db, &product_id, "Worker");
        block_on(&db, &waiting.id, &root.id);
        let execution = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&root.id)
                    .kind(ExecutionKind::ChoreImplementation)
                    .status(ExecutionStatus::Ready)
                    .build(),
            )
            .unwrap();
        let conn = db.connect().unwrap();
        conn.execute("UPDATE tasks SET status = 'active' WHERE id = ?1", [&root.id])
            .unwrap();
        conn.execute(
            "UPDATE work_executions SET status = ?2 WHERE id = ?1",
            rusqlite::params![execution.id, status],
        )
        .unwrap();
        let resolved = wait_root::resolve(&conn, &waiting.id).unwrap();
        assert_eq!(resolved.roots.first().unwrap().id, root.id);
        assert!(!crate::wait_diagnostics::was_reported_for_test(&root.id));
        assert!(!crate::wait_diagnostics::was_reported_for_test(&waiting.id));
    }
}

#[test]
fn paused_merge_root_matches_the_board_popover() {
    let db = WorkDb::open_in_memory().unwrap();
    let product_id = product(&db, "Paused merge");
    let waiting = chore(&db, &product_id, "Waiting");
    let root = chore(&db, &product_id, "Paused merge root");
    let pr_url = "https://github.com/spinyfin/mono/pull/4354";
    set_in_review(&db, &root.id, pr_url, "success", "mergeable");
    block_on(&db, &waiting.id, &root.id);
    let conn = db.connect().unwrap();
    conn.execute(
        "INSERT INTO merge_intents (id, work_item_id, pr_url, status, reason, created_at)
        VALUES ('intent', ?1, ?2, 'invalidated', 'non_remediation_revision', '1')",
        rusqlite::params![root.id, pr_url],
    )
    .unwrap();
    drop(conn);
    db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(&root.id)
            .kind(ExecutionKind::PrReview)
            .status(ExecutionStatus::Ready)
            .build(),
    )
    .unwrap();
    let tree = db.get_work_tree(&product_id).unwrap();
    let state = card(&tree, &root.id).merge_blocking_state.as_ref().unwrap();
    assert_eq!(state.next_actor.as_deref(), Some(NEXT_ACTOR_BOSS));
    let conn = db.connect().unwrap();
    let resolved = wait_root::resolve(&conn, &waiting.id).unwrap();
    let hop = resolved.roots.first().unwrap();
    assert_eq!(hop.next_actor, state.next_actor);
    assert_eq!(hop.state_label, state.status_line);
}
