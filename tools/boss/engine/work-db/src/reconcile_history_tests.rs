use super::reconcile_history::*;
use super::*;

const AUDIT: &str = "[engine-reconcile] epoch 1700000000: dead worker (exec old-run) detected via PID probe; chore reset to todo for redispatch. Uncommitted work backed up to /tmp/old-run.patch.";

#[test]
fn migration_keeps_quoted_examples_and_non_audit_text() {
    let (_dir, db) = test_support::open_db();
    let product = test_support::create_test_product_named(&db, "audit-examples");
    let brief = format!(
        "Explain this example:\n````text\n```\n{AUDIT}\n```\n````\n\n    {AUDIT}\n[engine-reconcile] epoch invalid: example.\nMention [engine-reconcile] in prose."
    );
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE products SET description = ?2 WHERE id = ?1",
        params![
            product.id,
            format!("{brief}\n{AUDIT}\nFinal authored instruction.\n{AUDIT}")
        ],
    )
    .unwrap();
    migrate(&conn).unwrap();
    drop(conn);
    let WorkItem::Product(item) = db.get_work_item(&product.id).unwrap() else {
        panic!("product")
    };
    assert_eq!(item.description, format!("{brief}\nFinal authored instruction."));
    assert_eq!(db.list_task_field_audit(&product.id).unwrap().len(), 2);
}

#[test]
fn failed_upgrade_rolls_back_history_and_description_together() {
    let (_dir, db) = test_support::open_db();
    let product = test_support::create_test_product_named(&db, "audit-rollback");
    let conn = db.connect().unwrap();
    let original = format!("Brief\n{AUDIT}");
    conn.execute(
        "UPDATE products SET description = ?2 WHERE id = ?1",
        params![product.id, original],
    )
    .unwrap();
    conn.execute("DELETE FROM schema_migrations WHERE id = ?1", [MIGRATION_ID])
        .unwrap();
    conn.execute_batch("CREATE TRIGGER reject_brief_cleanup BEFORE UPDATE OF description ON products BEGIN SELECT RAISE(ABORT, 'cleanup rejected'); END;").unwrap();
    let path = db.path().to_path_buf();
    drop(conn);
    drop(db);
    assert!(crate::test_support::open_with_cached_schema(path.clone()).is_err());
    let conn = Connection::open(path).unwrap();
    let stored: String = conn
        .query_row("SELECT description FROM products WHERE id = ?1", [&product.id], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(stored, original);
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM task_status_audit WHERE property = ?1",
            [RECONCILIATION_PROPERTY],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 0);
}
