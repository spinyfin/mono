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
        crate::schema_gatekeeper::install_open_operator_questions_view(&conn, None).unwrap();
        conn.execute("DELETE FROM schema_migrations WHERE id = ?1", [MIGRATION_ID])
            .unwrap();
    }
    drop(db);
    let upgraded = crate::WorkDb::open(path).unwrap();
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
    let reopened = crate::WorkDb::open(upgraded.path().to_path_buf()).unwrap();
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
