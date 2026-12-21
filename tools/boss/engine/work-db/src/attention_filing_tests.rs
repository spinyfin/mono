use super::*;
use crate::test_support::*;

fn assert_unknown<T: std::fmt::Debug>(result: Result<T>) {
    let error = result.unwrap_err();
    assert_eq!(
        error.downcast_ref::<UnregisteredAttentionKind>(),
        Some(&UnregisteredAttentionKind {
            kind: "unregistered_test_kind".to_owned()
        }),
        "expected a typed registration error, got {error:#}",
    );
}

#[test]
fn every_kind_write_boundary_rejects_unknown_even_without_matching_rows() {
    let db = crate::test_support::open_with_cached_schema(std::path::PathBuf::from(":memory:")).unwrap();
    let kind = "unregistered_test_kind";
    let input = CreateAttentionItemInput {
        execution_id: None,
        work_item_id: Some("missing".to_owned()),
        kind: kind.to_owned(),
        title: "title".to_owned(),
        body_markdown: "body".to_owned(),
        status: None,
        resolved_at: None,
    };
    assert_unknown(db.create_attention_item(input.clone()));
    assert_unknown(db.upsert_work_item_attention("missing", kind, "title", "body"));
    assert_unknown(db.upsert_execution_attention("missing", kind, "title", "body"));
    assert_unknown(db.upsert_refreshing_work_item_attention("missing", kind, "title", "body"));
    assert_unknown(db.upsert_external_tracker_attention("missing", kind, "title", "body"));
    assert_unknown(db.reraise_open_work_item_attention("missing", kind));
    assert_unknown(db.reraise_open_execution_attention("missing", kind));
    assert_unknown(db.resolve_work_item_attention_kind("missing", kind));
    assert_unknown(db.resolve_external_tracker_attention("missing", kind));
    assert_unknown(db.resolve_attention_kind_for_execution("missing", kind));
    assert_unknown(db.resolve_open_work_item_attention_kind(kind));

    let mut conn = db.connect().unwrap();
    assert_unknown(workitems::insert_attention_item_row(&conn, &input));
    assert_unknown(reraise_open_work_item_attention(&conn, "missing", kind));
    assert_unknown(reraise_open_execution_attention(&conn, "missing", kind));
    assert_unknown(resolve_attention_kind_in_tx(&conn, "missing", kind));
    assert_unknown(resolve_work_attention_kind_in_tx(&conn, None, kind));
    assert_unknown(upsert_execution_attention_in_tx(
        &conn, "missing", kind, "title", "body",
    ));
    let tx = conn.transaction().unwrap();
    assert_unknown(workitems::upsert_refreshing_work_item_attention_in_tx(
        &tx, "missing", kind, "title", "body",
    ));
}

#[test]
fn unknown_legacy_rows_survive_rejected_reraise_and_resolve() {
    let db = crate::test_support::open_with_cached_schema(std::path::PathBuf::from(":memory:")).unwrap();
    let product = create_test_product_named(&db, "legacy attention");
    let chore = create_test_chore(&db, product.id, "legacy attention");
    let conn = db.connect().unwrap();
    conn.execute(
        "INSERT INTO work_attention_items (id, work_item_id, kind, status, title, body_markdown, created_at, last_raised_at)
         VALUES ('legacy-unknown', ?1, 'unregistered_test_kind', 'open', 'legacy', 'body', '2000', '2000')",
        [&chore.id],
    ).unwrap();
    drop(conn);
    assert_unknown(db.resolve_open_work_item_attention_kind("unregistered_test_kind"));
    assert_unknown(db.reraise_open_work_item_attention(&chore.id, "unregistered_test_kind"));
    assert_unknown(db.upsert_work_item_attention(&chore.id, "unregistered_test_kind", "changed", "changed"));
    let row = db.get_attention_item("legacy-unknown").unwrap();
    assert_eq!(row.kind, "unregistered_test_kind");
    assert_eq!(row.status, "open");
    assert_eq!(row.title, "legacy");
    let conn = db.connect().unwrap();
    let raised: String = conn
        .query_row(
            "SELECT last_raised_at FROM work_attention_items WHERE id = 'legacy-unknown'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(raised, "2000");
}

#[test]
fn registered_kind_still_deduplicates_refreshes_and_resolves_in_both_scopes() {
    let db = crate::test_support::open_with_cached_schema(std::path::PathBuf::from(":memory:")).unwrap();
    let product = create_test_product_named(&db, "attention guard");
    let chore = create_test_chore(&db, product.id, "attention guard");
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore.id.clone())
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    let kind = boss_engine_storage_values::attention_kinds::PR_REVIEW_CYCLE_BOUND_ATTENTION_KIND;
    let item = db.upsert_work_item_attention(&chore.id, kind, "first", "body").unwrap();
    assert_eq!(
        db.upsert_work_item_attention(&chore.id, kind, "ignored", "ignored")
            .unwrap(),
        item
    );
    db.upsert_external_tracker_attention(&chore.id, kind, "refreshed", "new body")
        .unwrap();
    assert_eq!(db.get_attention_item(&item).unwrap().title, "refreshed");
    assert_eq!(
        db.reraise_open_work_item_attention(&chore.id, kind).unwrap(),
        Some(item.clone())
    );
    assert_eq!(db.resolve_work_item_attention_kind(&chore.id, kind).unwrap(), 1);
    assert_eq!(db.resolve_work_item_attention_kind(&chore.id, kind).unwrap(), 0);
    assert_eq!(db.get_attention_item(&item).unwrap().status, "resolved");

    let item = db
        .upsert_execution_attention(&execution.id, kind, "first", "body")
        .unwrap();
    assert_eq!(
        db.upsert_execution_attention(&execution.id, kind, "refreshed", "new body")
            .unwrap(),
        item
    );
    assert_eq!(
        db.reraise_open_execution_attention(&execution.id, kind).unwrap(),
        Some(item.clone())
    );
    assert_eq!(db.get_attention_item(&item).unwrap().title, "refreshed");
    assert_eq!(db.resolve_attention_kind_for_execution(&execution.id, kind).unwrap(), 1);
    assert_eq!(db.resolve_attention_kind_for_execution(&execution.id, kind).unwrap(), 0);
    assert_eq!(db.get_attention_item(&item).unwrap().status, "resolved");
}
