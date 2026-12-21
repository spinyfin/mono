//! Deterministic, production-cardinality fixture; never reads operator state.
use super::*;
#[cfg(feature = "scale_measurements")]
use boss_metrics::population_timing::{PopulationTrace, segment};
use std::sync::LazyLock;
#[cfg(feature = "scale_measurements")]
use std::time::Instant;

// Fixture load is not the thing under measurement. Skip durable commit
// cost so ~70k inserts finish well inside the test budget.
const FIXTURE_PRAGMAS: &str = "PRAGMA synchronous = OFF; PRAGMA journal_mode = MEMORY; PRAGMA temp_store = MEMORY;";

/// The seeded database, built once per test process: a template-seeded open
/// plus ~70k inserts that every scale test would otherwise repeat before its first
/// assertion. Tests take a private copy from [`open_seeded`] and never write
/// to this file.
static SEEDED: LazyLock<(tempfile::TempDir, PathBuf)> = LazyLock::new(|| {
    let (dir, path) = disk_db_path("scale-fixture");
    let db = WorkDb::open(path.clone()).unwrap();
    seed(&db.connect().unwrap());
    // The in-memory journal leaves nothing beside the database file, and
    // closing the only connection means no page is still unwritten.
    drop(db);
    (dir, path)
});

/// A writable copy of the seeded fixture, on a connection configured the way
/// the seeding connection was. It attaches without `init`, so the schema and
/// planner statistics are exactly the ones the seeded file was built with.
pub(super) fn open_seeded(label: &str) -> (tempfile::TempDir, WorkDb) {
    let (dir, path) = disk_db_path(label);
    std::fs::copy(&SEEDED.1, &path).unwrap();
    let db = WorkDb::open_existing(path).unwrap();
    db.connect().unwrap().execute_batch(FIXTURE_PRAGMAS).unwrap();
    (dir, db)
}

fn seed(conn: &Connection) {
    conn.execute_batch(FIXTURE_PRAGMAS).unwrap();
    conn.execute_batch("BEGIN").unwrap();
    {
        let mut insert_product = conn
            .prepare(
                "INSERT INTO products(id,name,slug,status,created_at,updated_at) VALUES (?1,?1,?1,'active','1','1')",
            )
            .unwrap();
        for i in 0..5 {
            insert_product.execute([format!("scale-product-{i}")]).unwrap();
        }
    }
    {
        let mut insert_project = conn
            .prepare("INSERT INTO projects(id,product_id,name,slug,status,priority,created_at,updated_at) VALUES (?1,'scale-product-0',?1,?1,'active','medium','1','1')")
            .unwrap();
        for i in 0..131 {
            insert_project.execute([format!("scale-project-{i}")]).unwrap();
        }
    }
    // Put the large board in one product; reserve four small empty products.
    // Fixed 3 KiB briefs approximate the observed multi-megabyte tree without
    // claiming to reproduce unknown production text or revision topology.
    let description = "Synthetic work item description. ".repeat(96);
    {
        let mut insert_task = conn
            .prepare("INSERT INTO tasks(id,product_id,project_id,kind,name,description,status,created_at,updated_at,pr_url,pr_head_sha,parent_task_id,completed_at) VALUES (?1,'scale-product-0',?2,?3,?1,?4,?5,'1','1',?6,'synthetic-head',?7,?8)")
            .unwrap();
        for i in 0..8030 {
            let status = match i {
                0..6640 => "done",
                6640..7085 => "archived",
                7085..7435 => "in_review",
                7435..7756 => "todo",
                7756..7953 => "blocked",
                _ => "active",
            };
            let parent = (i % 4 == 3).then(|| format!("scale-task-{}", i - 1));
            let kind = if parent.is_some() { "revision" } else { "project_task" };
            insert_task
                .execute(params![
                    format!("scale-task-{i}"),
                    format!("scale-project-{}", (i / 4) % 131),
                    kind,
                    description,
                    status,
                    format!("https://github.com/example/fixture/pull/{}", i + 1),
                    parent,
                    (status == "done").then_some("1")
                ])
                .unwrap();
        }
    }
    {
        let mut insert_execution = conn
            .prepare("INSERT INTO work_executions(id,work_item_id,kind,status,repo_remote_url,created_at,finished_at) VALUES (?1,?2,'pr_review','completed','https://github.com/example/fixture','1','2')")
            .unwrap();
        for i in 0..21127 {
            insert_execution
                .execute(params![
                    format!("scale-exec-{i}"),
                    format!("scale-task-{}", if i < 1818 { i * 4 } else { i % 8030 })
                ])
                .unwrap();
        }
    }
    {
        let mut insert_run = conn
            .prepare(
                "INSERT INTO work_runs(id,execution_id,agent_id,status,created_at,finished_at) VALUES (?1,?2,'synthetic','completed','1','2')",
            )
            .unwrap();
        for i in 0..19703 {
            insert_run
                .execute(params![format!("scale-run-{i}"), format!("scale-exec-{i}")])
                .unwrap();
        }
    }
    {
        let mut insert_proposal = conn
            .prepare("INSERT INTO worker_proposals(id,execution_id,work_item_id,kind,payload_json,idempotency_key,state,created_at) VALUES (?1,?2,?3,'done','{}',?1,'applied','1')")
            .unwrap();
        for i in 0..4131 {
            insert_proposal
                .execute(params![
                    format!("scale-proposal-{i}"),
                    format!("scale-exec-{i}"),
                    format!("scale-task-{}", if i < 1818 { i * 4 } else { i % 8030 })
                ])
                .unwrap();
        }
    }
    {
        let mut insert_batch = conn
            .prepare("INSERT INTO pr_review_batches(id,cycle_root_id,base_sha,classification_json,created_at,phase,pr_number,pr_url,status,target_sha,updated_at) VALUES (?1,?2,'base','{}','1','pre_merge',?3,'https://github.com/example/fixture/pull/1','completed','synthetic-head','2')")
            .unwrap();
        for i in 0..786 {
            insert_batch
                .execute(params![
                    format!("scale-batch-{i}"),
                    format!("scale-task-{}", i * 4),
                    i + 1
                ])
                .unwrap();
        }
    }
    {
        let mut insert_verdict = conn
            .prepare("INSERT INTO pr_review_verdicts(id,execution_id,work_item_id,head_sha,gate_outcome,created_at) VALUES (?1,?2,?3,'synthetic-head','completed_clean','2')")
            .unwrap();
        for i in 0..1818 {
            insert_verdict
                .execute(params![
                    format!("scale-verdict-{i}"),
                    format!("scale-exec-{i}"),
                    format!("scale-task-{}", i * 4)
                ])
                .unwrap();
        }
    }
    // Guide history and epochs in another product must not enlarge a board
    // or single-card lookup's result set.
    {
        let mut insert_unrelated = conn
            .prepare(
                "INSERT INTO tasks(id, product_id, kind, name, status, created_at, updated_at)
             VALUES (?1, 'scale-product-1', 'chore', ?1, 'done', '1', '1')",
            )
            .unwrap();
        let mut insert_series = conn
            .prepare(
                "INSERT INTO pr_review_guide_source_series(id, root_task_id, canonical_pr_url, selected_comparison_id, guide_lifecycle, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, 'failed', '1', '1')",
            )
            .unwrap();
        let mut insert_comparison = conn
            .prepare(
                "INSERT INTO pr_review_guide_source_comparisons(id, series_id, observation_sequence, observed_base_sha, merge_base_sha, head_sha, trigger, packet_hash, complete, captured_at)
             VALUES (?1, ?2, 1, 'base', 'base', 'head', 'manual', 'hash', 1, '1')",
            )
            .unwrap();
        let mut insert_attempt = conn
            .prepare(
                "INSERT INTO pr_review_guide_attempts(id, series_id, comparison_id, request_epoch, ordinal, status, prompt_version, error, created_at, finished_at)
             VALUES (?1, ?2, ?3, 0, 1, 'failed', 'v1', 'unrelated failure', '1', '2')",
            )
            .unwrap();
        for i in 0..2000 {
            let root = format!("unrelated-task-{i}");
            let series = format!("unrelated-series-{i}");
            let comparison = format!("unrelated-comparison-{i}");
            insert_unrelated.execute([&root]).unwrap();
            insert_series
                .execute(params![
                    &series,
                    &root,
                    format!("https://github.com/example/unrelated/pull/{i}"),
                    &comparison
                ])
                .unwrap();
            insert_comparison.execute(params![&comparison, &series]).unwrap();
            insert_attempt
                .execute(params![format!("unrelated-attempt-{i}"), &series, &comparison])
                .unwrap();
        }
    }
    conn.execute_batch("COMMIT").unwrap();
}

#[cfg(feature = "scale_measurements")]
#[test]
fn work_tree_production_scale_measurement() {
    let (_dir, db) = open_seeded("scale");
    let conn = db.connect().unwrap();
    for (table, expected) in [
        ("tasks", 10030),
        ("projects", 131),
        ("products", 5),
        ("work_executions", 21127),
        ("work_runs", 19703),
        ("worker_proposals", 4131),
        ("pr_review_batches", 786),
        ("pr_review_verdicts", 1818),
        ("pr_review_guide_source_series", 2000),
        ("pr_review_guide_attempts", 2000),
    ] {
        let count: i64 = conn
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, expected, "{table}");
    }
    assert!(!conn.prepare("PRAGMA foreign_key_check").unwrap().exists([]).unwrap());
    let keys = crate::board_review_cache::read_family_keys(&conn, &["scale-task-2".to_owned()]).unwrap();
    assert_eq!(keys.len(), 1);
    assert_eq!(keys["scale-task-2"].len(), 2);
    drop(conn);
    measure(&db, "scale-product-0", Some(7585));
}

#[cfg(feature = "scale_measurements")]
fn measure(db: &WorkDb, product: &str, expected: Option<usize>) {
    let samples: usize = std::env::var("BOSS_BENCH_SAMPLES")
        .map(|value| value.parse().expect("BOSS_BENCH_SAMPLES must be an integer"))
        .unwrap_or(1);
    assert!(samples > 0, "at least one sample is required");
    let mut totals = Vec::new();
    let mut reviews = Vec::new();
    for sample in 0..samples {
        let start = Instant::now();
        let mut trace = PopulationTrace::new(product, "scale", Some(i64::try_from(sample).unwrap()), start);
        let tree = db.get_work_tree_instrumented(product, &mut trace).unwrap();
        let bytes = serde_json::to_vec(&tree).unwrap().len();
        totals.push(start.elapsed().as_secs_f64() * 1000.0);
        let navigator = trace.segment_counts(segment::DB_NAVIGATOR).unwrap();
        let queries = navigator.2.expect("measured Navigator statement count");
        assert!((1..=6).contains(&queries), "Navigator ran {queries} statements");
        // Measure the same adapter at increasing cardinalities on this snapshot;
        // the trace must report actual statements, including nested helper reads.
        let conn = db.connect().unwrap();
        for count in [1, 10, 100] {
            let mut cards: Vec<_> = tree.tasks.iter().chain(&tree.chores).take(count).cloned().collect();
            let (result, measured) = crate::db_diagnostics::count_statements(&conn, || {
                crate::navigator_projection::attach_navigator(&conn, &mut cards, &mut [], &HashMap::new())
            });
            result.unwrap();
            assert_eq!(
                i64::try_from(measured).unwrap(),
                queries,
                "Navigator statements for {count} cards"
            );
        }
        drop(conn);
        println!("scale navigator={navigator:?}");
        reviews.push(trace.segment_counts(segment::DB_AI_REVIEW_STATE).unwrap().0);
        println!(
            "scale sample={sample} fetch_db_and_serialize_ms={:.3} ai_review_state_ms={:.3}",
            totals[sample], reviews[sample]
        );
        if let Some(expected) = expected {
            assert_eq!(tree.tasks.len() + tree.chores.len(), expected);
            assert!(
                tree.tasks
                    .iter()
                    .any(|task| task.ai_review_state.as_deref() == Some(AI_REVIEW_STATE_REVIEWED_CLEAN_PENDING)),
                "the review query must succeed, not silently fall back to empty badges"
            );
        }
        if sample == 0 {
            let descriptions: usize = tree.tasks.iter().chain(&tree.chores).map(|t| t.description.len()).sum();
            println!(
                "scale payload_bytes={bytes} description_bytes={descriptions} returned={}",
                tree.tasks.len() + tree.chores.len()
            );
            println!(
                "scale runtime_queries={:?}",
                trace.segment_counts(segment::DB_TASK_RUNTIMES)
            );
            println!(
                "scale review_guide_state={:?}",
                trace.segment_counts(segment::DB_REVIEW_GUIDE_STATE)
            );
            let hidden_revisions = tree
                .tasks
                .iter()
                .chain(&tree.chores)
                .filter(|t| t.kind == TaskKind::Revision && matches!(t.status, TaskStatus::Done | TaskStatus::InReview))
                .count();
            let done = tree
                .tasks
                .iter()
                .chain(&tree.chores)
                .filter(|t| t.status == TaskStatus::Done)
                .count();
            println!("scale done={done} hidden_terminal_revisions={hidden_revisions}");
            for count in [1, 10, 100] {
                let records: Vec<_> = tree.tasks.iter().chain(&tree.chores).take(count).collect();
                println!(
                    "scale candidate_raw_records={count} bytes={}",
                    serde_json::to_vec(&records).unwrap().len()
                );
            }
        }
    }
    totals.sort_by(f64::total_cmp);
    reviews.sort_by(f64::total_cmp);
    let p50 = (samples * 50).div_ceil(100) - 1;
    let p95 = (samples * 95).div_ceil(100) - 1;
    println!(
        "scale samples={samples} fetch_db_and_serialize_ms p50={:.3} p95={:.3}; ai_review_state_ms p50={:.3} p95={:.3}",
        totals[p50], totals[p95], reviews[p50], reviews[p95]
    );
    if expected.is_some() {
        measure_probes(db, product, samples);
    }
}

/// The probes that follow the full-tree samples on the seeded fixture. Each
/// writing probe changes different rows and compares only against trees it
/// assembles itself, so none depends on what another wrote: each gets a
/// private copy of the fixture. An ordinary run only checks their invariants
/// and runs them side by side, which bounds the test by its longest probe
/// rather than their sum. A benchmark run (`BOSS_BENCH_SAMPLES`) keeps them
/// back to back so no probe's timings include another's load.
#[cfg(feature = "scale_measurements")]
fn measure_probes(db: &WorkDb, product: &str, samples: usize) {
    fn on_private_copy(label: &str, probe: impl FnOnce(&WorkDb)) {
        let (_dir, db) = open_seeded(label);
        probe(&db);
    }
    let deltas = || on_private_copy("scale-deltas", |db| measure_deltas(db, product));
    let runtimes = || on_private_copy("scale-runtimes", |db| measure_cached_runtimes(db, product, samples));
    let reviews = || on_private_copy("scale-reviews", |db| measure_cached_reviews(db, product, samples));
    if std::env::var_os("BOSS_BENCH_SAMPLES").is_some() {
        measure_runtime_patches(db, product);
        deltas();
        runtimes();
        reviews();
    } else {
        std::thread::scope(|scope| {
            scope.spawn(deltas);
            scope.spawn(runtimes);
            scope.spawn(reviews);
            // On the caller's copy, which no spawned probe opens.
            measure_runtime_patches(db, product);
        });
    }
}

/// Per-owner review cache: the same assembly, with the verdict-derived review
/// projection served from the epoch-validated cache. Pins the statement count
/// of the `db.ai_review_state` segment so a regression back to per-card or
/// per-board reads fails here, not on a laptop's CPU.
#[cfg(feature = "scale_measurements")]
fn measure_cached_reviews(db: &WorkDb, product: &str, samples: usize) {
    use crate::board_caches::BoardCaches;
    let assemble = |caches: Option<&BoardCaches>, label: &str| {
        let start = Instant::now();
        let mut trace = PopulationTrace::new(product, "scale-review-cache", None, start);
        let tree = match caches {
            Some(caches) => db.get_work_tree_cached(product, &mut trace, caches),
            None => db.get_work_tree_instrumented(product, &mut trace),
        }
        .unwrap();
        let total_ms = start.elapsed().as_secs_f64() * 1000.0;
        let (review_ms, cards, queries) = trace.segment_counts(segment::DB_AI_REVIEW_STATE).unwrap();
        println!(
            "scale review_cache pass={label} assemble_ms={total_ms:.3} ai_review_state_ms={review_ms:.3} \
             review_cards={} review_queries={}",
            cards.unwrap(),
            queries.unwrap()
        );
        (tree, review_ms, queries.unwrap())
    };
    let cards = |tree: &boss_protocol::WorkTree| serde_json::to_value((&tree.tasks, &tree.chores)).unwrap();

    let (reference, _, uncached_queries) = assemble(None, "uncached");
    // Uncached: one owner-keyed state query, the live queued-review probe,
    // and one owner-keyed history query for the badge-bearing owners.
    assert_eq!(uncached_queries, 3, "uncached review statements");
    let caches = BoardCaches::default();
    let (cold, _, cold_queries) = assemble(Some(&caches), "cold");
    assert_eq!(
        cards(&cold),
        cards(&reference),
        "cold cached review projections diverged"
    );
    // Cold: the epoch read, the two owner-keyed miss queries, the live
    // review-due read and the live probe.
    assert_eq!(cold_queries, 5, "cold review statements");
    let stats = caches.reviews.stats();
    println!(
        "scale review_cache entries={} hits={} misses={}",
        stats.entries, stats.hits, stats.misses
    );
    assert!(stats.misses > 0 && stats.hits == 0);

    let mut warm = Vec::new();
    let mut uncached = Vec::new();
    for sample in 0..samples {
        let misses_before = caches.reviews.stats().misses;
        let (tree, review_ms, queries) = assemble(Some(&caches), &format!("warm-{sample}"));
        assert_eq!(
            cards(&tree),
            cards(&reference),
            "warm cached review projections diverged"
        );
        // Warm with nothing written: the epoch read, the live review-due read
        // (its inputs are not epoch-versioned) and the live probe only.
        assert_eq!(queries, 3, "warm review statements");
        assert_eq!(
            caches.reviews.stats().misses,
            misses_before,
            "a warm pass recomputes no owner"
        );
        warm.push(review_ms);
        let (_, review_ms, _) = assemble(None, &format!("uncached-{sample}"));
        uncached.push(review_ms);
    }
    let p50 = |values: &mut Vec<f64>| {
        values.sort_by(f64::total_cmp);
        values[(values.len() * 50).div_ceil(100) - 1]
    };
    println!(
        "scale review_cache samples={samples} ai_review_state_ms p50 uncached={:.3} warm={:.3}",
        p50(&mut uncached),
        p50(&mut warm)
    );

    // Writing N verdicts recomputes exactly the N owners they belong to.
    // Verdict `i` belongs to task `4 * i`, a distinct owner per verdict.
    for count in [1usize, 10, 100] {
        let conn = db.connect().unwrap();
        for i in 0..count {
            conn.execute(
                "UPDATE pr_review_verdicts SET created_at = ?2 WHERE id = ?1",
                params![format!("scale-verdict-{i}"), format!("{}", 3 + count)],
            )
            .unwrap();
        }
        drop(conn);
        let misses_before = caches.reviews.stats().misses;
        let (tree, _, queries) = assemble(Some(&caches), &format!("after-{count}-verdict-writes"));
        let (reference, _, _) = assemble(None, &format!("uncached-after-{count}-verdict-writes"));
        assert_eq!(
            cards(&tree),
            cards(&reference),
            "{count} verdict writes: cached review projections diverged"
        );
        assert_eq!(
            caches.reviews.stats().misses - misses_before,
            count as u64,
            "{count} verdict writes"
        );
        assert_eq!(queries, 5, "{count} verdict writes: statements");
    }
}

/// Per-item runtime cache: the same assembly, with runtimes served from the
/// epoch-validated cache. Every cached tree must equal the uncached one, so the
/// timings below compare identical outputs.
#[cfg(feature = "scale_measurements")]
fn measure_cached_runtimes(db: &WorkDb, product: &str, samples: usize) {
    use crate::board_caches::BoardCaches;
    let assemble = |cache: Option<&BoardCaches>, label: &str| {
        let start = Instant::now();
        let mut trace = PopulationTrace::new(product, "scale-cache", None, start);
        let tree = match cache {
            Some(cache) => db.get_work_tree_cached(product, &mut trace, cache),
            None => db.get_work_tree_instrumented(product, &mut trace),
        }
        .unwrap();
        let total_ms = start.elapsed().as_secs_f64() * 1000.0;
        let (runtime_ms, _, queries) = trace.segment_counts(segment::DB_TASK_RUNTIMES).unwrap();
        println!(
            "scale runtime_cache pass={label} assemble_ms={total_ms:.3} task_runtimes_ms={runtime_ms:.3} \
             runtime_queries={}",
            queries.unwrap()
        );
        (tree, total_ms, runtime_ms)
    };
    let runtimes = |tree: &boss_protocol::WorkTree| serde_json::to_value(&tree.task_runtimes).unwrap();

    let (reference, _, _) = assemble(None, "uncached");
    let cache = BoardCaches::default();
    let (cold, _, _) = assemble(Some(&cache), "cold");
    assert_eq!(runtimes(&cold), runtimes(&reference), "cold cached runtimes diverged");
    let stats = cache.runtimes.stats();
    println!(
        "scale runtime_cache entries={} approx_bytes={} hits={} misses={}",
        stats.entries, stats.approx_bytes, stats.hits, stats.misses
    );

    let mut warm = Vec::new();
    let mut warm_runtime = Vec::new();
    let mut uncached = Vec::new();
    let mut uncached_runtime = Vec::new();
    for sample in 0..samples {
        let (tree, total_ms, runtime_ms) = assemble(Some(&cache), &format!("warm-{sample}"));
        assert_eq!(runtimes(&tree), runtimes(&reference), "warm cached runtimes diverged");
        warm.push(total_ms);
        warm_runtime.push(runtime_ms);
        let (_, total_ms, runtime_ms) = assemble(None, &format!("uncached-{sample}"));
        uncached.push(total_ms);
        uncached_runtime.push(runtime_ms);
    }
    let p50 = |values: &mut Vec<f64>| {
        values.sort_by(f64::total_cmp);
        values[(values.len() * 50).div_ceil(100) - 1]
    };
    println!(
        "scale runtime_cache samples={samples} assemble_ms p50 uncached={:.3} warm={:.3}; \
         task_runtimes_ms p50 uncached={:.3} warm={:.3}",
        p50(&mut uncached),
        p50(&mut warm),
        p50(&mut uncached_runtime),
        p50(&mut warm_runtime)
    );

    // Writing N executions recomputes exactly the N items they belong to.
    // Execution `i < 1818` belongs to task `4 * i`, so these items are distinct.
    for count in [1usize, 10, 100] {
        let conn = db.connect().unwrap();
        for i in 0..count {
            conn.execute(
                "UPDATE work_executions SET finished_at = ?2 WHERE id = ?1",
                params![format!("scale-exec-{i}"), format!("{}", 3 + count)],
            )
            .unwrap();
        }
        drop(conn);
        let misses_before = cache.runtimes.stats().misses;
        let (tree, _, _) = assemble(Some(&cache), &format!("after-{count}-writes"));
        let (reference, _, _) = assemble(None, &format!("uncached-after-{count}-writes"));
        assert_eq!(
            runtimes(&tree),
            runtimes(&reference),
            "{count} writes: cached runtimes diverged"
        );
        assert_eq!(
            cache.runtimes.stats().misses - misses_before,
            count as u64,
            "{count} writes"
        );
    }
}

/// The cost of answering a runtime-class invalidation (hub-and-spoke design
/// §2.4): a patch of the named cards, against the full assembly above that
/// every invalidation costs without the split. Also pins, at production
/// cardinality, that a patched card is the card the tree produces.
#[cfg(feature = "scale_measurements")]
fn measure_runtime_patches(db: &WorkDb, product: &str) {
    use std::collections::HashMap;
    let samples: usize = std::env::var("BOSS_BENCH_SAMPLES")
        .map(|value| value.parse().expect("BOSS_BENCH_SAMPLES must be an integer"))
        .unwrap_or(1)
        .max(5);
    let tree = db.get_work_tree(product).unwrap();
    let tree_cards: HashMap<&str, serde_json::Value> = tree
        .tasks
        .iter()
        .chain(&tree.chores)
        .map(|task| (task.id.as_str(), serde_json::to_value(task).unwrap()))
        .collect();
    // The cards runtime changes land on: in review, running or queued.
    let live: Vec<String> = tree
        .tasks
        .iter()
        .chain(&tree.chores)
        .filter(|task| {
            matches!(
                task.status,
                TaskStatus::InReview | TaskStatus::Active | TaskStatus::Todo
            )
        })
        .map(|task| task.id.clone())
        .collect();
    for count in [1usize, 10, 100] {
        let ids: Vec<String> = live.iter().take(count).cloned().collect();
        assert_eq!(ids.len(), count, "the fixture must have {count} live cards");
        let mut millis = Vec::new();
        let mut bytes = 0;
        let mut returned = 0;
        for _ in 0..samples {
            let start = Instant::now();
            let patch = db.get_work_runtime_patch(product, &ids).unwrap();
            bytes = serde_json::to_vec(&patch.items).unwrap().len();
            millis.push(start.elapsed().as_secs_f64() * 1000.0);
            returned = patch.items.len();
            assert!(
                patch.absent.is_empty(),
                "live cards are never absent: {:?}",
                patch.absent
            );
            for entry in &patch.items {
                let (WorkItem::Task(task) | WorkItem::Chore(task)) = &entry.item else {
                    panic!("a patch carries only tasks and chores");
                };
                assert_eq!(
                    serde_json::to_value(task).unwrap(),
                    tree_cards[task.id.as_str()],
                    "patched card {} differs from the tree's card at production scale",
                    task.id
                );
            }
        }
        millis.sort_by(f64::total_cmp);
        let p50 = (samples * 50).div_ceil(100) - 1;
        let p95 = (samples * 95).div_ceil(100) - 1;
        println!(
            "scale runtime_patch cards_requested={count} cards_returned={returned} bytes={bytes} \
             samples={samples} patch_ms p50={:.3} p95={:.3}",
            millis[p50], millis[p95]
        );
    }
}

#[cfg(feature = "scale_measurements")]
fn measure_deltas(db: &WorkDb, product: &str) {
    use boss_protocol::work_tree_delta::WorkTreeCache;
    let mut cache = WorkTreeCache::default();
    let tree = db.get_work_tree(product).unwrap();
    let snapshot = cache.update(&tree).unwrap();
    println!(
        "scale snapshot_update_bytes={}",
        serde_json::to_vec(&snapshot).unwrap().len()
    );
    for count in [1, 10, 100] {
        let conn = db.connect().unwrap();
        for task in tree.tasks.iter().take(count) {
            conn.execute("UPDATE tasks SET name = name || ' changed' WHERE id = ?1", [&task.id])
                .unwrap();
        }
        drop(conn);
        let start = Instant::now();
        let next = db.get_work_tree(product).unwrap();
        let update = cache.update(&next).unwrap();
        let bytes = serde_json::to_vec(&update).unwrap().len();
        let elapsed = start.elapsed().as_secs_f64() * 1000.0;
        assert!(update.base_sequence.is_some());
        assert_eq!(update.changes["tasks"]["upserts"].as_array().unwrap().len(), count);
        assert!(bytes < serde_json::to_vec(&next).unwrap().len() / 10);
        println!("scale changed_records={count} delta_update_bytes={bytes} db_diff_serialize_ms={elapsed:.3}");
    }
}

// Optional authorized snapshot measurement. Copies into Bazel's private tmpdir;
// no source rows, identifiers, or descriptions are printed or checked in.
#[cfg(feature = "scale_measurements")]
#[test]
fn work_tree_authorized_snapshot_measurement() {
    let Ok(source) = std::env::var("BOSS_BENCH_SNAPSHOT") else {
        return;
    };
    let (_dir, path) = disk_db_path("snapshot-scale");
    assert!(
        std::process::Command::new("cp")
            .args(["-c", &source, path.to_str().unwrap()])
            .status()
            .unwrap()
            .success()
    );
    let db = WorkDb::open(path).unwrap();
    let product: String = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT product_id FROM tasks GROUP BY product_id ORDER BY count(*) DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let selection = boss_protocol::DoneSectionSelection {
        expanded_buckets: Default::default(),
        visible_revision_roots: true,
        recency_buckets: vec![boss_protocol::DoneRecencyBucketBoundary {
            id: "earlier".into(),
            start_epoch_secs: None,
            end_epoch_secs: None,
        }],
    };
    for sample in 0..3 {
        let caches = crate::board_caches::BoardCaches::default();
        let mut model = None;
        let mut expected = None;
        for pass in 0..2 {
            let ((tree, refresh), reads) = crate::db_diagnostics::read_volume::measure(|| {
                db.refresh_board_projection_for_selection(
                    &product,
                    &mut model,
                    &mut PopulationTrace::disabled(),
                    &caches,
                    1797766920,
                    Some(&selection),
                )
                .unwrap()
            });
            println!(
                "snapshot sample={sample} pass={pass} refresh={refresh:?} cards={} pages={} statements={} scans={} held_ms={:.3}",
                tree.tasks.len() + tree.chores.len(),
                reads.pages,
                reads.statements,
                reads.full_scan_steps,
                reads.held.as_secs_f64() * 1000.0
            );
            let actual = serde_json::to_value(&tree).unwrap();
            if let Some(expected) = &expected {
                assert!(expected == &actual, "full and incremental card data differ");
            }
            expected = Some(actual);
        }
    }
    // Include every live card, including collapsed Done cards, and compare
    // runtime patches with the full tree at the same instant and snapshot.
    let conn = db.connect().unwrap();
    let tree = WorkDb::assemble_work_tree_in(
        &conn,
        &product,
        &mut PopulationTrace::disabled(),
        None,
        1797766920,
        None,
    )
    .unwrap();
    let cards: HashMap<_, _> = tree
        .tasks
        .iter()
        .chain(&tree.chores)
        .map(|card| (&card.id, card))
        .collect();
    let ids = cards.keys().map(|id| (*id).clone()).collect();
    let patch = crate::board_patch::read_cards(&conn, &product, &ids, &[], 1797766920).unwrap();
    assert!(patch.absent.is_empty());
    assert_eq!(patch.items.len(), cards.len());
    let runtimes: HashMap<_, _> = tree
        .task_runtimes
        .iter()
        .map(|runtime| (&runtime.work_item_id, runtime))
        .collect();
    for item in patch.items {
        let (WorkItem::Task(card) | WorkItem::Chore(card)) = item.item else {
            panic!("a board patch must contain cards");
        };
        assert!(
            serde_json::to_value(&card).unwrap() == serde_json::to_value(cards[&card.id]).unwrap(),
            "full and patch card data differ"
        );
        assert!(
            serde_json::to_value(&item.runtime).unwrap() == serde_json::to_value(runtimes[&card.id]).unwrap(),
            "full and patch runtimes differ"
        );
    }
    super::board_runtime_equivalence::assert_scalar_runtimes(&conn, &tree, 1797766920);
    println!(
        "snapshot equivalence: full/patch cards={} and single-item runtimes={} identical",
        cards.len(),
        runtimes.len()
    );
}
