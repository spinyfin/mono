use super::*;

#[test]
fn overlapping_drains_cannot_move_the_cursor_backwards() {
    let (_dir, db, task) = fixture();
    db.observe_merge_lifecycle(&task, "requested", "merge_when_ready");
    db.emit_merge_intent_audit(|_| {
        db.observe_merge_lifecycle(&task, "merge_attempted", "retry");
        let mut count = 0;
        db.emit_merge_intent_audit(|_| {
            count += 1;
            Ok(())
        })?;
        assert_eq!(count, 2);
        Ok(())
    })
    .unwrap();
    db.emit_merge_intent_audit(|_| panic!("newer drain already emitted both rows"))
        .unwrap();
}

#[test]
fn explicit_heads_control_coalescing_and_reason_is_separate_from_detail() {
    let (_dir, db, task) = fixture();
    for head in ["observed-a", "observed-a", "observed-b"] {
        db.record_merge_observation_detail(
            &task,
            "deferred",
            "github_error",
            ("engine", "engine_internal", "test"),
            Some("network unavailable"),
            Some(head),
        )
        .unwrap();
    }
    let mut events = Vec::new();
    db.emit_merge_intent_audit(|event| {
        events.push(event.clone());
        Ok(())
    })
    .unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["head_sha"], "observed-a");
    assert_eq!(events[1]["head_sha"], "observed-b");
    for event in events {
        assert_eq!(event["reason"], "github_error");
        assert_eq!(event["detail"], "network unavailable");
    }
}

fn fixture() -> (tempfile::TempDir, WorkDb, String) {
    let (dir, db) = crate::test_support::open_db();
    let product = crate::test_support::create_test_product_named(&db, "Merge audit");
    let task = crate::test_support::create_test_chore_manual(&db, product.id, "Merge");
    db.update_work_item(
        &task.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some("https://github.com/example/repo/pull/1".into()),
            ..Default::default()
        },
    )
    .unwrap();
    (dir, db, task.id)
}

#[test]
fn observations_survive_restart_and_failed_emission_retries() {
    let (dir, db, task) = fixture();
    db.record_merge_observation(
        &task,
        "requested",
        "merge_when_ready",
        ("human", "app_button", "handler request=one"),
    )
    .unwrap();
    db.observe_merge_lifecycle(&task, "deferred", "waiting_for_review");
    db.observe_merge_lifecycle(&task, "deferred", "waiting_for_review");
    let path = db.path().to_path_buf();
    drop(db);
    let db = WorkDb::open(path).unwrap();
    let history = db.list_task_field_audit(&task).unwrap();
    let events: Vec<_> = history.iter().filter(|row| row.property == "merge_intent").collect();
    assert_eq!(events.len(), 2, "unchanged deferral is coalesced");
    assert_eq!(events[0].actor, "human");
    assert!(events[0].changed_at.ends_with('Z'));
    let mut attempted = 0;
    assert!(
        db.emit_merge_intent_audit(|_| {
            attempted += 1;
            anyhow::ensure!(attempted < 2, "disk full");
            Ok(())
        })
        .is_err()
    );
    assert_eq!(attempted, 2);
    let path = db.path().to_path_buf();
    drop(db);
    let db = WorkDb::open(path).unwrap();
    let mut emitted = vec![];
    db.emit_merge_intent_audit(|event| {
        emitted.push(event.clone());
        Ok(())
    })
    .unwrap();
    assert_eq!(emitted.len(), 2);
    assert_eq!(emitted[0]["surface"], "app_button");
    assert_eq!(emitted[0]["code_path"], "handler request=one");
    assert!(emitted[0]["audit_id"].as_i64().unwrap() < emitted[1]["audit_id"].as_i64().unwrap());
    db.emit_merge_intent_audit(|_| panic!("already emitted")).unwrap();
    drop(dir);
}

#[test]
fn emission_releases_database_locks_and_keeps_new_events_pending() {
    let (_dir, db, task) = fixture();
    db.observe_merge_lifecycle_detail(
        &task,
        "attempt_failed",
        "direct_merge_error",
        Some("network unavailable"),
    );
    db.emit_merge_intent_audit(|event| {
        assert_eq!(event["reason"], "direct_merge_error");
        assert_eq!(event["detail"], "network unavailable");
        // A second connection must be able to write while the log sink runs.
        db.record_merge_observation(&task, "merge_attempted", "retry", ("engine", "engine_internal", "test"))?;
        Ok(())
    })
    .unwrap();
    let mut pending = Vec::new();
    db.emit_merge_intent_audit(|event| {
        pending.push(event.clone());
        Ok(())
    })
    .unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0]["event"], "merge_attempted");
}

#[test]
fn rollback_and_task_trigger_clears_are_recorded_atomically() {
    let (_dir, db, task) = fixture();
    let pr = "https://github.com/example/repo/pull/1";
    let mut conn = db.connect().unwrap();
    let tx = conn.transaction().unwrap();
    crate::merge_intent::record_merge_intent_in_tx(&tx, &task, pr, Some("head-a")).unwrap();
    tx.rollback().unwrap();
    drop(conn);
    assert!(
        db.list_task_field_audit(&task)
            .unwrap()
            .iter()
            .all(|row| row.property != "merge_intent")
    );
    db.record_merge_intent(&task, pr, Some("head-a")).unwrap();
    db.update_work_item(
        &task,
        WorkItemPatch {
            status: Some("todo".into()),
            ..Default::default()
        },
    )
    .unwrap();
    let rows = db.list_task_field_audit(&task).unwrap();
    let ended = rows
        .iter()
        .find(|row| row.reason_code.as_deref() == Some("moved_out_of_review"))
        .unwrap();
    assert!(ended.basis.contains("update") || ended.basis == "merge_intents_follow_task");
    let event: serde_json::Value = serde_json::from_str(ended.new_value.as_deref().unwrap()).unwrap();
    assert_eq!(event["event"], "cleared");
    assert_eq!(event["head_sha"], "head-a");
}

#[test]
fn upgrade_preserves_old_intents_without_inventing_callers_and_is_idempotent() {
    let (_dir, db, task) = fixture();
    let conn = db.connect().unwrap();
    drop_for_upgrade_test(&conn);
    drop(conn);
    db.record_waiting_merge_intent(&task, "https://github.com/example/repo/pull/1", "old-head")
        .unwrap();
    let path = db.path().to_path_buf();
    drop(db);
    let db = WorkDb::open(path.clone()).unwrap();
    drop(db);
    let db = WorkDb::open(path).unwrap();
    let events: Vec<_> = db
        .list_task_field_audit(&task)
        .unwrap()
        .into_iter()
        .filter(|row| row.property == "merge_intent")
        .collect();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].actor, "unknown");
    assert!(events[0].age_is_lower_bound);
    let event: serde_json::Value = serde_json::from_str(events[0].new_value.as_deref().unwrap()).unwrap();
    assert_eq!(event["event"], "historical_state");
    assert_eq!(event["head_sha"], "old-head");
}
