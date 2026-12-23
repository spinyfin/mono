use super::*;
use crate::test_support::{create_test_chore, create_test_product, open_db};
use rusqlite::params;

#[test]
fn stored_forward_rewrite_is_primary_on_board_and_detail_and_switch_is_reversible() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let task = create_test_chore(&db, product.id.clone(), "Storage cleanup");
    let conn = db.connect().unwrap();
    conn.execute(
        "INSERT INTO gatekeeper_events
        (id, work_item_id, product_id, execution_id, trigger_kind, original_payload_json,
         task_snapshot_updated_at, task_description_sha256, state, disposition, decision_summary, created_at)
        VALUES ('forward-event', ?1, ?2, 'worker', 'operator_question', '{}', '1', 'sha',
                'resolved', 'forwarded', 'Internal audit reason', '1')",
        params![task.id, product.id],
    )
    .unwrap();
    let original = serde_json::to_string(&boss_protocol::OperatorQuestion {
        text: "Original question".into(),
        explanation: "Raw worker report".into(),
        answer_type: boss_protocol::OperatorAnswerType::YesNo,
    })
    .unwrap();
    conn.execute("INSERT INTO operator_questions
        (id, work_item_id, execution_id, proposal_id, question_json, original_question_json, gatekeeper_event_id, status, created_at)
        VALUES ('oq_incomplete_forward', ?1, NULL, NULL, ?2, ?2, 'forward-event', 'open', '1')",
        params![task.id, original]).unwrap();
    let load = |conn: &Connection| {
        crate::query_ensure::query_task(conn, &task.id)
            .unwrap()
            .unwrap()
            .operator_question
            .unwrap()
    };
    // A historical forwarded event without a stored rewrite retains the original fields.
    let fallback = load(&conn);
    assert_eq!(fallback.text, "Original question");
    assert!(!fallback.provenance.unwrap().forwarded_rewrite);
    let detail = serde_json::json!({"resolution": {"outcome": "forward", "text": "Which cleanup approach should we use?",
        "explanation": "Context:\nCleanup interrupts work already in progress.\nRecommendation:\nChange the approach.\nDetails:\nAn earlier operation can still be published."}});
    conn.execute(
        "INSERT INTO gatekeeper_actions (id, gatekeeper_event_id, action_kind, target_id, detail_json, created_at)
        VALUES ('forward-action', 'forward-event', 'forward_card', ?1, ?2, '2')",
        params![task.id, detail.to_string()],
    )
    .unwrap();
    let rewritten = load(&conn);
    assert_eq!(rewritten.text, detail["resolution"]["text"]);
    assert_eq!(rewritten.explanation, detail["resolution"]["explanation"]);
    let provenance = rewritten.provenance.as_ref().unwrap();
    assert!(provenance.forwarded_rewrite);
    assert_eq!(provenance.decision_summary.as_deref(), Some("Internal audit reason"));
    assert_eq!(
        provenance.original_question.as_ref().unwrap().explanation,
        "Raw worker report"
    );
    assert_eq!(rewritten.answer_type, boss_protocol::OperatorAnswerType::YesNo);
    drop(conn);
    assert_eq!(db.list_operator_questions(&task.id).unwrap()[0].question, rewritten);
    let conn = db.connect().unwrap();
    let serialized = serde_json::to_value(&rewritten).unwrap();
    assert!(serialized.get("_forward_resolution").is_none());
    conn.execute(
        "INSERT INTO metadata(key, value) VALUES ('forwarded_question_rewrites', 'false')",
        [],
    )
    .unwrap();
    assert_eq!(load(&conn).text, "Original question");
    conn.execute(
        "UPDATE metadata SET value = 'true' WHERE key = 'forwarded_question_rewrites'",
        [],
    )
    .unwrap();
    assert_eq!(load(&conn), rewritten);
    conn.execute(
        "UPDATE gatekeeper_actions SET detail_json = json_set(detail_json, '$.resolution.explanation', '  ')",
        [],
    )
    .unwrap();
    assert_eq!(load(&conn).text, "Original question");
}

#[test]
fn upgrade_installs_projection_without_rewriting_stored_questions() {
    let (_dir, db) = open_db();
    let path = db.path().to_path_buf();
    {
        let conn = db.connect().unwrap();
        // Reinstall the view without the forward projection, as it was before
        // this migration shipped.
        let wrapped: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE name = 'open_operator_questions'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let (head, _) = wrapped.rsplit_once("SELECT legacy.work_item_id").unwrap();
        let inner = head
            .split_once("WITH legacy AS (")
            .unwrap()
            .1
            .trim_end()
            .strip_suffix(')')
            .unwrap();
        conn.execute_batch(&format!(
            "DROP VIEW open_operator_questions; CREATE VIEW open_operator_questions AS {inner};"
        ))
        .unwrap();
        let unwrapped: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE name = 'open_operator_questions'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!unwrapped.contains("_forward_resolution"));
        conn.execute("DELETE FROM schema_migrations WHERE id = ?1", [MIGRATION_ID])
            .unwrap();
    }
    drop(db);
    let upgraded = crate::test_support::open_with_cached_schema(path).unwrap();
    let conn = upgraded.connect().unwrap();
    let sql: String = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE name = 'open_operator_questions'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(sql.contains("_forward_resolution"));
    // Opening again must not wrap the view repeatedly.
    drop(conn);
    let reopened = crate::test_support::open_with_cached_schema(upgraded.path().to_path_buf()).unwrap();
    let sql_again: String = reopened
        .connect()
        .unwrap()
        .query_row(
            "SELECT sql FROM sqlite_master WHERE name = 'open_operator_questions'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(sql, sql_again);
}

#[test]
fn raw_summary_is_secondary_and_nonforwarded_cards_are_unchanged() {
    let payload = serde_json::json!({
        "id": "oq_incomplete_example", "text": "Original question", "explanation": "Original explanation",
        "answer_type": boss_protocol::OperatorAnswerType::YesNo, "asked_at": "1",
        "run_summary": "Verbatim worker report", "_forward_enabled": 1,
        "_forward_resolution": {"text": "Rewritten question", "explanation": "Rewritten explanation"},
        "provenance": {"gatekeeper_event_id": "event", "origin": "rewritten", "decision_summary": "Audit notes"}
    });
    let projected = parse(&payload.to_string()).unwrap();
    assert!(projected.run_summary.is_none());
    let original = projected.provenance.unwrap().original_question.unwrap();
    assert_eq!(original.run_summary.as_deref(), Some("Verbatim worker report"));
    assert_eq!(original.explanation, "Original explanation");
    let mut raised = payload;
    raised["provenance"]["origin"] = "raised_by_coordinator".into();
    let unchanged = parse(&raised.to_string()).unwrap();
    assert_eq!(unchanged.text, "Original question");
    assert_eq!(unchanged.run_summary.as_deref(), Some("Verbatim worker report"));
}

#[test]
fn scope_decision_refresh_preserves_forwarded_rewrite_for_per_item_and_legacy_multiple_choice() {
    use boss_protocol::{OperatorAnswerType, OperatorChoiceItem, OperatorQuestion};

    let (_dir, db) = open_db();
    let product = create_test_product(&db);

    // 1. PerItemChoice forwarded scope card with a real owed scope_disposition.
    let per_item_task = create_test_chore(&db, product.id.clone(), "Per-item scope");
    let per_item_rewrite_text = "Should we leave the retry backoff out of this PR?";
    let per_item_rewrite_explanation = "Context:\nThe worker left retry backoff out of this PR and no follow-up is filed.\nRecommendation:\nFix it in this PR.";
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "INSERT INTO pr_review_finding_dispositions
             (id, proposal_id, work_item_id, finding_id, severity, disposition, evidence,
              triggered_confirmation, created_at, updated_at)
             VALUES ('fd_pi', 'prp_pi', ?1, 'C1', 'high', 'scope_disposition', 'Deferred retry backoff', 1, '1', '1')",
            params![per_item_task.id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO gatekeeper_events
             (id, work_item_id, product_id, execution_id, trigger_kind, original_payload_json,
              task_snapshot_updated_at, task_description_sha256, state, disposition, decision_summary, created_at)
             VALUES ('ev_pi', ?1, ?2, 'exec_pi', 'operator_question', '{}', '1', 'sha',
                     'resolved', 'forwarded', 'Coordinator audit', '1')",
            params![per_item_task.id, product.id],
        )
        .unwrap();
        let original = serde_json::to_string(&OperatorQuestion {
            text: "Original per-item headline".into(),
            explanation: "Original per-item explanation".into(),
            answer_type: OperatorAnswerType::PerItemChoice {
                choices: vec![
                    crate::finding_confirmation::SCOPE_ACCEPT.into(),
                    crate::finding_confirmation::SCOPE_FIX.into(),
                ],
                bulk_labels: Vec::new(),
                subject: None,
                items: vec![OperatorChoiceItem {
                    severity: Some("high".into()),
                    evidence: Some("Deferred retry backoff".into()),
                    ..OperatorChoiceItem::plain("C1", "Add retry backoff")
                }],
            },
        })
        .unwrap();
        conn.execute(
            "INSERT INTO operator_questions
             (id, work_item_id, execution_id, proposal_id, question_json, original_question_json,
              gatekeeper_event_id, status, created_at)
             VALUES ('oq_pi', ?1, 'exec_pi', NULL, ?2, ?2, 'ev_pi', 'open', '1')",
            params![per_item_task.id, original],
        )
        .unwrap();
        let detail = serde_json::json!({
            "resolution": {
                "outcome": "forward",
                "text": per_item_rewrite_text,
                "explanation": per_item_rewrite_explanation,
            }
        });
        conn.execute(
            "INSERT INTO gatekeeper_actions
             (id, gatekeeper_event_id, action_kind, target_id, detail_json, created_at)
             VALUES ('act_pi', 'ev_pi', 'forward_card', ?1, ?2, '2')",
            params![per_item_task.id, detail.to_string()],
        )
        .unwrap();
    }

    let (boss_protocol::WorkItem::Task(board_pi_task) | boss_protocol::WorkItem::Chore(board_pi_task)) =
        db.get_work_item(&per_item_task.id).unwrap()
    else {
        panic!("expected Task or Chore");
    };
    let board_pi = board_pi_task.operator_question.unwrap();
    let list_pi = db.list_operator_questions(&per_item_task.id).unwrap()[0]
        .question
        .clone();
    for view in [&board_pi, &list_pi] {
        assert_eq!(view.text, per_item_rewrite_text);
        assert_eq!(view.explanation, per_item_rewrite_explanation);
        assert!(view.provenance.as_ref().unwrap().forwarded_rewrite);
        let OperatorAnswerType::PerItemChoice { items, .. } = &view.answer_type else {
            panic!("expected PerItemChoice");
        };
        assert!(
            items[0].scope_deferral.is_some(),
            "answer_type must still refresh scope_deferral"
        );
    }

    // 2. Legacy MultipleChoice forwarded scope card with a real owed scope_disposition.
    let mc_task = create_test_chore(&db, product.id.clone(), "Legacy MC scope");
    let mc_rewrite_text = "Leave the cache invalidation work out of this PR?";
    let mc_rewrite_explanation = "Context:\nCache invalidation was deferred with no follow-up filed.\nLeave it out of this PR:\nDrops cache invalidation.\nFix it in this PR:\nWorker implements cache invalidation.\nRecommendation:\nFix it in this PR";
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "INSERT INTO pr_review_finding_dispositions
             (id, proposal_id, work_item_id, finding_id, severity, disposition, evidence,
              triggered_confirmation, created_at, updated_at)
             VALUES ('fd_mc', 'prp_mc', ?1, 'C1', 'high', 'scope_disposition', 'Deferred cache invalidation', 1, '1', '1')",
            params![mc_task.id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO gatekeeper_events
             (id, work_item_id, product_id, execution_id, trigger_kind, original_payload_json,
              task_snapshot_updated_at, task_description_sha256, state, disposition, decision_summary, created_at)
             VALUES ('ev_mc', ?1, ?2, 'exec_mc', 'operator_question', '{}', '1', 'sha',
                     'resolved', 'forwarded', 'Coordinator audit', '1')",
            params![mc_task.id, product.id],
        )
        .unwrap();
        let original = serde_json::to_string(&OperatorQuestion {
            text: "Original MC headline".into(),
            explanation: "Original MC explanation".into(),
            answer_type: OperatorAnswerType::MultipleChoice {
                choices: vec![
                    "Confirm: accept the scope disposition".into(),
                    "Reject: fix the finding in this PR".into(),
                ],
                options: Vec::new(),
                scope_deferral: None,
            },
        })
        .unwrap();
        conn.execute(
            "INSERT INTO operator_questions
             (id, work_item_id, execution_id, proposal_id, question_json, original_question_json,
              gatekeeper_event_id, status, created_at)
             VALUES ('oq_mc', ?1, 'exec_mc', NULL, ?2, ?2, 'ev_mc', 'open', '1')",
            params![mc_task.id, original],
        )
        .unwrap();
        let detail = serde_json::json!({
            "resolution": {
                "outcome": "forward",
                "text": mc_rewrite_text,
                "explanation": mc_rewrite_explanation,
            }
        });
        conn.execute(
            "INSERT INTO gatekeeper_actions
             (id, gatekeeper_event_id, action_kind, target_id, detail_json, created_at)
             VALUES ('act_mc', 'ev_mc', 'forward_card', ?1, ?2, '2')",
            params![mc_task.id, detail.to_string()],
        )
        .unwrap();
    }

    let (boss_protocol::WorkItem::Task(board_mc_task) | boss_protocol::WorkItem::Chore(board_mc_task)) =
        db.get_work_item(&mc_task.id).unwrap()
    else {
        panic!("expected Task or Chore");
    };
    let board_mc = board_mc_task.operator_question.unwrap();
    let list_mc = db.list_operator_questions(&mc_task.id).unwrap()[0].question.clone();
    for view in [&board_mc, &list_mc] {
        assert_eq!(view.text, mc_rewrite_text);
        assert_eq!(view.explanation, mc_rewrite_explanation);
        assert!(view.provenance.as_ref().unwrap().forwarded_rewrite);
        assert!(
            view.answer_type.scope_deferral().is_some(),
            "answer_type must still refresh scope_deferral"
        );
    }
}

#[test]
fn legacy_forwarded_confirmation_keeps_button_labels_and_section_headings_aligned() {
    let payload = serde_json::json!({
        "id": "oq_legacy_confirm",
        "text": "Original legacy confirmation",
        "explanation": "Original body",
        "answer_type": boss_protocol::OperatorAnswerType::MultipleChoice {
            choices: vec![
                "Confirm: accept the scope disposition".into(),
                "Reject: fix the finding in this PR".into(),
            ],
            options: Vec::new(),
            scope_deferral: None,
        },
        "asked_at": "1",
        "_forward_enabled": 1,
        "_forward_resolution": {
            "text": "Should we leave the optional export out of this PR?",
            "explanation": "Context:\nThe worker left the optional export out.\nConfirm: accept the scope disposition:\nMerges without the export.\nReject: fix the finding in this PR:\nSends the worker back to add the export.\nRecommendation:\nConfirm: accept the scope disposition\nIt is optional for this change."
        },
        "provenance": {
            "gatekeeper_event_id": "ev_legacy",
            "origin": "rewritten",
            "decision_summary": "Audit notes"
        }
    });

    let view = parse(&payload.to_string()).unwrap();
    assert!(view.provenance.as_ref().unwrap().forwarded_rewrite);
    assert_eq!(view.text, "Should we leave the optional export out of this PR?");
    let boss_protocol::OperatorAnswerType::MultipleChoice { choices, .. } = &view.answer_type else {
        panic!("expected MultipleChoice");
    };
    assert_eq!(choices, &["Leave it out of this PR", "Do it in this PR now"]);
    assert!(
        view.explanation
            .contains("Leave it out of this PR:\nMerges without the export.")
    );
    assert!(
        view.explanation
            .contains("Do it in this PR now:\nSends the worker back to add the export.")
    );
    assert!(
        view.explanation
            .contains("Recommendation:\nLeave it out of this PR\nIt is optional for this change.")
    );
    assert!(!view.explanation.contains("Confirm: accept the scope disposition"));
    assert!(!view.explanation.contains("Reject: fix the finding in this PR"));
}

#[test]
fn immutable_forwards_validate_submitted_rewrite_and_per_item_deferral_claims() {
    use boss_protocol::{GatekeeperResolution, OperatorAnswerType, OperatorChoiceItem, OperatorQuestion};

    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let task = create_test_chore(&db, product.id.clone(), "Immutable forward validation");
    let conn = db.connect().unwrap();
    conn.execute(
        "INSERT INTO pr_review_finding_dispositions
         (id, proposal_id, work_item_id, finding_id, severity, disposition, evidence,
          triggered_confirmation, created_at, updated_at)
         VALUES ('fd_val', 'prp_val', ?1, 'C1', 'high', 'scope_disposition', 'Deferred cleanup', 1, '1', '1')",
        params![task.id],
    )
    .unwrap();
    let desc_sha = crate::gatekeeper::task_description_sha256(&task.description);
    conn.execute(
        "INSERT INTO gatekeeper_events
         (id, work_item_id, product_id, execution_id, trigger_kind, operator_question_id,
          original_payload_json, task_snapshot_updated_at, task_description_sha256, state,
          coordinator_spawn_token, created_at)
         VALUES ('ev_val', ?1, ?2, 'exec_val', 'operator_question', 'oq_val',
                 '{}', ?3, ?4, 'evaluating', 'tok_val', '1')",
        params![task.id, product.id, task.updated_at, desc_sha],
    )
    .unwrap();
    let per_item_q = serde_json::to_string(&OperatorQuestion {
        text: "Original scope question".into(),
        explanation: "Original scope explanation".into(),
        answer_type: OperatorAnswerType::PerItemChoice {
            choices: vec![
                crate::finding_confirmation::SCOPE_ACCEPT.into(),
                crate::finding_confirmation::SCOPE_FIX.into(),
            ],
            bulk_labels: Vec::new(),
            subject: None,
            items: vec![OperatorChoiceItem {
                severity: Some("high".into()),
                evidence: Some("Deferred cleanup".into()),
                ..OperatorChoiceItem::plain("C1", "Cleanup")
            }],
        },
    })
    .unwrap();
    conn.execute(
        "INSERT INTO operator_questions
         (id, work_item_id, execution_id, proposal_id, question_json, original_question_json,
          gatekeeper_event_id, status, created_at)
         VALUES ('oq_val', ?1, 'exec_val', NULL, ?2, ?2, 'ev_val', 'pending_gatekeeper', '1')",
        params![task.id, per_item_q],
    )
    .unwrap();
    drop(conn);

    let binding = crate::gatekeeper_guard::GatekeeperBinding {
        event_id: "ev_val".into(),
        spawn_token: "tok_val".into(),
    };

    // Multiline headline is refused.
    let err = db
        .resolve_gatekeeper_event(
            &binding,
            "Forwarding scope decision",
            GatekeeperResolution::Forward {
                text: "Line one\nLine two".into(),
                explanation: "Context:\nNo follow-up is filed.".into(),
                retry_ci_on_yes: None,
            },
        )
        .unwrap_err();
    assert!(err.to_string().contains("one nonempty line"), "got: {err}");

    // Internal ID in user-facing text is refused.
    let err = db
        .resolve_gatekeeper_event(
            &binding,
            "Forwarding scope decision",
            GatekeeperResolution::Forward {
                text: "Leave cleanup out of exec_1234567890abcdef?".into(),
                explanation: "Context:\nNo follow-up is filed.".into(),
                retry_ci_on_yes: None,
            },
        )
        .unwrap_err();
    assert!(err.to_string().contains("internal id"), "got: {err}");

    // Owner-handoff wording is refused.
    let err = db
        .resolve_gatekeeper_event(
            &binding,
            "Forwarding scope decision",
            GatekeeperResolution::Forward {
                text: "How should we proceed?".into(),
                explanation: "Context:\nPlease check the logs and fix it yourself.".into(),
                retry_ci_on_yes: None,
            },
        )
        .unwrap_err();
    assert!(err.to_string().contains("coordinator work"), "got: {err}");

    // False deferral tracking claim on PerItemChoice with no tracked records is refused.
    let err = db
        .resolve_gatekeeper_event(
            &binding,
            "Forwarding scope decision",
            GatekeeperResolution::Forward {
                text: "Leave cleanup out of this PR?".into(),
                explanation: "Context:\nThis work is already tracked in a follow-up task.".into(),
                retry_ci_on_yes: None,
            },
        )
        .unwrap_err();
    assert!(
        err.to_string().contains("No engine-created follow-up work item exists"),
        "got: {err}"
    );

    // Clean coordinator rewrite succeeds (no per-button sections required, Details: may carry IDs).
    db.resolve_gatekeeper_event(
        &binding,
        "Forwarding scope decision",
        GatekeeperResolution::Forward {
            text: "Leave cleanup out of this PR?".into(),
            explanation: "Context:\nNo follow-up is filed for the deferred cleanup.\nRecommendation:\nFix it in this PR.\nDetails:\nTracked against exec_1234567890abcdef.".into(),
            retry_ci_on_yes: None,
        },
    )
    .unwrap();
}

#[test]
fn plain_reinstall_keeps_forward_projection() {
    let (_dir, db) = open_db();
    let conn = db.connect().unwrap();
    crate::schema_gatekeeper::install_open_operator_questions_view(&conn, None).unwrap();
    let sql: String = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE name = 'open_operator_questions'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(sql.contains("_forward_enabled"), "{sql}");
    assert!(sql.contains("_forward_resolution"), "{sql}");
    crate::schema_gatekeeper::install_open_operator_questions_view(&conn, Some("1 = 1")).unwrap();
    let sql_again: String = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE name = 'open_operator_questions'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(sql_again.contains("_forward_resolution"), "{sql_again}");
    assert!(sql_again.contains("1 = 1"), "{sql_again}");
}

#[test]
fn answering_a_forwarded_declared_incomplete_card_keeps_stored_question_json() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let task = create_test_chore(&db, product.id.clone(), "Storage cleanup");
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE tasks SET status = 'blocked', blocked_reason = 'awaiting_operator_answer' WHERE id = ?1",
        params![task.id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO gatekeeper_events
        (id, work_item_id, product_id, execution_id, trigger_kind, original_payload_json,
         task_snapshot_updated_at, task_description_sha256, state, disposition, decision_summary, created_at)
        VALUES ('forward-event', ?1, ?2, 'worker', 'operator_question', '{}', '1', 'sha',
                'resolved', 'forwarded', 'Internal audit reason', '1')",
        params![task.id, product.id],
    )
    .unwrap();
    let original = serde_json::to_string(&boss_protocol::OperatorQuestion {
        text: "The worker could not finish. What should happen next?".into(),
        explanation:
            "Context:\nThe worker stopped.\nRecommendation:\nReview the explanation.\nDetails:\nRaw worker report."
                .into(),
        answer_type: boss_protocol::OperatorAnswerType::multiple_choice(vec![
            boss_protocol::OperatorChoiceOption::new("Re-run as is", boss_protocol::ChoiceDisposition::Restart),
            boss_protocol::OperatorChoiceOption::new("Edit brief and re-run", boss_protocol::ChoiceDisposition::Resume),
            boss_protocol::OperatorChoiceOption::new("Park", boss_protocol::ChoiceDisposition::Park),
        ]),
    })
    .unwrap();
    conn.execute(
        "INSERT INTO operator_questions
        (id, work_item_id, execution_id, proposal_id, question_json, original_question_json, gatekeeper_event_id, status, created_at)
        VALUES ('oq_incomplete_forward_answer', ?1, NULL, NULL, ?2, ?2, 'forward-event', 'open', '1')",
        params![task.id, original],
    )
    .unwrap();
    let detail = serde_json::json!({"resolution": {"outcome": "forward", "text": "Which cleanup approach should we use?",
        "explanation": "Context:\nCleanup interrupts work already in progress.\nRecommendation:\nChange the approach.\nDetails:\nAn earlier operation can still be published."}});
    conn.execute(
        "INSERT INTO gatekeeper_actions (id, gatekeeper_event_id, action_kind, target_id, detail_json, created_at)
        VALUES ('forward-action', 'forward-event', 'forward_card', ?1, ?2, '2')",
        params![task.id, detail.to_string()],
    )
    .unwrap();
    drop(conn);
    let listed = db.list_operator_questions(&task.id).unwrap();
    assert_eq!(listed[0].question.text, "Which cleanup approach should we use?");
    db.answer_operator_question(
        "oq_incomplete_forward_answer",
        boss_protocol::OperatorAnswer::MultipleChoice { value: "Park".into() },
    )
    .unwrap();
    let stored: String = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT question_json FROM operator_questions WHERE id = 'oq_incomplete_forward_answer'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let stored_question: boss_protocol::OperatorQuestion = serde_json::from_str(&stored).unwrap();
    assert_eq!(
        stored_question.text,
        "The worker could not finish. What should happen next?"
    );
    assert!(stored_question.explanation.contains("Raw worker report."));
    assert!(!stored_question.explanation.contains("Which cleanup approach"));
    // The brief-append block records the stored worker prose, not the display rewrite.
    let description = crate::query_ensure::query_task(&db.connect().unwrap(), &task.id)
        .unwrap()
        .unwrap()
        .description;
    assert!(description.contains("Operator chose:** Park"), "{description}");
    assert!(
        description.contains("The worker could not finish. What should happen next?"),
        "{description}"
    );
    assert!(description.contains("Raw worker report."), "{description}");
    assert!(!description.contains("Which cleanup approach"), "{description}");
    assert!(
        !description.contains("An earlier operation can still be published."),
        "{description}"
    );
}

#[test]
fn answering_a_non_forwarded_scope_card_persists_the_refreshed_prose() {
    use boss_protocol::{OperatorAnswerType, OperatorChoiceItem, OperatorQuestion};

    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let task = create_test_chore(&db, product.id.clone(), "Per-item scope");
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE tasks SET status = 'blocked', blocked_reason = 'awaiting_operator_answer' WHERE id = ?1",
        params![task.id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO pr_review_finding_dispositions
         (id, proposal_id, work_item_id, finding_id, severity, disposition, evidence,
          triggered_confirmation, created_at, updated_at)
         VALUES ('fd_nf', 'prp_nf', ?1, 'C1', 'high', 'scope_disposition', 'Deferred retry backoff', 1, '1', '1')",
        params![task.id],
    )
    .unwrap();
    let stale = serde_json::to_string(&OperatorQuestion {
        text: "Stale headline".into(),
        explanation: "Stale explanation".into(),
        answer_type: OperatorAnswerType::PerItemChoice {
            choices: vec![
                crate::finding_confirmation::SCOPE_ACCEPT.into(),
                crate::finding_confirmation::SCOPE_FIX.into(),
            ],
            bulk_labels: Vec::new(),
            subject: None,
            items: vec![OperatorChoiceItem {
                severity: Some("high".into()),
                evidence: Some("Deferred retry backoff".into()),
                ..OperatorChoiceItem::plain("C1", "Add retry backoff")
            }],
        },
    })
    .unwrap();
    conn.execute(
        "INSERT INTO operator_questions
         (id, work_item_id, execution_id, proposal_id, question_json, original_question_json, status, created_at)
         VALUES ('oq_nf', ?1, 'exec_nf', NULL, ?2, ?2, 'open', '1')",
        params![task.id, stale],
    )
    .unwrap();
    drop(conn);
    let refreshed = db.list_operator_questions(&task.id).unwrap()[0].question.clone();
    assert_ne!(
        refreshed.text, "Stale headline",
        "the refresh must rebuild this card's headline"
    );
    db.answer_operator_question(
        "oq_nf",
        boss_protocol::OperatorAnswer::PerItemChoice {
            choices: std::collections::BTreeMap::from([(
                "C1".to_owned(),
                crate::finding_confirmation::SCOPE_FIX.to_owned(),
            )]),
        },
    )
    .unwrap();
    let stored: String = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT question_json FROM operator_questions WHERE id = 'oq_nf'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let stored: OperatorQuestion = serde_json::from_str(&stored).unwrap();
    assert_eq!(stored.text, refreshed.text);
    assert_eq!(stored.explanation, refreshed.explanation);
}

/// Forward a pending per-item scope card through the real resolution path and
/// return its work item id.
fn forward_per_item_scope_card(db: &WorkDb, text: &str, explanation: &str) -> String {
    use boss_protocol::{GatekeeperResolution, OperatorAnswerType, OperatorChoiceItem, OperatorQuestion};

    let product = create_test_product(db);
    let task = create_test_chore(db, product.id.clone(), "Flag-off immutable forward");
    let conn = db.connect().unwrap();
    conn.execute(
        "INSERT INTO pr_review_finding_dispositions
         (id, proposal_id, work_item_id, finding_id, severity, disposition, evidence,
          triggered_confirmation, created_at, updated_at)
         VALUES ('fd_off', 'prp_off', ?1, 'C1', 'high', 'scope_disposition', 'Deferred cleanup', 1, '1', '1')",
        params![task.id],
    )
    .unwrap();
    let desc_sha = crate::gatekeeper::task_description_sha256(&task.description);
    conn.execute(
        "INSERT INTO gatekeeper_events
         (id, work_item_id, product_id, execution_id, trigger_kind, operator_question_id,
          original_payload_json, task_snapshot_updated_at, task_description_sha256, state,
          coordinator_spawn_token, created_at)
         VALUES ('ev_off', ?1, ?2, 'exec_off', 'operator_question', 'oq_off',
                 '{}', ?3, ?4, 'evaluating', 'tok_off', '1')",
        params![task.id, product.id, task.updated_at, desc_sha],
    )
    .unwrap();
    let per_item_q = serde_json::to_string(&OperatorQuestion {
        text: "Original scope question".into(),
        explanation: "Original scope explanation".into(),
        answer_type: OperatorAnswerType::PerItemChoice {
            choices: vec![
                crate::finding_confirmation::SCOPE_ACCEPT.into(),
                crate::finding_confirmation::SCOPE_FIX.into(),
            ],
            bulk_labels: Vec::new(),
            subject: None,
            items: vec![OperatorChoiceItem {
                severity: Some("high".into()),
                evidence: Some("Deferred cleanup".into()),
                ..OperatorChoiceItem::plain("C1", "Cleanup")
            }],
        },
    })
    .unwrap();
    conn.execute(
        "INSERT INTO operator_questions
         (id, work_item_id, execution_id, proposal_id, question_json, original_question_json,
          gatekeeper_event_id, status, created_at)
         VALUES ('oq_off', ?1, 'exec_off', NULL, ?2, ?2, 'ev_off', 'pending_gatekeeper', '1')",
        params![task.id, per_item_q],
    )
    .unwrap();
    drop(conn);

    let binding = crate::gatekeeper_guard::GatekeeperBinding {
        event_id: "ev_off".into(),
        spawn_token: "tok_off".into(),
    };
    db.resolve_gatekeeper_event(
        &binding,
        "Forwarding scope decision",
        GatekeeperResolution::Forward {
            text: text.into(),
            explanation: explanation.into(),
            retry_ci_on_yes: None,
        },
    )
    .unwrap();
    task.id
}

#[test]
fn rewrite_refusals_restore_when_forwarded_question_rewrites_is_off() {
    let (_dir, db) = open_db();
    db.set_forwarded_question_rewrites(false).unwrap();
    forward_per_item_scope_card(
        &db,
        "Line one\nLine two",
        "Context:\nThis work is already tracked in a follow-up task.",
    );
}

#[test]
fn per_item_forward_with_rewrites_on_shows_the_rewrite() {
    let (_dir, db) = open_db();
    let text = "Should we leave the cleanup out of this PR?";
    let explanation = "Context:\nThe worker left cleanup out and no follow-up is filed.\nAccept:\nThe PR ships without it.\nFix in this PR:\nThe worker adds it.\nRecommendation:\nFix it in this PR.";
    let task_id = forward_per_item_scope_card(&db, text, explanation);
    let listed = db.list_operator_questions(&task_id).unwrap()[0].question.clone();
    assert_eq!(listed.text, text);
    assert!(
        listed.explanation.contains("The worker left cleanup out"),
        "{}",
        listed.explanation
    );
}

#[test]
fn per_item_forward_with_rewrites_off_keeps_engine_text_after_re_enabling() {
    let (_dir, db) = open_db();
    db.set_forwarded_question_rewrites(false).unwrap();
    let task_id = forward_per_item_scope_card(
        &db,
        "Line one\nLine two",
        "Context:\nThis work is already tracked in a follow-up task.",
    );
    let while_off = db.list_operator_questions(&task_id).unwrap()[0].question.clone();
    db.set_forwarded_question_rewrites(true).unwrap();
    let re_enabled = db.list_operator_questions(&task_id).unwrap()[0].question.clone();
    assert_eq!(re_enabled.text, while_off.text);
    assert_eq!(re_enabled.explanation, while_off.explanation);
    assert!(!re_enabled.text.contains("Line one"), "{}", re_enabled.text);
    assert!(
        !re_enabled.explanation.contains("already tracked"),
        "{}",
        re_enabled.explanation
    );
}
