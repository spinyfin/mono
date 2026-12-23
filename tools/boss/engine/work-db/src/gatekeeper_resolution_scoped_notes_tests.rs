use boss_protocol::GatekeeperActionKind as Kind;
use rusqlite::{OptionalExtension, params};

use crate::create_entities::WorkDbTestCreators;
use crate::gatekeeper_guard::GatekeeperBinding;
use crate::gatekeeper_resolution::BG_COORDINATOR_NOTES_KEY;

#[test]
fn upgrade_clears_legacy_shared_notes_once_without_erasing_new_session_notes() {
    let (_dir, db) = crate::test_support::open_db();
    let path = db.path().to_path_buf();
    db.set_metadata(BG_COORDINATOR_NOTES_KEY, "Mixed legacy observations")
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "DELETE FROM schema_migrations WHERE id = '20261206_1919_gatekeeper_scoped_notes'",
            [],
        )
        .unwrap();
    drop(db);
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    assert_eq!(db.gatekeeper_notes().unwrap(), "");
    db.set_metadata(BG_COORDINATOR_NOTES_KEY, "New cross-cutting state")
        .unwrap();
    drop(db);
    let db = crate::test_support::open_with_cached_schema(path).unwrap();
    assert_eq!(db.gatekeeper_notes().unwrap(), "New cross-cutting state");
    assert_eq!(db.gatekeeper_digest(None, 10).unwrap().notes, "New cross-cutting state");
    assert!(db.gatekeeper_digest(Some("product"), 10).unwrap().notes.is_empty());
    assert!(
        db.gatekeeper_digest_filtered(None, Some("item"), 10)
            .unwrap()
            .notes
            .is_empty()
    );
}

#[test]
fn session_note_write_stays_in_event_detail_without_body_and_excluded_from_item_digest() {
    let (_dir, db) = crate::test_support::open_db();
    let product = db
        .create_product(
            boss_protocol::CreateProductInput::builder()
                .name("Test")
                .repo_remote_url("https://github.com/example/test")
                .build(),
        )
        .unwrap();
    let task = db
        .create_chore(
            boss_protocol::CreateChoreInput::builder()
                .product_id(&product.id)
                .name("Scoped note item")
                .description("desc")
                .build(),
        )
        .unwrap();
    let exec = db
        .create_execution(
            boss_protocol::CreateExecutionInput::builder()
                .work_item_id(&task.id)
                .kind(boss_protocol::ExecutionKind::ChoreImplementation)
                .status(boss_protocol::ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    db.enqueue_gatekeeper_live_signal(&exec.id, boss_protocol::GatekeeperTriggerKind::LiveBlocked, "{}")
        .unwrap();
    let event_id = db.list_gatekeeper_events_for_item(&task.id).unwrap()[0].id.clone();
    db.mark_gatekeeper_event_evaluating(&event_id, Some("tok-secret"))
        .unwrap()
        .unwrap();
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "INSERT INTO gatekeeper_actions (id, gatekeeper_event_id, action_kind, target_id, detail_json, created_at)
                 VALUES ('gka_legacy_unscoped', ?1, 'write_notes', ?2, ?3, '1756800016')",
            params![
                event_id,
                task.id,
                serde_json::json!({"body": "legacy unscoped"}).to_string()
            ],
        )
        .unwrap();
    }
    let binding = GatekeeperBinding {
        event_id: event_id.clone(),
        spawn_token: "tok-secret".to_owned(),
    };
    db.write_gatekeeper_notes(&binding, "tok-secret", "event-only note", false)
        .unwrap();
    db.write_gatekeeper_notes(&binding, "tok-secret", "cross-cutting session note", true)
        .unwrap();

    let detail = db.gatekeeper_event_detail(&event_id).unwrap();
    let note_actions: Vec<_> = detail
        .actions
        .iter()
        .filter(|a| a.action_kind == Kind::WriteNotes)
        .collect();
    assert_eq!(
        note_actions.len(),
        2,
        "event and session writes stay in detail; legacy row is dropped: {note_actions:?}"
    );
    let event_action = note_actions
        .iter()
        .find(|a| a.event_note_body().as_deref() == Some("event-only note"))
        .expect("event-scoped note action present with body");
    assert!(event_action.detail_json.contains("event-only note"));

    let session_action = note_actions
        .iter()
        .find(|a| a.event_note_body().is_none())
        .expect("session-scoped note action present in event detail");
    let parsed: serde_json::Value = serde_json::from_str(&session_action.detail_json).unwrap();
    assert_eq!(parsed["scope"], "session");
    assert!(
        parsed.get("body").is_none(),
        "session body must be stripped from event detail: {parsed}"
    );
    assert!(!session_action.detail_json.contains("cross-cutting session note"));
    assert_eq!(
        session_action.detail_summary().as_deref(),
        Some("recorded coordinator note")
    );

    let global_digest = db.gatekeeper_digest(None, 10).unwrap();
    assert_eq!(global_digest.events.len(), 1);
    assert_eq!(global_digest.events[0].actions.len(), 2);
    assert!(global_digest.notes.contains("cross-cutting session note"));

    let item_digest = db.gatekeeper_digest_filtered(None, Some(&task.id), 10).unwrap();
    assert_eq!(item_digest.events.len(), 1);
    let item_note_actions: Vec<_> = item_digest.events[0]
        .actions
        .iter()
        .filter(|a| a.action_kind == Kind::WriteNotes)
        .collect();
    assert_eq!(
        item_note_actions.len(),
        1,
        "item-filtered digest must exclude session-scoped writes: {item_note_actions:?}"
    );
    assert_eq!(
        item_note_actions[0].event_note_body().as_deref(),
        Some("event-only note")
    );
}

#[test]
fn upgrade_clears_orphaned_notes_event_ids_only_when_notes_absent() {
    let (_dir, db) = crate::test_support::open_db();
    let path = db.path().to_path_buf();
    db.set_metadata(
        crate::gatekeeper_notes::NOTES_EVENTS_KEY,
        r#"{"stale line":"gk_old_1"}"#,
    )
    .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "DELETE FROM schema_migrations WHERE id = '20261214_0311_gatekeeper_scoped_notes_sources'",
            [],
        )
        .unwrap();
    drop(db);

    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let remaining: Option<String> = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            [crate::gatekeeper_notes::NOTES_EVENTS_KEY],
            |row| row.get(0),
        )
        .optional()
        .unwrap();
    assert_eq!(
        remaining, None,
        "orphaned notes_event_ids must be cleared when bg_coordinator.notes is absent"
    );

    // When a new --session write has populated both keys, the migration must preserve them.
    db.set_metadata(BG_COORDINATOR_NOTES_KEY, "Active session note")
        .unwrap();
    db.set_metadata(
        crate::gatekeeper_notes::NOTES_EVENTS_KEY,
        r#"{"Active session note":"gk_new_1"}"#,
    )
    .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "DELETE FROM schema_migrations WHERE id = '20261214_0311_gatekeeper_scoped_notes_sources'",
            [],
        )
        .unwrap();
    drop(db);

    let db = crate::test_support::open_with_cached_schema(path).unwrap();
    let preserved: Option<String> = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            [crate::gatekeeper_notes::NOTES_EVENTS_KEY],
            |row| row.get(0),
        )
        .optional()
        .unwrap();
    assert_eq!(
        preserved.as_deref(),
        Some(r#"{"Active session note":"gk_new_1"}"#),
        "notes_event_ids must be preserved when bg_coordinator.notes is present"
    );
}
