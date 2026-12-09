//! Regression coverage for passthrough answers and recovery isolation.
use super::{load_task, sample_question, start_chore_execution, submit_run_done_question};
use crate::test_support::{create_test_chore, create_test_product, open_db};
use crate::{ProposalApplyFlags, SubmitWorkerProposalInput};
use boss_protocol::{
    BlockedProposalPayload, ChoiceDisposition, EffortEscalationProposalPayload, EffortLevel, GatekeeperDisposition,
    GatekeeperEventState, GatekeeperTriggerKind, OperatorAnswer, OperatorAnswerType, OperatorChoiceOption,
    OperatorQuestionProvenanceOrigin, ProposalKind, TaskStatus, WorkerFailureBasis,
};
use rusqlite::params;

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

#[test]
fn every_trigger_kind_passthrough_yields_visible_actionable_card_on_immediate_and_deferred_paths() {
    for &kind in GatekeeperTriggerKind::ALL {
        // CI judgement events are not worker blockers: their passthrough
        // re-queues a PR reconcile instead of raising a card.
        if kind.is_ci_judgement() {
            continue;
        }
        for immediate in [false, true] {
            let (_dir, db) = open_db();
            let product = create_test_product(&db);
            let chore = create_test_chore(
                &db,
                product.id.clone(),
                format!("Passthrough {kind} immediate={immediate}"),
            );
            let pr_url = "https://github.com/spinyfin/mono/pull/4373";
            {
                let conn = db.connect().unwrap();
                conn.execute("UPDATE tasks SET pr_url = ?2 WHERE id = ?1", params![chore.id, pr_url])
                    .unwrap();
            }
            let exec = start_chore_execution(&db, &chore.id);
            if immediate {
                db.set_bg_coordinator_available(false).unwrap();
            }

            let verbatim_reason = format!("Verbatim blocker for {kind} (immediate={immediate})");
            match kind {
                GatekeeperTriggerKind::CiAmbiguousClassification
                | GatekeeperTriggerKind::CiFairTestJudgement
                | GatekeeperTriggerKind::CiExhaustedBudget => unreachable!("CI judgement kinds are skipped above"),
                GatekeeperTriggerKind::OperatorQuestion => {
                    let q = sample_question("Approve switching schema version?");
                    submit_run_done_question(&db, &exec, &chore.id, &q, true, "all-oq");
                    db.record_worker_awaiting_operator_answer(&exec, "blocked", &q)
                        .unwrap()
                        .unwrap();
                }
                GatekeeperTriggerKind::UnparkableQuestion => {
                    db.connect()
                        .unwrap()
                        .execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [&chore.id])
                        .unwrap();
                    let q = sample_question("Proceed with helper retry?");
                    submit_run_done_question(&db, &exec, &chore.id, &q, true, "all-unparkable");
                    db.record_worker_awaiting_operator_answer(&exec, "blocked", &q)
                        .unwrap()
                        .unwrap();
                }
                GatekeeperTriggerKind::DeclaredBlocked => {
                    db.record_worker_failure_with_gatekeeper(
                        &exec,
                        &verbatim_reason,
                        WorkerFailureBasis::DeclaredBlocked,
                        true,
                    )
                    .unwrap()
                    .unwrap();
                }
                GatekeeperTriggerKind::LiveBlocked => {
                    let payload = serde_json::to_string(&BlockedProposalPayload {
                        reason: verbatim_reason.clone(),
                    })
                    .unwrap();
                    db.submit_worker_proposal_with_apply_flags(
                        SubmitWorkerProposalInput {
                            execution_id: &exec,
                            work_item_id: &chore.id,
                            kind: ProposalKind::Blocked,
                            payload_json: &payload,
                            idempotency_key: "all-live-blocked",
                        },
                        ProposalApplyFlags {
                            pr_created_proposals_seam: false,
                            background_coordinator: true,
                            ..ProposalApplyFlags::default()
                        },
                    )
                    .unwrap()
                    .unwrap();
                }
                GatekeeperTriggerKind::EffortEscalation => {
                    let payload = serde_json::to_string(&EffortEscalationProposalPayload {
                        requested_level: EffortLevel::Large,
                        reason: verbatim_reason.clone(),
                    })
                    .unwrap();
                    db.submit_worker_proposal_with_apply_flags(
                        SubmitWorkerProposalInput {
                            execution_id: &exec,
                            work_item_id: &chore.id,
                            kind: ProposalKind::EffortEscalation,
                            payload_json: &payload,
                            idempotency_key: "all-effort",
                        },
                        ProposalApplyFlags {
                            pr_created_proposals_seam: false,
                            background_coordinator: true,
                            ..ProposalApplyFlags::default()
                        },
                    )
                    .unwrap()
                    .unwrap();
                }
                GatekeeperTriggerKind::FollowupProposals => {
                    let payload = serde_json::json!({
                        "proposed_name": "Harden parser timeout",
                        "proposed_description": "Cap regex backtracking.",
                        "proposed_effort": "small",
                        "proposed_work_kind": "task",
                        "rationale": verbatim_reason.clone(),
                    })
                    .to_string();
                    db.submit_worker_proposal_with_apply_flags(
                        SubmitWorkerProposalInput {
                            execution_id: &exec,
                            work_item_id: &chore.id,
                            kind: ProposalKind::FollowupTask,
                            payload_json: &payload,
                            idempotency_key: "all-followup",
                        },
                        ProposalApplyFlags {
                            pr_created_proposals_seam: false,
                            background_coordinator: true,
                            bg_coordinator_followup_triage: true,
                        },
                    )
                    .unwrap()
                    .unwrap();
                }
            }

            if kind == GatekeeperTriggerKind::UnparkableQuestion {
                if !immediate {
                    assert!(
                        db.promote_all_active_gatekeeper_events_unavailable()
                            .unwrap()
                            .is_empty()
                    );
                }
                let events = db.list_gatekeeper_events_for_item(&chore.id).unwrap();
                assert_eq!(events.len(), 1);
                let ev = &events[0];
                assert_eq!(ev.trigger_kind, kind);
                assert_eq!(ev.state, GatekeeperEventState::Resolved);
                assert_eq!(ev.disposition, Some(GatekeeperDisposition::QuestionWithdrawn));
                let after = load_task(&db, &chore.id);
                assert_eq!(after.status, TaskStatus::InReview);
                assert!(after.operator_question.is_none());
                assert_eq!(
                    db.list_attention_groups(&chore.product_id, None, None, Some("question"), None)
                        .unwrap()
                        .len(),
                    1
                );
                continue;
            }
            if kind == GatekeeperTriggerKind::FollowupProposals {
                if !immediate {
                    let promoted = db.promote_all_active_gatekeeper_events_unavailable().unwrap();
                    assert_eq!(promoted.len(), 1, "expected 1 promoted event for {kind}");
                    assert!(promoted[0].question_attention.is_none());
                }
                let events = db.list_gatekeeper_events_for_item(&chore.id).unwrap();
                assert_eq!(events.len(), 1, "expected 1 gatekeeper event for {kind}");
                let ev = &events[0];
                assert_eq!(ev.trigger_kind, kind);
                assert_eq!(ev.state, GatekeeperEventState::Passthrough);
                let after = load_task(&db, &chore.id);
                assert!(
                    after.operator_question.is_none(),
                    "follow-up passthrough must leave the origin unparked"
                );
                assert_ne!(after.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
                continue;
            }

            if !immediate {
                let promoted = db.promote_all_active_gatekeeper_events_unavailable().unwrap();
                assert_eq!(promoted.len(), 1, "expected 1 promoted event for {kind}");
                assert!(promoted[0].question_attention.is_none());
            }

            let events = db.list_gatekeeper_events_for_item(&chore.id).unwrap();
            assert_eq!(
                events.len(),
                1,
                "expected 1 gatekeeper event for {kind} immediate={immediate}"
            );
            let ev = &events[0];
            assert_eq!(ev.trigger_kind, kind);
            assert_eq!(ev.state, GatekeeperEventState::Passthrough);
            assert_eq!(ev.disposition, Some(GatekeeperDisposition::PassthroughUnavailable));

            let after = load_task(&db, &chore.id);
            assert_eq!(after.status, TaskStatus::Blocked, "{kind} immediate={immediate}");
            assert_eq!(
                after.blocked_reason.as_deref(),
                Some("awaiting_operator_answer"),
                "{kind} immediate={immediate}"
            );
            let card = after
                .operator_question
                .unwrap_or_else(|| panic!("passthrough for {kind} (immediate={immediate}) must yield a visible card"));
            assert_eq!(ev.result_question_id.as_deref(), Some(card.id.as_str()));
            assert_eq!(
                card.provenance.as_deref().map(|p| p.origin),
                Some(OperatorQuestionProvenanceOrigin::PassthroughUnavailable)
            );

            if matches!(
                kind,
                GatekeeperTriggerKind::DeclaredBlocked
                    | GatekeeperTriggerKind::LiveBlocked
                    | GatekeeperTriggerKind::EffortEscalation
            ) {
                assert!(
                    card.explanation.contains(&verbatim_reason),
                    "card for {kind} must carry worker reason verbatim: {}",
                    card.explanation
                );
                let OperatorAnswerType::MultipleChoice { options, subject, .. } = &card.answer_type else {
                    panic!("synthesized passthrough card for {kind} must be multiple_choice");
                };
                let dispositions: Vec<_> = options.iter().map(|o| o.disposition).collect();
                assert_eq!(
                    dispositions,
                    vec![
                        boss_protocol::ChoiceDisposition::Resume,
                        boss_protocol::ChoiceDisposition::LinkPrerequisite,
                        boss_protocol::ChoiceDisposition::Park,
                        boss_protocol::ChoiceDisposition::Archive,
                    ]
                );
                let subj = subject.as_ref().expect("synthesized card must carry subject");
                assert_eq!(subj.work_item_id.as_deref(), Some(chore.id.as_str()));
                assert_eq!(subj.pr_url.as_deref(), Some(pr_url));
                assert_eq!(subj.pr_number, Some(4373));
            }
        }
    }
}

#[test]
fn passthrough_invariant_fails_loudly_when_card_cannot_be_created() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id, "Invariant failure check");
    let exec = start_chore_execution(&db, &chore.id);

    db.record_worker_failure_with_gatekeeper(
        &exec,
        "Cannot proceed without dependency order",
        WorkerFailureBasis::DeclaredBlocked,
        true,
    )
    .unwrap()
    .unwrap();
    let event = db.get_active_gatekeeper_event_for_item(&chore.id).unwrap().unwrap();

    // Block card insertion with a SQLite trigger to simulate a broken card path:
    // passthrough promotion must fail loudly and roll back rather than leaving
    // a cardless `passthrough` event.
    db.connect()
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER reject_passthrough_card BEFORE INSERT ON operator_questions
             BEGIN SELECT RAISE(ABORT, 'simulated card creation failure'); END;",
        )
        .unwrap();

    let err = db
        .promote_gatekeeper_event_passthrough(&event.id, GatekeeperDisposition::PassthroughUnavailable)
        .expect_err("passthrough must fail loudly when card creation fails");
    assert!(
        err.to_string().contains("simulated card creation failure"),
        "unexpected error: {err:#}"
    );
    let ev_after = db.get_gatekeeper_event(&event.id).unwrap().unwrap();
    assert_eq!(
        ev_after.state,
        GatekeeperEventState::Queued,
        "failed passthrough must roll back instead of leaving a cardless passthrough row"
    );

    // Also verify `materialize_passthrough_card_in_tx` fails loudly on a terminal work item.
    db.connect()
        .unwrap()
        .execute_batch("DROP TRIGGER reject_passthrough_card;")
        .unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&chore.id])
        .unwrap();
    let mut conn = db.connect().unwrap();
    let tx = conn.transaction().unwrap();
    let mut pending = crate::PendingEvents::new();
    let mut synthetic_event = ev_after;
    synthetic_event.state = GatekeeperEventState::Passthrough;
    let err =
        crate::gatekeeper_passthrough::materialize_passthrough_card_in_tx(&tx, &mut pending, &synthetic_event, "200")
            .expect_err("materializing a passthrough card on a terminal task must fail loudly");
    assert!(
        err.to_string().contains("deleted or terminal"),
        "unexpected error: {err:#}"
    );
}

#[test]
fn passthrough_blocked_card_actions_unblock_with_guidance_link_prerequisite_cycle_and_cancel() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let checker = crate::FakePrStateChecker::always(crate::PrOpenState::Open);

    // Reproduce a review revision for PR #4373 blocked on ordering with PR #4357.
    let parent_4373 = create_test_chore(&db, product.id.clone(), "Parent PR 4373");
    let prereq_4357 = create_test_chore(&db, product.id.clone(), "Prerequisite PR 4357");
    let cyclic_item = create_test_chore(&db, product.id.clone(), "Cyclic dependent");
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/spinyfin/mono/pull/4373', repo_remote_url = 'git@github.com:spinyfin/mono.git' WHERE id = ?1",
            [&parent_4373.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/spinyfin/mono/pull/4357', repo_remote_url = 'git@github.com:spinyfin/mono.git' WHERE id = ?1",
            [&prereq_4357.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/spinyfin/mono/pull/4400', repo_remote_url = 'git@github.com:spinyfin/mono.git' WHERE id = ?1",
            [&cyclic_item.id],
        )
        .unwrap();
    }
    let rev_id = db
        .create_revision(
            boss_protocol::CreateRevisionInput::builder()
                .parent_task_id(parent_4373.id.clone())
                .name("Review revision for #4373")
                .description("Address finding C1")
                .build(),
            &checker,
        )
        .unwrap()
        .id;
    // Make `cyclic_item` depend on `rev_id` so linking `cyclic_item` as a prereq of `rev_id` would cycle.
    db.add_dependency(boss_protocol::AddDependencyInput {
        dependent: cyclic_item.id.clone(),
        prerequisite: rev_id.clone(),
        relation: Some("blocks".into()),
    })
    .unwrap();

    db.set_bg_coordinator_available(false).unwrap();
    let rev_exec = start_chore_execution(&db, &rev_id);
    let reason = "Resolve the dependency order between #4357 and #4373 before implementing finding C1";
    db.record_worker_failure_with_gatekeeper(&rev_exec, reason, WorkerFailureBasis::DeclaredBlocked, true)
        .unwrap()
        .unwrap();

    let blocked_rev = load_task(&db, &rev_id);
    assert_eq!(blocked_rev.status, TaskStatus::Blocked);
    assert_eq!(blocked_rev.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    let card = blocked_rev
        .operator_question
        .expect("revision declared_blocked passthrough must produce visible card");
    assert!(card.explanation.contains(reason), "{}", card.explanation);
    let OperatorAnswerType::MultipleChoice { subject, .. } = &card.answer_type else {
        panic!("expected multiple choice");
    };
    let subj = subject.as_ref().expect("subject must inherit chain-root PR");
    assert_eq!(subj.pr_number, Some(4373));
    assert_eq!(
        subj.pr_url.as_deref(),
        Some("https://github.com/spinyfin/mono/pull/4373")
    );

    // 1. Linking a cyclic prerequisite is refused cleanly without closing the card.
    let cycle_err = db
        .answer_operator_question_with(
            &card.id,
            OperatorAnswer::GuidedChoice {
                value: boss_protocol::PASSTHROUGH_CHOICE_LINK_PREREQUISITE.into(),
                guidance: None,
                prerequisite: Some("#4400".into()),
            },
            &checker,
        )
        .expect_err("linking a cyclic prerequisite must fail validation");
    assert!(
        cycle_err.to_string().contains("cycle"),
        "expected cycle error, got: {cycle_err:#}"
    );
    assert!(load_task(&db, &rev_id).operator_question.is_some());

    // 2. Linking a valid prerequisite (#4357) with optional guidance succeeds and parks behind it.
    let outcome = db
        .answer_operator_question_with(
            &card.id,
            OperatorAnswer::GuidedChoice {
                value: boss_protocol::PASSTHROUGH_CHOICE_LINK_PREREQUISITE.into(),
                guidance: Some("Rebase onto #4357 once it merges".into()),
                prerequisite: Some("#4357".into()),
            },
            &checker,
        )
        .unwrap();
    assert_eq!(
        outcome.prerequisite_work_item_id.as_deref(),
        Some(prereq_4357.id.as_str())
    );
    let after_link = load_task(&db, &rev_id);
    assert_eq!(after_link.blocked_reason.as_deref(), Some("dependency"));
    assert!(after_link.description.contains("Rebase onto #4357 once it merges"));

    // 3. Unblock with guidance on a live-blocked passthrough card records guidance,
    // resolves the open worker_blocked attention, stops the stalled live execution, and restarts.
    let live_chore = create_test_chore(&db, product.id.clone(), "Live blocked item");
    let live_exec = start_chore_execution(&db, &live_chore.id);
    let blk_payload = serde_json::to_string(&BlockedProposalPayload {
        reason: "Need API endpoint choice".to_owned(),
    })
    .unwrap();
    db.submit_worker_proposal_with_apply_flags(
        SubmitWorkerProposalInput {
            execution_id: &live_exec,
            work_item_id: &live_chore.id,
            kind: ProposalKind::Blocked,
            payload_json: &blk_payload,
            idempotency_key: "live-blk-guidance",
        },
        ProposalApplyFlags {
            pr_created_proposals_seam: false,
            background_coordinator: true,
            ..ProposalApplyFlags::default()
        },
    )
    .unwrap()
    .unwrap();
    let live_card = load_task(&db, &live_chore.id)
        .operator_question
        .expect("live_blocked passthrough must produce visible card");
    let unblock = db
        .answer_operator_question_with(
            &live_card.id,
            OperatorAnswer::GuidedChoice {
                value: boss_protocol::PASSTHROUGH_CHOICE_UNBLOCK.into(),
                guidance: Some("Use the v2 endpoint and skip legacy fallback.".into()),
                prerequisite: None,
            },
            &checker,
        )
        .unwrap();
    assert!(
        unblock.stopped_execution_ids.contains(&live_exec),
        "unblocking a live-blocked passthrough card must release the stalled live execution"
    );
    let after_unblock = load_task(&db, &live_chore.id);
    assert_eq!(after_unblock.status, TaskStatus::Todo);
    assert!(
        after_unblock
            .description
            .contains("Use the v2 endpoint and skip legacy fallback."),
        "{}",
        after_unblock.description
    );
    let open_live_attentions: i64 = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM work_attention_items WHERE execution_id = ?1 AND status = 'open'",
            [&live_exec],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(open_live_attentions, 0);

    // 4. Cancel archives the work item.
    let cancel_chore = create_test_chore(&db, product.id, "Cancel passthrough item");
    let cancel_exec = start_chore_execution(&db, &cancel_chore.id);
    db.record_worker_failure_with_gatekeeper(
        &cancel_exec,
        "Work is obsolete",
        WorkerFailureBasis::DeclaredBlocked,
        true,
    )
    .unwrap()
    .unwrap();
    let cancel_card = load_task(&db, &cancel_chore.id)
        .operator_question
        .expect("declared_blocked passthrough card");
    db.answer_operator_question_with(
        &cancel_card.id,
        OperatorAnswer::MultipleChoice {
            value: boss_protocol::PASSTHROUGH_CHOICE_CANCEL.into(),
        },
        &checker,
    )
    .unwrap();
    assert_eq!(load_task(&db, &cancel_chore.id).status, TaskStatus::Archived);
}
