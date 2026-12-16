use crate::test_support::{create_ready_chore_execution, create_test_chore, create_test_product, open_db};
use crate::*;
use boss_protocol::{OperatorAnswerType, OperatorQuestion, RequestFields, RequestProducer, RequestRule};

fn question() -> OperatorQuestion {
    OperatorQuestion {
        text: "Use the changes above?".into(),
        answer_type: OperatorAnswerType::YesNo,
        explanation: "Context:\nThe background reviewer forwarded an alternative.\nYes:\nDeploy to two machines.\nNo:\nDeploy to four machines.\nRecommendation:\nI recommend Yes because it meets demand.".into(),
    }
}

#[test]
fn request_fields_upgrade_preserves_old_rows_and_indexes_subjects() {
    let (dir, db) = open_db();
    let product = create_test_product(&db);
    let task = create_test_chore(&db, product.id, "Old question");
    let conn = db.connect().unwrap();
    let json = serde_json::to_string(&question()).unwrap();
    conn.execute("INSERT INTO operator_questions(id, work_item_id, question_json, status, created_at, question_kind) VALUES ('old', ?1, ?2, 'open', '1', 'origin_gap')", params![task.id, json]).unwrap();
    conn.execute_batch(
        "DROP VIEW open_operator_questions; DROP INDEX operator_questions_by_subject;
        ALTER TABLE operator_questions DROP COLUMN request_json;
        ALTER TABLE operator_questions DROP COLUMN subject_kind;
        ALTER TABLE operator_questions DROP COLUMN subject_key;",
    )
    .unwrap();
    conn.execute("DELETE FROM schema_migrations WHERE id = ?1", [super::MIGRATION_ID])
        .unwrap();
    crate::schema_gatekeeper::install_open_operator_questions_view(
        &conn,
        Some(&crate::pr_flow::open_operator_questions_priority_filter_sql()),
    )
    .unwrap();
    drop(conn);
    drop(db);
    let db = WorkDb::open(dir.path().join("state.db")).unwrap();
    let conn = db.connect().unwrap();
    let row: (String, String, String, Option<String>, String) = conn.query_row("SELECT subject_kind, subject_key, question_json, request_json, question_kind FROM operator_questions WHERE id = 'old'", [], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?))).unwrap();
    assert_eq!(
        row,
        ("work_item".into(), task.id.clone(), json, None, "origin_gap".into())
    );
    // SQLite may prefer a scan for this one-row fixture; require that the
    // subject lookup can use the migrated index, independent of row count.
    let plan: String = conn.query_row("EXPLAIN QUERY PLAN SELECT id FROM operator_questions INDEXED BY operator_questions_by_subject WHERE subject_kind = 'work_item' AND subject_key = ?1", [&task.id], |r| r.get(3)).unwrap();
    assert!(plan.contains("operator_questions_by_subject"), "{plan}");
    let view: String = conn
        .query_row(
            "SELECT view_json FROM open_operator_questions WHERE work_item_id = ?1",
            [&task.id],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        serde_json::from_str::<boss_protocol::OperatorQuestionView>(&view)
            .unwrap()
            .request
            .is_none()
    );
    drop(conn);
    assert!(
        db.list_operator_questions(&task.id).unwrap()[0]
            .question
            .request
            .is_none()
    );
}

#[test]
fn request_fields_migration_replay_preserves_recorded_subject_and_request() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let task = create_test_chore(&db, product.id, "Document decision");
    let conn = db.connect().unwrap();
    let question = question();
    let admitted = boss_engine_proposal_validation::admit_request(
        &question,
        Some(boss_protocol::RequestSubject::Document {
            path: "docs/plan.md".into(),
            anchor: "deployment".into(),
            pr_url: "https://github.com/example/repo/pull/1".into(),
        }),
        RequestProducer::Engine,
        boss_engine_proposal_validation::RequestAdmissionRules::Shadow,
    )
    .unwrap();
    let request_json = serde_json::to_string(admitted.fields()).unwrap();
    conn.execute("INSERT INTO operator_questions(id, work_item_id, question_json, request_json, subject_kind, subject_key, status, created_at) VALUES ('document', ?1, ?2, ?3, 'document', 'docs/plan.md', 'open', '1')", params![task.id, serde_json::to_string(&question).unwrap(), request_json]).unwrap();
    super::migrate(&conn).unwrap();
    let stored: (String, String, String) = conn
        .query_row(
            "SELECT subject_kind, subject_key, request_json FROM operator_questions WHERE id = 'document'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(stored, ("document".into(), "docs/plan.md".into(), request_json));
}

#[test]
fn worker_and_reviewer_insert_store_shadow_findings_without_changing_text() {
    for (kind, producer) in [
        ("chore_implementation", RequestProducer::Worker),
        ("pr_review", RequestProducer::Reviewer),
    ] {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let task = create_test_chore(&db, product.id, "Request");
        let execution = create_ready_chore_execution(&db, task.id.clone());
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE work_executions SET kind = ?2 WHERE id = ?1",
            params![execution.id, kind],
        )
        .unwrap();
        let q = question();
        crate::gatekeeper::insert_question_row(&conn, &task, (&execution.id, "", "question"), &q, None, ("open", None))
            .unwrap();
        let stored: String = conn
            .query_row(
                "SELECT question_json FROM operator_questions WHERE id = 'question'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(serde_json::from_str::<OperatorQuestion>(&stored).unwrap(), q);
        let view = query_task(&conn, &task.id).unwrap().unwrap().operator_question.unwrap();
        drop(conn);
        let record = db.list_operator_questions(&task.id).unwrap().remove(0);
        let request = record.question.request.unwrap();
        assert_eq!(request.producer, producer);
        assert!(
            request
                .verdict
                .findings
                .iter()
                .any(|f| f.rule == RequestRule::MissingContentReference)
        );
        assert!(
            request
                .verdict
                .findings
                .iter()
                .any(|f| f.rule == RequestRule::ProcessVocabulary)
        );
        assert_eq!(view.request.unwrap(), request);
    }
}

#[test]
fn background_card_insert_records_shadow_verdict_and_keeps_hard_refusals() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let task = create_test_chore(&db, product.id, "Candidate decision");
    let execution = create_ready_chore_execution(&db, task.id.clone());
    db.start_execution_run(
        &execution.id,
        "worker",
        "session",
        "lease",
        "workspace",
        "/tmp/workspace",
    )
    .unwrap();
    db.enqueue_gatekeeper_live_signal(&execution.id, boss_protocol::GatekeeperTriggerKind::LiveBlocked, "{}")
        .unwrap();
    let event = db.get_active_gatekeeper_event_for_item(&task.id).unwrap().unwrap();
    let conn = db.connect().unwrap();
    let mut q = question();
    let id = crate::review_retry::insert_open_yes_no_question(
        &conn,
        &task.id,
        &q,
        "1",
        &event.id,
        "candidate_review",
        RequestProducer::BgRaised,
    )
    .unwrap();
    let json: String = conn
        .query_row(
            "SELECT request_json FROM operator_questions WHERE id = ?1",
            [&id],
            |r| r.get(0),
        )
        .unwrap();
    let request: RequestFields = serde_json::from_str(&json).unwrap();
    assert_eq!(request.producer, RequestProducer::BgRaised);
    assert!(request.verdict.would_refuse());
    drop(conn);
    db.set_request_admission_shadow(false).unwrap();
    let conn = db.connect().unwrap();
    crate::request_admission::shadow_in_tx(&conn, &task.id, &id, &q, RequestProducer::BgRaised).unwrap();
    let disabled: Option<String> = conn
        .query_row(
            "SELECT request_json FROM operator_questions WHERE id = ?1",
            [&id],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        disabled.is_none(),
        "disabling recording clears obsolete request metadata"
    );
    q.explanation = "Missing decision sections".into();
    assert!(
        crate::review_retry::insert_open_yes_no_question(
            &conn,
            &task.id,
            &q,
            "1",
            &event.id,
            "worker",
            RequestProducer::BgRaised
        )
        .is_err()
    );
}

#[test]
fn forwarding_and_fail_open_update_the_stored_producer_and_content() {
    use boss_protocol::{GatekeeperDisposition, GatekeeperResolution, ProposalKind};
    for expected in [
        RequestProducer::BgForwardedVerbatim,
        RequestProducer::BgRewritten,
        RequestProducer::FailOpenPassthrough,
    ] {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let task = create_test_chore(&db, product.id, "Deployment decision");
        let execution = create_ready_chore_execution(&db, task.id.clone());
        db.start_execution_run(
            &execution.id,
            "worker",
            "session",
            "lease",
            "workspace",
            "/tmp/workspace",
        )
        .unwrap();
        let original = question();
        let payload = serde_json::json!({ "outcome":"blocked", "summary":"Waiting for a deployment choice", "question": original }).to_string();
        db.submit_worker_proposal_with_apply_flags(
            SubmitWorkerProposalInput {
                execution_id: &execution.id,
                work_item_id: &task.id,
                kind: ProposalKind::RunDone,
                payload_json: &payload,
                idempotency_key: "question",
            },
            ProposalApplyFlags {
                background_coordinator: true,
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
        let event = db.get_active_gatekeeper_event_for_item(&task.id).unwrap().unwrap();
        let mut shown = original.clone();
        if expected == RequestProducer::FailOpenPassthrough {
            db.promote_gatekeeper_event_passthrough(&event.id, GatekeeperDisposition::PassthroughTimeout)
                .unwrap();
        } else {
            if expected == RequestProducer::BgRewritten {
                shown.text = "Deploy to two machines?".into();
            }
            db.mark_gatekeeper_event_evaluating(&event.id, Some("session"))
                .unwrap()
                .unwrap();
            db.resolve_gatekeeper_event(
                &crate::gatekeeper_guard::GatekeeperBinding {
                    event_id: event.id,
                    spawn_token: "session".into(),
                },
                "Owner choice needed",
                GatekeeperResolution::Forward {
                    text: shown.text.clone(),
                    explanation: shown.explanation.clone(),
                },
            )
            .unwrap();
        }
        let record = db.list_operator_questions(&task.id).unwrap().remove(0);
        assert_eq!(record.question.text, shown.text);
        assert_eq!(record.question.explanation, shown.explanation);
        assert_eq!(record.status, boss_protocol::OperatorQuestionStatus::Open);
        assert_eq!(record.question.request.unwrap().producer, expected);
    }
}

#[test]
fn revision_subject_keeps_its_own_identity_and_the_roots_bound_pr() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let root = create_test_chore(&db, &product.id, "Original change");
    let revision = create_test_chore(&db, &product.id, "Revision");
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE tasks SET pr_url = 'https://github.com/example/repo/pull/1' WHERE id = ?1",
        [&root.id],
    )
    .unwrap();
    conn.execute(
        "UPDATE tasks SET kind = 'revision', parent_task_id = ?2 WHERE id = ?1",
        params![revision.id, root.id],
    )
    .unwrap();
    let admitted = crate::request_admission::admit_in_tx(
        &conn,
        &revision.id,
        &question(),
        RequestProducer::Worker,
        boss_engine_proposal_validation::RequestAdmissionRules::Shadow,
    )
    .unwrap();
    assert_eq!(
        admitted.fields().subject,
        Some(boss_protocol::RequestSubject::WorkItem {
            work_item_id: revision.id,
            pr_url: Some("https://github.com/example/repo/pull/1".into()),
        })
    );
}

#[test]
fn raised_card_preserves_complete_on_yes_when_wired_effect_checks_are_off() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let task = create_test_chore(&db, product.id, "Closure decision");
    let execution = create_ready_chore_execution(&db, task.id.clone());
    db.start_execution_run(
        &execution.id,
        "worker",
        "session",
        "lease",
        "workspace",
        "/tmp/workspace",
    )
    .unwrap();
    db.enqueue_gatekeeper_live_signal(&execution.id, boss_protocol::GatekeeperTriggerKind::LiveBlocked, "{}")
        .unwrap();
    let event = db.get_active_gatekeeper_event_for_item(&task.id).unwrap().unwrap();
    db.set_gatekeeper_over_limit_split_guard(false).unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'failed' WHERE id = ?1",
            [&execution.id],
        )
        .unwrap();
    db.mark_gatekeeper_event_evaluating(&event.id, Some("session"))
        .unwrap()
        .unwrap();
    db.resolve_gatekeeper_event(
        &crate::gatekeeper_guard::GatekeeperBinding {
            event_id: event.id,
            spawn_token: "session".into(),
        },
        "Owner confirmation needed",
        boss_protocol::GatekeeperResolution::RaiseCard {
            on_item: task.id.clone(),
            question: Box::new(question()),
            complete_item_on_yes: true,
        },
    )
    .unwrap();
    let record = db.list_operator_questions(&task.id).unwrap().remove(0);
    assert!(record.complete_item_on_yes);
    let request = record.question.request.unwrap();
    assert!(request.complete_item_on_yes);
    assert_eq!(request.producer, RequestProducer::BgRaised);
}
