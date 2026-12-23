use super::*;
use boss_engine_coordinator_chat::DefaultConversationRedactor;
use boss_protocol::{
    CoordinatorChatItem, CoordinatorChatItemKind, CoordinatorChatMessageItem, CoordinatorChatMessageRole,
    CoordinatorThreadsOperation as Op, CreateChoreInput, CreateProductInput,
};
use boss_work_db::{
    COORDINATOR_HISTORY_SOURCE_CHAT_GENERATION, CoordinatorHistoryItemInput, CoordinatorHistorySessionInput,
    CoordinatorHistoryTurnInput, PRODUCT_SOURCE_EXPLICIT, WorkDbTestCreators,
};

fn fixture() -> (tempfile::TempDir, WorkDb) {
    let dir = tempfile::tempdir().unwrap();
    let db = WorkDb::open(dir.path().join("state.db")).unwrap();
    (dir, db)
}

fn make_product(db: &WorkDb, name: &str) -> boss_protocol::Product {
    db.create_product(
        CreateProductInput::builder()
            .name(name)
            .repo_remote_url("https://github.com/example/repository")
            .build(),
    )
    .unwrap()
}

fn make_chore(db: &WorkDb, product: &boss_protocol::Product, name: &str) -> boss_protocol::Task {
    db.create_chore(
        CreateChoreInput::builder()
            .product_id(&product.id)
            .name(name)
            .autostart(false)
            .build(),
    )
    .unwrap()
}

fn persist_turn(
    db: &WorkDb,
    generation: &str,
    product_id: &str,
    item_id: &str,
    text: &str,
    started_at_ms: i64,
) -> String {
    let session_id = format!("gen:{generation}");
    let turn_uid = format!("{session_id}:turn:1");
    let item = CoordinatorChatItem {
        id: item_id.into(),
        seq: 1,
        updated_seq: 1,
        ts_ms: started_at_ms as u64,
        kind: CoordinatorChatItemKind::Message(
            CoordinatorChatMessageItem::builder()
                .role(CoordinatorChatMessageRole::Operator)
                .text(text)
                .build(),
        ),
    };
    db.persist_coordinator_history_session(
        &CoordinatorHistorySessionInput::builder()
            .session_id(&session_id)
            .source_kind(COORDINATOR_HISTORY_SOURCE_CHAT_GENERATION)
            .generation_id(generation)
            .driver("claude")
            .source_key(&session_id)
            .started_at_ms(started_at_ms)
            .build(),
        &[CoordinatorHistoryTurnInput::builder()
            .turn_uid(&turn_uid)
            .turn_seq(1)
            .primary_product_id(product_id)
            .product_source(PRODUCT_SOURCE_EXPLICIT)
            .product_ids(vec![product_id.to_owned()])
            .started_at_ms(started_at_ms)
            .ended_at_ms(started_at_ms + 10)
            .items(vec![
                CoordinatorHistoryItemInput::builder()
                    .item_uid(format!("{session_id}:{item_id}"))
                    .item_id(item_id)
                    .item_seq(1)
                    .created_at_ms(started_at_ms)
                    .item_kind("message")
                    .item_json(serde_json::to_string(&item).unwrap())
                    .searchable_text(text)
                    .build(),
            ])
            .build()],
    )
    .unwrap();
    turn_uid
}

fn exec(
    db: &WorkDb,
    operation: Op,
    selected_product: Option<&str>,
    live_turn: LiveTurn,
) -> Result<(CoordinatorThreadsOutcome, PublishPayload)> {
    execute_operation(
        db,
        &DefaultConversationRedactor,
        operation,
        selected_product,
        live_turn,
        true,
        1_700_000_000_000,
    )
}

#[test]
fn current_turn_uses_live_snapshot_item_uids_not_newest_stored_turn() {
    let (_dir, db) = fixture();
    let alpha = make_product(&db, "Alpha");
    let older = persist_turn(&db, "old", &alpha.id, "old-msg", "older archived", 1_700_000_000_000);
    let current = persist_turn(
        &db,
        "live",
        &alpha.id,
        "live-msg",
        "current live turn",
        1_600_000_000_000,
    );
    let created = exec(
        &db,
        Op::Tag {
            thread_id: None,
            new_title: Some("Live current".into()),
            product_id: Some(alpha.slug.clone()),
            turn: Some("current".into()),
            link: None,
        },
        None,
        LiveTurn::Snapshot {
            item_uids: vec!["gen:live:live-msg".into()],
        },
    )
    .unwrap();
    let CoordinatorThreadsOutcome::Updated {
        thread, tagged_items, ..
    } = created.0
    else {
        panic!("expected updated");
    };
    assert_eq!(tagged_items, 1);
    let current_items = db.coordinator_history_turn_item_uids(&current).unwrap();
    let older_items = db.coordinator_history_turn_item_uids(&older).unwrap();
    let tags = db.coordinator_chat_item_thread_tags(&current_items).unwrap();
    assert!(
        tags.iter()
            .any(|tag| tag.thread_ids.contains(&thread.id) && current_items.contains(&tag.item_uid))
    );
    let older_tags = db.coordinator_chat_item_thread_tags(&older_items).unwrap();
    assert!(older_tags.iter().all(|tag| !tag.thread_ids.contains(&thread.id)));
}

#[test]
fn current_turn_errors_when_live_snapshot_is_not_archived_yet() {
    let (_dir, db) = fixture();
    let alpha = make_product(&db, "Alpha");
    persist_turn(&db, "old", &alpha.id, "old-msg", "older archived", 9_000);
    let err = exec(
        &db,
        Op::Tag {
            thread_id: None,
            new_title: Some("Waiting on archive".into()),
            product_id: Some(alpha.slug.clone()),
            turn: Some("current".into()),
            link: None,
        },
        None,
        LiveTurn::Snapshot {
            item_uids: vec!["gen:live:in-flight".into()],
        },
    )
    .unwrap_err();
    assert!(err.to_string().contains("not archived yet"), "{err:#}");
    assert!(db.list_all_coordinator_threads(false, None, 50).unwrap().is_empty());
}

#[test]
fn current_turn_falls_back_to_newest_stored_only_without_a_live_snapshot() {
    let (_dir, db) = fixture();
    let alpha = make_product(&db, "Alpha");
    persist_turn(&db, "older", &alpha.id, "a", "first", 100);
    let newest = persist_turn(&db, "newer", &alpha.id, "b", "second", 200);
    let created = exec(
        &db,
        Op::Tag {
            thread_id: None,
            new_title: Some("Fallback".into()),
            product_id: Some(alpha.slug.clone()),
            turn: Some("current".into()),
            link: None,
        },
        None,
        LiveTurn::Unavailable,
    )
    .unwrap();
    let CoordinatorThreadsOutcome::Updated { thread, .. } = created.0 else {
        panic!("expected updated");
    };
    let newest_items = db.coordinator_history_turn_item_uids(&newest).unwrap();
    let tags = db.coordinator_chat_item_thread_tags(&newest_items).unwrap();
    assert!(tags.iter().any(|tag| tag.thread_ids.contains(&thread.id)));
}

#[test]
fn invalid_turn_leaves_new_and_existing_thread_state_unchanged() {
    let (_dir, db) = fixture();
    let alpha = make_product(&db, "Alpha");
    let beta = make_product(&db, "Beta");
    let existing_chore = make_chore(&db, &alpha, "Keep this link");
    let extra_chore = make_chore(&db, &beta, "Must not attach");
    let turn = persist_turn(&db, "one", &alpha.id, "msg", "archived", 100);
    let created = exec(
        &db,
        Op::Tag {
            thread_id: None,
            new_title: Some("Existing".into()),
            product_id: Some(alpha.slug.clone()),
            turn: Some(turn.clone()),
            link: Some(existing_chore.id.clone()),
        },
        None,
        LiveTurn::Unavailable,
    )
    .unwrap();
    let CoordinatorThreadsOutcome::Updated { thread, .. } = created.0 else {
        panic!("expected updated");
    };
    let before = db.get_coordinator_thread(&thread.id).unwrap().unwrap();

    let new_err = exec(
        &db,
        Op::Tag {
            thread_id: None,
            new_title: Some("Orphan".into()),
            product_id: Some(alpha.slug.clone()),
            turn: Some("missing-turn".into()),
            link: Some(extra_chore.id.clone()),
        },
        None,
        LiveTurn::Unavailable,
    )
    .unwrap_err();
    assert!(new_err.to_string().contains("unknown history turn"), "{new_err:#}");
    let titles: Vec<_> = db
        .list_all_coordinator_threads(false, None, 50)
        .unwrap()
        .into_iter()
        .map(|t| t.title)
        .collect();
    assert_eq!(titles, vec!["Existing".to_owned()]);

    let existing_err = exec(
        &db,
        Op::Tag {
            thread_id: Some(thread.id.clone()),
            new_title: None,
            product_id: None,
            turn: Some("missing-turn".into()),
            link: Some(extra_chore.id.clone()),
        },
        None,
        LiveTurn::Unavailable,
    )
    .unwrap_err();
    assert!(
        existing_err.to_string().contains("unknown history turn"),
        "{existing_err:#}"
    );
    let after = db.get_coordinator_thread(&thread.id).unwrap().unwrap();
    assert_eq!(after.links, before.links);
    assert_eq!(after.product_ids, before.product_ids);
    assert_eq!(db.count_coordinator_thread_items(&thread.id).unwrap(), 1);
}

#[test]
fn scoped_bare_short_id_does_not_fall_back_to_another_product() {
    let (_dir, db) = fixture();
    let alpha = make_product(&db, "Alpha");
    let beta = make_product(&db, "Beta");
    let foreign = make_chore(&db, &beta, "Only on Beta");
    let n = foreign.short_id.expect("short id");
    let err = exec(
        &db,
        Op::Tag {
            thread_id: None,
            new_title: Some("Scoped".into()),
            product_id: Some(alpha.slug.clone()),
            turn: None,
            link: Some(n.to_string()),
        },
        Some(&alpha.id),
        LiveTurn::Unavailable,
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("no matching work item") || err.to_string().contains(&alpha.id),
        "{err:#}"
    );
    assert!(db.list_all_coordinator_threads(false, None, 50).unwrap().is_empty());

    let created = exec(
        &db,
        Op::Tag {
            thread_id: None,
            new_title: Some("Cross product".into()),
            product_id: Some(alpha.slug.clone()),
            turn: None,
            link: Some(format!("{}/{}", beta.slug, n)),
        },
        Some(&alpha.id),
        LiveTurn::Unavailable,
    )
    .unwrap();
    let CoordinatorThreadsOutcome::Updated { thread, .. } = created.0 else {
        panic!("expected updated");
    };
    assert!(thread.product_ids.contains(&alpha.id));
    assert!(thread.product_ids.contains(&beta.id));
    assert!(thread.links.iter().any(|link| link.target_id == foreign.id));
}
