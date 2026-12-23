use super::*;
use boss_engine_storage_values::merge_ledger::MergeLedgerEvent;

#[test]
fn overlapping_drains_cannot_move_the_cursor_backwards() {
    let (_dir, db, task) = fixture();
    db.observe_merge_lifecycle(&task, MergeLedgerEvent::Requested, "merge_when_ready");
    db.emit_merge_intent_audit(|_| {
        db.observe_merge_lifecycle(&task, MergeLedgerEvent::MergeAttempted, "retry");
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
            MergeLedgerEvent::Deferred,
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

#[test]
fn identical_disarm_failures_coalesce_and_a_changed_error_is_kept() {
    let (_dir, db, task) = fixture();
    for detail in ["permissions", "permissions", "schema rejected"] {
        db.record_merge_observation_detail(
            &task,
            MergeLedgerEvent::DisarmFailed,
            "github_withdrawal_failed",
            ("engine", "engine_internal", "test"),
            Some(detail),
            None,
        )
        .unwrap();
    }
    let history = db.list_task_field_audit(&task).unwrap();
    let events: Vec<_> = history.iter().filter(|row| row.property == "merge_intent").collect();
    assert_eq!(events.len(), 2, "identical disarm failures coalesce");
    assert_eq!(events[0].detail.as_deref(), Some("permissions"));
    assert_eq!(events[1].detail.as_deref(), Some("schema rejected"));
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
        MergeLedgerEvent::Requested,
        "merge_when_ready",
        ("human", "app_button", "handler request=one"),
    )
    .unwrap();
    db.observe_merge_lifecycle(&task, MergeLedgerEvent::Deferred, "waiting_for_review");
    db.observe_merge_lifecycle(&task, MergeLedgerEvent::Deferred, "waiting_for_review");
    let path = db.path().to_path_buf();
    drop(db);
    let db = crate::test_support::open_with_cached_schema(path).unwrap();
    let history = db.list_task_field_audit(&task).unwrap();
    let events: Vec<_> = history.iter().filter(|row| row.property == "merge_intent").collect();
    assert_eq!(events.len(), 2, "unchanged deferral is coalesced");
    assert_eq!(events[0].actor, "human");
    assert_epoch_seconds(&events[0].changed_at);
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
    let db = crate::test_support::open_with_cached_schema(path).unwrap();
    let mut emitted = vec![];
    db.emit_merge_intent_audit(|event| {
        emitted.push(event.clone());
        Ok(())
    })
    .unwrap();
    assert_eq!(emitted.len(), 2);
    assert_eq!(emitted[0]["surface"], "app_button");
    assert_eq!(emitted[0]["code_path"], "handler request=one");
    let ts = emitted[0]["timestamp"].as_str().unwrap();
    assert!(
        ts.ends_with('Z'),
        "emitted forensic timestamp should be UTC ISO-8601: {ts}"
    );
    chrono::DateTime::parse_from_rfc3339(ts).unwrap();
    assert!(emitted[0]["audit_id"].as_i64().unwrap() < emitted[1]["audit_id"].as_i64().unwrap());
    db.emit_merge_intent_audit(|_| panic!("already emitted")).unwrap();
    drop(dir);
}

#[test]
fn emission_releases_database_locks_and_keeps_new_events_pending() {
    let (_dir, db, task) = fixture();
    db.observe_merge_lifecycle_detail(
        &task,
        MergeLedgerEvent::AttemptFailed,
        "direct_merge_error",
        Some("network unavailable"),
    );
    db.emit_merge_intent_audit(|event| {
        assert_eq!(event["reason"], "direct_merge_error");
        assert_eq!(event["detail"], "network unavailable");
        // A second connection must be able to write while the log sink runs.
        db.record_merge_observation(
            &task,
            MergeLedgerEvent::MergeAttempted,
            "retry",
            ("engine", "engine_internal", "test"),
        )?;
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
    assert_eq!(ended.basis, "update_task");
    let event: serde_json::Value = serde_json::from_str(ended.new_value.as_deref().unwrap()).unwrap();
    assert_eq!(event["event"], "cleared");
    assert_eq!(event["head_sha"], "head-a");
}

#[test]
fn upgrade_preserves_old_intents_without_inventing_callers_and_is_idempotent() {
    let (_dir, db, task) = fixture();
    let merged_product = crate::test_support::create_test_product_named(&db, "Merged audit");
    let merged_task = crate::test_support::create_test_chore_manual(&db, merged_product.id, "Merged");
    let merged_pr = "https://github.com/example/repo/pull/2";
    db.update_work_item(
        &merged_task.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(merged_pr.into()),
            ..Default::default()
        },
    )
    .unwrap();
    let conn = db.connect().unwrap();
    drop_for_upgrade_test(&conn);
    drop(conn);
    let waiting_intent = db
        .record_waiting_merge_intent(&task, "https://github.com/example/repo/pull/1", "old-head")
        .unwrap();
    db.record_merge_intent(&merged_task.id, merged_pr, Some("approved-head"))
        .unwrap();
    db.retire_github_merge_intent(&merged_task.id, merged_pr, "merged")
        .unwrap();
    let merged_ended_at: String = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT ended_at FROM merge_intents WHERE work_item_id = ?1",
            [&merged_task.id],
            |row| row.get(0),
        )
        .unwrap();
    let path = db.path().to_path_buf();
    drop(db);
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    drop(db);
    let db = crate::test_support::open_with_cached_schema(path).unwrap();

    let waiting_events: Vec<_> = db
        .list_task_field_audit(&task)
        .unwrap()
        .into_iter()
        .filter(|row| row.property == "merge_intent")
        .collect();
    assert_eq!(waiting_events.len(), 1);
    assert_eq!(waiting_events[0].actor, "unknown");
    assert!(waiting_events[0].age_is_lower_bound);
    assert_eq!(waiting_events[0].reason_code.as_deref(), Some("waiting_for_checks"));
    assert_eq!(waiting_events[0].changed_at, waiting_intent.requested_at);
    assert_epoch_seconds(&waiting_events[0].changed_at);
    let waiting_payload: serde_json::Value =
        serde_json::from_str(waiting_events[0].new_value.as_deref().unwrap()).unwrap();
    assert_eq!(waiting_payload["event"], "historical_state");
    assert_eq!(waiting_payload["status"], "active");
    assert_eq!(waiting_payload["head_sha"], "old-head");

    let merged_events: Vec<_> = db
        .list_task_field_audit(&merged_task.id)
        .unwrap()
        .into_iter()
        .filter(|row| row.property == "merge_intent")
        .collect();
    assert_eq!(merged_events.len(), 1);
    assert_eq!(merged_events[0].actor, "unknown");
    assert!(merged_events[0].age_is_lower_bound);
    assert_eq!(merged_events[0].reason_code.as_deref(), Some("merged"));
    assert_eq!(merged_events[0].changed_at, merged_ended_at);
    assert_epoch_seconds(&merged_events[0].changed_at);
    let merged_payload: serde_json::Value =
        serde_json::from_str(merged_events[0].new_value.as_deref().unwrap()).unwrap();
    assert_eq!(merged_payload["event"], "historical_state");
    assert_eq!(merged_payload["status"], "merged");
    assert_eq!(merged_payload["head_sha"], "approved-head");
}

#[test]
fn merge_events_keep_epoch_seconds_in_ledger_and_preserve_stuck_report_age() {
    let (_dir, db, task) = fixture();
    let pr = "https://github.com/example/repo/pull/1";
    db.record_merge_intent(&task, pr, Some("head-fresh")).unwrap();
    db.observe_merge_lifecycle(&task, MergeLedgerEvent::Deferred, "waiting_for_review");

    let rows: Vec<_> = db
        .list_task_field_audit(&task)
        .unwrap()
        .into_iter()
        .filter(|row| row.property == "merge_intent")
        .collect();
    assert_eq!(rows.len(), 2);
    for row in &rows {
        assert_epoch_seconds(&row.changed_at);
    }

    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let report = db.stuck_report(0, now, &|_| false).unwrap();
    let entry = report
        .rows
        .iter()
        .find(|row| row.work_item_id == task)
        .expect("in-review item present in unfiltered stuck report");
    assert!(
        entry.age_in_state_secs < 60,
        "fresh merge event must not inflate stuck_report age (got {}s)",
        entry.age_in_state_secs
    );
    assert!(
        db.stuck_report(3600, now, &|_| false)
            .unwrap()
            .rows
            .iter()
            .all(|row| row.work_item_id != task),
        "fresh in-review item must not pass a 1-hour minimum-age filter"
    );

    let mut emitted = Vec::new();
    db.emit_merge_intent_audit(|event| {
        emitted.push(event.clone());
        Ok(())
    })
    .unwrap();
    assert_eq!(emitted.len(), 2);
    for event in &emitted {
        let ts = event["timestamp"].as_str().unwrap();
        assert!(ts.ends_with('Z'), "expected UTC ISO-8601 timestamp, got {ts}");
        chrono::DateTime::parse_from_rfc3339(ts).unwrap();
    }
}

#[test]
fn every_lifecycle_trigger_maps_event_reason_head_sha_and_epoch_timestamp() {
    let (_dir, db, task) = fixture();
    let pr = "https://github.com/example/repo/pull/1";
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_head_sha = 'task-head' WHERE id = ?1", [&task])
        .unwrap();

    // 1. accepted + waiting (record_waiting_merge_intent inserts active then marks waiting_for_checks)
    db.record_waiting_merge_intent(&task, pr, "approved-head").unwrap();
    // 2. dequeued
    let dequeue_at = boss_engine_utils::epoch_time::now_epoch_secs() + 10;
    db.note_merge_intent_left_queue_at_head(&task, pr, "failed_checks", dequeue_at, None)
        .unwrap();
    // 3. github_submitted
    db.record_github_merge_intent(
        GithubMergeIntentInsertInput::builder()
            .work_item_id(&task)
            .pr_url(pr)
            .head_sha("gh-head")
            .build(),
        "queued",
    )
    .unwrap();
    // 4. github_outcome + ended (retiring as merged ends both github_merge_intents and merge_intents)
    assert!(db.retire_github_merge_intent(&task, pr, "merged").unwrap());
    // 5. trunk_recorded
    let trunk = db
        .insert_trunk_merge_intent(
            TrunkMergeIntentInsertInput::builder()
                .work_item_id(&task)
                .pr_url(pr)
                .pr_number(1)
                .repo("example/repo")
                .target_branch("main")
                .build(),
        )
        .unwrap()
        .expect("trunk intent inserted");
    // 6. trunk_resubmitted (while last_trunk_state is still NULL so trunk_state does not also fire)
    assert!(db.record_trunk_merge_intent_resubmit(&trunk.id).unwrap().is_some());
    // 7. trunk_state
    assert!(db.record_trunk_merge_intent_state(&trunk.id, "testing").unwrap());
    // 8. trunk_outcome
    assert!(db.retire_trunk_merge_intent(&trunk.id, "merged").unwrap());

    let expected: &[(&str, &str, &str)] = &[
        ("accepted", "active", "approved-head"),
        ("deferred", "waiting_for_checks", "approved-head"),
        ("dequeued", "failed_checks", "task-head"),
        ("enqueued", "github_accepted", "gh-head"),
        ("merged", "merged", "task-head"),
        ("merged", "merged", "task-head"),
        ("attempt_recorded", "trunk_submission_pending", "task-head"),
        ("enqueued", "trunk_resubmitted", "task-head"),
        ("queue_state", "testing", "task-head"),
        ("merged", "merged", "task-head"),
    ];

    let rows: Vec<_> = db
        .list_task_field_audit(&task)
        .unwrap()
        .into_iter()
        .filter(|row| row.property == "merge_intent")
        .collect();
    assert_eq!(rows.len(), expected.len());
    for (row, (want_event, want_reason, want_head)) in rows.iter().zip(expected) {
        let payload: serde_json::Value = serde_json::from_str(row.new_value.as_deref().unwrap()).unwrap();
        assert_eq!(payload["event"].as_str(), Some(*want_event));
        assert_eq!(row.reason_code.as_deref(), Some(*want_reason));
        assert_eq!(payload["head_sha"].as_str(), Some(*want_head));
        assert_epoch_seconds(&row.changed_at);
    }
}

fn assert_epoch_seconds(value: &str) {
    assert!(
        !value.is_empty() && value.chars().all(|c| c.is_ascii_digit()),
        "changed_at must be decimal Unix epoch seconds, got {value:?}"
    );
    let secs: i64 = value.parse().unwrap();
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    assert!(
        (now - secs).abs() < 300,
        "changed_at ({secs}s) should be within 300s of now ({now}s)"
    );
}

#[tokio::test]
async fn merge_flow_producers_publish_events_after_commit() {
    use boss_event_bus::{Event, EventKind, TopicFilter};

    let (_dir, db, task) = fixture();
    let pr = "https://github.com/example/repo/pull/1";
    let mut sub = db.event_bus().subscribe(TopicFilter::kinds([
        EventKind::MergeIntentLeftQueue,
        EventKind::DirectMergeAttemptFailed,
        EventKind::PrMergeabilityConflicting,
        EventKind::MergeIntentReadyToSettle,
    ]));

    // Without an active merge intent, a conflicting mergeability update emits nothing.
    db.update_task_pr_poll_state(
        &task,
        PrPollStateInput {
            caller: "test",
            ci_required_state: "success",
            review_required_state: "approved",
            ci_required_detail: None,
            review_required_detail: None,
            merge_queue_state: None,
            merge_queue_detail: None,
            preserve_merge_queue_state: true,
            pr_mergeable_state: "conflicting",
            pr_merge_state_status: Some("DIRTY"),
            pr_head_sha: Some("head-0"),
            pr_updated_at: None,
        },
    )
    .unwrap();

    // Reset to mergeable and record an active merge intent.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_mergeable_state = 'mergeable' WHERE id = ?1",
            [&task],
        )
        .unwrap();
    db.record_merge_intent(&task, pr, Some("head-1")).unwrap();
    let now = boss_engine_utils::epoch_time::now_epoch_secs();

    // 1. Dequeue publishes MergeIntentLeftQueue with normalized reason; replay emits nothing.
    db.note_merge_intent_left_queue_at_head(&task, pr, "MERGE_CONFLICT", now + 10, Some("head-1"))
        .unwrap();
    db.note_merge_intent_left_queue_at_head(&task, pr, "MERGE_CONFLICT", now + 10, Some("head-1"))
        .unwrap();
    assert_eq!(
        sub.recv().await,
        Some(Event::MergeIntentLeftQueue {
            work_item_id: task.clone(),
            pr_url: pr.into(),
            reason: "merge_conflict".into(),
            head_sha: Some("head-1".into()),
        })
    );

    // 2. Direct-merge failure publishes DirectMergeAttemptFailed with its classification.
    db.observe_direct_merge_attempt_failed(
        &task,
        pr,
        "direct_merge_error",
        "conflict",
        Some("dirty"),
        Some("head-1"),
    );
    assert_eq!(
        sub.recv().await,
        Some(Event::DirectMergeAttemptFailed {
            work_item_id: task.clone(),
            pr_url: pr.into(),
            classification: "conflict".into(),
            head_sha: Some("head-1".into()),
        })
    );

    // 3. Mergeability changing to conflicting while an intent is active publishes PrMergeabilityConflicting.
    db.update_task_pr_poll_state(
        &task,
        PrPollStateInput {
            caller: "test",
            ci_required_state: "success",
            review_required_state: "approved",
            ci_required_detail: None,
            review_required_detail: None,
            merge_queue_state: None,
            merge_queue_detail: None,
            preserve_merge_queue_state: true,
            pr_mergeable_state: "conflicting",
            pr_merge_state_status: Some("DIRTY"),
            pr_head_sha: Some("head-1"),
            pr_updated_at: None,
        },
    )
    .unwrap();
    assert_eq!(
        sub.recv().await,
        Some(Event::PrMergeabilityConflicting {
            work_item_id: task.clone(),
            pr_url: pr.into(),
            head_sha: Some("head-1".into()),
        })
    );

    // 4. Transition back to mergeable + success on a new head publishes MergeIntentReadyToSettle.
    db.update_task_pr_poll_state(
        &task,
        PrPollStateInput {
            caller: "test",
            ci_required_state: "success",
            review_required_state: "approved",
            ci_required_detail: None,
            review_required_detail: None,
            merge_queue_state: None,
            merge_queue_detail: None,
            preserve_merge_queue_state: true,
            pr_mergeable_state: "mergeable",
            pr_merge_state_status: Some("CLEAN"),
            pr_head_sha: Some("head-2"),
            pr_updated_at: None,
        },
    )
    .unwrap();
    assert_eq!(
        sub.recv().await,
        Some(Event::MergeIntentReadyToSettle {
            work_item_id: task.clone(),
            pr_url: pr.into(),
            head_sha: Some("head-2".into()),
        })
    );
}

#[tokio::test]
async fn wait_satisfied_producers_publish_only_when_merge_intent_is_active() {
    use boss_event_bus::{Event, EventKind, TopicFilter};

    let (_dir, db, task) = fixture();
    let pr = "https://github.com/example/repo/pull/1";
    let mut sub = db
        .event_bus()
        .subscribe(TopicFilter::kind(EventKind::MergeIntentWaitSatisfied));

    let exec_without_intent = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&task)
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap();

    // Without an active merge intent, review skips and standalone review exits
    // emit nothing on MergeIntentWaitSatisfied.
    db.record_settled_review_skip(
        &exec_without_intent.id,
        &task,
        Some("head-0"),
        REVIEW_GATE_OUTCOME_SKIPPED_NOOP,
        None,
        None,
    )
    .unwrap();
    assert!(db.cancel_running_execution(&exec_without_intent.id).unwrap());
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(50), sub.recv())
            .await
            .is_err(),
        "must not publish MergeIntentWaitSatisfied when no merge intent is active"
    );

    // Record an active merge intent; now every wait-satisfying transition emits.
    db.record_merge_intent(&task, pr, Some("head-1")).unwrap();

    // 1. Review skipped publishes `review_skipped`.
    let skip_exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&task)
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Completed)
                .build(),
        )
        .unwrap();
    db.record_settled_review_skip(
        &skip_exec.id,
        &task,
        Some("head-2"),
        REVIEW_GATE_OUTCOME_SKIPPED_NOOP,
        None,
        None,
    )
    .unwrap();
    assert_eq!(
        sub.recv().await,
        Some(Event::MergeIntentWaitSatisfied {
            work_item_id: task.clone(),
            pr_url: pr.into(),
            reason: "review_skipped".into(),
            head_sha: Some("head-2".into()),
        })
    );

    // 2. Standalone PrReview execution ending without a verdict publishes
    //    `review_ended_without_verdict`.
    let review_exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&task)
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    assert!(db.cancel_running_execution(&review_exec.id).unwrap());
    assert_eq!(
        sub.recv().await,
        Some(Event::MergeIntentWaitSatisfied {
            work_item_id: task.clone(),
            pr_url: pr.into(),
            reason: "review_ended_without_verdict".into(),
            head_sha: None,
        })
    );

    // 3. Settling a CI remediation publishes `ci_remediation_settled`.
    let item = db.get_work_item(&task).unwrap();
    let ci_attempt = db
        .insert_ci_remediation(
            CiRemediationInsertInput::builder()
                .product_id(item.product_id())
                .work_item_id(&task)
                .pr_url(pr)
                .pr_number(1)
                .head_branch("feat/merge-audit")
                .head_sha_at_trigger("head-2")
                .attempt_kind("worker")
                .consumes_budget(1)
                .failed_checks("[]")
                .failure_kind("pr_branch_ci")
                .build(),
        )
        .unwrap()
        .expect("ci remediation inserted");
    db.mark_ci_remediation_succeeded(&ci_attempt.id, Some("head-3"))
        .unwrap();
    assert_eq!(
        sub.recv().await,
        Some(Event::MergeIntentWaitSatisfied {
            work_item_id: task.clone(),
            pr_url: pr.into(),
            reason: "ci_remediation_settled".into(),
            head_sha: Some("head-3".into()),
        })
    );

    // 4. Failing a CI remediation also publishes `ci_remediation_settled`.
    let failed_attempt = db
        .insert_ci_remediation(
            CiRemediationInsertInput::builder()
                .product_id(item.product_id())
                .work_item_id(&task)
                .pr_url(pr)
                .pr_number(1)
                .head_branch("feat/merge-audit")
                .head_sha_at_trigger("head-3-failed")
                .attempt_kind("worker")
                .consumes_budget(1)
                .failed_checks("[]")
                .failure_kind("pr_branch_ci")
                .build(),
        )
        .unwrap()
        .expect("ci remediation inserted");
    db.mark_ci_remediation_failed(&failed_attempt.id, "no_push_no_classification")
        .unwrap();
    assert_eq!(
        sub.recv().await,
        Some(Event::MergeIntentWaitSatisfied {
            work_item_id: task.clone(),
            pr_url: pr.into(),
            reason: "ci_remediation_settled".into(),
            head_sha: None,
        })
    );

    // 5. Abandoning a CI remediation publishes `ci_remediation_settled` with the
    //    superseding head.
    let abandoned_attempt = db
        .insert_ci_remediation(
            CiRemediationInsertInput::builder()
                .product_id(item.product_id())
                .work_item_id(&task)
                .pr_url(pr)
                .pr_number(1)
                .head_branch("feat/merge-audit")
                .head_sha_at_trigger("head-3-abandoned")
                .attempt_kind("worker")
                .consumes_budget(1)
                .failed_checks("[]")
                .failure_kind("pr_branch_ci")
                .build(),
        )
        .unwrap()
        .expect("ci remediation inserted");
    db.mark_ci_remediation_abandoned_with_head(&abandoned_attempt.id, "superseded_by_resolved_ci", Some("head-4"))
        .unwrap();
    assert_eq!(
        sub.recv().await,
        Some(Event::MergeIntentWaitSatisfied {
            work_item_id: task.clone(),
            pr_url: pr.into(),
            reason: "ci_remediation_settled".into(),
            head_sha: Some("head-4".into()),
        })
    );
}

#[tokio::test]
async fn no_op_completion_of_pr_review_findings_revision_wakes_active_merge_intent() {
    use boss_event_bus::{Event, EventKind, TopicFilter};

    let (_dir, db, task) = fixture();
    let pr = "https://github.com/example/repo/pull/1";
    let revision = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(&task)
                .description("Address review findings")
                .created_via(format!("{}prp_findings", boss_protocol::CREATED_VIA_PR_REVIEW_PREFIX))
                .build(),
            &FakePrStateChecker::always(PrOpenState::Open),
        )
        .unwrap();
    db.record_merge_intent(&task, pr, Some("head-1")).unwrap();
    let mut sub = db
        .event_bus()
        .subscribe(TopicFilter::kind(EventKind::MergeIntentWaitSatisfied));
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&revision.id)
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    db.record_worker_no_op_completion(&execution.id, "no code change needed", None)
        .unwrap()
        .expect("live findings revision must complete");
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(2), sub.recv())
            .await
            .expect("no-op findings revision must publish MergeIntentWaitSatisfied"),
        Some(Event::MergeIntentWaitSatisfied {
            work_item_id: task,
            pr_url: pr.into(),
            reason: "review_findings_revision_completed".into(),
            head_sha: None,
        })
    );
}

#[tokio::test]
async fn archiving_pr_review_findings_revision_wakes_active_merge_intent() {
    use boss_event_bus::{Event, EventKind, TopicFilter};

    let (_dir, db, task) = fixture();
    let pr = "https://github.com/example/repo/pull/1";
    let revision = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(&task)
                .description("Address review findings")
                .created_via(format!("{}prp_findings", boss_protocol::CREATED_VIA_PR_REVIEW_PREFIX))
                .build(),
            &FakePrStateChecker::always(PrOpenState::Open),
        )
        .unwrap();
    db.record_merge_intent(&task, pr, Some("head-1")).unwrap();
    let mut sub = db
        .event_bus()
        .subscribe(TopicFilter::kind(EventKind::MergeIntentWaitSatisfied));
    let now = now_string();
    let mut conn = db.connect().unwrap();
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    let mut pending = crate::event_publish::PendingEvents::new();
    crate::chain_helpers::archive_revision_task_as_actor(
        &tx,
        &mut pending,
        &revision.id,
        &now,
        crate::chain_helpers::ArchiveProvenance::new("test_drop_findings", "owner dropped the findings revision"),
        "engine",
    )
    .unwrap();
    crate::event_publish::commit_and_publish(tx, pending, db.event_bus()).unwrap();
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(2), sub.recv())
            .await
            .expect("archiving a findings revision must publish MergeIntentWaitSatisfied"),
        Some(Event::MergeIntentWaitSatisfied {
            work_item_id: task,
            pr_url: pr.into(),
            reason: "review_findings_revision_dropped".into(),
            head_sha: None,
        })
    );
}

#[tokio::test]
async fn deleting_pr_review_findings_revision_wakes_active_merge_intent() {
    use boss_event_bus::{Event, EventKind, TopicFilter};

    let (_dir, db, task) = fixture();
    let pr = "https://github.com/example/repo/pull/1";
    let revision = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(&task)
                .description("Address review findings")
                .created_via(format!("{}prp_findings", boss_protocol::CREATED_VIA_PR_REVIEW_PREFIX))
                .build(),
            &FakePrStateChecker::always(PrOpenState::Open),
        )
        .unwrap();
    db.record_merge_intent(&task, pr, Some("head-1")).unwrap();
    let mut sub = db
        .event_bus()
        .subscribe(TopicFilter::kind(EventKind::MergeIntentWaitSatisfied));
    db.delete_work_item(&revision.id).unwrap();
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(2), sub.recv())
            .await
            .expect("deleting a findings revision must publish MergeIntentWaitSatisfied"),
        Some(Event::MergeIntentWaitSatisfied {
            work_item_id: task,
            pr_url: pr.into(),
            reason: "review_findings_revision_dropped".into(),
            head_sha: None,
        })
    );
}

#[tokio::test]
async fn terminal_member_of_already_closed_review_batch_does_not_publish_standalone_wakeup() {
    use boss_event_bus::{EventKind, TopicFilter};

    let (_dir, db, task) = fixture();
    let pr = "https://github.com/example/repo/pull/1";
    db.record_merge_intent(&task, pr, Some("head-1")).unwrap();
    let mut sub = db
        .event_bus()
        .subscribe(TopicFilter::kind(EventKind::MergeIntentWaitSatisfied));

    let review_exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&task)
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "INSERT INTO pr_review_batches(
                 id, cycle_root_id, base_sha, classification_json, created_at,
                 phase, pr_number, pr_url, status, target_sha, updated_at
             ) VALUES (
                 'batch-closed', ?1, 'base', '{}', '1',
                 'pre_merge', 1, ?2, 'completed', 'head-1', '1'
             )",
            rusqlite::params![task, pr],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pr_review_batch_members(
                 id, batch_id, attempt, created_at, provider_effort, requested_driver,
                 resolved_model, role, status, updated_at, execution_id
             ) VALUES (
                 'member-closed', 'batch-closed', 1, '1', 'medium', 'claude',
                 'synthetic', 'claude_reviewer', 'reported', '1', ?1
             )",
            [&review_exec.id],
        )
        .unwrap();
    }
    assert!(db.cancel_running_execution(&review_exec.id).unwrap());
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(50), sub.recv())
            .await
            .is_err(),
        "members of an already-terminal review batch must not publish review_ended_without_verdict"
    );
}
