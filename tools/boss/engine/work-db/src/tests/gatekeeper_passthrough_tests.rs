//! Regression coverage for passthrough answers and recovery isolation.
use super::{load_task, sample_question, start_chore_execution, submit_run_done_question};
use crate::test_support::{create_test_chore, create_test_product, open_db};
use boss_protocol::{
    ChoiceDisposition, GatekeeperTriggerKind, OperatorAnswer, OperatorAnswerType, OperatorChoiceOption, TaskStatus,
    WorkerFailureBasis,
};

fn unblock(db: &crate::WorkDb, item: &str) -> crate::OperatorAnswerOutcome {
    let card = load_task(db, item).operator_question.unwrap();
    db.answer_operator_question_with(
        &card.id,
        OperatorAnswer::MultipleChoice {
            value: boss_protocol::PASSTHROUGH_CHOICE_UNBLOCK.into(),
        },
        &crate::FakePrStateChecker::always(crate::PrOpenState::Open),
    )
    .unwrap()
}

#[test]
fn progression_passthrough_unblock_restarts_and_clears_dispatch_failure() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let item = create_test_chore(&db, product.id, "Progression blocker");
    let exec = start_chore_execution(&db, &item.id);
    db.connect()
        .unwrap()
        .execute("UPDATE work_executions SET kind = 'progression' WHERE id = ?1", [&exec])
        .unwrap();
    db.set_bg_coordinator_available(false).unwrap();
    db.record_worker_failure_with_gatekeeper(&exec, "Need guidance", WorkerFailureBasis::DeclaredBlocked, true)
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET dispatch_failed_reason = 'spawn_failed' WHERE id = ?1",
            [&item.id],
        )
        .unwrap();
    unblock(&db, &item.id);
    let after = load_task(&db, &item.id);
    assert_eq!(after.status, TaskStatus::Todo);
    assert!(after.autostart);
    assert!(after.dispatch_failed_reason.is_none());
}

#[test]
fn review_passthrough_unblock_restores_review_without_new_implementation() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let item = create_test_chore(&db, product.id, "Review blocker");
    let exec = start_chore_execution(&db, &item.id);
    db.connect().unwrap().execute("UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/spinyfin/mono/pull/4390' WHERE id = ?1", [&item.id]).unwrap();
    db.set_bg_coordinator_available(false).unwrap();
    db.enqueue_gatekeeper_live_signal(
        &exec,
        GatekeeperTriggerKind::LiveBlocked,
        r#"{"reason":"Review needs guidance"}"#,
    )
    .unwrap();
    db.enqueue_gatekeeper_live_signal(
        &exec,
        GatekeeperTriggerKind::LiveBlocked,
        r#"{"reason":"Second review decision"}"#,
    )
    .unwrap();
    unblock(&db, &item.id);
    assert_eq!(
        load_task(&db, &item.id).blocked_reason.as_deref(),
        Some("awaiting_operator_answer")
    );
    unblock(&db, &item.id);
    let after = load_task(&db, &item.id);
    assert_eq!(after.status, TaskStatus::InReview);
    assert!(!after.autostart);
    let count: i64 = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM work_executions WHERE work_item_id = ?1",
            [&item.id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
}

#[test]
fn prerequisite_answer_keeps_second_passthrough_card_answerable() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let item = create_test_chore(&db, product.id.clone(), "Two blockers");
    let prereq = create_test_chore(&db, product.id, "Required work");
    let exec = start_chore_execution(&db, &item.id);
    db.set_bg_coordinator_available(false).unwrap();
    for reason in ["First blocker", "Second blocker"] {
        db.enqueue_gatekeeper_live_signal(
            &exec,
            GatekeeperTriggerKind::LiveBlocked,
            &serde_json::json!({"reason":reason}).to_string(),
        )
        .unwrap();
    }
    let card = load_task(&db, &item.id).operator_question.unwrap();
    db.answer_operator_question_with(
        &card.id,
        OperatorAnswer::GuidedChoice {
            value: boss_protocol::PASSTHROUGH_CHOICE_LINK_PREREQUISITE.into(),
            guidance: None,
            prerequisite: Some(prereq.id),
        },
        &crate::FakePrStateChecker::always(crate::PrOpenState::Open),
    )
    .unwrap();
    let after = load_task(&db, &item.id);
    assert_eq!(after.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    assert_ne!(after.operator_question.unwrap().id, card.id);
    unblock(&db, &item.id);
    assert_eq!(load_task(&db, &item.id).blocked_reason.as_deref(), Some("dependency"));
}

#[test]
fn ordinary_multiple_choice_does_not_cancel_live_asking_run_or_resolve_attention() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let item = create_test_chore(&db, product.id, "Ordinary choice");
    let exec = start_chore_execution(&db, &item.id);
    let mut q = sample_question("Which approach?");
    q.answer_type = OperatorAnswerType::MultipleChoice {
        choices: vec!["First".into(), "Second".into()],
        options: vec!["First", "Second"]
            .into_iter()
            .map(|label| OperatorChoiceOption::new(label, ChoiceDisposition::Resume))
            .collect(),
        subject: None,
    };
    submit_run_done_question(&db, &exec, &item.id, &q, false, "ordinary-choice");
    // The card is answerable while its asking run is still winding down.
    db.connect().unwrap().execute("UPDATE tasks SET status = 'blocked', blocked_reason = 'awaiting_operator_answer', autostart = 0 WHERE id = ?1", [&item.id]).unwrap();
    db.connect().unwrap().execute("INSERT INTO work_attention_items (id, execution_id, kind, status, title, body_markdown, created_at) VALUES ('ordinary-blocked', ?1, 'worker_blocked', 'open', 'Blocker', 'Details', '1')", [&exec]).unwrap();
    let card = load_task(&db, &item.id).operator_question.unwrap();
    let outcome = db
        .answer_operator_question_with(
            &card.id,
            OperatorAnswer::MultipleChoice { value: "First".into() },
            &crate::FakePrStateChecker::always(crate::PrOpenState::Open),
        )
        .unwrap();
    assert!(outcome.stopped_execution_ids.is_empty());
    let status: String = db
        .connect()
        .unwrap()
        .query_row("SELECT status FROM work_executions WHERE id = ?1", [&exec], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(status, "running");
    let attention_status: String = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT status FROM work_attention_items WHERE id = 'ordinary-blocked'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(attention_status, "open");
}

#[test]
fn malformed_event_does_not_rollback_healthy_batch_cards() {
    for unavailable in [false, true] {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        db.set_bg_coordinator_available(true).unwrap();
        let mut ids = Vec::new();
        for name in ["Malformed blocker", "Healthy blocker"] {
            let item = create_test_chore(&db, product.id.clone(), name);
            let exec = start_chore_execution(&db, &item.id);
            db.enqueue_gatekeeper_live_signal(
                &exec,
                GatekeeperTriggerKind::LiveBlocked,
                r#"{"reason":"Need guidance"}"#,
            )
            .unwrap();
            ids.push(item.id);
        }
        let conn = db.connect().unwrap();
        // Reproduce a historical event whose referenced question is missing.
        conn.execute("PRAGMA foreign_keys = OFF", []).unwrap();
        conn.execute("UPDATE gatekeeper_events SET operator_question_id = 'missing-question', created_at = '1' WHERE work_item_id = ?1", [&ids[0]]).unwrap();
        conn.execute(
            "UPDATE gatekeeper_events SET created_at = '2' WHERE work_item_id = ?1",
            [&ids[1]],
        )
        .unwrap();
        drop(conn);
        let promoted = if unavailable {
            db.promote_all_active_gatekeeper_events_unavailable().unwrap()
        } else {
            db.promote_overdue_gatekeeper_events(10000, 1, 1).unwrap()
        };
        assert_eq!(promoted.len(), 1);
        assert_eq!(promoted[0].work_item_id, ids[1]);
        assert!(load_task(&db, &ids[1]).operator_question.is_some());
        // Backfill also isolates a broken historical event from a healthy one.
        let historical = create_test_chore(&db, product.id.clone(), "Historical healthy blocker");
        let historical_exec = start_chore_execution(&db, &historical.id);
        db.enqueue_gatekeeper_live_signal(
            &historical_exec,
            GatekeeperTriggerKind::LiveBlocked,
            r#"{"reason":"Historical guidance"}"#,
        )
        .unwrap();
        let conn = db.connect().unwrap();
        conn.execute("UPDATE gatekeeper_events SET state = 'passthrough', disposition = 'passthrough_unavailable' WHERE work_item_id IN (?1, ?2)", rusqlite::params![ids[0], historical.id]).unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'worker_failed' WHERE id IN (?1, ?2)",
            rusqlite::params![ids[0], historical.id],
        )
        .unwrap();
        drop(conn);
        let backfilled = db.backfill_passthrough_cards_on_startup().unwrap();
        assert_eq!(backfilled.len(), 1);
        assert_eq!(backfilled[0].work_item_id, historical.id);
    }
}

#[test]
fn backfill_recovers_withdrawn_card_despite_unstarted_newer_execution() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let item = create_test_chore(&db, product.id, "Recoverable blocker");
    let exec = start_chore_execution(&db, &item.id);
    db.set_bg_coordinator_available(false).unwrap();
    let reason = r#"[blocked] reason="Inspect C:\work\file and regex \w+""#;
    db.enqueue_gatekeeper_live_signal(
        &exec,
        GatekeeperTriggerKind::LiveBlocked,
        &serde_json::json!({"marker_line": reason}).to_string(),
    )
    .unwrap();
    let card = load_task(&db, &item.id).operator_question.unwrap();
    assert!(
        card.explanation.contains(r"C:\work\file and regex \w+"),
        "{}",
        card.explanation
    );
    let newer = crate::test_support::create_ready_chore_execution(&db, item.id.clone());
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE work_executions SET created_at = '9999999999', started_at = NULL WHERE id = ?1",
        [&newer.id],
    )
    .unwrap();
    // The task override trigger withdraws a card when the blocked reason changes.
    conn.execute(
        "UPDATE tasks SET blocked_reason = 'worker_failed' WHERE id = ?1",
        [&item.id],
    )
    .unwrap();
    drop(conn);
    assert!(load_task(&db, &item.id).operator_question.is_none());
    let recovered = db.backfill_passthrough_cards_on_startup().unwrap();
    assert_eq!(recovered.len(), 1);
    assert!(load_task(&db, &item.id).operator_question.is_some());
    assert!(db.backfill_passthrough_cards_on_startup().unwrap().is_empty());
}

#[test]
fn startup_backfill_creates_cards_for_blocked_passthrough_items_and_is_idempotent() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let checker = crate::FakePrStateChecker::always(crate::PrOpenState::Open);

    // 1. Stuck revision matching the pre-fix production state (blocked: worker_failed,
    //    passthrough declared_blocked event with result_question_id = NULL, zero cards).
    let parent = create_test_chore(&db, product.id.clone(), "Parent PR #4373");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/spinyfin/mono/pull/4373' WHERE id = ?1",
            [&parent.id],
        )
        .unwrap();
    let stuck_id = db
        .create_revision(
            boss_protocol::CreateRevisionInput::builder()
                .parent_task_id(parent.id.clone())
                .name("Stuck review revision")
                .description("Implement finding C1")
                .build(),
            &checker,
        )
        .unwrap()
        .id;
    let stuck_exec = start_chore_execution(&db, &stuck_id);
    let reason = "Resolve the dependency order between #4357 and #4373 before implementing finding C1";
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'worker_failed', blocked_detail = ?2 WHERE id = ?1",
            rusqlite::params![stuck_id, reason],
        )
        .unwrap();
        conn.execute(
            "UPDATE work_executions SET status = 'failed', created_at = '100' WHERE work_item_id = ?1",
            [&stuck_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO gatekeeper_events (
                id, work_item_id, product_id, execution_id, trigger_kind,
                original_payload_json, task_snapshot_updated_at, task_description_sha256,
                state, disposition, created_at, resolved_at
             ) VALUES (
                'gk_backfill_stuck', ?1, ?2, ?3, 'declared_blocked', ?4, '100', 'sha',
                'passthrough', 'passthrough_unavailable', '100', '100'
             )",
            rusqlite::params![
                stuck_id,
                product.id,
                stuck_exec,
                serde_json::json!({"execution_id": stuck_exec, "diagnostic": reason}).to_string()
            ],
        )
        .unwrap();
    }

    // 2. Historical passthrough superseded by a later execution must NOT be backfilled.
    let newer_chore = create_test_chore(&db, product.id.clone(), "Retried after old passthrough");
    let old_exec = start_chore_execution(&db, &newer_chore.id);
    let new_exec = start_chore_execution(&db, &newer_chore.id);
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'worker_failed' WHERE id = ?1",
            [&newer_chore.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE work_executions SET status = 'failed', created_at = '100' WHERE id = ?1",
            [&old_exec],
        )
        .unwrap();
        conn.execute(
            "UPDATE work_executions SET status = 'failed', created_at = '200', started_at = '200' WHERE id = ?1",
            [&new_exec],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO gatekeeper_events (
                id, work_item_id, product_id, execution_id, trigger_kind,
                original_payload_json, task_snapshot_updated_at, task_description_sha256,
                state, disposition, created_at, resolved_at
             ) VALUES (
                'gk_backfill_old', ?1, ?2, ?3, 'declared_blocked', '{\"diagnostic\":\"stale\"}', '100', 'sha',
                'passthrough', 'passthrough_unavailable', '100', '100'
             )",
            rusqlite::params![newer_chore.id, product.id, old_exec],
        )
        .unwrap();
    }

    let backfilled = db.backfill_passthrough_cards_on_startup().unwrap();
    assert_eq!(backfilled.len(), 1);
    assert_eq!(backfilled[0].event_id, "gk_backfill_stuck");
    assert_eq!(backfilled[0].work_item_id, stuck_id);

    let after = load_task(&db, &stuck_id);
    assert_eq!(after.status, TaskStatus::Blocked);
    assert_eq!(after.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    let card = after
        .operator_question
        .expect("backfilled revision must have a visible open card");
    assert!(card.explanation.contains(reason), "{}", card.explanation);
    assert!(
        load_task(&db, &newer_chore.id).operator_question.is_none(),
        "historical passthrough superseded by newer execution must not be backfilled"
    );

    // Second startup pass is idempotent.
    assert!(db.backfill_passthrough_cards_on_startup().unwrap().is_empty());

    // Dismissing the backfilled card must NOT be resurrected on the next startup.
    db.dismiss_operator_question_from(&stuck_id, Some(&card.id), Some("handled manually"), "human", None)
        .unwrap();
    assert!(load_task(&db, &stuck_id).operator_question.is_none());
    assert!(
        db.backfill_passthrough_cards_on_startup().unwrap().is_empty(),
        "dismissed backfilled card must never be resurrected on startup"
    );
}
