//! What one token usage overview refresh costs the engine, database read
//! included, on a window the size of a long-lived install's.
//!
//! Timings are printed, not asserted. Run with `--compilation_mode=opt` for
//! figures comparable to a shipped engine.

use std::time::Instant;

use boss_protocol::{TokenUsageRowsReport, UsagePageRequest, UsageSortColumn};
use boss_usage_report::{UsagePageCache, UsageRowsQuery, build_usage_rows_report};

const NOW: i64 = 1_796_700_000;
const SINCE: i64 = NOW - 30 * 86_400;

/// 9,000 tasks with four executions of one run each, and 1,500 coordinator
/// usage slices, all inside the window.
const SEED: &str = r#"
BEGIN;
CREATE TEMP TABLE overview_tasks AS
WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<9000)
SELECT i, CAST(1796700000 - (i % 29)*86400 - i % 3600 AS TEXT) AS at FROM n;
INSERT INTO tasks(id, product_id, kind, name, status, created_at, updated_at, pr_url)
SELECT 'overview-task-'||i, 'prod_seed_boss', 'chore', 'Overview task '||i, 'done', at, at,
       'https://github.com/example/boss/pull/'||i FROM overview_tasks;
INSERT INTO work_executions(id, work_item_id, kind, status, repo_remote_url, created_at, started_at,
                            finished_at, driver, model)
SELECT 'overview-exec-'||i||'-'||k, 'overview-task-'||i,
       CASE k WHEN 2 THEN 'pr_review' ELSE 'chore_implementation' END, 'completed',
       'https://github.com/example/boss', at, at, CAST(at+600 AS TEXT), 'claude', 'opus'
FROM overview_tasks CROSS JOIN (SELECT 0 k UNION ALL SELECT 1 UNION ALL SELECT 2 UNION ALL SELECT 3);
INSERT INTO work_runs(id, execution_id, agent_id, status, created_at, started_at, finished_at, model,
                      input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens,
                      rounds, agent_active_ms, peak_context_tokens)
SELECT 'overview-run-'||id, id, 'scale', 'completed', created_at, started_at, finished_at,
       'claude-opus-4-6', 1000, 2000, 3000, 4000, 12, 600000, 90000
FROM work_executions WHERE id LIKE 'overview-exec-%';
INSERT INTO coordinator_usage_slices(id, session_id, source, driver, bucket_start_epoch_s,
                                     first_event_at, last_event_at, model_key, model,
                                     input_tokens, output_tokens, updated_at)
WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<1500)
SELECT 'overview-slice-'||i, 'overview-session-'||(i / 24), 'claude_transcript', 'claude',
       1796700000 - 1500*1200 + i*1200, 1796700000 - 1500*1200 + i*1200,
       1796700000 - 1500*1200 + i*1200, 'claude-opus-4-6', 'claude-opus-4-6', 100, 200, 1796700000
FROM n;
COMMIT;
ANALYZE;
"#;

#[test]
#[ignore = "production-cardinality scale measurement; run by //tools/boss/engine/work-db:work_db_scale_test"]
fn usage_overview_refresh_at_scale() {
    let (_dir, db) = crate::test_support::open_db();
    let conn = db.connect().unwrap();
    conn.execute_batch(include_str!(env!("BOSS_USAGE_SEED_SQL"))).unwrap();
    conn.execute_batch(SEED).unwrap();
    drop(conn);

    let query = UsageRowsQuery::builder()
        .since_epoch_s(SINCE)
        .until_epoch_s(NOW + 1)
        .generated_at_epoch_s(NOW)
        .capture_start_epoch_s(0)
        .retention_max_age_secs(crate::DEFAULT_RETENTION_MAX_AGE_SECS)
        .build();
    let build = || {
        db.usage_records_for_window(query.since_epoch_s, query.until_epoch_s)
            .map(|records| build_usage_rows_report(&query, &records, None))
    };
    let bytes = |report: &TokenUsageRowsReport| serde_json::to_vec(report).expect("serialise").len();
    let cache = UsagePageCache::default();
    let ask = |page: &UsagePageRequest| {
        cache
            .reply(&query, false, page, db.usage_generation(), Instant::now(), build)
            .unwrap()
    };
    let overview = UsagePageRequest::builder().limit(50u32).build();

    for round in 1..=5 {
        let started = Instant::now();
        let full = build().unwrap();
        let full_bytes = bytes(&full);
        let before = started.elapsed();

        let started = Instant::now();
        let paged = ask(&overview);
        let paged_bytes = bytes(&paged);
        let after = started.elapsed();

        let resort = UsagePageRequest {
            sort: UsageSortColumn::Total,
            ascending: false,
            snapshot: paged.listing.as_ref().map(|listing| listing.snapshot),
            ..overview.clone()
        };
        let started = Instant::now();
        let resorted = ask(&resort);
        bytes(&resorted);
        let resort_elapsed = started.elapsed();

        println!(
            "round {round}: before {before:?} ({full_bytes} bytes), after {after:?} ({paged_bytes} bytes), \
             re-sort {resort_elapsed:?}"
        );
        assert!(full.runs_listed > 0);
        assert_eq!(paged.overall, full.overall);
        assert_eq!(paged.runs_matched, full.runs_matched);
        assert_eq!(resorted.listing.map(|l| l.snapshot), paged.listing.map(|l| l.snapshot));
    }
}
