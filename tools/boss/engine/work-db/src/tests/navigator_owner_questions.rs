use super::*;
use crate::tests::gatekeeper_routing_tests::{sample_question, submit_run_done_question};
use boss_protocol::{GatekeeperResolution, OperatorQuestion, OperatorQuestionProvenanceOrigin};

#[test]
fn owner_question_survives_a_sibling_waiting_for_its_answer() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("owner-question-waiting-sibling")).unwrap();
    let product = make_revision_product(&db, "owner-question-waiting-sibling");
    let root = make_in_review_chore(&db, &product, PR);
    let asked = insert_revision_row(&db, &product, &root);
    let asking_run = exec(
        &db,
        &asked,
        ExecutionKind::RevisionImplementation,
        "completed",
        Some("completed"),
    );
    update(
        &db,
        "UPDATE tasks SET status = 'blocked', autostart = 0, blocked_reason = 'awaiting_operator_answer' WHERE id = ?1",
        &asked,
    );
    ask(&db, &asked, &asking_run);
    let sibling = insert_revision_row(&db, &product, &root);
    exec(
        &db,
        &sibling,
        ExecutionKind::RevisionImplementation,
        "waiting_dependency",
        None,
    );
    update(
        &db,
        "UPDATE tasks SET status = 'blocked', blocked_reason = 'dependency' WHERE id = ?1",
        &sibling,
    );
    db.connect().unwrap().execute("INSERT INTO work_item_dependencies(dependent_id, prerequisite_id, relation, created_at) VALUES (?1, ?2, 'blocks', '1')", params![sibling, asked]).unwrap();
    let mut model = None;
    step(&db, &product, &mut model);
    assert_eq!(card(&model, &asked).review_section, Some(ReviewSection::NeedsAttention));
    assert!(!card(&model, &asked).board_folded_revision);
    assert_eq!(row(&model, &root).section, NavigatorSection::NeedsAttention);
    assert_eq!(actions(&model, &root), [(NavigatorHumanAction::Question, asked)]);
}

fn forward_question(db: &WorkDb, asked: &str, question: &OperatorQuestion) {
    let execution = exec(
        db,
        asked,
        ExecutionKind::RevisionImplementation,
        "running",
        Some("active"),
    );
    submit_run_done_question(db, &execution, asked, question, true, asked);
    db.record_worker_awaiting_operator_answer(&execution, "Owner decision required", question)
        .unwrap()
        .unwrap();
    let event = db.get_active_gatekeeper_event_for_item(asked).unwrap().unwrap();
    db.mark_gatekeeper_event_evaluating(&event.id, Some("owner-placement-session"))
        .unwrap()
        .unwrap();
    db.resolve_gatekeeper_event(
        &crate::gatekeeper_guard::GatekeeperBinding {
            event_id: event.id,
            spawn_token: "owner-placement-session".into(),
        },
        "Forward this decision to the owner",
        GatekeeperResolution::Forward {
            retry_ci_on_yes: None,
            text: question.text.clone(),
            explanation: question.explanation.clone(),
        },
    )
    .unwrap();
}

fn capture(model: &Model, name: &str, ids: &[&str]) {
    if let Ok(output) = std::env::var("TEST_UNDECLARED_OUTPUTS_DIR") {
        let tasks: Vec<_> = ids.iter().map(|id| card(model, id)).collect();
        let root_id = &tasks[0].navigator.as_ref().unwrap().root_task_id;
        let root = card(model, root_id);
        std::fs::write(
            std::path::Path::new(&output).join(format!("owner-questions-{name}.json")),
            serde_json::to_vec_pretty(&serde_json::json!({"tasks": tasks, "root": root})).unwrap(),
        )
        .unwrap();
    }
}

#[test]
fn forwarded_owner_questions_reproject_on_runtime_toggle_and_clear() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("forwarded-owner-question-placement")).unwrap();
    let product = make_revision_product(&db, "forwarded-owner-question-placement");
    let root = make_in_review_chore(&db, &product, PR);
    let asked = insert_revision_row(&db, &product, &root);
    update(
        &db,
        "UPDATE tasks SET name = 'Review findings need a decision' WHERE id = ?1",
        &asked,
    );
    let question: OperatorQuestion = serde_json::from_value(serde_json::json!({
        "text": "Split out the test fix so the pull request stays within its file allowance?",
        "answer_type": {
            "kind": "create_prerequisite_task",
            "name": "Repair the test fixture",
            "brief": "Repair the test fixture in a separate pull request.",
            "file_count_bypass": {"files": 34, "limit": 30, "split_clunky_reason": "Only a two-line test repair remains."},
            "option_labels": {"yes": "Split", "no": "Bypass limit"}
        },
        "explanation": "Context:\nThe test repair exceeds the file allowance.\nSplit:\nLand the test repair in a separate pull request first.\nBypass limit:\nApprove including the repair in this pull request.\nRecommendation:\nI recommend Split because the repair can land independently."
    })).unwrap();
    forward_question(&db, &asked, &question);
    let sibling = insert_revision_row(&db, &product, &root);
    let writer = exec(
        &db,
        &sibling,
        ExecutionKind::RevisionImplementation,
        "waiting_dependency",
        None,
    );
    update(
        &db,
        "UPDATE tasks SET status = 'blocked', blocked_reason = 'dependency' WHERE id = ?1",
        &sibling,
    );
    db.connect().unwrap().execute(
        "INSERT INTO work_item_dependencies(dependent_id, prerequisite_id, relation, created_at) VALUES (?1, ?2, 'blocks', '1')",
        params![sibling, asked],
    ).unwrap();
    let mut model = None;
    db.set_owner_question_placement(false).unwrap();
    step(&db, &product, &mut model);
    assert_eq!(card(&model, &asked).review_section, None);
    capture(&model, "single-before", &[&asked]);
    db.set_owner_question_placement(true).unwrap();
    step(&db, &product, &mut model);
    let task = card(&model, &asked);
    assert!(!task.autostart);
    assert_eq!(
        task.operator_question
            .as_ref()
            .unwrap()
            .provenance
            .as_ref()
            .unwrap()
            .origin,
        OperatorQuestionProvenanceOrigin::Rewritten
    );
    assert_eq!(task.review_section, Some(ReviewSection::NeedsAttention));
    assert!(!task.board_folded_revision);
    assert_eq!(row(&model, &root).section, NavigatorSection::NeedsAttention);
    let WorkItem::Task(single) = db.get_work_item(&asked).unwrap() else {
        panic!("revision expected")
    };
    assert_eq!(single.review_section, task.review_section);
    capture(&model, "single-after", &[&asked]);

    let second = insert_revision_row(&db, &product, &root);
    update(
        &db,
        "UPDATE tasks SET name = 'Another revision needs an answer' WHERE id = ?1",
        &second,
    );
    forward_question(&db, &second, &sample_question("Keep the revised rollout?"));
    for (enabled, name) in [(false, "multiple-before"), (true, "multiple-after")] {
        db.set_owner_question_placement(enabled).unwrap();
        step(&db, &product, &mut model);
        for id in [&asked, &second] {
            assert_eq!(
                card(&model, id).review_section,
                enabled.then_some(ReviewSection::NeedsAttention)
            );
        }
        capture(&model, name, &[&asked, &second]);
    }
    assert_eq!(actions(&model, &root).len(), 2);

    // Dispatch progress cannot hide either owner decision.
    for status in ["queued", "ready", "claimed", "running"] {
        set_exec(&db, &writer, status);
        step(&db, &product, &mut model);
        assert_eq!(row(&model, &root).section, NavigatorSection::NeedsAttention, "{status}");
        assert_eq!(
            card(&model, &asked).review_section,
            Some(ReviewSection::NeedsAttention),
            "{status}"
        );
    }
    db.connect()
        .unwrap()
        .execute(
            "UPDATE operator_questions SET status = 'answered' WHERE work_item_id IN (?1, ?2)",
            params![asked, second],
        )
        .unwrap();
    for (enabled, name) in [(false, "cleared-before"), (true, "cleared-after")] {
        db.set_owner_question_placement(enabled).unwrap();
        step(&db, &product, &mut model);
        assert_eq!(card(&model, &asked).review_section, None);
        assert!(card(&model, &asked).operator_question.is_none());
        assert_ne!(row(&model, &root).section, NavigatorSection::NeedsAttention);
        capture(&model, name, &[&asked, &second]);
    }
}
