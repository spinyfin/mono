use boss_protocol::{
    CoordinatorChatClearPoint, CoordinatorChatHistoryPage, CoordinatorChatItem, CoordinatorChatItemKind,
    CoordinatorChatKeptItem, CoordinatorChatMessageItem, CoordinatorChatMessageRole,
};

use crate::{
    CoordinatorHistoryCursor, CoordinatorHistoryItemInput, CoordinatorHistorySessionInput, CoordinatorHistoryTurnInput,
    PRODUCT_SOURCE_UNSCOPED, WorkDb,
};

/// Archive one session whose items `item:<ts>` were created at each of `times`.
fn archive(db: &WorkDb, session: &str, times: &[u64]) {
    let items = times
        .iter()
        .map(|&ts_ms| {
            let item = CoordinatorChatItem {
                id: format!("item:{ts_ms}"),
                seq: ts_ms,
                updated_seq: ts_ms,
                ts_ms,
                kind: CoordinatorChatItemKind::Message(
                    CoordinatorChatMessageItem::builder()
                        .role(CoordinatorChatMessageRole::Coordinator)
                        .text("an automatic message")
                        .build(),
                ),
            };
            CoordinatorHistoryItemInput::builder()
                .item_uid(format!("{session}:{}", item.id))
                .item_id(item.id.clone())
                .item_seq(ts_ms as i64)
                .created_at_ms(ts_ms as i64)
                .item_kind("message")
                .item_json(serde_json::to_string(&item).unwrap())
                .build()
        })
        .collect();
    db.persist_coordinator_history_session(
        &CoordinatorHistorySessionInput::builder()
            .session_id(session)
            .driver("claude")
            .source_key(session)
            .source_kind("chat_generation")
            .started_at_ms(times[0] as i64)
            .build(),
        &[CoordinatorHistoryTurnInput::builder()
            .turn_uid(format!("{session}:turn"))
            .ended_at_ms(times[times.len() - 1] as i64)
            .items(items)
            .product_source(PRODUCT_SOURCE_UNSCOPED)
            .started_at_ms(times[0] as i64)
            .turn_seq(0)
            .build()],
    )
    .unwrap();
}

fn times(page: &CoordinatorChatHistoryPage) -> Vec<u64> {
    page.items.iter().map(|entry| entry.item.ts_ms).collect()
}

fn page(db: &WorkDb, instance_id: &str, limit: u32, before: Option<&str>) -> CoordinatorChatHistoryPage {
    let view = db.coordinator_chat_view(instance_id).unwrap();
    let before = before.map(|raw| CoordinatorHistoryCursor::parse(raw).unwrap());
    db.fetch_coordinator_history_page_since(before.as_ref(), None, None, None, view.point.as_ref(), limit)
        .unwrap()
}

fn point(cleared_before_ms: u64) -> CoordinatorChatClearPoint {
    CoordinatorChatClearPoint {
        cleared_before_ms,
        kept: Vec::new(),
    }
}

#[test]
fn paging_back_stops_at_the_clear_point_and_restoring_brings_it_all_back() {
    let db = WorkDb::open_in_memory().unwrap();
    archive(&db, "earlier", &[10, 20]);
    archive(&db, "current", &[30, 40, 50]);

    let view = db.set_coordinator_chat_clear_point("main", Some(&point(30))).unwrap();
    assert!(view.cleared());
    let newest = page(&db, "main", 1, None);
    assert_eq!(times(&newest), [50]);
    let older = page(&db, "main", 1, newest.next_cursor.as_deref());
    assert_eq!(times(&older), [40]);
    assert_eq!(older.next_cursor, None, "nothing before the clear point is paged in");

    let restored = db.set_coordinator_chat_clear_point("main", None).unwrap();
    assert!(!restored.cleared());
    assert!(restored.revision > view.revision);
    assert_eq!(times(&page(&db, "main", 10, None)), [10, 20, 30, 40, 50]);
}

#[test]
fn a_kept_item_stays_without_keeping_its_namesake_from_another_session() {
    let db = WorkDb::open_in_memory().unwrap();
    archive(&db, "earlier", &[10]);
    archive(&db, "current", &[20, 30]);
    let clear = CoordinatorChatClearPoint {
        cleared_before_ms: 25,
        kept: vec![CoordinatorChatKeptItem {
            item_id: "item:20".into(),
            ts_ms: 20,
        }],
    };
    db.set_coordinator_chat_clear_point("main", Some(&clear)).unwrap();
    assert_eq!(times(&page(&db, "main", 10, None)), [20, 30]);
}

#[test]
fn the_point_survives_reopening_the_database_and_is_per_conversation() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    let db = WorkDb::open(path.clone()).unwrap();
    db.set_coordinator_chat_clear_point("main", Some(&point(5))).unwrap();
    drop(db);

    let db = WorkDb::open(path).unwrap();
    assert_eq!(db.coordinator_chat_view("main").unwrap().point, Some(point(5)));
    assert!(!db.coordinator_chat_view("device:phone").unwrap().cleared());
}

#[test]
fn restoring_an_uncleared_chat_changes_nothing() {
    let db = WorkDb::open_in_memory().unwrap();
    let view = db.set_coordinator_chat_clear_point("main", None).unwrap();
    assert_eq!(view, Default::default());
}
