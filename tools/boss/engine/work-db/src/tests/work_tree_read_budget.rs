//! Production-shaped reads, including the non-cacheable dependency waits that
//! force revision-family lookups on every otherwise unchanged board refresh.
use super::wait_scale_fixture::{BOARD_CARDS, PRODUCT, open_seeded};
use super::*;
use crate::board_caches::BoardCaches;
use crate::db_diagnostics::read_volume::measure;
use crate::revision_helpers::REVISION_CHAIN_CONTEXT_SQL;
use boss_metrics::population_timing::PopulationTrace;
use boss_protocol::{DoneRecencyBucketBoundary, DoneSectionSelection};
use std::time::Instant;

fn plan(conn: &Connection, sql: &str, ids: &str) -> String {
    conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
        .unwrap()
        .query_map(params![PRODUCT, ids], |row| row.get::<_, String>(3))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
        .join("\n")
}

fn revision_rows(db: &WorkDb, sql: &str, ids: &str) -> (Vec<Vec<Option<String>>>, i32) {
    let conn = db.connect().unwrap();
    let mut stmt = conn.prepare(sql).unwrap();
    let mut rows = stmt
        .query_map(params![PRODUCT, ids], |row| (0..5).map(|i| row.get(i)).collect())
        .unwrap()
        .collect::<rusqlite::Result<Vec<Vec<Option<String>>>>>()
        .unwrap();
    rows.sort();
    (rows, stmt.get_status(rusqlite::StatementStatus::VmStep))
}

#[test]
#[ignore = "production-cardinality scale measurement; run by //tools/boss/engine/work-db:work_db_scale_test"]
fn work_tree_read_budget_revision_plan() {
    let (_dir, db) = open_seeded("tree-revision-reads");
    let ids: Vec<_> = (3563..3760).step_by(4).map(|n| format!("task_ws{n:05}")).collect();
    let ids = serde_json::to_string(&ids).unwrap();
    // The comparison query leaves join order and index selection to SQLite.
    let old = REVISION_CHAIN_CONTEXT_SQL
        .replace(" INDEXED BY idx_tasks_parent_kind_id", "")
        .replace(" INDEXED BY sqlite_autoindex_tasks_1", "")
        .replace(
            "FROM (SELECT DISTINCT id FROM family) f\n           CROSS JOIN tasks t ON t.id = f.id",
            "FROM tasks t\n           JOIN (SELECT DISTINCT id FROM family) f ON f.id = t.id",
        );
    assert_ne!(old, REVISION_CHAIN_CONTEXT_SQL);
    assert!(!old.contains("INDEXED BY"));
    assert!(old.contains("FROM tasks t\n           JOIN (SELECT DISTINCT id FROM family) f ON f.id = t.id"));
    for stats in ["none", "fresh", "averages"] {
        {
            let conn = db.connect().unwrap();
            conn.execute_batch(match stats {
                "none" => "DELETE FROM sqlite_stat1; DELETE FROM sqlite_stat4; ANALYZE sqlite_schema",
                "fresh" => "ANALYZE",
                _ => "DELETE FROM sqlite_stat4; ANALYZE sqlite_schema",
            })
            .unwrap();
            let old_plan = plan(&conn, &old, &ids);
            println!("revision old plan ({stats}):\n{old_plan}");
            // Without statistics the comparison must expose the product-wide probe.
            // Fresh statistics can independently select the parent index.
            if stats == "none" {
                assert!(
                    !old_plan.contains("idx_tasks_parent_kind_id (parent_task_id=?"),
                    "{old_plan}"
                );
            }
            let fixed_plan = plan(&conn, REVISION_CHAIN_CONTEXT_SQL, &ids);
            println!("revision indexed plan ({stats}):\n{fixed_plan}");
            assert!(
                fixed_plan.contains("idx_tasks_parent_kind_id (parent_task_id=?"),
                "{fixed_plan}"
            );
        }
        let start = Instant::now();
        let ((before, before_steps), before_reads) = measure(|| revision_rows(&db, &old, &ids));
        let before_ms = start.elapsed().as_secs_f64() * 1000.0;
        let start = Instant::now();
        let ((after, after_steps), after_reads) = measure(|| revision_rows(&db, REVISION_CHAIN_CONTEXT_SQL, &ids));
        println!(
            "revision {stats}: before pages={} steps={before_steps} ms={before_ms:.3}; after pages={} steps={after_steps} ms={:.3}",
            before_reads.pages,
            after_reads.pages,
            start.elapsed().as_secs_f64() * 1000.0
        );
        assert_eq!(before, after);
        assert_eq!(after.len(), 100);
        assert!(after_reads.pages < 2000, "{after_reads:?}");
        // VM work also catches regressions on warm SQLite pages.
        assert!(after_steps < 50_000, "{after_steps}");
    }
}

#[test]
#[ignore = "production-cardinality scale measurement; run by //tools/boss/engine/work-db:work_db_scale_test"]
fn work_tree_read_budget_refresh() {
    let (_dir, db) = open_seeded("tree-refresh-reads");
    review_waits(&db, 80);
    {
        let conn = db.connect().unwrap();
        let pages: u64 = conn.query_row("PRAGMA page_count", [], |row| row.get(0)).unwrap();
        println!("tree fixture: database_pages={pages}");
        for table in ["tasks", "work_executions", "work_runs", "work_attention_items"] {
            let rows: u64 = conn
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| row.get(0))
                .unwrap();
            println!("tree fixture: {table}={rows}");
        }
    }
    let selection = DoneSectionSelection {
        expanded_buckets: Default::default(),
        visible_revision_roots: false,
        recency_buckets: vec![DoneRecencyBucketBoundary {
            id: "earlier".into(),
            start_epoch_secs: None,
            end_epoch_secs: None,
        }],
    };
    for selection in [None, Some(&selection)] {
        // Include cold assembly (empty application caches) and repeated reads
        // that must recompute dependency waits even without a database write.
        let caches = BoardCaches::default();
        let mut model = None;
        let mut expected = None;
        for pass in 0..3 {
            let start = Instant::now();
            let ((tree, refresh), reads) = measure(|| {
                db.refresh_board_projection_for_selection(
                    PRODUCT,
                    &mut model,
                    &mut PopulationTrace::disabled(),
                    &caches,
                    1900000000,
                    selection,
                )
                .unwrap()
            });
            println!(
                "tree selective={} pass={pass} refresh={refresh:?} cards={} wall_ms={:.3} held_ms={:.3} pages={} scans={} statements={} top={:?}",
                selection.is_some(),
                tree.tasks.len() + tree.chores.len(),
                start.elapsed().as_secs_f64() * 1000.0,
                reads.held.as_secs_f64() * 1000.0,
                reads.pages,
                reads.full_scan_steps,
                reads.statements,
                reads.top_statement()
            );
            if selection.is_none() {
                assert_eq!(tree.tasks.len() + tree.chores.len(), BOARD_CARDS);
            }
            if pass > 0 {
                // All 80 waits are worked out again; none changed, so no card is read.
                assert_eq!(refresh, crate::board_projection::Refresh::Incremental(0));
            }
            let actual = serde_json::to_value(&tree).unwrap();
            if let Some(expected) = &expected {
                assert_eq!(&actual, expected);
            }
            expected = Some(actual);
            // Repeated refreshes must read fewer than 2,000 pages. Cold assembly
            // reads every requested card and its inputs, so it has a larger budget.
            let budget = if pass == 0 { 80_000 } else { 2_000 };
            assert!(reads.pages < budget, "{reads:?}");
        }
    }
}

/// Independent waiting cards with an in-review PR prerequisite: unlike a
/// backlog prerequisite, this exercises the review-family branch of the walk.
fn review_waits(db: &WorkDb, waiting: usize) {
    let conn = db.connect().unwrap();
    conn.execute_batch(
        "UPDATE tasks SET kind = 'project_task', parent_task_id = NULL
         WHERE id >= 'task_ws03560' AND id < 'task_ws03640';
         INSERT INTO work_executions(id, work_item_id, kind, status, repo_remote_url, created_at)
         SELECT 'exec_' || id, id, 'task_implementation', 'completed', 'https://example.invalid/wait-scale', '1800000000'
         FROM tasks WHERE id >= 'task_ws03560' AND id < 'task_ws03640';
         DELETE FROM work_item_dependencies
         WHERE dependent_id >= 'task_ws03560' AND dependent_id < 'task_ws03640';
         INSERT INTO work_item_dependencies(dependent_id, prerequisite_id, relation, created_at)
         SELECT id, 'task_ws06505', 'blocks', '1760000000' FROM tasks
         WHERE id >= 'task_ws03560' AND id < 'task_ws03640';",
    ).unwrap();
    conn.execute(
        "UPDATE work_executions SET status = CASE WHEN work_item_id < ?1
         THEN 'waiting_dependency' ELSE 'completed' END
         WHERE work_item_id >= 'task_ws03560' AND work_item_id < 'task_ws03640'",
        [format!("task_ws{:05}", 3560 + waiting)],
    )
    .unwrap();
}

#[test]
#[ignore = "production-cardinality scale measurement; run by //tools/boss/engine/work-db:work_db_scale_test"]
fn work_tree_read_budget_wait_statements_do_not_grow() {
    let mut baseline = None;
    for waiting in [10, 80] {
        let (_dir, db) = open_seeded("tree-wait-statements");
        review_waits(&db, waiting);
        let caches = BoardCaches::default();
        let mut model = None;
        db.refresh_board_projection(
            PRODUCT,
            &mut model,
            &mut PopulationTrace::disabled(),
            &caches,
            1900000000,
        )
        .unwrap();
        let ((_, refresh), reads) = measure(|| {
            db.refresh_board_projection(
                PRODUCT,
                &mut model,
                &mut PopulationTrace::disabled(),
                &caches,
                1900000000,
            )
            .unwrap()
        });
        assert_eq!(refresh, crate::board_projection::Refresh::Incremental(0));
        println!(
            "incremental waiting={waiting} statements={} pages={}",
            reads.statements, reads.pages
        );
        if let Some(baseline) = baseline {
            assert_eq!(
                reads.statements, baseline,
                "incremental statements must not grow with waiting cards"
            );
        }
        baseline = Some(reads.statements);
    }
}
