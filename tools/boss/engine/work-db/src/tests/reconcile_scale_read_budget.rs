//! The product-wide execution reconcile runs under the write lock after every
//! structural board edit, so neither finished cards nor other products' live
//! cards may add to what it reads.
use super::*;
use crate::db_diagnostics::read_volume::measure;

/// Pages one reconcile reads on a cold connection, for a product with 100
/// open cards and `done` finished ones, beside another product with
/// `other_live` open cards.
fn reconcile_pages(done: usize, other_live: usize) -> u64 {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    db.connect()
        .unwrap()
        .execute_batch(&format!(
            "BEGIN;
             INSERT INTO products(id, name, slug, status, created_at, updated_at)
             VALUES ('load', 'Load', 'load', 'active', '1', '1'),
                    ('other', 'Other', 'other', 'active', '1', '1');
             WITH RECURSIVE s(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM s WHERE n < 100 + {done})
             INSERT INTO tasks(id, product_id, kind, name, description, status, autostart, created_at, updated_at)
             SELECT 'task_' || n, 'load', 'chore', 'Card ' || n, printf('%.*c', 6000, 'x'),
                    CASE WHEN n <= 100 THEN 'todo' ELSE 'done' END, 1, '1', '1' FROM s;
             WITH RECURSIVE s(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM s WHERE n < {other_live})
             INSERT INTO tasks(id, product_id, kind, name, description, status, autostart, created_at, updated_at)
             SELECT 'other_' || n, 'other', 'chore', 'Other ' || n, printf('%.*c', 6000, 'x'),
                    'todo', 1, '1', '1' FROM s;
             COMMIT;"
        ))
        .unwrap();
    drop(db);
    let db = WorkDb::open(path).unwrap();
    let (_, reads) = measure(|| db.reconcile_product_executions("load").unwrap());
    println!("reconcile with {done} finished cards, {other_live} elsewhere: {reads:?}");
    reads.pages
}

#[test]
#[ignore = "production-cardinality scale measurement; run by //tools/boss/engine/work-db:work_db_scale_test"]
fn finished_cards_do_not_add_to_the_reconciles_reads() {
    let small = reconcile_pages(100, 100);
    let large = reconcile_pages(5_000, 100);
    assert!(
        large <= small + 200,
        "a reconcile read {small} pages with 100 finished cards but {large} with 5,000"
    );
}

#[test]
#[ignore = "production-cardinality scale measurement; run by //tools/boss/engine/work-db:work_db_scale_test"]
fn other_products_live_cards_do_not_add_to_the_reconciles_reads() {
    let small = reconcile_pages(100, 100);
    let large = reconcile_pages(100, 5_000);
    assert!(
        large <= small + 200,
        "a reconcile read {small} pages with 100 cards in another product but {large} with 5,000"
    );
}
