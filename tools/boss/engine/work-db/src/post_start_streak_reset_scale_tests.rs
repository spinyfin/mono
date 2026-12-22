//! Production-shaped measurement of the one-time post-start streak upgrade
//! (`post_start_streak_intentional_outcomes` and
//! `post_start_streak_reset_boundaries`), which runs inside `WorkDb::init`
//! before the engine binds its sockets.
//!
//! Sized from a 1.78 GB production database: about 52,700 terminal
//! executions, 80% of them completed, a few thousand terminals in failure
//! islands, and no planner statistics for the `post_start_*` tables, which
//! were created after the last `ANALYZE`.
use super::*;
use crate::db_diagnostics::read_volume::measure;
use std::time::Instant;

const EXECUTIONS: i64 = 52_676;
/// Legacy zero-share resets are replayed between chunks of history.
const CHUNKS: i64 = 12;
/// Executions that never reached a terminal post-start status.
const OTHER_EXECUTIONS: i64 = 1_516;
const OTHER_STATUSES: [&str; 6] = [
    "cancelled",
    "queued",
    "ready",
    "waiting_dependency",
    "claimed",
    "running",
];
const DRIVERS: i64 = 6;
const KINDS: [&str; 8] = [
    "progression",
    "task_implementation",
    "chore_implementation",
    "review",
    "ci_remediation",
    "revision",
    "planning",
    "triage",
];

/// Seed a long-lived engine's history: `EXECUTIONS` finished runs over 48
/// (driver, kind) pairs, of which 80% complete, 5% fail after starting and the
/// rest fail before launch, so they never join an island. Failures are split
/// over `failed`, `orphaned` and `abandoned`. Between chunks one driver is
/// reset the way the old zero-share reset did it, leaving islands with no
/// recorded boundary for the upgrade to recover.
fn seed_history(conn: &Connection, items: &[String]) {
    let items_json = serde_json::to_string(items).unwrap();
    let kinds_json = serde_json::to_string(&KINDS).unwrap();
    let other_json = serde_json::to_string(&OTHER_STATUSES).unwrap();
    let pairs = DRIVERS * KINDS.len() as i64;
    let per_chunk = EXECUTIONS / CHUNKS;
    conn.execute_batch("BEGIN").unwrap();
    for chunk in 0..CHUNKS {
        let first = chunk * per_chunk + 1;
        let last = if chunk + 1 == CHUNKS {
            EXECUTIONS
        } else {
            (chunk + 1) * per_chunk
        };
        conn.execute_batch(&format!(
            "WITH RECURSIVE n(v) AS (SELECT {first} UNION ALL SELECT v + 1 FROM n WHERE v < {last}),
             h AS (SELECT v, ((v * 2654435761) % 4294967296 >> 8) % {pairs} AS pair,
                          ((v * 2246822519 + 374761393) % 4294967296 >> 11) % 100 AS roll FROM n)
             INSERT INTO work_executions(id, work_item_id, kind, status, driver, created_at, started_at,
                                         finished_at, repo_remote_url, last_error, pr_body_before)
             SELECT 'scale_' || v, json_extract('{items_json}', '$[' || (v % 20) || ']'),
                    json_extract('{kinds_json}', '$[' || (pair / {DRIVERS}) || ']'),
                    CASE WHEN roll < 80 THEN 'completed' WHEN roll % 3 = 0 THEN 'orphaned'
                         WHEN roll % 3 = 1 THEN 'abandoned' ELSE 'failed' END,
                    'driver_' || (pair % {DRIVERS}),
                    CAST(1700000000 + v AS TEXT),
                    CASE WHEN roll < 85 THEN CAST(1700000000 + v AS TEXT) END,
                    CAST(1700000000 + v AS TEXT),
                    'https://github.com/test/repo',
                    CASE WHEN roll >= 80 THEN 'driver crashed: ' || hex(zeroblob(96)) END,
                    hex(zeroblob(512))
             FROM h ORDER BY v;
             DELETE FROM post_start_pairs WHERE driver = 'driver_{}';",
            chunk % DRIVERS
        ))
        .unwrap();
    }
    // Cancelled and in-flight executions never become terminals, but they
    // spread `work_executions` over production's range of status values.
    conn.execute_batch(&format!(
        "WITH RECURSIVE n(v) AS (SELECT 1 UNION ALL SELECT v + 1 FROM n WHERE v < {OTHER_EXECUTIONS})
         INSERT INTO work_executions(id, work_item_id, kind, status, driver, created_at, repo_remote_url)
         SELECT 'other_' || v, json_extract('{items_json}', '$[' || (v % 20) || ']'), 'progression',
                json_extract('{other_json}', '$[' || (v % {}) || ']'), 'driver_0',
                CAST(1800000000 + v AS TEXT), 'https://github.com/test/repo'
         FROM n;",
        OTHER_STATUSES.len()
    ))
    .unwrap();
    conn.execute_batch("COMMIT").unwrap();
    // Production statistics cover `work_executions` but not the streak tables.
    // They come from `PRAGMA optimize`, which samples and so records no
    // `sqlite_stat4` histograms; a full `ANALYZE` does, hence the delete.
    conn.execute_batch(
        "ANALYZE;
         DELETE FROM sqlite_stat1 WHERE tbl LIKE 'post_start_%';
         DELETE FROM sqlite_stat4;
         ANALYZE sqlite_schema;",
    )
    .unwrap();
}

fn query_plan(conn: &Connection, sql: &str) -> String {
    conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
        .unwrap()
        .query_map([], |row| row.get::<_, String>(3))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
        .join("\n")
}

/// Undo the upgrade, as a database written by the previous release has it.
fn forget_upgrade(fx: &Fx) {
    fx.sql(
        "DELETE FROM post_start_resets;
         DELETE FROM metadata WHERE key = 'post_start_reset_boundaries';
         DELETE FROM schema_migrations WHERE id IN (
             '20261215_1200_post_start_streak_intentional_outcomes',
             '20261216_0332_post_start_streak_reset_boundaries');
         PRAGMA shrink_memory;",
    );
}

#[test]
#[ignore = "production-cardinality scale measurement; run by //tools/boss/engine/work-db:work_db_scale_test"]
fn reset_boundary_upgrade_scale_measurement() {
    let (_dir, db) = crate::test_support::open_db();
    let path = db.path().to_path_buf();
    let product = create_test_product(&db).id;
    let fx = Fx {
        db,
        product: product.clone(),
    };
    let seeding = Instant::now();
    let items: Vec<String> = (0..20).map(|n| fx.stuck_chore(&format!("Scale {n}"))).collect();
    // Detach `WorkDb` while bulk-seeding 54k executions so memory-journal mode
    // and raw SQLite execution avoid WAL fsyncs and per-row observer hooks;
    // WAL mode is restored before reattaching `WorkDb` for the measured phases.
    drop(fx);
    crate::test_support::seed_existing_raw(&path, true, |conn| seed_history(conn, &items));
    let fx = Fx {
        db: WorkDb::open_existing(path.clone()).unwrap(),
        product,
    };
    let conn = fx.db.connect().unwrap();
    let shape: (i64, i64, i64, i64) = conn
        .query_row(
            "SELECT (SELECT COUNT(*) FROM post_start_terminals),
                    (SELECT COUNT(*) FROM post_start_terminals WHERE island IS NOT NULL),
                    (SELECT COUNT(*) FROM post_start_islands),
                    (SELECT COUNT(*) FROM work_executions WHERE status = 'completed')",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    eprintln!(
        "reset boundary scale: seeded {} terminals ({} in islands), {} islands, {} completed in {:?}",
        shape.0,
        shape.1,
        shape.2,
        shape.3,
        seeding.elapsed()
    );
    drop(conn);
    // A new connection, as at startup: a pooled one keeps the row estimates it
    // loaded before the streak tables' statistics were deleted.
    let plan = query_plan(
        &Connection::open(fx.db.path()).unwrap(),
        &super::super::schema::reset_boundaries_sql(),
    );
    eprintln!("reset boundary scale: plan\n{plan}");

    forget_upgrade(&fx);
    let started = Instant::now();
    let ((), recovery) = measure(|| {
        let conn = fx.db.connect_new().unwrap();
        crate::post_start_streak::preserve_reset_boundaries(&conn).unwrap();
    });
    eprintln!(
        "reset boundary scale: boundary recovery {:?}, {} pages",
        started.elapsed(),
        recovery.pages
    );

    forget_upgrade(&fx);
    drop(fx);
    let started = Instant::now();
    let (db, measured) = measure(|| crate::test_support::open_with_cached_schema(path.clone()).unwrap());
    eprintln!(
        "reset boundary scale: WorkDb::init {:?}, {} pages, {} statements, {} full-scan steps",
        started.elapsed(),
        measured.pages,
        measured.statements,
        measured.full_scan_steps
    );
    if let Some(top) = measured.top_statement() {
        eprintln!(
            "reset boundary scale: top statement {} pages in {:?}: {}",
            top.pages,
            top.elapsed,
            top.sql.chars().take(120).collect::<String>()
        );
    }
    let recovered: i64 = db
        .connect()
        .unwrap()
        .query_row("SELECT COUNT(*) FROM post_start_resets", [], |r| r.get(0))
        .unwrap();
    eprintln!("reset boundary scale: recovered {recovered} reset boundaries");
    assert!(recovered > 0, "the seeded legacy resets must be recovered");
    assert!(
        !plan.contains("work_executions_ready_idx"),
        "boundary recovery drives from every completed execution:\n{plan}"
    );

    // Every later start, with the upgrade already recorded.
    drop(db);
    let started = Instant::now();
    let (_db, measured) = measure(|| crate::test_support::open_with_cached_schema(path).unwrap());
    eprintln!(
        "reset boundary scale: ordinary WorkDb::init {:?}, {} pages",
        started.elapsed(),
        measured.pages
    );
}
