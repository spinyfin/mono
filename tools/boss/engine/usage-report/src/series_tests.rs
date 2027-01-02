//! Unit tests pinning every invariant of [`crate::series`].

use boss_protocol::{TokenUsageSeriesReport, UsageBucketWidth, UsageDimension, UsageFilter, UsageRatios};

use super::*;

const HOUR: i64 = 3_600;
const DAY: i64 = 86_400;
const COMPLETED_AT_START: i64 = 1_782_805_232;
const CAPTURE_START: i64 = 1_785_144_180;
/// Aligned to UTC midnight (`1_790_035_200 % 86_400 == 0`, 2026-09-22T00:00:00Z).
const DAY0: i64 = 1_790_035_200;
const RETENTION: i64 = 14 * DAY;

fn series_query(since: i64, until: i64) -> UsageSeriesQuery {
    UsageSeriesQuery::builder()
        .since_epoch_s(since)
        .until_epoch_s(until)
        .generated_at_epoch_s(until)
        .capture_start_epoch_s(CAPTURE_START)
        .completed_at_start_epoch_s(COMPLETED_AT_START)
        .reasoning_start_epoch_s(0)
        .retention_max_age_secs(RETENTION)
        .build()
}

fn run(id: &str, execution: &str, item: &str, created: i64) -> UsageRunRecord {
    UsageRunRecord::builder()
        .run_id(id)
        .run_status("completed")
        .run_created_at_epoch_s(created)
        .run_host_id("local")
        .execution_id(execution)
        .work_item_id(item)
        .execution_kind("task_implementation")
        .execution_status("completed")
        .execution_created_at_epoch_s(created)
        .driver(RecordedDriver::LaunchTuple("claude".into()))
        .build()
}

fn with_tokens(
    mut rec: UsageRunRecord,
    input: Option<i64>,
    output: Option<i64>,
    cache_creation: Option<i64>,
    cache_read: Option<i64>,
    active_ms: Option<i64>,
) -> UsageRunRecord {
    rec.input_tokens = input;
    rec.output_tokens = output;
    rec.cache_creation_tokens = cache_creation;
    rec.cache_read_tokens = cache_read;
    rec.agent_active_ms = active_ms;
    rec
}

fn exec(id: &str, item: &str, status: &str, finished_at: i64) -> UsageExecutionRecord {
    UsageExecutionRecord::builder()
        .execution_id(id)
        .work_item_id(item)
        .execution_kind("task_implementation")
        .execution_status(status)
        .execution_created_at_epoch_s(finished_at - 60)
        .execution_finished_at_epoch_s(finished_at)
        .driver(RecordedDriver::LaunchTuple("claude".into()))
        .build()
}

fn task(id: &str, root: &str, completed_at: Option<i64>) -> UsageTaskRecord {
    UsageTaskRecord::builder()
        .task_id(id)
        .name(format!("task {id}"))
        .kind(if id == root { "task" } else { "revision" })
        .status(if completed_at.is_some() { "done" } else { "in_progress" })
        .product_id("prod_a")
        .product_name("Product A")
        .chain_root_id(root)
        .run_count_all_time(1)
        .maybe_completed_at_epoch_s(completed_at)
        .build()
}

fn approx(actual: Option<f64>, expected: f64) {
    let actual = actual.unwrap_or_else(|| panic!("expected Some({expected}), got None"));
    assert!((actual - expected).abs() < 1e-6, "expected {expected}, got {actual}");
}

// ── Width selection, alignment, absent buckets ───────────────────────────

#[test]
fn engine_chooses_bucket_width_from_window_span() {
    assert_eq!(choose_bucket_width(0, HOUR), UsageBucketWidth::Hour);
    assert_eq!(choose_bucket_width(0, 3 * DAY), UsageBucketWidth::Hour);
    assert_eq!(choose_bucket_width(0, 3 * DAY + 1), UsageBucketWidth::Day);
    assert_eq!(choose_bucket_width(0, 200 * DAY), UsageBucketWidth::Day);
    assert_eq!(choose_bucket_width(0, 200 * DAY + 1), UsageBucketWidth::Week);
    assert_eq!(choose_bucket_width(0, 4 * 365 * DAY), UsageBucketWidth::Week);
    assert_eq!(choose_bucket_width(0, 4 * 365 * DAY + 1), UsageBucketWidth::Month);

    // Week buckets align to Monday 00:00:00 UTC (epoch 4 * 86_400 = 1970-01-05).
    let week_start = bucket_start_epoch_s(DAY0 + 123, UsageBucketWidth::Week);
    assert_eq!((week_start - 4 * DAY).rem_euclid(7 * DAY), 0);

    // Month buckets align to UTC calendar-month starts, not 30-day epoch blocks.
    // DAY0 is 2026-09-22T00:00:00Z; its month starts 21 days earlier.
    assert_eq!(bucket_start_epoch_s(DAY0, UsageBucketWidth::Month), DAY0 - 21 * DAY);
    assert_eq!(
        bucket_start_epoch_s(DAY0 + 9 * DAY, UsageBucketWidth::Month),
        DAY0 + 9 * DAY,
        "2026-10-01 is itself a month start"
    );
    assert_eq!(bucket_start_epoch_s(0, UsageBucketWidth::Month), 0);
    // 2024-02-29 12:00 UTC (leap day) belongs to February, not a 30-day block.
    let leap_noon: i64 = 1_709_208_000; // 2024-02-29T12:00:00Z
    let feb_2024: i64 = 1_706_745_600; // 2024-02-01T00:00:00Z
    assert_eq!(bucket_start_epoch_s(leap_noon, UsageBucketWidth::Month), feb_2024);

    // Day buckets follow the report zone's local midnights; the UTC helper
    // stays for hour/week/month.
    use chrono::DateTime;
    let ts = |s: &str| DateTime::parse_from_rfc3339(s).unwrap().timestamp();
    let instant = ts("2026-03-08T12:00:00Z");
    assert_eq!(
        bucket_start_epoch_s_in_zone(instant, UsageBucketWidth::Day, Some("America/Los_Angeles")),
        ts("2026-03-08T08:00:00Z")
    );
    assert_eq!(
        bucket_start_epoch_s_in_zone(instant, UsageBucketWidth::Day, Some("UTC")),
        ts("2026-03-08T00:00:00Z")
    );
    assert_eq!(
        bucket_start_epoch_s_in_zone(instant, UsageBucketWidth::Hour, Some("America/Los_Angeles")),
        bucket_start_epoch_s(instant, UsageBucketWidth::Hour)
    );
}

#[test]
fn empty_buckets_are_absent_never_fabricated_as_zero() {
    let q = UsageSeriesQuery {
        bucket: Some(UsageBucketWidth::Day),
        ..series_query(DAY0, DAY0 + 10 * DAY)
    };
    let empty = build_usage_series_report(&q, &UsageSeriesRecords::default(), None);
    assert!(empty.buckets.is_empty());
    assert_eq!(empty.groups, vec![ALL_GROUP]);
    assert_eq!(empty.coverage.data_from_epoch_s, None);

    // Facts on day 1 and day 7 only -> days 0, 2..6, 8, 9 are absent.
    let r1 = with_tokens(
        run("r1", "e1", "t1", DAY0 + DAY + 60),
        Some(100),
        Some(50),
        Some(0),
        Some(0),
        Some(60_000),
    );
    let r2 = with_tokens(
        run("r2", "e2", "t2", DAY0 + 7 * DAY + 60),
        Some(200),
        Some(100),
        Some(0),
        Some(0),
        Some(60_000),
    );
    let recs = UsageSeriesRecords {
        runs: vec![r1, r2],
        finished_executions: Vec::new(),
        tasks: vec![task("t1", "t1", None), task("t2", "t2", None)],
    };
    let report = build_usage_series_report(&q, &recs, None);
    let starts: Vec<i64> = report.buckets.iter().map(|b| b.start_epoch_s).collect();
    assert_eq!(starts, vec![DAY0 + DAY, DAY0 + 7 * DAY]);
}

// ── Per-class NULL handling & zero denominators ──────────────────────────

#[test]
fn bucket_sums_preserve_per_class_nulls_and_mark_partial() {
    let q = UsageSeriesQuery {
        bucket: Some(UsageBucketWidth::Day),
        ..series_query(DAY0, DAY0 + 2 * DAY)
    };
    let claude = with_tokens(
        run("r_claude", "e1", "t1", DAY0 + 100),
        Some(1_000),
        Some(500),
        Some(200),
        Some(300),
        Some(1_800_000),
    );
    let mut grok = with_tokens(
        run("r_grok", "e2", "t2", DAY0 + 200),
        Some(400),
        Some(100),
        None,
        Some(500),
        None,
    );
    grok.driver = RecordedDriver::LaunchTuple("grok".into());

    let recs = UsageSeriesRecords {
        runs: vec![claude, grok],
        finished_executions: Vec::new(),
        tasks: vec![task("t1", "t1", None), task("t2", "t2", None)],
    };
    let report = build_usage_series_report(&q, &recs, None);
    assert_eq!(report.buckets.len(), 1);
    let cell = &report.buckets[0].cells[0];
    let m = &cell.measurement;
    assert_eq!(m.runs_total, 2);
    assert_eq!(m.runs_measured, 2);
    assert_eq!(m.input_tokens, Some(1_400));
    assert_eq!(m.output_tokens, Some(600));
    assert_eq!(
        m.cache_creation_tokens, None,
        "a bucket with a measured run lacking cache_creation must keep it unknown, never zero"
    );
    assert_eq!(m.cache_read_tokens, Some(800));
    assert!(m.tokens_partial);
    assert_eq!(m.total_tokens, 3_000);
}

#[test]
fn ratios_are_none_on_zero_denominators_and_unmeasured_numerators() {
    let q = UsageSeriesQuery {
        bucket: Some(UsageBucketWidth::Day),
        ..series_query(DAY0, DAY0 + 4 * DAY)
    };

    // Day 0: unmeasured run only + completed execution + PR -> all ratios None.
    let r_unmeasured = run("r0", "e0", "t0", DAY0 + 10);
    let mut e0 = exec("e0", "t0", "completed", DAY0 + 20);
    e0.execution_pr_url = Some("https://github.com/org/repo/pull/1".to_owned());

    // Day 1: measured run (1000 tokens, active_ms = 0 -> zero active-hour denominator),
    // no completed executions, no completed tasks, no PRs.
    let r_measured_no_denoms = with_tokens(
        run("r1", "e1", "t1", DAY0 + DAY + 10),
        Some(600),
        Some(400),
        Some(0),
        Some(0),
        Some(0),
    );

    // Day 2: measured-zero run (all 0s), 1 completed execution, 1 PR ->
    // tokens_per_run / per_completed_execution / per_pr are Some(0.0),
    // tokens_per_active_hour and share_of_bucket_total_tokens are None.
    let r_zero = with_tokens(
        run("r2", "e2", "t2", DAY0 + 2 * DAY + 10),
        Some(0),
        Some(0),
        Some(0),
        Some(0),
        Some(0),
    );
    let mut e2 = exec("e2", "t2", "completed", DAY0 + 2 * DAY + 20);
    e2.execution_pr_url = Some("https://github.com/org/repo/pull/2".to_owned());

    let recs = UsageSeriesRecords {
        runs: vec![r_unmeasured, r_measured_no_denoms, r_zero],
        finished_executions: vec![e0, e2],
        tasks: vec![task("t0", "t0", None), task("t1", "t1", None), task("t2", "t2", None)],
    };
    let report = build_usage_series_report(&q, &recs, None);
    assert_eq!(report.buckets.len(), 3);

    // Day 0: unmeasured numerator => every ratio None.
    let c0 = &report.buckets[0].cells[0];
    assert_eq!(c0.measurement.runs_measured, 0);
    assert_eq!(c0.measurement.runs_unmeasured, 1);
    assert_eq!(c0.executions_completed, 1);
    assert_eq!(c0.distinct_prs, 1);
    assert_eq!(c0.share_of_bucket_total_tokens, None);
    assert_eq!(c0.ratios, UsageRatios::default());

    // Day 1: only tokens_per_run is defined; all zero denominators yield None.
    let c1 = &report.buckets[1].cells[0];
    approx(c1.ratios.tokens_per_run, 1_000.0);
    assert_eq!(c1.ratios.tokens_per_completed_execution, None);
    assert_eq!(c1.ratios.tokens_per_active_hour, None);
    assert_eq!(c1.ratios.tokens_per_completed_task, None);
    assert_eq!(c1.ratios.tokens_per_pr, None);
    approx(c1.share_of_bucket_total_tokens, 1.0);

    // Day 2: recorded zero yields Some(0.0) where denominator > 0.
    let c2 = &report.buckets[2].cells[0];
    approx(c2.ratios.tokens_per_run, 0.0);
    approx(c2.ratios.tokens_per_completed_execution, 0.0);
    approx(c2.ratios.tokens_per_pr, 0.0);
    assert_eq!(c2.ratios.tokens_per_active_hour, None);
    assert_eq!(c2.ratios.tokens_per_completed_task, None);
    assert_eq!(c2.share_of_bucket_total_tokens, None);
}

// ── Active-hour restriction for missing agent_active_ms (Grok / agy) ─────

#[test]
fn tokens_per_active_hour_excludes_missing_active_time_from_both_numerator_and_denominator() {
    let q = UsageSeriesQuery {
        bucket: Some(UsageBucketWidth::Day),
        ..series_query(DAY0, DAY0 + 3 * DAY)
    };

    // Day 0: Claude (10,000 tokens in 0.5h = 20,000 tok/hr) + Grok (50,000 tokens, active_ms = None).
    // If Grok's tokens leaked into the numerator we'd get 120,000 tok/hr — wrong!
    let claude = with_tokens(
        run("r_claude", "e1", "t1", DAY0 + 10),
        Some(4_000),
        Some(1_000),
        Some(2_000),
        Some(3_000),
        Some(1_800_000), // 0.5 hour
    );
    let mut grok = with_tokens(
        run("r_grok", "e2", "t2", DAY0 + 20),
        Some(20_000),
        Some(5_000),
        None,
        Some(25_000),
        None,
    );
    grok.driver = RecordedDriver::LaunchTuple("grok".into());

    // Day 1: ONLY a Grok run (active_ms = None) -> tokens_per_active_hour must be None.
    let mut grok_only = with_tokens(
        run("r_grok2", "e3", "t3", DAY0 + DAY + 10),
        Some(8_000),
        Some(2_000),
        None,
        Some(10_000),
        None,
    );
    grok_only.driver = RecordedDriver::LaunchTuple("grok".into());

    let recs = UsageSeriesRecords {
        runs: vec![claude, grok, grok_only],
        finished_executions: Vec::new(),
        tasks: vec![task("t1", "t1", None), task("t2", "t2", None), task("t3", "t3", None)],
    };
    let report = build_usage_series_report(&q, &recs, None);
    assert_eq!(report.buckets.len(), 2);

    // Day 0: 10,000 / 0.5h = 20,000.0 (Grok excluded from both numerator & denominator).
    let d0 = &report.buckets[0].cells[0];
    assert_eq!(d0.measurement.total_tokens, 60_000);
    approx(d0.ratios.tokens_per_run, 30_000.0);
    approx(d0.ratios.tokens_per_active_hour, 20_000.0);

    // Day 1: only Grok => tokens_per_active_hour is None.
    let d1 = &report.buckets[1].cells[0];
    assert_eq!(d1.ratios.tokens_per_active_hour, None);

    // Coverage records 2 excluded measured runs and emits active_time_missing note.
    assert_eq!(report.coverage.runs_excluded_from_active_hour, 2);
    let active_note = report
        .coverage
        .notes
        .iter()
        .find(|n| n.code == note::ACTIVE_TIME_MISSING)
        .expect("missing active time must emit a coverage note");
    assert!(
        active_note.detail.contains("2 of 3"),
        "expected '2 of 3' in detail, got: {}",
        active_note.detail
    );
}

// ── Attributed inclusive task cost (including out-of-window runs) ────────

#[test]
fn attributed_task_cost_includes_out_of_window_root_and_revision_runs_without_double_counting_revisions() {
    let since = DAY0;
    let until = DAY0 + 5 * DAY;
    let q = UsageSeriesQuery {
        bucket: Some(UsageBucketWidth::Day),
        ..series_query(since, until)
    };

    // Root task completed on day 3. Its own run happened 40 days BEFORE the window!
    // Its revision also completed on day 3, with a run on day 1 (inside the window).
    let root = task("root", "root", Some(DAY0 + 3 * DAY + 100));
    let rev = task("rev", "root", Some(DAY0 + 3 * DAY + 100));

    let r_old_root = with_tokens(
        run("r_old_root", "e_root", "root", DAY0 - 40 * DAY),
        Some(50_000),
        Some(10_000),
        Some(0),
        Some(0),
        Some(600_000),
    );
    let r_in_window_rev = with_tokens(
        run("r_rev", "e_rev", "rev", DAY0 + DAY + 50),
        Some(15_000),
        Some(5_000),
        Some(0),
        Some(0),
        Some(300_000),
    );

    let recs = UsageSeriesRecords {
        runs: vec![r_old_root, r_in_window_rev],
        finished_executions: Vec::new(),
        tasks: vec![root, rev],
    };
    let report = build_usage_series_report(&q, &recs, None);

    // Day 1 has the revision's in-window run; Day 3 has the completed task (and NO runs of its own).
    let starts: Vec<i64> = report.buckets.iter().map(|b| b.start_epoch_s).collect();
    assert_eq!(starts, vec![DAY0 + DAY, DAY0 + 3 * DAY]);

    let day1 = &report.buckets[0].cells[0];
    assert_eq!(day1.measurement.total_tokens, 20_000);
    assert_eq!(day1.tasks_completed, 0);
    assert_eq!(day1.ratios.tokens_per_completed_task, None);

    let day3 = &report.buckets[1].cells[0];
    assert_eq!(day3.measurement.runs_total, 0);
    assert_eq!(
        day3.tasks_completed, 1,
        "only the chain root counts as a completed task; revisions do not double-count"
    );
    assert_eq!(day3.tasks_completed_cost.runs_total, 2);
    assert_eq!(
        day3.tasks_completed_cost.total_tokens, 80_000,
        "inclusive task cost must include both the out-of-window root run (60k) and the revision run (20k)"
    );
    approx(day3.ratios.tokens_per_completed_task, 80_000.0);
    assert_eq!(day3.ratios.tokens_per_run, None);
    assert_eq!(day3.ratios.tokens_per_completed_execution, None);
    assert_eq!(day3.ratios.tokens_per_active_hour, None);
    assert_eq!(day3.ratios.tokens_per_pr, None);
}

#[test]
fn a_completed_tasks_cost_and_the_window_total_both_include_its_review_guide_runs() {
    let since = DAY0;
    let until = DAY0 + 5 * DAY;
    let q = UsageSeriesQuery {
        bucket: Some(UsageBucketWidth::Day),
        group_by: Some(UsageDimension::ExecutionKind),
        ..series_query(since, until)
    };
    let root = task("root", "root", Some(DAY0 + 2 * DAY + 100));
    let implementation = with_tokens(
        run("r_impl", "e_impl", "root", DAY0 + DAY + 10),
        Some(1_000),
        Some(100),
        Some(0),
        Some(0),
        Some(60_000),
    );
    // The guide binds to a source comparison; the database attributes it to
    // the task that owns the PR.
    let mut guide = with_tokens(
        run("r_guide", "e_guide", "prgc_1", DAY0 + DAY + 20),
        Some(400),
        Some(50),
        Some(0),
        Some(0),
        None,
    );
    guide.execution_kind = "pr_review_guide".into();
    guide.owning_task_id = Some("root".into());
    let mut guide_exec = exec("e_guide", "prgc_1", "completed", DAY0 + DAY + 30);
    guide_exec.execution_kind = "pr_review_guide".into();
    guide_exec.owning_task_id = Some("root".into());

    let recs = UsageSeriesRecords {
        runs: vec![implementation, guide],
        finished_executions: vec![exec("e_impl", "root", "completed", DAY0 + DAY + 30), guide_exec],
        tasks: vec![root],
    };
    let report = build_usage_series_report(&q, &recs, None);
    // Groups are ordered by tokens, largest first.
    assert_eq!(report.groups, vec!["task_implementation", "pr_review_guide"]);

    let day1 = &report.buckets[0];
    let cell = |group: &str| {
        let index = report.groups.iter().position(|g| g == group).unwrap();
        &day1.cells[index]
    };
    assert_eq!(cell("pr_review_guide").measurement.total_tokens, 450);
    assert_eq!(cell("pr_review_guide").measurement.runs_total, 1);
    assert_eq!(cell("pr_review_guide").executions_completed, 1);
    assert_eq!(cell("task_implementation").measurement.total_tokens, 1_100);

    // The task completes on day 2. Its cost is its implementation run plus
    // the guide generated for its PR, counted once.
    let completed: i64 = report
        .buckets
        .iter()
        .flat_map(|b| b.cells.iter())
        .map(|c| c.tasks_completed_cost.total_tokens)
        .sum();
    let completed_runs: u32 = report
        .buckets
        .iter()
        .flat_map(|b| b.cells.iter())
        .map(|c| c.tasks_completed_cost.runs_total)
        .sum();
    assert_eq!((completed, completed_runs), (1_550, 2));

    // Filtering by the task's product keeps the guide run: it carries its
    // owning task's dimensions.
    let filtered = UsageSeriesQuery {
        group_by: None,
        filters: vec![UsageFilter {
            dimension: UsageDimension::Product,
            values: vec!["prod_a".into()],
        }],
        ..q
    };
    let report = build_usage_series_report(&filtered, &recs, None);
    assert_eq!(report.buckets[0].cells[0].measurement.total_tokens, 1_550);
}

// ── Executions completed, distinct PRs, grouping, share & filters ────────

#[test]
fn distinct_prs_deduplicates_urls_and_grouping_computes_bucket_shares() {
    let q = UsageSeriesQuery {
        bucket: Some(UsageBucketWidth::Day),
        group_by: Some(UsageDimension::Driver),
        ..series_query(DAY0, DAY0 + 2 * DAY)
    };

    let r_claude = with_tokens(
        run("r1", "e1", "t1", DAY0 + 10),
        Some(3_000),
        Some(0),
        Some(0),
        Some(0),
        Some(3_600_000),
    );
    let mut r_codex = with_tokens(
        run("r2", "e2", "t2", DAY0 + 20),
        Some(1_000),
        Some(0),
        Some(0),
        Some(0),
        Some(1_800_000),
    );
    r_codex.driver = RecordedDriver::LaunchTuple("codex".into());
    let mut r_unmeasured_grok = run("r3", "e3", "t3", DAY0 + 30);
    r_unmeasured_grok.driver = RecordedDriver::LaunchTuple("grok".into());

    // Two Claude executions finish on Day 0 with the SAME PR URL -> distinct_prs = 1, executions_completed = 2.
    let mut e1 = exec("e1", "t1", "completed", DAY0 + 40);
    e1.execution_pr_url = Some("https://github.com/org/repo/pull/42".to_owned());
    let mut e1_rev = exec("e1_rev", "t1", "completed", DAY0 + 50);
    e1_rev.execution_pr_url = Some("https://github.com/org/repo/pull/42".to_owned());
    // A failed execution with a distinct PR URL still counts in distinct_prs, not executions_completed.
    let mut e_failed_pr = exec("e_failed", "t1", "failed", DAY0 + 60);
    e_failed_pr.execution_pr_url = Some("https://github.com/org/repo/pull/43".to_owned());

    let recs = UsageSeriesRecords {
        runs: vec![r_claude, r_codex, r_unmeasured_grok],
        finished_executions: vec![e1, e1_rev, e_failed_pr],
        tasks: vec![task("t1", "t1", None), task("t2", "t2", None), task("t3", "t3", None)],
    };
    let report = build_usage_series_report(&q, &recs, None);
    assert_eq!(report.groups, vec!["claude", "codex", "grok"]);
    assert_eq!(report.buckets.len(), 1);
    let cells = &report.buckets[0].cells;
    assert_eq!(cells.len(), 3);

    assert_eq!(cells[0].group, "claude");
    approx(cells[0].share_of_bucket_total_tokens, 0.75);
    assert_eq!(cells[0].executions_completed, 2);
    assert_eq!(cells[0].distinct_prs, 2);
    approx(cells[0].ratios.tokens_per_completed_execution, 1_500.0);
    approx(cells[0].ratios.tokens_per_pr, 1_500.0);

    assert_eq!(cells[1].group, "codex");
    approx(cells[1].share_of_bucket_total_tokens, 0.25);

    assert_eq!(cells[2].group, "grok");
    assert_eq!(
        cells[2].share_of_bucket_total_tokens, None,
        "an unmeasured group must not get share 0.0"
    );

    // Codex's gross input is normalised, so no caveat marks it as incomparable.
    assert!(
        report.coverage.by_caveat.iter().all(|c| c.code != "gross_input"),
        "no run carries a gross_input caveat"
    );

    // Filtering restricts runs, executions and tasks consistently.
    let filtered_q = UsageSeriesQuery {
        filters: vec![UsageFilter {
            dimension: UsageDimension::Driver,
            values: vec!["claude".to_owned()],
        }],
        ..q
    };
    let filtered = build_usage_series_report(&filtered_q, &recs, None);
    assert_eq!(filtered.groups, vec!["claude"]);
    approx(filtered.buckets[0].cells[0].share_of_bucket_total_tokens, 1.0);
}

// ── Coverage boundaries & notes ──────────────────────────────────────────

#[test]
fn coverage_emits_notes_for_every_boundary_and_pricing_gap() {
    // Window starts before BOTH completed_at migration and capture_start, and
    // more than 14 days before generated_at.
    let since = COMPLETED_AT_START - 2 * DAY;
    let until = DAY0 + 2 * DAY;
    let q = UsageSeriesQuery {
        bucket: Some(UsageBucketWidth::Day),
        group_by: Some(UsageDimension::Driver),
        ..series_query(since, until)
    };

    // Pre-capture run with NO recorded driver (NULL launch tuple).
    let mut pre = run("r_pre", "e_pre", "t_pre", COMPLETED_AT_START - DAY);
    pre.driver = RecordedDriver::Unknown;

    // Post-capture Grok run (recorded driver, unreported cache writes, no active_ms).
    // Missing cache writes do not make the run unpriceable.
    let mut grok = with_tokens(
        run("r_grok", "e_grok", "t_grok", DAY0 + 100),
        Some(500),
        Some(100),
        None,
        Some(200),
        None,
    );
    grok.driver = RecordedDriver::LaunchTuple("grok".into());
    grok.run_model = Some("grok-4.6-build".to_owned());

    // Post-capture Claude run with an unpriced model -> pricing gap.
    let mut unpriced = with_tokens(
        run("r_unpriced", "e_unpriced", "t_unpriced", DAY0 + 200),
        Some(100),
        Some(0),
        Some(0),
        Some(50),
        Some(1_000),
    );
    unpriced.driver = RecordedDriver::LaunchTuple("claude".into());
    unpriced.run_model = Some("<synthetic>".to_owned());

    let recs = UsageSeriesRecords {
        runs: vec![pre, grok, unpriced],
        finished_executions: Vec::new(),
        tasks: vec![
            task("t_pre", "t_pre", None),
            task("t_grok", "t_grok", None),
            task("t_unpriced", "t_unpriced", None),
        ],
    };
    let pricer = |model: &str, _tokens: PricedTokens| (model != "<synthetic>").then_some(1.0);
    let report = build_usage_series_report(&q, &recs, Some(&pricer));

    assert!(report.spans_capture_boundary);
    assert_eq!(
        report.coverage.data_from_epoch_s,
        Some(CAPTURE_START),
        "data_from_epoch_s clamps upward to capture_start_epoch_s"
    );
    assert_eq!(
        report.coverage.dimension_from_epoch_s,
        Some(DAY0 + 100),
        "dimension_from_epoch_s is the earliest fact carrying a recorded launch-tuple driver"
    );

    let note_codes: Vec<&str> = report.coverage.notes.iter().map(|n| n.code.as_str()).collect();
    assert!(note_codes.contains(&note::CAPTURE_STARTED), "{note_codes:?}");
    assert!(note_codes.contains(&note::RETENTION_BOUNDED), "{note_codes:?}");
    let retention = report
        .coverage
        .notes
        .iter()
        .find(|n| n.code == note::RETENTION_BOUNDED)
        .unwrap();
    assert!(
        retention.detail.contains("never-started")
            && retention.detail.contains("per-work-item floor")
            && retention.detail.contains("worker run"),
        "{}",
        retention.detail
    );
    assert!(note_codes.contains(&note::ACTIVE_TIME_MISSING), "{note_codes:?}");
    assert!(note_codes.contains(&note::PRICING_GAPS), "{note_codes:?}");

    // Two `dimension_started` notes: one for the `completed_at` migration boundary
    // and one for the `driver` grouping boundary.
    let dim_notes: Vec<_> = report
        .coverage
        .notes
        .iter()
        .filter(|n| n.code == note::DIMENSION_STARTED)
        .collect();
    assert_eq!(
        dim_notes.len(),
        2,
        "expected completed_at + driver notes: {dim_notes:?}"
    );
    assert!(
        dim_notes.iter().any(|n| n.epoch_s == Some(COMPLETED_AT_START)),
        "completed_at migration boundary must be stamped: {dim_notes:?}"
    );
    assert!(
        dim_notes.iter().any(|n| n.epoch_s == Some(DAY0 + 100)),
        "grouped dimension boundary must be stamped: {dim_notes:?}"
    );
    assert_eq!(report.pricing_gaps, vec!["<synthetic>"]);
}

#[test]
fn reasoning_grouping_stamps_the_launch_tuple_migration() {
    const REASONING_START: i64 = 1_798_761_600;
    let legacy = with_tokens(
        run("r_old", "e_old", "t1", DAY0),
        Some(100),
        Some(50),
        Some(10),
        Some(20),
        Some(60_000),
    );
    let mut launched = with_tokens(
        run("r_new", "e_new", "t1", DAY0 + DAY),
        Some(100),
        Some(50),
        Some(10),
        Some(20),
        Some(60_000),
    );
    launched.execution_reasoning = Some("investigation".into());
    let mut task_record = task("t1", "t1", None);
    task_record.reasoning = Some("standard".into());
    let q = UsageSeriesQuery {
        bucket: Some(UsageBucketWidth::Day),
        group_by: Some(UsageDimension::Reasoning),
        reasoning_start_epoch_s: REASONING_START,
        ..series_query(DAY0, DAY0 + 5 * DAY)
    };
    let recs = UsageSeriesRecords {
        runs: vec![legacy, launched],
        finished_executions: Vec::new(),
        tasks: vec![task_record],
    };

    let report = build_usage_series_report(&q, &recs, None);

    assert_eq!(report.coverage.dimension_from_epoch_s, Some(DAY0 + DAY));
    let notes: Vec<_> = report
        .coverage
        .notes
        .iter()
        .filter(|note| note.code == note::DIMENSION_STARTED)
        .collect();
    assert_eq!(notes.len(), 1, "expected only the reasoning migration note: {notes:?}");
    assert_eq!(notes[0].epoch_s, Some(REASONING_START));
    assert!(
        notes[0].detail.starts_with("grouped by reasoning:"),
        "{}",
        notes[0].detail
    );
}

#[test]
fn recent_window_with_complete_dimension_emits_no_spurious_boundary_notes() {
    let q = UsageSeriesQuery {
        bucket: Some(UsageBucketWidth::Day),
        group_by: Some(UsageDimension::Driver),
        ..series_query(DAY0, DAY0 + 5 * DAY)
    };
    let r = with_tokens(
        run("r1", "e1", "t1", DAY0 + DAY),
        Some(100),
        Some(50),
        Some(10),
        Some(20),
        Some(60_000),
    );
    let recs = UsageSeriesRecords {
        runs: vec![r],
        finished_executions: Vec::new(),
        tasks: vec![task("t1", "t1", None)],
    };
    let report = build_usage_series_report(&q, &recs, None);
    assert!(!report.spans_capture_boundary);
    assert_eq!(report.coverage.data_from_epoch_s, Some(DAY0 + DAY));
    assert_eq!(report.coverage.dimension_from_epoch_s, Some(DAY0 + DAY));
    assert!(
        report.coverage.notes.is_empty(),
        "unexpected boundary notes on a clean recent window: {:?}",
        report.coverage.notes
    );
}

#[test]
fn grouping_by_dimension_without_recording_era_never_reports_a_boundary() {
    let q = UsageSeriesQuery {
        bucket: Some(UsageBucketWidth::Day),
        group_by: Some(UsageDimension::Product),
        ..series_query(DAY0, DAY0 + 5 * DAY)
    };
    // The earliest fact is a taskless run (no product, permanently), followed
    // by an ordinary task run that has a product.
    let early = with_tokens(
        run("r_answer", "e_answer", "comment_1", DAY0),
        Some(10),
        Some(5),
        Some(0),
        Some(0),
        Some(1_000),
    );
    let later = with_tokens(
        run("r_task", "e_task", "t1", DAY0 + 2 * DAY),
        Some(100),
        Some(50),
        Some(10),
        Some(20),
        Some(60_000),
    );
    let recs = UsageSeriesRecords {
        runs: vec![early, later],
        finished_executions: Vec::new(),
        tasks: vec![task("t1", "t1", None)],
    };
    let report = build_usage_series_report(&q, &recs, None);
    assert_eq!(report.coverage.dimension_from_epoch_s, None);
    assert!(
        report.coverage.notes.iter().all(|n| n.code != note::DIMENSION_STARTED),
        "unexpected dimension_started note: {:?}",
        report.coverage.notes
    );
}

// ── Bucket coarsening at the cell cap ────────────────────────────────────

#[test]
fn exceeding_cell_cap_coarsens_bucket_width_and_preserves_every_token() {
    // 10 hours across 3 drivers = 30 cells at Hour. With cell_cap = 10, Hour
    // (30 cells) coarsens to Day (3 cells <= 10) without dropping any runs.
    let mut runs = Vec::new();
    let drivers = ["claude", "codex", "grok"];
    for hour in 0..10 {
        for (d_idx, driver) in drivers.iter().enumerate() {
            let id = format!("r_{hour}_{d_idx}");
            let mut r = with_tokens(
                run(&id, &id, "t1", DAY0 + hour * HOUR + d_idx as i64),
                Some(100),
                Some(0),
                Some(0),
                Some(0),
                Some(60_000),
            );
            r.driver = RecordedDriver::LaunchTuple((*driver).to_owned());
            runs.push(r);
        }
    }
    let q = UsageSeriesQuery {
        bucket: Some(UsageBucketWidth::Hour),
        group_by: Some(UsageDimension::Driver),
        cell_cap: 10,
        ..series_query(DAY0, DAY0 + DAY)
    };
    let recs = UsageSeriesRecords {
        runs,
        finished_executions: Vec::new(),
        tasks: vec![task("t1", "t1", None)],
    };
    let report = build_usage_series_report(&q, &recs, None);
    assert_eq!(report.bucket_width, UsageBucketWidth::Day);
    assert_eq!(report.bucket_secs, UsageBucketWidth::Day.bucket_secs());
    assert_eq!(report.buckets.len(), 1);
    assert_eq!(report.buckets[0].cells.len(), 3);
    let total_tokens: i64 = report.buckets[0].cells.iter().map(|c| c.measurement.total_tokens).sum();
    assert_eq!(total_tokens, 30 * 100, "coarsening must preserve every run's tokens");
    let coarsen_note = report
        .coverage
        .notes
        .iter()
        .find(|n| n.code == note::BUCKET_COARSENED)
        .expect("coarsening must emit a bucket_coarsened note");
    assert!(
        coarsen_note.detail.contains("hour") && coarsen_note.detail.contains("day"),
        "{}",
        coarsen_note.detail
    );

    // Multi-step coarsening: 40 days across 1 group = 40 cells at Day;
    // cap = 5 coarsens Day (40) -> Week (7) -> Month (2 <= 5).
    let multi_runs: Vec<_> = (0..40)
        .map(|day| {
            let id = format!("d_{day}");
            with_tokens(
                run(&id, &id, "t1", DAY0 + day * DAY + 10),
                Some(50),
                Some(0),
                Some(0),
                Some(0),
                Some(60_000),
            )
        })
        .collect();
    let multi_q = UsageSeriesQuery {
        bucket: Some(UsageBucketWidth::Day),
        cell_cap: 5,
        ..series_query(DAY0, DAY0 + 45 * DAY)
    };
    let multi = build_usage_series_report(
        &multi_q,
        &UsageSeriesRecords {
            runs: multi_runs,
            finished_executions: Vec::new(),
            tasks: vec![task("t1", "t1", None)],
        },
        None,
    );
    assert_eq!(multi.bucket_width, UsageBucketWidth::Month);
    assert_eq!(multi.bucket_secs, UsageBucketWidth::Month.bucket_secs());
    let multi_tokens: i64 = multi
        .buckets
        .iter()
        .flat_map(|b| b.cells.iter())
        .map(|c| c.measurement.total_tokens)
        .sum();
    assert_eq!(multi_tokens, 40 * 50);
    assert!(
        multi
            .coverage
            .notes
            .iter()
            .any(|n| n.code == note::BUCKET_COARSENED && n.detail.contains("month"))
    );
}

#[test]
fn explicit_month_request_over_cap_keeps_every_fact_and_notes_the_overage() {
    // 6 groups × 2 UTC calendar months (Sep 22 and Oct 1 of 2026) = 12 cells.
    // cell_cap 10 cannot coarsen past Month, so the grid is returned with a note.
    let mut runs = Vec::new();
    for (g, driver) in ["d0", "d1", "d2", "d3", "d4", "d5"].iter().enumerate() {
        for (offset, day) in [0_i64, 9].iter().enumerate() {
            let mut r = with_tokens(
                run(
                    &format!("r{g}_{offset}"),
                    &format!("e{g}_{offset}"),
                    "t1",
                    DAY0 + day * DAY + g as i64,
                ),
                Some(10),
                Some(0),
                Some(0),
                Some(0),
                Some(1_000),
            );
            r.driver = RecordedDriver::LaunchTuple((*driver).to_owned());
            runs.push(r);
        }
    }
    let q = UsageSeriesQuery {
        bucket: Some(UsageBucketWidth::Month),
        group_by: Some(UsageDimension::Driver),
        cell_cap: 10,
        ..series_query(DAY0, DAY0 + 40 * DAY)
    };
    let report = build_usage_series_report(
        &q,
        &UsageSeriesRecords {
            runs,
            finished_executions: Vec::new(),
            tasks: vec![task("t1", "t1", None)],
        },
        None,
    );
    assert_eq!(report.bucket_width, UsageBucketWidth::Month);
    assert_eq!(report.bucket_secs, UsageBucketWidth::Month.bucket_secs());
    let cells: usize = report.buckets.iter().map(|b| b.cells.len()).sum();
    assert_eq!(cells, 12);
    let tokens: i64 = report
        .buckets
        .iter()
        .flat_map(|b| b.cells.iter())
        .map(|c| c.measurement.total_tokens)
        .sum();
    assert_eq!(tokens, 12 * 10);
    assert!(
        report
            .coverage
            .notes
            .iter()
            .any(|n| n.code == note::CELL_CAP_EXCEEDED && n.detail.contains("12") && n.detail.contains("10")),
        "{:?}",
        report.coverage.notes
    );
    assert!(
        report.coverage.notes.iter().all(|n| n.code != note::BUCKET_COARSENED),
        "an explicit month request must not claim coarsening stayed within the cap: {:?}",
        report.coverage.notes
    );
}

#[test]
fn coarsening_into_month_that_still_exceeds_cap_notes_the_overage() {
    // 40 day-buckets × 6 groups coarsens Day → Week → Month (2 calendar months
    // × 6 groups = 12 cells) against cell_cap 10.
    let mut runs = Vec::new();
    for day in 0..40 {
        for (g, driver) in ["d0", "d1", "d2", "d3", "d4", "d5"].iter().enumerate() {
            let mut r = with_tokens(
                run(
                    &format!("d{day}_{g}"),
                    &format!("e{day}_{g}"),
                    "t1",
                    DAY0 + day * DAY + g as i64,
                ),
                Some(5),
                Some(0),
                Some(0),
                Some(0),
                Some(1_000),
            );
            r.driver = RecordedDriver::LaunchTuple((*driver).to_owned());
            runs.push(r);
        }
    }
    let q = UsageSeriesQuery {
        bucket: Some(UsageBucketWidth::Day),
        group_by: Some(UsageDimension::Driver),
        cell_cap: 10,
        ..series_query(DAY0, DAY0 + 45 * DAY)
    };
    let report = build_usage_series_report(
        &q,
        &UsageSeriesRecords {
            runs,
            finished_executions: Vec::new(),
            tasks: vec![task("t1", "t1", None)],
        },
        None,
    );
    assert_eq!(report.bucket_width, UsageBucketWidth::Month);
    assert_eq!(report.bucket_secs, UsageBucketWidth::Month.bucket_secs());
    let tokens: i64 = report
        .buckets
        .iter()
        .flat_map(|b| b.cells.iter())
        .map(|c| c.measurement.total_tokens)
        .sum();
    assert_eq!(tokens, 40 * 6 * 5);
    let coarsen = report
        .coverage
        .notes
        .iter()
        .find(|n| n.code == note::BUCKET_COARSENED)
        .expect("coarsening note");
    assert!(
        coarsen.detail.contains("month") && coarsen.detail.contains("above the 10 cell cap"),
        "{}",
        coarsen.detail
    );
    assert!(
        report.coverage.notes.iter().any(|n| n.code == note::CELL_CAP_EXCEEDED),
        "{:?}",
        report.coverage.notes
    );
}

// ── Validation & JSON round-trip ─────────────────────────────────────────

#[test]
fn query_validation_and_report_json_round_trip() {
    let reversed = series_query(DAY0, DAY0);
    assert!(reversed.validate().is_err());

    let zero_cap = UsageSeriesQuery {
        cell_cap: 0,
        ..series_query(DAY0, DAY0 + DAY)
    };
    assert!(zero_cap.validate().is_err());

    let q = series_query(DAY0, DAY0 + DAY);
    q.validate().unwrap();
    let r = with_tokens(
        run("r1", "e1", "t1", DAY0 + 100),
        Some(10),
        Some(20),
        Some(30),
        Some(40),
        Some(1_000),
    );
    let report = build_usage_series_report(
        &q,
        &UsageSeriesRecords {
            runs: vec![r],
            finished_executions: vec![exec("e1", "t1", "completed", DAY0 + 200)],
            tasks: vec![task("t1", "t1", Some(DAY0 + 300))],
        },
        None,
    );
    let json = serde_json::to_value(&report).unwrap();
    let decoded: TokenUsageSeriesReport = serde_json::from_value(json).unwrap();
    assert_eq!(decoded, report);
}

#[test]
fn in_window_execution_with_pre_window_run_groups_and_filters_by_observed_model() {
    let since = DAY0 + 2 * DAY;
    let until = DAY0 + 3 * DAY;
    let q = UsageSeriesQuery {
        bucket: Some(UsageBucketWidth::Day),
        group_by: Some(UsageDimension::Model),
        filters: vec![
            UsageFilter {
                dimension: UsageDimension::Model,
                values: vec!["claude-sonnet-4".to_owned()],
            },
            UsageFilter {
                dimension: UsageDimension::Coverage,
                values: vec!["measured".to_owned()],
            },
        ],
        ..series_query(since, until)
    };
    let mut r = with_tokens(
        run("r_old", "e1", "t1", DAY0 + 100),
        Some(400),
        Some(100),
        Some(0),
        Some(0),
        Some(60_000),
    );
    r.run_model = Some("claude-sonnet-4".to_owned());
    let mut e = exec("e1", "t1", "completed", since + 200);
    e.execution_model = Some("opus".to_owned());
    let recs = UsageSeriesRecords {
        runs: vec![r],
        finished_executions: vec![e],
        tasks: vec![task("t1", "t1", None)],
    };
    let report = build_usage_series_report(&q, &recs, None);
    assert_eq!(report.groups, vec!["claude-sonnet-4"]);
    assert_eq!(report.buckets.len(), 1);
    assert_eq!(report.buckets[0].start_epoch_s, since);
    let cell = &report.buckets[0].cells[0];
    assert_eq!(cell.executions_completed, 1);
    assert_eq!(
        cell.measurement.runs_total, 0,
        "the pre-window run must not enter bucket measurement"
    );
    assert!(
        report.coverage.notes.iter().all(|n| n.code != note::DIMENSION_STARTED),
        "observed model/coverage from the pre-window run must not look unrecorded: {:?}",
        report.coverage.notes
    );
}

#[test]
fn orphan_revision_completed_in_window_is_not_counted_as_a_chain_root() {
    let q = UsageSeriesQuery {
        bucket: Some(UsageBucketWidth::Day),
        ..series_query(DAY0, DAY0 + 2 * DAY)
    };
    let mut orphan = task("orphan", "orphan", Some(DAY0 + 100));
    orphan.kind = "revision".to_owned();
    let r = with_tokens(
        run("r_orphan", "e_orphan", "orphan", DAY0 + 50),
        Some(80),
        Some(20),
        Some(0),
        Some(0),
        Some(1_000),
    );
    let report = build_usage_series_report(
        &q,
        &UsageSeriesRecords {
            runs: vec![r],
            finished_executions: Vec::new(),
            tasks: vec![orphan],
        },
        None,
    );
    let cell = &report.buckets[0].cells[0];
    assert_eq!(cell.measurement.total_tokens, 100);
    assert_eq!(
        cell.tasks_completed, 0,
        "an orphan revision must not count as a completed chain-root task"
    );
    assert_eq!(cell.tasks_completed_cost.runs_total, 0);
}

#[test]
fn coordinator_runs_appear_as_their_own_series_and_unknown_when_unmeasured() {
    let q = UsageSeriesQuery {
        bucket: Some(UsageBucketWidth::Day),
        group_by: Some(UsageDimension::ExecutionKind),
        ..series_query(DAY0, DAY0 + 2 * DAY)
    };
    let worker = with_tokens(
        run("r_worker", "e_worker", "t1", DAY0 + 100),
        Some(100),
        Some(50),
        Some(0),
        Some(0),
        Some(1_000),
    );
    let mut coord = with_tokens(
        run("coord_run_1", "coord_sess_1", "coordinator:1", DAY0 + 200),
        Some(400),
        Some(100),
        Some(50),
        Some(450),
        Some(2_000),
    );
    coord.execution_kind = boss_protocol::COORDINATOR_USAGE_KIND.into();
    let mut coord_unmeasured = run("coord_run_2", "coord_sess_2", "coordinator:2", DAY0 + DAY + 200);
    coord_unmeasured.execution_kind = boss_protocol::COORDINATOR_USAGE_KIND.into();
    coord_unmeasured.usage_unavailable = Some("Coordinator transcript unreadable".into());

    let report = build_usage_series_report(
        &q,
        &UsageSeriesRecords {
            runs: vec![worker, coord, coord_unmeasured],
            finished_executions: Vec::new(),
            tasks: vec![task("t1", "t1", None)],
        },
        None,
    );
    assert_eq!(
        report
            .group_labels
            .get(boss_protocol::COORDINATOR_USAGE_KIND)
            .map(String::as_str),
        Some("Coordinator")
    );
    assert!(report.groups.iter().any(|g| g == boss_protocol::COORDINATOR_USAGE_KIND));
    assert_eq!(report.buckets.len(), 2);

    let day0_coord = report.buckets[0]
        .cells
        .iter()
        .find(|c| c.group == boss_protocol::COORDINATOR_USAGE_KIND)
        .expect("day 0 coordinator cell");
    assert_eq!(day0_coord.measurement.total_tokens, 1_000);
    assert_eq!(day0_coord.measurement.runs_measured, 1);
    assert_eq!(
        day0_coord.ratios.tokens_per_run, None,
        "a coordinator hour slice is not a run"
    );

    let day1_coord = report.buckets[1]
        .cells
        .iter()
        .find(|c| c.group == boss_protocol::COORDINATOR_USAGE_KIND)
        .expect("day 1 unmeasured coordinator cell");
    assert_eq!(day1_coord.measurement.runs_measured, 0);
    assert_eq!(day1_coord.measurement.runs_unmeasured, 1);
    assert_eq!(day1_coord.measurement.input_tokens, None);
    assert_eq!(day1_coord.ratios.tokens_per_run, None);
}

#[test]
fn an_event_only_coordinator_slice_does_not_make_a_series_cell_unmeasured() {
    let q = UsageSeriesQuery {
        bucket: Some(UsageBucketWidth::Day),
        group_by: Some(UsageDimension::ExecutionKind),
        ..series_query(DAY0, DAY0 + 2 * DAY)
    };
    let mut coord = with_tokens(
        run("coord_run_1", "coord_sess_1", "coordinator:1", DAY0 + 200),
        Some(400),
        Some(100),
        Some(50),
        Some(450),
        Some(2_000),
    );
    coord.execution_kind = boss_protocol::COORDINATOR_USAGE_KIND.into();
    let mut event_only = run("coord_event", "coord_sess_1", "coordinator:1", DAY0 + DAY + 200);
    event_only.execution_kind = boss_protocol::COORDINATOR_USAGE_KIND.into();
    event_only.compactions = Some(1);
    event_only.inbound_turns = Some(0);

    let report = build_usage_series_report(
        &q,
        &UsageSeriesRecords {
            runs: vec![coord, event_only],
            finished_executions: Vec::new(),
            tasks: Vec::new(),
        },
        None,
    );
    assert_eq!(
        report.buckets.len(),
        1,
        "the event-only hour does not open a token cell"
    );
    let day0_coord = &report.buckets[0].cells[0];
    assert_eq!(day0_coord.measurement.total_tokens, 1_000);
    assert_eq!(day0_coord.measurement.runs_unmeasured, 0);
    assert_eq!(day0_coord.measurement.runs_measured, 1);
}

#[test]
fn completed_task_cost_excludes_event_only_coordinator_slices() {
    let q = series_query(DAY0, DAY0 + DAY);
    let worker = with_tokens(
        run("worker", "exec", "root", DAY0 + 100),
        Some(100),
        Some(10),
        Some(0),
        Some(0),
        None,
    );
    let mut event = run("event", "coord", "root", DAY0 + 200);
    event.execution_kind = boss_protocol::COORDINATOR_USAGE_KIND.into();
    event.inbound_turns = Some(1);
    let report = build_usage_series_report(
        &q,
        &UsageSeriesRecords {
            runs: vec![worker, event],
            tasks: vec![task("root", "root", Some(DAY0 + 300))],
            finished_executions: Vec::new(),
        },
        None,
    );
    let cell = &report.buckets[0].cells[0];
    assert_eq!(cell.tasks_completed, 1);
    assert_eq!(cell.tasks_completed_cost.runs_total, 1);
    assert_eq!(cell.tasks_completed_cost.runs_unmeasured, 0);
    assert_eq!(cell.tasks_completed_cost.total_tokens, 110);
}

#[test]
fn coordinator_hour_slices_stay_out_of_the_tokens_per_run_normalizer() {
    let q = UsageSeriesQuery {
        bucket: Some(UsageBucketWidth::Day),
        group_by: None,
        ..series_query(DAY0, DAY0 + DAY)
    };
    let worker = with_tokens(
        run("r_worker", "e_worker", "t1", DAY0 + 100),
        Some(100),
        Some(50),
        Some(0),
        Some(0),
        Some(1_000),
    );
    let mut coords = Vec::new();
    for hour in 0..3 {
        let mut coord = with_tokens(
            run(
                &format!("coord_run_{hour}"),
                "coord_sess_1",
                "coordinator:1",
                DAY0 + 200 + hour * 3_600,
            ),
            Some(400),
            Some(100),
            Some(50),
            Some(450),
            Some(2_000),
        );
        coord.execution_kind = boss_protocol::COORDINATOR_USAGE_KIND.into();
        coords.push(coord);
    }
    let mut runs = vec![worker];
    runs.extend(coords);
    let mut finished_exec = exec("e_worker", "t1", "completed", DAY0 + 500);
    finished_exec.execution_pr_url = Some("https://github.com/spinyfin/mono/pull/9999".to_owned());
    let report = build_usage_series_report(
        &q,
        &UsageSeriesRecords {
            runs,
            finished_executions: vec![finished_exec],
            tasks: vec![task("t1", "t1", None)],
        },
        None,
    );
    let cell = &report.buckets[0].cells[0];
    assert_eq!(
        cell.measurement.runs_measured, 4,
        "the totals still include the coordinator"
    );
    assert_eq!(cell.measurement.total_tokens, 150 + 3 * 1_000);
    assert_eq!(
        cell.ratios.tokens_per_run,
        Some(150.0),
        "per-run is over worker runs only"
    );
    assert_eq!(
        cell.ratios.tokens_per_completed_execution,
        Some(150.0),
        "per-completed-execution excludes coordinator slice tokens"
    );
    assert_eq!(
        cell.ratios.tokens_per_pr,
        Some(150.0),
        "per-PR excludes coordinator slice tokens"
    );
    assert!(
        report
            .coverage
            .notes
            .iter()
            .any(|n| n.code == note::COORDINATOR_HOUR_SLICES),
        "coordinator slices emit the COORDINATOR_HOUR_SLICES coverage note"
    );
    let coordinator_note = report
        .coverage
        .notes
        .iter()
        .find(|n| n.code == note::COORDINATOR_HOUR_SLICES)
        .unwrap();
    assert!(coordinator_note.detail.contains("hourly/model slices"));
    assert!(coordinator_note.detail.contains("worker work only"));
}

fn priced_run(id: &str, exec_id: &str, at: i64) -> UsageRunRecord {
    let mut record = with_tokens(run(id, exec_id, "t1", at), Some(100), Some(10), Some(0), Some(0), None);
    record.run_model = Some("claude-opus".to_owned());
    record
}

#[test]
fn usd_per_pr_uses_the_shared_distinct_pr_count_and_stays_empty_without_prs() {
    let q = UsageSeriesQuery {
        bucket: Some(UsageBucketWidth::Day),
        group_by: None,
        ..series_query(DAY0, DAY0 + 3 * DAY)
    };
    // Day 0: $1.00 per run, two runs, two executions sharing one PR plus one more PR -> 2 PRs.
    let mut e1 = exec("e1", "t1", "completed", DAY0 + 40);
    e1.execution_pr_url = Some("https://github.com/org/repo/pull/1".to_owned());
    let mut e2 = exec("e2", "t1", "completed", DAY0 + 50);
    e2.execution_pr_url = Some("https://github.com/org/repo/pull/1".to_owned());
    let mut e3 = exec("e3", "t1", "completed", DAY0 + 60);
    e3.execution_pr_url = Some("https://github.com/org/repo/pull/2".to_owned());
    // Day 1: priced run but no PR finishes -> no per-PR value.
    // Day 2: one PR, one priced and one unpriced run -> floor, still a per-PR value.
    let mut e4 = exec("e4", "t1", "completed", DAY0 + 2 * DAY + 40);
    e4.execution_pr_url = Some("https://github.com/org/repo/pull/3".to_owned());
    let mut unpriced = priced_run("r5", "e5", DAY0 + 2 * DAY + 20);
    unpriced.run_model = Some("<synthetic>".to_owned());
    let recs = UsageSeriesRecords {
        runs: vec![
            priced_run("r1", "e1", DAY0 + 10),
            priced_run("r2", "e2", DAY0 + 20),
            priced_run("r3", "e3", DAY0 + DAY + 10),
            priced_run("r4", "e4", DAY0 + 2 * DAY + 10),
            unpriced,
        ],
        finished_executions: vec![e1, e2, e3, e4],
        tasks: vec![task("t1", "t1", None)],
    };
    let pricer = |model: &str, _tokens: PricedTokens| (model != "<synthetic>").then_some(1.0);
    let report = build_usage_series_report(&q, &recs, Some(&pricer));
    let cells: Vec<_> = report.buckets.iter().map(|b| &b.cells[0]).collect();
    assert_eq!(cells.len(), 3);

    assert_eq!(cells[0].distinct_prs, 2);
    assert_eq!(cells[0].measurement.estimated_usd, Some(2.0));
    approx(cells[0].ratios.usd_per_pr, 1.0);

    assert_eq!(cells[1].distinct_prs, 0);
    assert_eq!(
        cells[1].ratios.usd_per_pr, None,
        "zero PRs is a gap, not $0 or a divide"
    );

    assert_eq!(cells[2].distinct_prs, 1);
    assert!(
        cells[2].measurement.estimated_usd_partial,
        "unpriced run keeps the floor flag"
    );
    approx(cells[2].ratios.usd_per_pr, 1.0);
}

#[test]
fn dollar_normalizers_share_token_denominators_and_restrict_active_time() {
    let mut active = priced_run("active", "e1", DAY0 + 10);
    active.agent_active_ms = Some(1_800_000);
    let missing_time = priced_run("missing", "e1", DAY0 + 20);
    let mut earlier = priced_run("earlier", "e1", DAY0 - DAY);
    earlier.agent_active_ms = None;
    let mut coordinator = priced_run("coord", "coordinator", DAY0 + 30);
    coordinator.execution_kind = boss_protocol::COORDINATOR_USAGE_KIND.into();
    coordinator.work_item_id = String::new();
    let mut finished = exec("e1", "t1", "completed", DAY0 + 60);
    finished.execution_pr_url = Some("https://github.com/org/repo/pull/1".into());
    let records = UsageSeriesRecords {
        runs: vec![active, missing_time, earlier, coordinator],
        finished_executions: vec![finished],
        tasks: vec![task("t1", "t1", Some(DAY0 + 60))],
    };
    let query = UsageSeriesQuery {
        bucket: Some(UsageBucketWidth::Day),
        ..series_query(DAY0, DAY0 + DAY)
    };
    let pricer = |_: &str, _: PricedTokens| Some(2.0);
    let report = build_usage_series_report(&query, &records, Some(&pricer));
    let cell = &report.buckets[0].cells[0];
    approx(cell.ratios.usd_per_run, 2.0);
    approx(cell.ratios.usd_per_completed_execution, 4.0);
    approx(cell.ratios.usd_per_active_hour, 4.0);
    approx(cell.ratios.usd_per_completed_task, 6.0);
    approx(cell.ratios.usd_per_pr, 6.0);
    assert_eq!(cell.measurement.estimated_usd, Some(6.0));
}

#[test]
fn dollar_normalizers_without_denominators_or_prices_are_gaps() {
    let mut unpriced = priced_run("r", "e", DAY0 + 10);
    unpriced.agent_active_ms = None;
    let records = UsageSeriesRecords {
        runs: vec![unpriced],
        finished_executions: vec![],
        tasks: vec![task("t1", "t1", None)],
    };
    let query = UsageSeriesQuery {
        bucket: Some(UsageBucketWidth::Day),
        ..series_query(DAY0, DAY0 + DAY)
    };
    let report = build_usage_series_report(&query, &records, None);
    let ratios = &report.buckets[0].cells[0].ratios;
    assert_eq!(ratios.usd_per_run, None);
    assert_eq!(ratios.usd_per_completed_execution, None);
    assert_eq!(ratios.usd_per_active_hour, None);
    assert_eq!(ratios.usd_per_completed_task, None);
    assert_eq!(ratios.usd_per_pr, None);
}

#[test]
fn local_days_bucket_every_fact_across_midnight_and_dst() {
    use chrono::DateTime;
    let ts = |s: &str| DateTime::parse_from_rfc3339(s).unwrap().timestamp();
    // Each pair straddles local midnight, including the spring/fall DST day.
    for (evening, midnight, start) in [
        ("2026-12-12T05:30:00Z", "2026-12-12T06:00:00Z", "2026-12-11T06:00:00Z"),
        ("2026-03-09T04:30:00Z", "2026-03-09T05:00:00Z", "2026-03-08T06:00:00Z"),
        ("2026-11-02T05:30:00Z", "2026-11-02T06:00:00Z", "2026-11-01T05:00:00Z"),
    ] {
        let start = ts(start);
        let evening = ts(evening);
        let midnight = ts(midnight);
        let query = UsageSeriesQuery {
            time_zone: Some("America/Chicago".into()),
            bucket: Some(UsageBucketWidth::Day),
            ..series_query(start, midnight + 1)
        };
        let mut execution = exec("e", "t", "completed", evening);
        execution.execution_pr_url = Some("https://github.com/example/repo/pull/1".into());
        let records = UsageSeriesRecords {
            runs: vec![with_tokens(
                run("r", "e", "t", evening),
                Some(100),
                Some(50),
                Some(0),
                Some(0),
                None,
            )],
            finished_executions: vec![execution, exec("next", "t", "completed", midnight)],
            tasks: vec![task("t", "t", Some(evening))],
        };
        let report = build_usage_series_report(&query, &records, None);
        assert_eq!(report.buckets[0].start_epoch_s, start);
        assert_eq!(report.buckets[1].start_epoch_s, midnight);
        let cell = &report.buckets[0].cells[0];
        assert_eq!(cell.measurement.total_tokens, 150);
        assert_eq!(cell.distinct_prs, 1);
        assert_eq!(cell.executions_completed, 1);
        assert_eq!(cell.tasks_completed, 1);
    }
}

#[test]
fn coverage_names_the_models_a_usd_estimate_leaves_out() {
    let on_model = |id: &str, model: &str, input: i64| {
        let mut rec = with_tokens(
            run(id, id, "t1", DAY0 + 10),
            Some(input),
            Some(0),
            Some(0),
            Some(0),
            None,
        );
        rec.run_model = Some(model.into());
        rec
    };
    let records = UsageSeriesRecords {
        runs: vec![on_model("r1", "claude-priced", 900), on_model("r2", "claude-next", 100)],
        finished_executions: vec![],
        tasks: vec![task("t1", "t1", None)],
    };
    let pricer = |model: &str, _: PricedTokens| (model == "claude-priced").then_some(1.0);
    let report = build_usage_series_report(&series_query(DAY0, DAY0 + DAY), &records, Some(&pricer));

    let unpriced = &report.coverage.by_driver[0].unpriced_models;
    assert_eq!(unpriced.len(), 1);
    assert_eq!(unpriced[0].model.as_deref(), Some("claude-next"));
    assert_eq!((unpriced[0].runs, unpriced[0].tokens), (1, 100));
    approx(unpriced[0].token_share, 0.1);
    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(
        json["coverage"]["by_driver"][0]["unpriced_models"][0]["model"],
        "claude-next"
    );

    let without_usd = build_usage_series_report(&series_query(DAY0, DAY0 + DAY), &records, None);
    assert!(without_usd.coverage.by_driver.is_empty());
}
