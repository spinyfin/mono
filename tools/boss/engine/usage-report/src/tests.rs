//! Each test pins one rule the usage builders enforce, over plain records.

use boss_protocol::{
    DriverSource, InputConvention, RunCoverage, SpendClass, TaskUsageNode, TokenUsageRowsReport, UsageDimension,
    UsageFilter,
};

use super::*;

const CAPTURE_START: i64 = 1_785_144_180;
const BASE_EPOCH_S: i64 = 1_790_000_000;
const DAY: i64 = 86_400;
const RETENTION: i64 = 14 * DAY;

fn query(since: i64, until: i64) -> UsageRowsQuery {
    UsageRowsQuery::builder()
        .since_epoch_s(since)
        .until_epoch_s(until)
        .generated_at_epoch_s(until)
        .capture_start_epoch_s(CAPTURE_START)
        .retention_max_age_secs(RETENTION)
        .build()
}

fn window() -> UsageRowsQuery {
    query(BASE_EPOCH_S - 100, BASE_EPOCH_S + 100_000)
}

/// A completed Claude run with no recorded tokens, owned by `item`.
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

fn tokens(mut record: UsageRunRecord, input: i64, output: i64, cache_creation: i64, cache_read: i64) -> UsageRunRecord {
    record.input_tokens = Some(input);
    record.output_tokens = Some(output);
    record.cache_creation_tokens = Some(cache_creation);
    record.cache_read_tokens = Some(cache_read);
    record
}

fn with_driver(mut record: UsageRunRecord, driver: Option<&str>) -> UsageRunRecord {
    record.driver = driver.map_or(RecordedDriver::Unknown, |slug| {
        RecordedDriver::LaunchTuple(slug.to_owned())
    });
    record
}

fn with_resolved_driver(mut record: UsageRunRecord, driver: &str) -> UsageRunRecord {
    record.driver = RecordedDriver::Resolved(driver.to_owned());
    record
}

fn with_model(mut record: UsageRunRecord, model: &str) -> UsageRunRecord {
    record.run_model = Some(model.to_owned());
    record
}

fn task(id: &str, root: &str, runs_all_time: u32) -> UsageTaskRecord {
    UsageTaskRecord::builder()
        .task_id(id)
        .name(format!("task {id}"))
        .kind(if id == root { "task" } else { "revision" })
        .status("done")
        .product_id("prod_a")
        .product_name("Product A")
        .chain_root_id(root)
        .run_count_all_time(runs_all_time)
        .build()
}

fn records(runs: Vec<UsageRunRecord>, tasks: Vec<UsageTaskRecord>) -> UsageWindowRecords {
    UsageWindowRecords {
        runs,
        tasks,
        ..Default::default()
    }
}

fn run_codes(report: &TokenUsageRowsReport) -> Vec<Vec<String>> {
    fn collect(tasks: &[TaskUsageNode], out: &mut Vec<Vec<String>>) {
        for task in tasks {
            for execution in &task.executions {
                for run in &execution.runs {
                    out.push(run.caveats.iter().map(|c| c.code.clone()).collect());
                }
            }
            collect(&task.revisions, out);
        }
    }
    let mut out = Vec::new();
    collect(&report.tasks, &mut out);
    out
}

fn only_run(report: &TokenUsageRowsReport) -> &boss_protocol::RunUsageRow {
    &report.tasks[0].executions[0].runs[0]
}

fn build(query: &UsageRowsQuery, records: &UsageWindowRecords) -> TokenUsageRowsReport {
    build_usage_rows_report(query, records, None)
}

fn flat_pricer(_model: &str, _tokens: PricedTokens) -> Option<f64> {
    Some(2.0)
}

fn priced_only_claude(model: &str, _tokens: PricedTokens) -> Option<f64> {
    model.starts_with("claude").then_some(1.5)
}

// ── NULL is never zero ────────────────────────────────────────────────────

#[test]
fn an_unmeasured_run_is_excluded_from_every_sum_and_never_read_as_zero() {
    let report = build(
        &window(),
        &records(
            vec![
                tokens(run("r1", "e1", "t1", BASE_EPOCH_S), 100, 50, 10, 5),
                run("r2", "e1", "t1", BASE_EPOCH_S + 1),
            ],
            vec![task("t1", "t1", 2)],
        ),
    );
    let overall = &report.overall;
    assert_eq!(
        (overall.runs_total, overall.runs_measured, overall.runs_unmeasured),
        (2, 1, 1)
    );
    assert_eq!(overall.runs_zero, 0);
    assert_eq!(overall.total_tokens, 165);
    assert_eq!(overall.input_tokens, Some(100));
    assert!(!overall.tokens_partial);

    let runs = &report.tasks[0].executions[0].runs;
    let unmeasured = runs.iter().find(|r| r.run_id == "r2").unwrap();
    assert_eq!(unmeasured.coverage, RunCoverage::Unmeasured);
    assert_eq!(
        unmeasured.tokens, None,
        "an unmeasured run carries no token classes at all"
    );
    assert_eq!(unmeasured.total_tokens, None, "and no total: unknown, never zero");
    assert_eq!(report.coverage.runs_unmeasured, 1);
    assert_eq!(report.coverage.runs_complete, 1);
}

#[test]
fn a_window_of_only_unmeasured_runs_reports_unknown_classes_not_zero() {
    let report = build(
        &window(),
        &records(vec![run("r1", "e1", "t1", BASE_EPOCH_S)], vec![task("t1", "t1", 1)]),
    );
    let overall = &report.overall;
    assert_eq!(overall.runs_measured, 0);
    assert_eq!(overall.input_tokens, None);
    assert_eq!(overall.output_tokens, None);
    assert_eq!(overall.cache_creation_tokens, None);
    assert_eq!(overall.cache_read_tokens, None);
}

#[test]
fn a_missing_class_stays_unknown_and_makes_the_run_partial() {
    // Grok and Antigravity never report cache creation: the other classes are
    // present, that one is NULL.
    let mut partial = with_driver(run("r1", "e1", "t1", BASE_EPOCH_S), Some("grok"));
    partial.input_tokens = Some(2_486);
    partial.output_tokens = Some(115);
    partial.cache_read_tokens = Some(24_576);
    let report = build(&window(), &records(vec![partial], vec![task("t1", "t1", 1)]));

    let row = only_run(&report);
    assert_eq!(row.coverage, RunCoverage::Partial);
    assert_eq!(
        row.total_tokens,
        Some(2_486 + 115 + 24_576),
        "the known classes only, a floor"
    );
    let classes = row.tokens.as_ref().expect("a partial run is measured");
    assert_eq!(classes.input, Some(2_486));
    assert_eq!(classes.cache_creation, None, "the unreported class is NULL, not 0");
    assert_eq!(classes.cache_read, Some(24_576));

    let overall = &report.overall;
    assert_eq!(overall.cache_creation_tokens, None);
    assert_eq!(overall.input_tokens, Some(2_486));
    assert!(overall.tokens_partial, "known classes are a floor");
    assert_eq!(overall.total_tokens, 2_486 + 115 + 24_576);
    assert_eq!((report.coverage.runs_partial, report.coverage.runs_complete), (1, 0));
}

#[test]
fn per_class_nulls_never_collapse_into_zero_in_a_mixed_set() {
    let mut output_only = run("r2", "e1", "t1", BASE_EPOCH_S + 1);
    output_only.output_tokens = Some(7);
    let report = build(
        &window(),
        &records(
            vec![tokens(run("r1", "e1", "t1", BASE_EPOCH_S), 10, 20, 30, 40), output_only],
            vec![task("t1", "t1", 2)],
        ),
    );
    let overall = &report.overall;
    // Output is known on both runs; every other class is unknown on one.
    assert_eq!(overall.output_tokens, Some(27));
    assert_eq!(overall.input_tokens, None);
    assert_eq!(overall.cache_creation_tokens, None);
    assert_eq!(overall.cache_read_tokens, None);
    assert!(overall.tokens_partial);
    assert_eq!(overall.runs_measured, 2);
}

#[test]
fn only_a_fully_recorded_zero_counts_as_zero() {
    let mut input_zero_only = run("r2", "e1", "t1", BASE_EPOCH_S + 1);
    input_zero_only.input_tokens = Some(0);
    let report = build(
        &window(),
        &records(
            vec![tokens(run("r1", "e1", "t1", BASE_EPOCH_S), 0, 0, 0, 0), input_zero_only],
            vec![task("t1", "t1", 2)],
        ),
    );
    let runs = &report.tasks[0].executions[0].runs;
    assert_eq!(runs[0].coverage, RunCoverage::Zero);
    assert_eq!(runs[0].tokens.as_ref().unwrap().input, Some(0));
    assert_eq!(
        runs[1].coverage,
        RunCoverage::Partial,
        "one recorded zero among NULLs is not a zero run"
    );
    assert_eq!(report.overall.runs_zero, 1);
}

// ── Totals ────────────────────────────────────────────────────────────────

fn mixed_records() -> UsageWindowRecords {
    let codex = with_driver(
        tokens(run("r3", "e3", "t2", BASE_EPOCH_S + 3), 500, 60, 0, 400),
        Some("codex"),
    );
    let mut review = tokens(run("r5", "e5", "comment_1", BASE_EPOCH_S + 5), 9, 9, 0, 0);
    review.execution_kind = "answer_agent".into();
    records(
        vec![
            with_model(
                tokens(run("r1", "e1", "t1", BASE_EPOCH_S), 100, 10, 5, 50),
                "claude-opus",
            ),
            with_model(
                tokens(run("r2", "e2", "rev1", BASE_EPOCH_S + 1), 40, 4, 2, 20),
                "claude-opus",
            ),
            codex,
            run("r4", "e4", "rev2", BASE_EPOCH_S + 4),
            review,
        ],
        vec![
            task("t1", "t1", 1),
            task("rev1", "t1", 1),
            task("rev2", "t1", 1),
            task("t2", "t2", 1),
        ],
    )
}

fn sum_direct(tasks: &[TaskUsageNode]) -> (i64, u32) {
    tasks.iter().fold((0, 0), |(tokens, runs), node| {
        let (child_tokens, child_runs) = sum_direct(&node.revisions);
        (
            tokens + node.direct.total_tokens + child_tokens,
            runs + node.direct.runs_total + child_runs,
        )
    })
}

#[test]
fn overall_is_the_sum_of_direct_over_tasks_and_taskless_never_inclusive() {
    let report = build(&window(), &mixed_records());
    let taskless_tokens: i64 = report.taskless.iter().map(|e| e.measurement.total_tokens).sum();
    let taskless_runs: u32 = report.taskless.iter().map(|e| e.measurement.runs_total).sum();
    let (task_tokens, task_runs) = sum_direct(&report.tasks);

    assert_eq!(report.overall.total_tokens, task_tokens + taskless_tokens);
    assert_eq!(report.overall.runs_total, task_runs + taskless_runs);
    assert_eq!(report.overall.runs_total, 5);

    assert_eq!(
        report.overall.total_tokens,
        791 + 18,
        "direct of 4 task runs plus the taskless run, the Codex run's 400 cached tokens counted once"
    );
}

#[test]
fn group_sums_equal_overall_at_each_level() {
    let mut query = window();
    query.group_by = vec![UsageDimension::Driver, UsageDimension::ExecutionKind];
    let report = build(&query, &mixed_records());

    assert!(
        report.tasks.is_empty() && report.taskless.is_empty(),
        "a grouped reply carries trees only in groups"
    );
    let outer_tokens: i64 = report.groups.iter().map(|g| g.measurement.total_tokens).sum();
    let outer_runs: u32 = report.groups.iter().map(|g| g.measurement.runs_total).sum();
    assert_eq!(outer_tokens, report.overall.total_tokens);
    assert_eq!(outer_runs, report.overall.runs_total);

    for group in &report.groups {
        let inner_tokens: i64 = group.subgroups.iter().map(|g| g.measurement.total_tokens).sum();
        let inner_runs: u32 = group.subgroups.iter().map(|g| g.measurement.runs_total).sum();
        assert_eq!(inner_tokens, group.measurement.total_tokens, "{:?}", group.key);
        assert_eq!(inner_runs, group.measurement.runs_total, "{:?}", group.key);
        assert!(group.tasks.is_empty(), "a non-leaf group holds subgroups, not a tree");
        for sub in &group.subgroups {
            assert_eq!(sub.key.len(), 2, "a subgroup's key is the full path");
            let (tree_tokens, tree_runs) = sum_direct(&sub.tasks);
            let taskless: i64 = sub.taskless.iter().map(|e| e.measurement.total_tokens).sum();
            let taskless_runs: u32 = sub.taskless.iter().map(|e| e.measurement.runs_total).sum();
            assert_eq!(tree_tokens + taskless, sub.measurement.total_tokens);
            assert_eq!(tree_runs + taskless_runs, sub.measurement.runs_total);
        }
    }
}

#[test]
fn a_task_with_two_drivers_appears_under_both_groups_with_only_matching_executions() {
    let codex = with_driver(
        tokens(run("r2", "e2", "t1", BASE_EPOCH_S + 1), 5, 5, 0, 0),
        Some("codex"),
    );
    let mut query = window();
    query.group_by = vec![UsageDimension::Driver];
    let report = build(
        &query,
        &records(
            vec![tokens(run("r1", "e1", "t1", BASE_EPOCH_S), 1, 1, 0, 0), codex],
            vec![task("t1", "t1", 2)],
        ),
    );
    assert_eq!(report.groups.len(), 2);
    for group in &report.groups {
        assert_eq!(group.tasks.len(), 1);
        assert_eq!(
            group.tasks[0].executions.len(),
            1,
            "only this group's execution sits beneath"
        );
        assert_eq!(group.tasks[0].direct.runs_total, 1);
    }
}

// ── Chains ────────────────────────────────────────────────────────────────

#[test]
fn inclusive_exists_only_on_chain_roots() {
    let report = build(&window(), &mixed_records());
    let root = report.tasks.iter().find(|t| t.task_id == "t1").unwrap();
    assert!(root.is_chain_root);
    let inclusive = root.inclusive.as_ref().expect("a chain root carries inclusive");
    assert_eq!(root.revisions.len(), 2);
    let revisions_direct: i64 = root.revisions.iter().map(|r| r.direct.total_tokens).sum();
    assert_eq!(inclusive.total_tokens, root.direct.total_tokens + revisions_direct);
    assert_eq!(inclusive.runs_total, 3);
    for revision in &root.revisions {
        assert!(!revision.is_chain_root);
        assert_eq!(revision.chain_root_id, "t1");
        assert_eq!(revision.inclusive, None, "a revision never carries inclusive");
        assert!(revision.revisions.is_empty());
    }
    let lone = report.tasks.iter().find(|t| t.task_id == "t2").unwrap();
    assert!(lone.is_chain_root, "a task with no revisions is its own chain root");
    assert_eq!(lone.inclusive.as_ref().unwrap().total_tokens, lone.direct.total_tokens);
}

#[test]
fn a_root_with_no_runs_of_its_own_is_still_emitted_to_hold_its_revisions() {
    let report = build(
        &window(),
        &records(
            vec![tokens(run("r1", "e1", "rev1", BASE_EPOCH_S), 30, 3, 0, 0)],
            vec![task("t1", "t1", 4), task("rev1", "t1", 1)],
        ),
    );
    assert_eq!(
        report.tasks.len(),
        1,
        "the revision nests; it is not a second top-level row"
    );
    let root = &report.tasks[0];
    assert_eq!(root.task_id, "t1");
    assert!(root.executions.is_empty());
    assert_eq!(root.direct.runs_total, 0);
    assert_eq!(root.direct.total_tokens, 0);
    assert_eq!(root.direct.input_tokens, None, "no measured run: unknown, not zero");
    assert_eq!(
        root.runs_outside_window, 4,
        "the root's own runs all fall outside the window"
    );
    assert_eq!(root.revisions.len(), 1);
    assert_eq!(root.inclusive.as_ref().unwrap().total_tokens, 33);
    assert_eq!(
        report.overall.runs_total, 1,
        "an emitted empty root adds nothing to the list total"
    );
}

#[test]
fn revisions_are_top_level_siblings_when_not_rolled_up() {
    let mut query = window();
    query.roll_up_revisions = false;
    let report = build(&query, &mixed_records());
    assert!(report.tasks.iter().all(|t| t.revisions.is_empty()));
    let ids: Vec<&str> = report.tasks.iter().map(|t| t.task_id.as_str()).collect();
    assert!(ids.contains(&"rev1") && ids.contains(&"rev2") && ids.contains(&"t1"));
    for node in &report.tasks {
        assert_eq!(node.inclusive.is_some(), node.is_chain_root, "{}", node.task_id);
        assert_eq!(node.chain_root_id == node.task_id, node.is_chain_root);
    }
    let (tokens, runs) = sum_direct(&report.tasks);
    let taskless: i64 = report.taskless.iter().map(|e| e.measurement.total_tokens).sum();
    assert_eq!(tokens + taskless, report.overall.total_tokens);
    assert_eq!(runs, 4);
    // Summing inclusive down a list that also lists the revisions double counts them.
    let naive: i64 = report
        .tasks
        .iter()
        .map(|t| t.inclusive.as_ref().unwrap_or(&t.direct).total_tokens)
        .sum();
    assert!(naive > tokens, "{naive} should exceed the direct sum {tokens}");
}

#[test]
fn a_revision_whose_root_has_no_record_is_its_own_root() {
    let report = build(
        &window(),
        &records(
            vec![tokens(run("r1", "e1", "rev1", BASE_EPOCH_S), 1, 1, 0, 0)],
            vec![task("rev1", "missing_root", 1)],
        ),
    );
    assert_eq!(report.tasks.len(), 1);
    assert!(report.tasks[0].is_chain_root);
    assert_eq!(report.tasks[0].chain_root_id, "rev1");
}

#[test]
fn runs_outside_window_counts_a_tasks_other_runs() {
    let report = build(
        &window(),
        &records(
            vec![tokens(run("r1", "e1", "t1", BASE_EPOCH_S), 1, 1, 0, 0)],
            vec![task("t1", "t1", 6)],
        ),
    );
    assert_eq!(report.tasks[0].runs_outside_window, 5);
}

// ── Taskless executions ───────────────────────────────────────────────────

#[test]
fn taskless_runs_are_listed_and_counted_in_overall() {
    let report = build(&window(), &mixed_records());
    assert_eq!(report.taskless.len(), 1);
    let node = &report.taskless[0];
    assert_eq!(node.kind, "answer_agent");
    assert_eq!(node.work_item_id, "comment_1");
    assert_eq!(node.spend_class, SpendClass::Overhead);
    assert_eq!(report.overall.runs_total, 5, "the taskless run is in the window total");
    assert_eq!(report.coverage.runs_total, 5);
}

// ── Window, cap, notes ────────────────────────────────────────────────────

#[test]
fn the_window_is_half_open_on_run_created_at() {
    let query = query(BASE_EPOCH_S, BASE_EPOCH_S + 10);
    let report = build(
        &query,
        &records(
            vec![
                run("before", "e0", "t1", BASE_EPOCH_S - 1),
                run("at_since", "e1", "t1", BASE_EPOCH_S),
                run("last", "e2", "t1", BASE_EPOCH_S + 9),
                run("at_until", "e3", "t1", BASE_EPOCH_S + 10),
            ],
            vec![task("t1", "t1", 4)],
        ),
    );
    let ids: Vec<&str> = report.tasks[0]
        .executions
        .iter()
        .flat_map(|e| e.runs.iter().map(|r| r.run_id.as_str()))
        .collect();
    assert_eq!(ids, ["at_since", "last"]);
    assert_eq!(report.tasks[0].runs_outside_window, 2);
}

#[test]
fn the_cap_lists_the_most_recent_runs_without_cutting_the_totals() {
    let mut query = window();
    query.run_cap = 3;
    let runs: Vec<_> = (0..5)
        .map(|i| {
            tokens(
                run(&format!("r{i}"), &format!("e{i}"), "t1", BASE_EPOCH_S + i),
                1,
                0,
                0,
                0,
            )
        })
        .collect();
    let report = build(&query, &records(runs, vec![task("t1", "t1", 5)]));
    assert!(report.truncated);
    assert_eq!(report.run_cap, 3);
    assert_eq!(
        report.overall.runs_total, 5,
        "the totals describe the window, not the listing"
    );
    assert_eq!((report.runs_matched, report.runs_listed), (5, 3));
    let kept: Vec<&str> = report.tasks[0]
        .executions
        .iter()
        .map(|e| e.runs[0].run_id.as_str())
        .collect();
    assert_eq!(kept, ["r2", "r3", "r4"]);

    query.run_cap = 5;
    let exact = build(
        &query,
        &records(
            (0..5)
                .map(|i| run(&format!("r{i}"), &format!("e{i}"), "t1", BASE_EPOCH_S + i))
                .collect(),
            vec![task("t1", "t1", 5)],
        ),
    );
    assert!(!exact.truncated, "exactly at the cap is not truncation");
}

#[test]
fn the_cap_applies_after_filters_so_a_narrow_filter_is_not_truncated_by_other_runs() {
    let mut codex_runs: Vec<_> = (0..4)
        .map(|i| {
            with_driver(
                run(&format!("c{i}"), &format!("ce{i}"), "t1", BASE_EPOCH_S + i),
                Some("codex"),
            )
        })
        .collect();
    codex_runs.push(run("claude_run", "e_claude", "t1", BASE_EPOCH_S + 9));
    let mut query = window();
    query.run_cap = 2;
    query.filters = vec![UsageFilter {
        dimension: UsageDimension::Driver,
        values: vec!["claude".into()],
    }];
    let report = build(&query, &records(codex_runs, vec![task("t1", "t1", 5)]));
    assert!(!report.truncated);
    assert_eq!(report.overall.runs_total, 1);
}

#[test]
fn report_notes_name_the_capture_boundary_the_retention_bound_and_pricing_gaps() {
    let now = CAPTURE_START + 30 * DAY;
    let old = build_usage_rows_report(
        &UsageRowsQuery::builder()
            .since_epoch_s(CAPTURE_START - DAY)
            .until_epoch_s(now)
            .generated_at_epoch_s(now)
            .capture_start_epoch_s(CAPTURE_START)
            .retention_max_age_secs(RETENTION)
            .build(),
        &records(
            vec![with_model(
                tokens(run("r1", "e1", "t1", CAPTURE_START + 1), 1, 1, 0, 0),
                "<synthetic>",
            )],
            vec![task("t1", "t1", 1)],
        ),
        Some(&priced_only_claude),
    );
    assert!(old.spans_capture_boundary);
    let codes: Vec<&str> = old.coverage.notes.iter().map(|n| n.code.as_str()).collect();
    assert_eq!(codes, ["capture_started", "retention_bounded", "pricing_gaps"]);
    let retention = old
        .coverage
        .notes
        .iter()
        .find(|n| n.code == "retention_bounded")
        .unwrap();
    assert!(
        retention.detail.contains("never-started")
            && retention.detail.contains("per-work-item floor")
            && retention.detail.contains("worker run"),
        "{}",
        retention.detail
    );
    assert_eq!(old.pricing_gaps, ["<synthetic>"]);

    let recent = build(&query(now - DAY, now), &records(vec![], vec![]));
    assert!(!recent.spans_capture_boundary);
    assert!(recent.coverage.notes.is_empty());
}

#[test]
fn a_query_asking_for_three_levels_or_a_repeated_dimension_is_rejected() {
    let mut query = window();
    query.group_by = vec![UsageDimension::Driver, UsageDimension::Model, UsageDimension::Host];
    assert!(query.validate().unwrap_err().contains("at most 2"));
    query.group_by = vec![UsageDimension::Driver, UsageDimension::Driver];
    assert!(query.validate().unwrap_err().contains("twice"));
    query.group_by = vec![UsageDimension::Driver, UsageDimension::Model];
    assert!(query.validate().is_ok());
}

// ── Filters and dimension values ──────────────────────────────────────────

fn two_driver_records() -> UsageWindowRecords {
    records(
        vec![
            with_model(tokens(run("r1", "e1", "t1", BASE_EPOCH_S), 1, 1, 0, 0), "claude-opus"),
            with_model(
                tokens(run("r2", "e2", "t1", BASE_EPOCH_S + 1), 1, 1, 0, 0),
                "claude-sonnet",
            ),
            with_driver(
                with_model(tokens(run("r3", "e3", "t1", BASE_EPOCH_S + 2), 1, 1, 0, 0), "gpt"),
                Some("codex"),
            ),
        ],
        vec![task("t1", "t1", 3)],
    )
}

fn filter(dimension: UsageDimension, values: &[&str]) -> UsageFilter {
    UsageFilter {
        dimension,
        values: values.iter().map(|v| (*v).to_owned()).collect(),
    }
}

#[test]
fn filters_and_across_dimensions_and_or_within_one() {
    let mut query = window();
    query.filters = vec![
        filter(UsageDimension::Driver, &["claude"]),
        filter(UsageDimension::Model, &["claude-opus", "claude-sonnet"]),
    ];
    assert_eq!(build(&query, &two_driver_records()).overall.runs_total, 2);

    query.filters = vec![
        filter(UsageDimension::Driver, &["claude"]),
        filter(UsageDimension::Model, &["gpt"]),
    ];
    assert_eq!(build(&query, &two_driver_records()).overall.runs_total, 0);

    query.filters = vec![filter(UsageDimension::Driver, &[])];
    assert_eq!(
        build(&query, &two_driver_records()).overall.runs_total,
        3,
        "a filter with no values restricts nothing"
    );
}

#[test]
fn repeated_filters_on_the_same_dimension_union_their_values() {
    let mut query = window();
    query.filters = vec![
        filter(UsageDimension::Driver, &["claude"]),
        filter(UsageDimension::Driver, &["codex"]),
    ];
    assert_eq!(
        build(&query, &two_driver_records()).overall.runs_total,
        3,
        "two driver filters equal one comma-separated driver filter"
    );

    query.filters = vec![filter(UsageDimension::Driver, &["claude", "codex"])];
    assert_eq!(build(&query, &two_driver_records()).overall.runs_total, 3);

    query.filters = vec![
        filter(UsageDimension::Driver, &["claude"]),
        filter(UsageDimension::Driver, &["codex"]),
        filter(UsageDimension::Model, &["gpt"]),
    ];
    assert_eq!(
        build(&query, &two_driver_records()).overall.runs_total,
        1,
        "a different dimension still intersects"
    );
}

#[test]
fn dimension_values_count_what_each_value_would_add_ignoring_its_own_filter() {
    let mut query = window();
    query.filters = vec![filter(UsageDimension::Driver, &["claude"])];
    let report = build(&query, &two_driver_records());
    let values = |dimension| {
        report
            .dimension_values
            .iter()
            .find(|d| d.dimension == dimension)
            .unwrap()
            .values
            .iter()
            .map(|v| (v.value.as_str(), v.runs))
            .collect::<Vec<_>>()
    };
    // The driver chips still show codex so it can be added to the selection.
    assert_eq!(values(UsageDimension::Driver), [("claude", 2), ("codex", 1)]);
    // Other dimensions count only runs that pass the driver filter.
    assert_eq!(
        values(UsageDimension::Model),
        [("claude-opus", 1), ("claude-sonnet", 1)]
    );
    assert_eq!(report.dimension_values.len(), UsageDimension::ALL.len());
}

#[test]
fn rows_expose_and_group_driver_effort_with_explicit_none_and_unknown() {
    let mut high = run("r_high", "e_high", "t1", BASE_EPOCH_S);
    high.execution_effort_value = Some("high".into());
    high.execution_effort_source = Some("effort_level".into());
    let mut no_knob = run("r_none", "e_none", "t1", BASE_EPOCH_S);
    no_knob.execution_effort_source = Some("no_effort_knob".into());
    let unknown = run("r_unknown", "e_unknown", "t1", BASE_EPOCH_S);
    let input = records(vec![high, no_knob, unknown], vec![task("t1", "t1", 3)]);

    let report = build(&window(), &input);
    let execution = |id: &str| {
        report.tasks[0]
            .executions
            .iter()
            .find(|execution| execution.execution_id == id)
            .unwrap()
    };
    for (id, value, source) in [
        ("e_high", Some("high"), Some("effort_level")),
        ("e_none", Some("none"), Some("no_effort_knob")),
        ("e_unknown", None, None),
    ] {
        let execution = execution(id);
        assert_eq!(execution.effort_value.as_deref(), value);
        assert_eq!(execution.effort_source.as_deref(), source);
        assert_eq!(execution.runs[0].effort_value.as_deref(), value);
        assert_eq!(execution.runs[0].effort_source.as_deref(), source);
    }

    let mut grouped_query = window();
    grouped_query.group_by = vec![UsageDimension::EffortValue, UsageDimension::EffortSource];
    let grouped = build(&grouped_query, &input);
    let mut groups = grouped
        .groups
        .iter()
        .map(|group| {
            (
                group.key[0].value.as_str(),
                group.subgroups[0].key[1].value.as_str(),
                group.measurement.runs_total,
            )
        })
        .collect::<Vec<_>>();
    groups.sort_unstable();
    assert_eq!(
        groups,
        vec![
            ("(none)", "(none)", 1),
            ("high", "effort_level", 1),
            ("none", "no_effort_knob", 1),
        ]
    );
}

#[test]
fn dimension_values_carry_labels_and_name_an_absent_driver_not_recorded() {
    let report = build(
        &window(),
        &records(
            vec![with_driver(
                tokens(run("r1", "e1", "t1", BASE_EPOCH_S), 1, 1, 0, 0),
                None,
            )],
            vec![task("t1", "t1", 1)],
        ),
    );
    let find = |dimension| {
        report
            .dimension_values
            .iter()
            .find(|d| d.dimension == dimension)
            .unwrap()
            .values[0]
            .clone()
    };
    let driver = find(UsageDimension::Driver);
    assert_eq!(
        (driver.value.as_str(), driver.label.as_str()),
        ("(none)", "not recorded")
    );
    let product = find(UsageDimension::Product);
    assert_eq!(
        (product.value.as_str(), product.label.as_str()),
        ("prod_a", "Product A")
    );
}

// ── Classification ────────────────────────────────────────────────────────

#[test]
fn input_convention_is_net_for_every_known_driver_once_codex_is_normalised() {
    assert_eq!(input_convention(Some("claude")), InputConvention::Net);
    assert_eq!(
        input_convention(Some("grok")),
        InputConvention::Net,
        "Grok input is fresh input (inputTokens minus cached reads)"
    );
    assert_eq!(input_convention(Some("agy")), InputConvention::Net);
    assert_eq!(input_convention(Some("agy-3p")), InputConvention::Net);
    assert_eq!(
        input_convention(Some("codex")),
        InputConvention::Net,
        "Codex's gross input is normalised to net before any sum"
    );
    assert_eq!(
        input_convention(Some("bedrock")),
        InputConvention::Net,
        "Bedrock uses the Codex harness token convention"
    );
    assert_eq!(
        input_convention(Some("openrouter")),
        InputConvention::Net,
        "OpenRouter shares Bedrock's journal and stores gross input"
    );
    assert_eq!(input_convention(Some("someday")), InputConvention::Unknown);
    assert_eq!(input_convention(None), InputConvention::Unknown);
}

#[test]
fn legacy_bedrock_normalises_gross_input_but_cannot_price_missing_cache_writes() {
    // Bedrock stores gross input like Codex: 100_000 includes 80_000 cache reads,
    // and native Codex capture leaves cache_creation_tokens as None.
    let mut rec = with_model(
        with_driver(run("r_bedrock", "e1", "t1", BASE_EPOCH_S), Some("bedrock")),
        "global.amazon.ergo-1.0",
    );
    rec.input_tokens = Some(100_000);
    rec.output_tokens = Some(5_000);
    rec.cache_creation_tokens = None;
    rec.cache_read_tokens = Some(80_000);

    let report = build_usage_rows_report(
        &window(),
        &records(vec![rec], vec![task("t1", "t1", 1)]),
        Some(&priced_only_claude),
    );
    let r = only_run(&report);
    let tok = r.tokens.as_ref().expect("bedrock tokens should be reported");
    // Net input is 100_000 - 80_000 = 20_000; total is 20_000 + 5_000 + 80_000 = 105_000 (not 185_000).
    assert_eq!(tok.input, Some(20_000));
    assert_eq!(tok.output, Some(5_000));
    assert_eq!(tok.cache_read, Some(80_000));
    assert_eq!(tok.cache_creation, None);
    assert_eq!(r.total_tokens, Some(105_000));
    // Legacy Codex records lack a billed class and must remain unpriced.
    assert_eq!(r.unpriceable_cause.as_deref(), Some(cause::TOKENS_INCOMPLETE));
}

#[test]
fn openrouter_gross_input_counts_cache_reads_once() {
    let mut rec = with_model(
        with_driver(run("r_openrouter", "e1", "t1", BASE_EPOCH_S), Some("openrouter")),
        "deepseek/deepseek-v4.1-flash-1214",
    );
    rec.input_tokens = Some(100_000);
    rec.output_tokens = Some(5_000);
    rec.cache_creation_tokens = Some(0);
    rec.cache_read_tokens = Some(80_000);

    let report = build_usage_rows_report(
        &window(),
        &records(vec![rec], vec![task("t1", "t1", 1)]),
        Some(&priced_only_claude),
    );
    let tokens = only_run(&report)
        .tokens
        .as_ref()
        .expect("openrouter tokens should be reported");
    assert_eq!(tokens.input, Some(20_000));
    assert_eq!(tokens.cache_read, Some(80_000));
    assert_eq!(only_run(&report).total_tokens, Some(105_000));
}

#[test]
fn spend_class_follows_the_execution_kind_and_an_unknown_kind_is_unclassified() {
    for kind in [
        "task_implementation",
        "chore_implementation",
        "revision_implementation",
        "investigation_implementation",
        "ci_remediation",
        "conflict_resolution",
    ] {
        assert_eq!(spend_class(kind), SpendClass::Implementation, "{kind}");
    }
    for kind in ["project_design", "product_design"] {
        assert_eq!(spend_class(kind), SpendClass::Design, "{kind}");
    }
    for kind in [
        "pr_review",
        "pr_review_guide",
        "automation_triage",
        "answer_agent",
        "progression",
    ] {
        assert_eq!(spend_class(kind), SpendClass::Overhead, "{kind}");
    }
    assert_eq!(spend_class("a_kind_from_the_future"), SpendClass::Unclassified);
}

#[test]
fn a_tasks_spend_class_split_covers_its_direct_runs() {
    let mut design = tokens(run("r2", "e2", "t1", BASE_EPOCH_S + 1), 7, 0, 0, 0);
    design.execution_kind = "project_design".into();
    let report = build(
        &window(),
        &records(
            vec![tokens(run("r1", "e1", "t1", BASE_EPOCH_S), 3, 0, 0, 0), design],
            vec![task("t1", "t1", 2)],
        ),
    );
    let split: Vec<(&str, i64)> = report.tasks[0]
        .by_spend_class
        .iter()
        .map(|b| (b.label.as_str(), b.measurement.total_tokens))
        .collect();
    assert_eq!(split, [("design", 7), ("implementation", 3)]);
}

#[test]
fn the_driver_is_the_launch_tuple_or_unknown_never_assumed() {
    let report = build(
        &window(),
        &records(
            vec![
                tokens(run("r1", "e1", "t1", BASE_EPOCH_S), 1, 1, 0, 0),
                with_driver(tokens(run("r2", "e2", "t1", BASE_EPOCH_S + 1), 1, 1, 0, 0), None),
            ],
            vec![task("t1", "t1", 2)],
        ),
    );
    let executions = &report.tasks[0].executions;
    assert_eq!(
        (executions[0].driver.as_deref(), executions[0].driver_source),
        (Some("claude"), DriverSource::LaunchTuple)
    );
    assert_eq!(
        (executions[1].driver.as_deref(), executions[1].driver_source),
        (None, DriverSource::Unknown)
    );
}

#[test]
fn a_resolved_driver_is_distinct_from_the_launch_tuple_and_from_unknown() {
    let report = build(
        &window(),
        &records(
            vec![
                tokens(run("r1", "e1", "t1", BASE_EPOCH_S), 1, 1, 0, 0),
                with_resolved_driver(tokens(run("r2", "e2", "t1", BASE_EPOCH_S + 1), 9, 1, 0, 4), "codex"),
                with_driver(tokens(run("r3", "e3", "t1", BASE_EPOCH_S + 2), 1, 1, 0, 0), None),
            ],
            vec![task("t1", "t1", 3)],
        ),
    );
    let executions = &report.tasks[0].executions;
    assert_eq!(
        (executions[0].driver.as_deref(), executions[0].driver_source),
        (Some("claude"), DriverSource::LaunchTuple)
    );
    assert_eq!(
        (executions[1].driver.as_deref(), executions[1].driver_source),
        (Some("codex"), DriverSource::Resolved)
    );
    assert_eq!(
        only_run_of(&executions[1]).input_convention,
        InputConvention::Net,
        "classification uses the resolved slug"
    );
    assert_eq!(
        (executions[2].driver.as_deref(), executions[2].driver_source),
        (None, DriverSource::Unknown)
    );
}

fn only_run_of(execution: &boss_protocol::ExecutionUsageNode) -> &boss_protocol::RunUsageRow {
    &execution.runs[0]
}

// ── Caveats ───────────────────────────────────────────────────────────────

fn caveat_codes_of(record: UsageRunRecord) -> Vec<String> {
    let report = build(&window(), &records(vec![record], vec![task("t1", "t1", 1)]));
    run_codes(&report).remove(0)
}

fn codes(codes: &[&str]) -> Vec<String> {
    codes.iter().map(|code| (*code).to_owned()).collect()
}

#[test]
fn caveat_codes_follow_each_case() {
    // A healthy Claude run still carries the standing subagent caveat.
    assert_eq!(
        caveat_codes_of(with_model(
            tokens(run("r", "e", "t1", BASE_EPOCH_S), 1, 1, 1, 1),
            "claude-opus"
        )),
        codes(&[caveat::SUBAGENTS_EXCLUDED])
    );
    // Created before capture existed, with no tokens and the stored reason.
    let mut pre = run("r", "e", "t1", CAPTURE_START - 10);
    pre.usage_unavailable = Some("No provider token usage observed".into());
    let mut pre_query = window();
    pre_query.since_epoch_s = CAPTURE_START - 100;
    let pre_report = build(&pre_query, &records(vec![pre], vec![task("t1", "t1", 1)]));
    assert_eq!(
        run_codes(&pre_report)[0],
        codes(&[caveat::PRE_CAPTURE, caveat::USAGE_UNAVAILABLE])
    );
    assert_eq!(
        only_run(&pre_report).caveats[1].detail.as_deref(),
        Some("No provider token usage observed")
    );
    // No driver recorded.
    assert_eq!(
        caveat_codes_of(with_driver(run("r", "e", "t1", BASE_EPOCH_S), None)),
        codes(&[caveat::DRIVER_NOT_RECORDED])
    );
    // Codex input is gross, but it is normalised to net, so no caveat marks it.
    assert_eq!(
        caveat_codes_of(with_driver(
            tokens(run("r", "e", "t1", BASE_EPOCH_S), 9, 1, 0, 4),
            Some("codex")
        )),
        codes(&[])
    );
    // The literal synthetic marker, with the launched alias as detail.
    let mut synthetic = with_model(tokens(run("r", "e", "t1", BASE_EPOCH_S), 1, 1, 1, 1), "<synthetic>");
    synthetic.execution_model = Some("opus".into());
    let report = build(&window(), &records(vec![synthetic], vec![task("t1", "t1", 1)]));
    assert_eq!(
        run_codes(&report)[0],
        codes(&[caveat::SUBAGENTS_EXCLUDED, caveat::SYNTHETIC_MODEL])
    );
    assert_eq!(only_run(&report).caveats[1].detail.as_deref(), Some("opus"));
    assert_eq!(
        only_run(&report).model_observed.as_deref(),
        Some("<synthetic>"),
        "never replaced"
    );
    // No observed model: the launched alias stands in, marked.
    let mut aliased = tokens(run("r", "e", "t1", BASE_EPOCH_S), 1, 1, 1, 1);
    aliased.execution_model = Some("opus".into());
    assert_eq!(
        caveat_codes_of(aliased),
        codes(&[caveat::SUBAGENTS_EXCLUDED, caveat::MODEL_FROM_LAUNCH_TUPLE])
    );
}

#[test]
fn mixed_model_runs_carry_model_mixed_not_model_from_launch_tuple() {
    let mut mixed = with_model(
        tokens(run("r", "e", "t1", BASE_EPOCH_S), 1, 1, 1, 1),
        boss_protocol::MIXED_MODEL_SENTINEL,
    );
    mixed.execution_model = Some("opus".into());
    let mixed_codes = caveat_codes_of(mixed);
    assert!(mixed_codes.contains(&caveat::MODEL_MIXED.to_owned()), "{mixed_codes:?}");
    assert!(
        !mixed_codes.contains(&caveat::MODEL_FROM_LAUNCH_TUPLE.to_owned()),
        "{mixed_codes:?}"
    );
    assert_eq!(
        priceable_run_model(Some(boss_protocol::MIXED_MODEL_SENTINEL), Some("opus")),
        None
    );

    // A model-less (inferred) run keeps the launch-tuple caveat and prices at the launch model.
    let mut inferred = tokens(run("r", "e", "t1", BASE_EPOCH_S), 1, 1, 1, 1);
    inferred.execution_model = Some("opus".into());
    let inferred_codes = caveat_codes_of(inferred);
    assert!(inferred_codes.contains(&caveat::MODEL_FROM_LAUNCH_TUPLE.to_owned()));
    assert!(!inferred_codes.contains(&caveat::MODEL_MIXED.to_owned()));
    assert_eq!(priceable_run_model(None, Some("opus")), Some("opus"));
}

#[test]
fn grok_and_antigravity_measured_runs_are_partial_with_only_the_tokens_partial_caveat() {
    // Grok and Antigravity report every class except cache creation, so a measured run is partial.
    for driver in ["grok", "agy", "agy-3p"] {
        let mut record = with_driver(run("r", "e", "t1", BASE_EPOCH_S), Some(driver));
        record.input_tokens = Some(10);
        record.output_tokens = Some(2);
        record.cache_read_tokens = Some(5);
        let got = caveat_codes_of(record);
        assert_eq!(got, codes(&[caveat::TOKENS_PARTIAL]), "{driver}");
    }
}

#[test]
fn a_partial_run_names_the_classes_it_does_not_report() {
    let mut record = with_driver(run("r", "e", "t1", BASE_EPOCH_S), Some("agy"));
    record.input_tokens = Some(10);
    record.output_tokens = Some(2);
    record.cache_read_tokens = Some(5);
    let report = build(&window(), &records(vec![record], vec![task("t1", "t1", 1)]));
    assert_eq!(
        only_run(&report).caveats[0].detail.as_deref(),
        Some("not provided by driver: cache_creation")
    );
}

#[test]
fn a_reported_usage_unavailable_reason_becomes_a_caveat_and_stays_on_the_run() {
    let mut record = run("r", "e", "t1", BASE_EPOCH_S);
    record.usage_unavailable =
        Some("One or more provider responses omit valid input, output, or cache-read usage".into());
    let report = build(&window(), &records(vec![record], vec![task("t1", "t1", 1)]));
    let row = only_run(&report);
    assert_eq!(row.caveats.len(), 1);
    assert_eq!(row.caveats[0].code, caveat::USAGE_UNAVAILABLE);
    assert!(
        row.usage_unavailable
            .as_deref()
            .unwrap()
            .starts_with("One or more provider responses")
    );
    assert_eq!(report.overall.usage_unavailable.len(), 1);
    let counted: Vec<(&str, u32)> = report
        .coverage
        .by_caveat
        .iter()
        .map(|c| (c.code.as_str(), c.runs))
        .collect();
    assert_eq!(
        counted,
        [(caveat::USAGE_UNAVAILABLE, 1)],
        "subagents_excluded is not attached to an unmeasured run"
    );
}

#[test]
fn coverage_counts_each_caveat_once_per_run() {
    let report = build(&window(), &mixed_records());
    let count = |code: &str| {
        report
            .coverage
            .by_caveat
            .iter()
            .find(|c| c.code == code)
            .map(|c| c.runs)
            .unwrap_or(0)
    };
    assert_eq!(count("gross_input"), 0, "Codex input is normalised, not caveated");
    assert_eq!(count(caveat::SUBAGENTS_EXCLUDED), 3);
    assert_eq!(count(caveat::DRIVER_NOT_RECORDED), 0);
    let total = report.coverage;
    assert_eq!(
        total.runs_complete + total.runs_partial + total.runs_zero + total.runs_unmeasured,
        total.runs_total,
        "the four states are exclusive and exhaustive"
    );
}

// ── USD ───────────────────────────────────────────────────────────────────

#[test]
fn pricing_receives_recorded_prompt_size_never_cumulative_input() {
    let mut record = with_model(
        tokens(run("r", "e", "t1", BASE_EPOCH_S), 9_000_000, 100, 0, 0),
        "gpt-6-astra",
    );
    for (first, peak, expected) in [
        (None, None, None),
        (Some(40_000), None, Some(40_000)),
        (Some(40_000), Some(300_000), Some(300_000)),
    ] {
        record.first_call_context_tokens = first;
        record.peak_context_tokens = peak;
        let pricer = |_model: &str, tokens: PricedTokens| {
            assert_eq!(tokens.prompt_tokens, expected);
            Some(1.0)
        };
        let report = build_usage_rows_report(
            &window(),
            &records(vec![record.clone()], vec![task("t1", "t1", 1)]),
            Some(&pricer),
        );
        assert_eq!(report.overall.estimated_usd, Some(1.0));
        assert_eq!(report.overall.unpriced_tokens, Some(0));
    }
}

fn native_subscription_tokens(mut record: UsageRunRecord, input: i64, output: i64, cache_read: i64) -> UsageRunRecord {
    record.input_tokens = Some(input);
    record.output_tokens = Some(output);
    record.cache_creation_tokens = None;
    record.cache_read_tokens = Some(cache_read);
    record
}

#[test]
fn usd_prices_subscription_drivers_with_explicit_disclosures() {
    // Native Grok/Antigravity capture never reports cache writes.
    let agy = with_driver(
        with_model(
            native_subscription_tokens(run("a", "ea", "t1", BASE_EPOCH_S), 1, 1, 1),
            "gemini-4-neon",
        ),
        Some("agy"),
    );
    let grok = with_driver(
        with_model(
            native_subscription_tokens(run("g", "eg", "t1", BASE_EPOCH_S + 1), 1, 1, 1),
            "grok-4.6-build",
        ),
        Some("grok"),
    );
    let agy_3p = with_driver(
        with_model(
            native_subscription_tokens(run("a3p", "ea3p", "t1", BASE_EPOCH_S + 2), 1, 1, 1),
            "claude-sonnet-5-5-medium",
        ),
        Some("agy-3p"),
    );
    let report = build_usage_rows_report(
        &window(),
        &records(vec![agy, grok, agy_3p], vec![task("t1", "t1", 3)]),
        Some(&flat_pricer),
    );
    for execution in &report.tasks[0].executions {
        let row = &execution.runs[0];
        assert_eq!(row.estimated_usd, Some(2.0));
        assert_eq!(row.unpriceable_cause, None);
        assert!(
            row.caveats
                .iter()
                .any(|c| c.detail.as_deref() == Some("API-equivalent estimate (subscription driver)"))
        );
        assert!(
            row.caveats.iter().any(|c| c.code == "unreported_cache_write"),
            "{} missing unreported_cache_write",
            row.run_id
        );
        assert_eq!(row.tokens.as_ref().unwrap().cache_creation, None);
    }
    assert_eq!(
        report.overall.estimated_usd,
        Some(6.0),
        "all three subscription estimates contribute"
    );
    assert_eq!(report.overall.subscription_estimated_usd, Some(6.0));
    assert_eq!(report.overall.cache_creation_tokens, None);
    assert!(
        !report.overall.estimated_usd_partial,
        "subscription-billed drivers must not mark aggregates partial"
    );
    assert!(
        report.pricing_gaps.is_empty(),
        "subscription-billed drivers must not appear in pricing_gaps"
    );
    assert!(
        !report.coverage.notes.iter().any(|n| n.code == note::PRICING_GAPS),
        "subscription-billed drivers must not emit a pricing_gaps note"
    );
    assert_eq!(report.coverage.runs_priceable, Some(3));
}

#[test]
fn usd_unknown_subscription_model_is_a_pricing_gap() {
    let claude = with_driver(
        with_model(
            tokens(run("c", "ec", "t1", BASE_EPOCH_S), 1_000, 100, 0, 0),
            "claude-opus",
        ),
        Some("claude"),
    );
    let grok = with_driver(
        with_model(
            tokens(run("g", "eg", "t1", BASE_EPOCH_S + 1), 1, 1, 1, 1),
            "grok-4.5-build",
        ),
        Some("grok"),
    );
    let report = build_usage_rows_report(
        &window(),
        &records(vec![claude, grok], vec![task("t1", "t1", 2)]),
        Some(&priced_only_claude),
    );
    assert_eq!(report.overall.estimated_usd, Some(1.5));
    assert!(report.overall.estimated_usd_partial);
    assert_eq!(report.overall.unpriced_tokens, Some(4));
    assert_eq!(report.tasks[0].direct.estimated_usd, Some(1.5));
    assert!(report.tasks[0].direct.estimated_usd_partial);
    assert_eq!(report.pricing_gaps, ["grok-4.5-build"]);
    assert!(report.coverage.notes.iter().any(|n| n.code == note::PRICING_GAPS));
    assert_eq!(report.coverage.runs_priceable, Some(1));
}

#[test]
fn usd_causes_follow_the_first_rule_that_applies() {
    let codex = with_driver(
        with_model(tokens(run("codex", "e1", "t1", BASE_EPOCH_S), 9, 1, 0, 4), "gpt"),
        Some("codex"),
    );
    let no_driver = with_driver(
        with_model(
            tokens(run("nodriver", "e2", "t1", BASE_EPOCH_S + 1), 1, 1, 1, 1),
            "claude-x",
        ),
        None,
    );
    let mut incomplete = with_model(run("incomplete", "e3", "t1", BASE_EPOCH_S + 2), "claude-x");
    incomplete.input_tokens = Some(1);
    let unknown = with_model(
        tokens(run("unknown", "e4", "t1", BASE_EPOCH_S + 3), 1, 1, 1, 1),
        "mystery",
    );
    let unmodelled = tokens(run("unmodelled", "e5", "t1", BASE_EPOCH_S + 4), 1, 1, 1, 1);
    let unmeasured = run("unmeasured", "e6", "t1", BASE_EPOCH_S + 5);
    let priced = with_model(
        tokens(run("priced", "e7", "t1", BASE_EPOCH_S + 6), 1_000, 100, 0, 0),
        "claude-opus",
    );
    let report = build_usage_rows_report(
        &window(),
        &records(
            vec![codex, no_driver, incomplete, unknown, unmodelled, unmeasured, priced],
            vec![task("t1", "t1", 7)],
        ),
        Some(&priced_only_claude),
    );
    let cause_of = |id: &str| {
        report.tasks[0]
            .executions
            .iter()
            .flat_map(|e| &e.runs)
            .find(|r| r.run_id == id)
            .map(|r| (r.estimated_usd, r.unpriceable_cause.clone()))
            .unwrap()
    };
    assert_eq!(
        cause_of("codex").1.as_deref(),
        Some(cause::UNKNOWN_MODEL),
        "a normalised Codex run is priced like any net run, so only its model can block it"
    );
    assert_eq!(cause_of("nodriver").1.as_deref(), Some(cause::DRIVER_UNKNOWN));
    assert_eq!(cause_of("incomplete").1.as_deref(), Some(cause::TOKENS_INCOMPLETE));
    assert_eq!(cause_of("unknown").1.as_deref(), Some(cause::UNKNOWN_MODEL));
    assert_eq!(cause_of("unmodelled").1.as_deref(), Some(cause::MODEL_NOT_RECORDED));
    assert_eq!(cause_of("unmeasured").1.as_deref(), Some(cause::UNMEASURED));
    assert_eq!(cause_of("priced"), (Some(1.5), None));

    assert_eq!(
        report.overall.estimated_usd,
        Some(1.5),
        "only the priced run contributes"
    );
    assert!(report.overall.estimated_usd_partial);
    assert_eq!(report.coverage.runs_priceable, Some(1));
    // The unmeasured run is not a pricing gap: it has no tokens to price.
    assert_eq!(
        report.pricing_gaps,
        ["(no model recorded)", "claude-x", "gpt", "mystery"],
        "measured, unpriceable runs name their model; an unmeasured run does not"
    );
}

#[test]
fn every_usd_figure_carries_the_estimate_caveat_and_no_usd_is_made_unasked() {
    let record = with_model(tokens(run("r", "e", "t1", BASE_EPOCH_S), 1, 1, 1, 1), "claude-opus");
    let recs = records(vec![record], vec![task("t1", "t1", 1)]);
    let priced = build_usage_rows_report(&window(), &recs, Some(&priced_only_claude));
    assert!(
        only_run(&priced)
            .caveats
            .iter()
            .any(|c| c.code == caveat::ESTIMATE_ONLY)
    );
    let unasked = build(&window(), &recs);
    assert_eq!(only_run(&unasked).estimated_usd, None);
    assert_eq!(only_run(&unasked).unpriceable_cause, None);
    assert_eq!(unasked.overall.estimated_usd, None);
    assert!(!unasked.overall.estimated_usd_partial);
    assert_eq!(unasked.coverage.runs_priceable, None);
}

#[test]
fn usd_prices_split_cache_writes_when_present_and_labels_unsplit_cache_writes() {
    let split_pricer = |_model: &str, tokens: PricedTokens| {
        Some(match (tokens.cache_creation_5m, tokens.cache_creation_1h) {
            (Some(c5m), Some(c1h)) => (c5m as f64 * 10.0 + c1h as f64 * 16.0) / 1_000_000.0,
            _ => (tokens.cache_creation as f64 * 10.0) / 1_000_000.0,
        })
    };
    let mut split = with_model(
        tokens(run("r_split", "e1", "t1", BASE_EPOCH_S), 0, 0, 1_000_000, 0),
        "claude-fable-5-2",
    );
    split.cache_creation_5m_tokens = Some(400_000);
    split.cache_creation_1h_tokens = Some(600_000);

    let unsplit = with_model(
        tokens(run("r_unsplit", "e2", "t1", BASE_EPOCH_S + 1), 0, 0, 1_000_000, 0),
        "claude-fable-5-2",
    );

    let report = build_usage_rows_report(
        &window(),
        &records(vec![split, unsplit], vec![task("t1", "t1", 2)]),
        Some(&split_pricer),
    );
    let rows = &report.tasks[0].executions;
    let split_row = &rows[0].runs[0];
    let unsplit_row = &rows[1].runs[0];
    assert!((split_row.estimated_usd.unwrap() - 13.60).abs() < 1e-9);
    assert!(!split_row.caveats.iter().any(|c| c.code == caveat::UNSPLIT_CACHE_WRITE));
    assert!((unsplit_row.estimated_usd.unwrap() - 10.00).abs() < 1e-9);
    assert!(
        unsplit_row
            .caveats
            .iter()
            .any(|c| c.code == caveat::UNSPLIT_CACHE_WRITE)
    );
}

// ── Call statistics ───────────────────────────────────────────────────────

fn with_calls(
    mut record: UsageRunRecord,
    rounds: Option<i64>,
    first_call: Option<i64>,
    peak: Option<i64>,
    compactions: Option<i64>,
) -> UsageRunRecord {
    record.rounds = rounds;
    record.first_call_context_tokens = first_call;
    record.peak_context_tokens = peak;
    record.compactions = compactions;
    record
}

#[test]
fn a_run_carries_its_context_shape_and_an_unrecorded_figure_stays_null() {
    let mut recorded = with_calls(
        tokens(run("r1", "e1", "t1", BASE_EPOCH_S), 100, 50, 10, 5),
        Some(40),
        Some(19_806),
        Some(173_801),
        Some(2),
    );
    recorded.first_call_cache_write_tokens = Some(19_800);
    let report = build(&window(), &records(vec![recorded], vec![task("t1", "t1", 1)]));
    let row = only_run(&report);
    assert_eq!(
        (
            row.first_call_context_tokens,
            row.first_call_cache_write_tokens,
            row.peak_context_tokens,
            row.compactions
        ),
        (Some(19_806), Some(19_800), Some(173_801), Some(2))
    );

    let unrecorded = build(
        &window(),
        &records(
            vec![tokens(run("r1", "e1", "t1", BASE_EPOCH_S), 100, 50, 10, 5)],
            vec![task("t1", "t1", 1)],
        ),
    );
    let row = only_run(&unrecorded);
    assert_eq!(
        (
            row.first_call_context_tokens,
            row.first_call_cache_write_tokens,
            row.peak_context_tokens,
            row.compactions
        ),
        (None, None, None, None),
        "a run captured before the context shape existed is unknown, not zero"
    );
}

#[test]
fn call_stats_read_each_figure_only_over_the_runs_that_recorded_it() {
    let report = build(
        &window(),
        &records(
            vec![
                with_calls(
                    tokens(run("r1", "e1", "t1", BASE_EPOCH_S), 1_000, 400, 0, 600),
                    Some(40),
                    Some(20_000),
                    Some(100_000),
                    Some(1),
                ),
                with_calls(
                    tokens(run("r2", "e2", "t1", BASE_EPOCH_S + 1), 1_000, 100, 0, 900),
                    Some(10),
                    Some(30_000),
                    Some(60_000),
                    Some(0),
                ),
                // A driver whose transcript exposes rounds but no prompt size.
                with_calls(
                    tokens(run("r3", "e3", "t1", BASE_EPOCH_S + 2), 500, 100, 0, 400),
                    Some(20),
                    None,
                    None,
                    None,
                ),
                // Nothing recorded at all.
                run("r4", "e4", "t1", BASE_EPOCH_S + 3),
            ],
            vec![task("t1", "t1", 4)],
        ),
    );
    let calls = &report.overall_calls;
    assert_eq!((calls.runs_with_rounds, calls.rounds), (3, 70));
    assert_eq!(calls.rounds_per_run, Some(70.0 / 3.0));
    // (2,000 + 2,000 + 1,000) tokens over the same three runs' 70 rounds; the
    // fourth run reported neither tokens nor rounds and is in neither side.
    assert_eq!(calls.tokens_per_round, Some(5_000.0 / 70.0));
    assert_eq!(calls.runs_with_first_call_context, 2);
    assert_eq!(calls.median_first_call_context, Some(25_000.0));
    assert_eq!(calls.runs_with_peak_context, 2);
    assert_eq!(calls.median_peak_context, Some(80_000.0));
    assert_eq!(calls.max_peak_context, Some(100_000));
    // Only two runs record compactions: one of them compacted. The run that
    // records none is not a run that did not compact.
    assert_eq!((calls.runs_with_compactions_recorded, calls.runs_compacted), (2, 1));
}

#[test]
fn a_call_ratio_is_absent_when_no_run_contributes_and_never_zero() {
    let none_recorded = build(
        &window(),
        &records(
            vec![
                tokens(run("r1", "e1", "t1", BASE_EPOCH_S), 100, 50, 10, 5),
                run("r2", "e2", "t1", BASE_EPOCH_S + 1),
            ],
            vec![task("t1", "t1", 2)],
        ),
    );
    assert_eq!(none_recorded.overall_calls, boss_protocol::CallStats::default());
    assert_eq!(none_recorded.overall_calls.rounds_per_run, None);
    assert_eq!(none_recorded.overall_calls.tokens_per_round, None);
    assert_eq!(none_recorded.overall_calls.median_peak_context, None);

    // A recorded zero is a figure: a run that made no calls has zero rounds per
    // run, but no tokens per round, because there is no round to divide by.
    let zero_rounds = build(
        &window(),
        &records(
            vec![with_calls(
                tokens(run("r1", "e1", "t1", BASE_EPOCH_S), 100, 50, 10, 5),
                Some(0),
                None,
                None,
                None,
            )],
            vec![task("t1", "t1", 1)],
        ),
    );
    assert_eq!(zero_rounds.overall_calls.rounds_per_run, Some(0.0));
    assert_eq!(zero_rounds.overall_calls.tokens_per_round, None);

    // Rounds without tokens give a rounds-per-run but no tokens-per-round.
    let unmeasured = build(
        &window(),
        &records(
            vec![with_calls(
                run("r1", "e1", "t1", BASE_EPOCH_S),
                Some(8),
                None,
                None,
                None,
            )],
            vec![task("t1", "t1", 1)],
        ),
    );
    assert_eq!(unmeasured.overall_calls.rounds_per_run, Some(8.0));
    assert_eq!(unmeasured.overall_calls.tokens_per_round, None);
}

#[test]
fn every_node_and_group_carries_call_stats_over_its_own_runs() {
    let claude = |id: &str, execution: &str, item: &str, at: i64, rounds: i64, peak: i64| {
        with_calls(
            tokens(run(id, execution, item, at), 100, 50, 10, 5),
            Some(rounds),
            Some(20_000),
            Some(peak),
            Some(0),
        )
    };
    let codex = with_calls(
        with_driver(
            tokens(run("r3", "e3", "t1", BASE_EPOCH_S + 2), 100, 50, 0, 5),
            Some("codex"),
        ),
        Some(4),
        Some(14_000),
        Some(15_000),
        Some(0),
    );
    let recs = records(
        vec![
            claude("r1", "e1", "t1", BASE_EPOCH_S, 10, 50_000),
            claude("r2", "e2", "t2", BASE_EPOCH_S + 1, 30, 90_000),
            codex,
        ],
        vec![task("t1", "t1", 2), task("t2", "t1", 1)],
    );

    // The tree: a task's own runs, and on its chain root the whole chain too.
    let report = build(&window(), &recs);
    let root = &report.tasks[0];
    assert_eq!((root.calls.rounds, root.calls.max_peak_context), (14, Some(50_000)));
    let inclusive = root
        .inclusive_calls
        .as_ref()
        .expect("a chain root carries inclusive calls");
    assert_eq!((inclusive.rounds, inclusive.max_peak_context), (44, Some(90_000)));
    assert_eq!(root.revisions[0].calls.rounds, 30);
    assert_eq!(root.revisions[0].inclusive_calls, None);
    let first_execution = root.executions.iter().find(|e| e.execution_id == "e1").unwrap();
    assert_eq!(first_execution.calls.rounds, 10);
    assert_eq!(report.overall_calls.rounds, 44);

    // Groups: each sees only its own runs, so the driver groups differ.
    let grouped = build(
        &UsageRowsQuery {
            group_by: vec![UsageDimension::Driver],
            ..window()
        },
        &recs,
    );
    let by_driver = |value: &str| {
        grouped
            .groups
            .iter()
            .find(|group| group.key[0].value == value)
            .unwrap_or_else(|| panic!("driver group {value}"))
    };
    assert_eq!(by_driver("claude").calls.rounds, 40);
    assert_eq!(by_driver("claude").calls.max_peak_context, Some(90_000));
    assert_eq!(by_driver("codex").calls.rounds, 4);
    assert_eq!(by_driver("codex").calls.max_peak_context, Some(15_000));
}

#[test]
fn tokens_per_round_counts_codex_cache_reads_once_and_excludes_unknown_convention() {
    // Codex stores gross input (100,000 already includes 80,000 cache reads).
    // Normalised total is (100,000 - 80,000) + 5,000 + 0 + 80,000 = 105,000,
    // not 185,000.
    let codex = with_calls(
        with_driver(
            tokens(run("r_codex", "e1", "t1", BASE_EPOCH_S), 100_000, 5_000, 0, 80_000),
            Some("codex"),
        ),
        Some(10),
        Some(14_000),
        Some(15_000),
        Some(0),
    );
    // Claude reports net input: 20,000 + 5,000 + 0 + 80,000 = 105,000.
    let claude = with_calls(
        tokens(run("r_claude", "e2", "t1", BASE_EPOCH_S + 1), 20_000, 5_000, 0, 80_000),
        Some(10),
        Some(20_000),
        Some(30_000),
        Some(0),
    );
    // Unknown driver has an unknown input convention, so it is excluded from
    // `tokens_per_round` (both numerator and denominator) while still
    // contributing to `rounds_per_run`.
    let unknown = with_calls(
        with_driver(
            tokens(run("r_unknown", "e3", "t1", BASE_EPOCH_S + 2), 999_999, 1, 0, 500_000),
            None,
        ),
        Some(5),
        None,
        None,
        None,
    );

    let codex_only = build(&window(), &records(vec![codex.clone()], vec![task("t1", "t1", 1)]));
    assert_eq!(codex_only.overall_calls.tokens_per_round, Some(105_000.0 / 10.0));

    let mixed = build(
        &window(),
        &records(vec![codex, claude, unknown], vec![task("t1", "t1", 3)]),
    );
    assert_eq!(mixed.overall_calls.runs_with_rounds, 3);
    assert_eq!(mixed.overall_calls.rounds, 25);
    assert_eq!(mixed.overall_calls.rounds_per_run, Some(25.0 / 3.0));
    assert_eq!(mixed.overall_calls.tokens_per_round, Some(210_000.0 / 20.0));
}

#[test]
fn codex_cache_reads_are_counted_once_in_every_total() {
    // The same stored classes: Codex's `input` (100,000) already contains its
    // 80,000 cache reads, Claude's does not.
    let codex = with_driver(
        tokens(run("r_codex", "e1", "t1", BASE_EPOCH_S), 100_000, 5_000, 0, 80_000),
        Some("codex"),
    );
    let claude = tokens(run("r_claude", "e2", "t1", BASE_EPOCH_S + 1), 100_000, 5_000, 0, 80_000);

    let report = build(&window(), &records(vec![codex, claude], vec![task("t1", "t1", 2)]));
    let runs: Vec<_> = report.tasks[0].executions.iter().flat_map(|e| &e.runs).collect();
    let by_id = |id: &str| runs.iter().find(|r| r.run_id == id).copied().unwrap();

    let codex_run = by_id("r_codex");
    assert_eq!(
        codex_run.total_tokens,
        Some(105_000),
        "100k input includes the 80k cache reads"
    );
    let classes = codex_run.tokens.as_ref().expect("measured");
    assert_eq!((classes.input, classes.cache_read), (Some(20_000), Some(80_000)));
    assert_eq!(codex_run.input_convention, InputConvention::Net);

    assert_eq!(
        by_id("r_claude").total_tokens,
        Some(185_000),
        "a net driver sums every class"
    );
    assert_eq!(report.overall.total_tokens, 105_000 + 185_000);
    assert_eq!(report.overall.input_tokens, Some(20_000 + 100_000));
    assert_eq!(report.overall.cache_read_tokens, Some(160_000));
}

#[test]
fn normalise_run_tokens_only_adjusts_codex_and_only_when_both_figures_are_known() {
    use crate::{RunTokens, normalise_run_tokens};
    let stored = RunTokens {
        input: Some(100),
        output: Some(10),
        cache_creation: Some(0),
        cache_read: Some(80),
    };
    let codex = normalise_run_tokens(Some("codex"), stored);
    assert_eq!(
        (codex.input, codex.cache_read, codex.known_total()),
        (Some(20), Some(80), 110)
    );
    for driver in [Some("claude"), Some("grok"), Some("agy"), None] {
        assert_eq!(
            normalise_run_tokens(driver, stored),
            stored,
            "{driver:?} is already net"
        );
    }
    // An unreported class is never invented: the run keeps what it has.
    let no_cache = RunTokens {
        cache_read: None,
        ..stored
    };
    assert_eq!(normalise_run_tokens(Some("codex"), no_cache), no_cache);
    let no_input = RunTokens { input: None, ..stored };
    assert_eq!(normalise_run_tokens(Some("codex"), no_input), no_input);
    // Cache reads larger than input (a malformed row) saturate at zero.
    let skewed = RunTokens {
        cache_read: Some(500),
        ..stored
    };
    assert_eq!(normalise_run_tokens(Some("codex"), skewed).input, Some(0));
}

#[test]
fn a_reply_from_an_engine_without_call_stats_still_decodes_with_empty_ones() {
    let report = build(&window(), &mixed_records());
    let mut json = serde_json::to_value(&report).unwrap();
    json.as_object_mut().unwrap().remove("overall_calls");
    json.as_object_mut().unwrap().remove("overall_tool_calls");
    json["tasks"][0].as_object_mut().unwrap().remove("calls");
    json["tasks"][0].as_object_mut().unwrap().remove("tool_calls");
    let decoded: TokenUsageRowsReport = serde_json::from_value(json).expect("older replies decode");
    assert_eq!(decoded.overall_calls, boss_protocol::CallStats::default());
    assert_eq!(decoded.overall_tool_calls, boss_protocol::ToolCallStats::default());
    assert_eq!(decoded.tasks[0].calls, boss_protocol::CallStats::default());
    assert_eq!(decoded.tasks[0].tool_calls, boss_protocol::ToolCallStats::default());
}

// ── Tool-call class statistics ────────────────────────────────────────────

fn with_tool_calls(mut record: UsageRunRecord, tool_calls: boss_protocol::RunToolCalls) -> UsageRunRecord {
    record.tool_calls_json = Some(serde_json::to_string(&tool_calls).unwrap());
    record
}

#[test]
fn tool_call_stats_average_only_over_runs_that_recorded_them_and_keep_nulls_null() {
    use boss_protocol::{RunToolCalls, ToolCallClassSummary};

    let claude = with_tool_calls(
        tokens(run("r1", "e1", "t1", BASE_EPOCH_S), 100, 50, 10, 5),
        RunToolCalls::builder()
            .file_read(ToolCallClassSummary {
                calls: 10,
                result_bytes: 50_000,
            })
            .search(ToolCallClassSummary {
                calls: 4,
                result_bytes: 8_000,
            })
            .edit(ToolCallClassSummary {
                calls: 2,
                result_bytes: 600,
            })
            .shell_classes_approximate(true)
            .build(),
    );
    let codex = with_tool_calls(
        with_driver(
            tokens(run("r2", "e2", "t2", BASE_EPOCH_S + 1), 100, 50, 0, 5),
            Some("codex"),
        ),
        RunToolCalls::builder()
            .file_read(ToolCallClassSummary {
                calls: 2,
                result_bytes: 10_000,
            })
            .poll(ToolCallClassSummary {
                calls: 6,
                result_bytes: 12_000,
            })
            .wait(ToolCallClassSummary {
                calls: 2,
                result_bytes: 200,
            })
            .ci_watch(ToolCallClassSummary {
                calls: 2,
                result_bytes: 2_400,
            })
            .build_or_test(ToolCallClassSummary {
                calls: 4,
                result_bytes: 24_000,
            })
            .other(ToolCallClassSummary {
                calls: 2,
                result_bytes: 800,
            })
            .shell_classes_approximate(true)
            .poll_requested_yield_ms(180_000)
            .poll_wall_gap_ms(66_000)
            .wait_wall_gap_ms(12_000)
            .build(),
    );
    // Grok has NULL tool_calls_json: must stay NULL on the run row and never
    // dilute per-run averages as zero.
    let grok = with_driver(
        tokens(run("r3", "e3", "t1", BASE_EPOCH_S + 2), 100, 50, 0, 5),
        Some("grok"),
    );

    let recs = records(
        vec![claude, codex, grok],
        vec![task("t1", "t1", 2), task("t2", "t1", 1)],
    );
    let report = build(&window(), &recs);

    let overall = &report.overall_tool_calls;
    assert_eq!(overall.runs_with_tool_calls, 2);
    assert!(overall.shell_classes_approximate);
    assert_eq!(overall.total_calls, 34);
    assert_eq!(overall.calls_per_run, Some(17.0));
    assert_eq!(overall.file_read.calls, 12);
    assert_eq!(overall.file_read.calls_per_run, Some(6.0));
    assert_eq!(overall.file_read.result_bytes, 60_000);
    assert_eq!(overall.file_read.result_bytes_per_run, Some(30_000.0));
    assert_eq!(overall.poll.calls, 6);
    assert_eq!(overall.poll.calls_per_run, Some(3.0));
    assert_eq!(overall.wait.calls_per_run, Some(1.0));
    assert_eq!(overall.ci_watch.calls_per_run, Some(1.0));
    // Only Codex recorded poll yield and wall gap; denominator is 1, never 2 or 3.
    assert_eq!(overall.runs_with_poll_yield, 1);
    assert_eq!(overall.poll_requested_yield_ms, 180_000);
    assert_eq!(overall.poll_requested_yield_ms_per_run, Some(180_000.0));
    assert_eq!(overall.runs_with_poll_wall_gap, 1);
    assert_eq!(overall.poll_wall_gap_ms, 66_000);
    assert_eq!(overall.poll_wall_gap_ms_per_run, Some(66_000.0));
    assert_eq!(overall.runs_with_wait_wall_gap, 1);
    assert_eq!(overall.wait_wall_gap_ms, 12_000);
    assert_eq!(overall.wait_wall_gap_ms_per_run, Some(12_000.0));

    // Tree nodes: root direct has Claude + Grok (1 recorded run), inclusive has all 3 (2 recorded runs).
    let root = &report.tasks[0];
    assert_eq!(root.tool_calls.runs_with_tool_calls, 1);
    assert_eq!(root.tool_calls.file_read.calls_per_run, Some(10.0));
    let inclusive = root
        .inclusive_tool_calls
        .as_ref()
        .expect("chain root carries inclusive tool calls");
    assert_eq!(inclusive.runs_with_tool_calls, 2);
    assert_eq!(inclusive.file_read.calls_per_run, Some(6.0));
    assert_eq!(root.revisions[0].inclusive_tool_calls, None);
    let grok_row = root.executions.iter().find(|e| e.execution_id == "e3").unwrap().runs[0]
        .tool_calls
        .as_ref();
    assert_eq!(grok_row, None, "Grok run keeps tool_calls NULL");

    // Grouped by driver: Grok group has zero denominator -> every ratio is None.
    let grouped = build(
        &UsageRowsQuery {
            group_by: vec![UsageDimension::Driver],
            ..window()
        },
        &recs,
    );
    let by_driver = |value: &str| {
        grouped
            .groups
            .iter()
            .find(|g| g.key[0].value == value)
            .unwrap_or_else(|| panic!("missing group {value}"))
    };
    assert_eq!(by_driver("claude").tool_calls.runs_with_tool_calls, 1);
    assert_eq!(by_driver("claude").tool_calls.file_read.calls_per_run, Some(10.0));
    assert_eq!(by_driver("claude").tool_calls.poll_requested_yield_ms_per_run, None);
    assert_eq!(by_driver("codex").tool_calls.runs_with_tool_calls, 1);
    assert_eq!(by_driver("codex").tool_calls.poll.calls_per_run, Some(6.0));
    assert_eq!(by_driver("grok").tool_calls.runs_with_tool_calls, 0);
    assert_eq!(by_driver("grok").tool_calls.calls_per_run, None);
    assert_eq!(by_driver("grok").tool_calls.file_read.calls_per_run, None);
}

#[test]
fn tool_class_tokens_add_up_per_run_per_stage_and_overall() {
    use boss_protocol::{RoundTokens, RunToolCalls, ToolCallClass, ToolClassTokens};

    let polled = |rounds: i64, cache_read: i64| RunToolCalls {
        round_tokens: Some(ToolClassTokens {
            by_class: [(
                ToolCallClass::Poll,
                RoundTokens {
                    rounds,
                    cache_read,
                    ..Default::default()
                },
            )]
            .into(),
            no_tool_call: RoundTokens::default(),
        }),
        ..Default::default()
    };
    // Codex stores gross input: 100 fresh tokens and 900 cached reads.
    let codex = with_tool_calls(
        with_driver(
            tokens(run("r1", "e1", "t1", BASE_EPOCH_S), 1_000, 50, 0, 900),
            Some("codex"),
        ),
        polled(3, 900),
    );
    let mut claude = with_tool_calls(
        tokens(run("r2", "e2", "t1", BASE_EPOCH_S + 1), 10, 5, 0, 400),
        polled(1, 300),
    );
    let grok = with_driver(
        tokens(run("r3", "e3", "t1", BASE_EPOCH_S + 2), 7, 2, 0, 1),
        Some("grok"),
    );
    let unmeasured = run("r4", "e4", "t1", BASE_EPOCH_S + 3);
    claude.execution_kind = "pr_review".into();
    let recs = records(vec![codex, claude, grok, unmeasured], vec![task("t1", "t1", 1)]);
    let report = build(
        &UsageRowsQuery {
            group_by: vec![UsageDimension::PipelineStage],
            ..window()
        },
        &recs,
    );

    let overall = &report.overall_tool_calls.tool_class;
    assert_eq!(overall.by_class[&ToolCallClass::Poll].cache_read, 1_200);
    assert_eq!(overall.by_class[&ToolCallClass::Poll].rounds, 4);
    assert_eq!((overall.runs_attributed, overall.runs_unattributed), (2, 1));
    assert_eq!(overall.total_tokens(), report.overall.total_tokens);

    assert_eq!(report.groups.len(), 2);
    for group in &report.groups {
        let breakdown = &group.tool_calls.tool_class;
        assert_eq!(
            breakdown.total_tokens(),
            group.measurement.total_tokens,
            "{:?}",
            group.key
        );
    }

    let ungrouped = build(&window(), &recs);
    let row = |execution: &str| {
        let node = ungrouped.tasks[0]
            .executions
            .iter()
            .find(|e| e.execution_id == execution);
        node.unwrap().runs[0].tool_class.clone()
    };
    assert_eq!(row("e1").unwrap().unattributed.total(), 150);
    assert_eq!(row("e3").unwrap().runs_unattributed, 1);
    assert_eq!(row("e4"), None);
}

#[test]
fn a_recorded_zero_tool_calls_run_contributes_to_the_denominator_while_null_does_not() {
    use boss_protocol::RunToolCalls;

    let zero_tools = with_tool_calls(
        tokens(run("r_zero", "e1", "t1", BASE_EPOCH_S), 100, 50, 10, 5),
        RunToolCalls::default(),
    );
    let report = build(&window(), &records(vec![zero_tools], vec![task("t1", "t1", 1)]));
    assert_eq!(report.overall_tool_calls.runs_with_tool_calls, 1);
    assert_eq!(report.overall_tool_calls.calls_per_run, Some(0.0));
    assert_eq!(report.overall_tool_calls.file_read.calls_per_run, Some(0.0));
    assert_eq!(report.overall_tool_calls.poll_requested_yield_ms_per_run, None);
    assert_eq!(report.overall_tool_calls.poll_wall_gap_ms_per_run, None);
    assert_eq!(report.overall_tool_calls.wait_wall_gap_ms_per_run, None);
}

// ── Wire shape ────────────────────────────────────────────────────────────

#[test]
fn the_report_round_trips_through_json_with_unmeasured_tokens_as_null() {
    let report = build(&window(), &mixed_records());
    let json = serde_json::to_value(&report).unwrap();
    let decoded: TokenUsageRowsReport = serde_json::from_value(json.clone()).unwrap();
    assert_eq!(decoded, report);
    let unmeasured_run = json["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|t| t["revisions"].as_array().unwrap().iter())
        .flat_map(|t| t["executions"].as_array().unwrap().iter())
        .flat_map(|e| e["runs"].as_array().unwrap().iter())
        .find(|r| r["coverage"] == "unmeasured")
        .expect("the fixture has an unmeasured revision run");
    assert!(unmeasured_run["tokens"].is_null());
}

#[test]
fn coordinator_runs_are_included_in_totals_grouped_as_coordinator_and_omit_subagents_excluded_caveat() {
    let worker = with_model(
        tokens(run("r_worker", "e_worker", "t1", BASE_EPOCH_S), 100, 20, 10, 200),
        "claude-opus",
    );
    let mut coord_measured = with_model(
        tokens(
            run("coord_run_1", "coord_sess_a", "coordinator:a", BASE_EPOCH_S + 10),
            500,
            100,
            50,
            1_000,
        ),
        "claude-opus",
    );
    coord_measured.execution_kind = boss_protocol::COORDINATOR_USAGE_KIND.into();
    let mut coord_unknown = run("coord_run_2", "coord_sess_b", "coordinator:b", BASE_EPOCH_S + 20);
    coord_unknown.execution_kind = boss_protocol::COORDINATOR_USAGE_KIND.into();
    coord_unknown.usage_unavailable = Some("Coordinator transcript unreadable".into());

    let report = build(
        &window(),
        &records(vec![worker, coord_measured, coord_unknown], vec![task("t1", "t1", 1)]),
    );
    assert_eq!(report.overall.runs_total, 3);
    assert_eq!(report.overall.runs_measured, 2);
    assert_eq!(report.overall.runs_unmeasured, 1);
    assert_eq!(report.overall.total_tokens, 330 + 1_650);

    let coord_m = report
        .coordinator_measurement
        .as_ref()
        .expect("coordinator_measurement must be populated");
    assert_eq!(coord_m.runs_total, 2);
    assert_eq!(coord_m.runs_measured, 1);
    assert_eq!(coord_m.runs_unmeasured, 1);
    assert_eq!(coord_m.total_tokens, 1_650);

    let coord_exec_a = report
        .taskless
        .iter()
        .find(|e| e.execution_id == "coord_sess_a")
        .expect("measured coordinator session in taskless");
    assert_eq!(coord_exec_a.spend_class, SpendClass::Overhead);
    assert!(
        coord_exec_a.runs[0]
            .caveats
            .iter()
            .all(|c| c.code != caveat::SUBAGENTS_EXCLUDED),
        "coordinator capture includes subagents: {:?}",
        coord_exec_a.runs[0].caveats
    );

    let coord_exec_b = report
        .taskless
        .iter()
        .find(|e| e.execution_id == "coord_sess_b")
        .expect("unmeasured coordinator session in taskless");
    assert_eq!(coord_exec_b.runs[0].coverage, RunCoverage::Unmeasured);
    assert_eq!(coord_exec_b.runs[0].total_tokens, None);
    assert!(
        coord_exec_b.runs[0]
            .caveats
            .iter()
            .any(|c| c.code == caveat::USAGE_UNAVAILABLE)
    );

    // Filtering by execution_kind=coordinator isolates coordinator runs.
    let mut filtered_q = window();
    filtered_q.filters = vec![UsageFilter {
        dimension: UsageDimension::ExecutionKind,
        values: vec![boss_protocol::COORDINATOR_USAGE_KIND.into()],
    }];
    let filtered = build(
        &filtered_q,
        &records(
            vec![
                with_model(
                    tokens(run("r_worker", "e_worker", "t1", BASE_EPOCH_S), 100, 20, 10, 200),
                    "claude-opus",
                ),
                {
                    let mut r = with_model(
                        tokens(
                            run("coord_run_1", "coord_sess_a", "coordinator:a", BASE_EPOCH_S + 10),
                            500,
                            100,
                            50,
                            1_000,
                        ),
                        "claude-opus",
                    );
                    r.execution_kind = boss_protocol::COORDINATOR_USAGE_KIND.into();
                    r
                },
            ],
            vec![task("t1", "t1", 1)],
        ),
    );
    assert_eq!(filtered.overall.total_tokens, 1_650);
    assert!(filtered.tasks.is_empty());
    assert_eq!(filtered.taskless.len(), 1);
}

#[test]
fn background_coordinator_runs_are_measured_apart_from_the_interactive_row() {
    let mut interactive = with_model(
        tokens(
            run("coord_run_1", "coord_sess_a", "coordinator:a", BASE_EPOCH_S + 10),
            500,
            100,
            50,
            1_000,
        ),
        "claude-opus",
    );
    interactive.execution_kind = boss_protocol::COORDINATOR_USAGE_KIND.into();
    let mut background = with_model(
        tokens(
            run(
                "bg_coord_run_1",
                "bg_coord_sess_b",
                "bg_coordinator:b",
                BASE_EPOCH_S + 20,
            ),
            40,
            8,
            0,
            0,
        ),
        "claude-opus",
    );
    background.execution_kind = boss_protocol::BG_COORDINATOR_USAGE_KIND.into();
    background.inbound_turns = Some(3);

    let report = build(&window(), &records(vec![interactive, background], vec![]));
    let coord_m = report
        .coordinator_measurement
        .as_ref()
        .expect("interactive coordinator measurement");
    let bg_m = report
        .bg_coordinator_measurement
        .as_ref()
        .expect("background coordinator measurement");
    assert_eq!(coord_m.runs_total, 1);
    assert_eq!(coord_m.total_tokens, 1_650);
    assert_eq!(bg_m.runs_total, 1);
    assert_eq!(bg_m.total_tokens, 48);
    assert_eq!(
        report
            .bg_coordinator_context
            .as_ref()
            .expect("background coordinator context")
            .inbound_turns,
        Some(3)
    );
    let bg_exec = report
        .taskless
        .iter()
        .find(|e| e.kind == boss_protocol::BG_COORDINATOR_USAGE_KIND)
        .expect("background coordinator session in taskless");
    assert_eq!(bg_exec.spend_class, SpendClass::Overhead);
    assert_eq!(
        bg_exec.display_label.as_deref(),
        Some("Background coordinator session b")
    );
    let kind_values = report
        .dimension_values
        .iter()
        .find(|d| d.dimension == UsageDimension::ExecutionKind)
        .expect("execution_kind values");
    assert!(
        kind_values
            .values
            .iter()
            .any(|v| v.value == boss_protocol::BG_COORDINATOR_USAGE_KIND && v.label == "Background Coordinator")
    );
}

// ── Review guide attribution ──────────────────────────────────────────────

/// A review guide run: bound to a source comparison, owned by the task `owner`.
fn guide_run(id: &str, execution: &str, owner: Option<&str>, created: i64) -> UsageRunRecord {
    let mut record = with_driver(run(id, execution, "prgc_1", created), Some("codex"));
    record.execution_kind = "pr_review_guide".into();
    record.owning_task_id = owner.map(str::to_owned);
    record
}

#[test]
fn a_review_guide_run_is_listed_under_the_task_that_owns_its_pr() {
    let recs = records(
        vec![
            tokens(run("r_impl", "e_impl", "t1", BASE_EPOCH_S), 100, 10, 0, 0),
            tokens(
                guide_run("r_guide", "e_guide", Some("t1"), BASE_EPOCH_S + 1),
                200,
                5,
                0,
                40,
            ),
            // A second guide attempt that recorded no usage.
            guide_run("r_guide_failed", "e_guide_failed", Some("t1"), BASE_EPOCH_S + 2),
        ],
        // Four runs ever: the three here and one outside the window.
        vec![task("t1", "t1", 4)],
    );
    let report = build(&window(), &recs);

    assert!(
        report.taskless.is_empty(),
        "a guide with an owning task is not task-less"
    );
    let node = &report.tasks[0];
    let kinds: Vec<(&str, &str)> = node
        .executions
        .iter()
        .map(|e| (e.kind.as_str(), e.work_item_id.as_str()))
        .collect();
    assert_eq!(
        kinds,
        [
            ("task_implementation", "t1"),
            ("pr_review_guide", "prgc_1"),
            ("pr_review_guide", "prgc_1")
        ],
        "the guide keeps its own kind and the comparison it is bound to"
    );
    let guide = &node.executions[1];
    assert_eq!(guide.spend_class, SpendClass::Overhead);
    assert_eq!(
        guide.measurement.total_tokens, 205,
        "the Codex guide run's 40 cached tokens count once"
    );
    assert_eq!(guide.runs[0].input_convention, InputConvention::Net);

    assert_eq!(
        node.direct.total_tokens,
        110 + 205,
        "the task's cost includes its guide"
    );
    assert_eq!(node.direct.runs_total, 3);
    assert_eq!(node.runs_outside_window, 1);
    assert_eq!(report.overall.total_tokens, 315);

    // A guide run with no recorded usage is listed as unknown, never as zero.
    let failed = &node.executions[2].runs[0];
    assert_eq!(failed.coverage, RunCoverage::Unmeasured);
    assert_eq!(failed.tokens, None);
    assert_eq!(failed.total_tokens, None);
    assert_eq!(node.direct.runs_unmeasured, 1);
    assert_eq!(node.direct.runs_zero, 0);

    let split: Vec<(&str, i64)> = node
        .by_spend_class
        .iter()
        .map(|b| (b.label.as_str(), b.measurement.total_tokens))
        .collect();
    assert_eq!(split, [("overhead", 205), ("implementation", 110)]);
}

#[test]
fn review_guide_runs_group_under_their_own_execution_kind_and_their_tasks_product() {
    let recs = records(
        vec![
            tokens(run("r_impl", "e_impl", "t1", BASE_EPOCH_S), 100, 10, 0, 0),
            tokens(
                guide_run("r_guide", "e_guide", Some("t1"), BASE_EPOCH_S + 1),
                200,
                5,
                0,
                40,
            ),
        ],
        vec![task("t1", "t1", 2)],
    );
    let mut by_kind = window();
    by_kind.group_by = vec![UsageDimension::ExecutionKind];
    let report = build(&by_kind, &recs);
    let groups: Vec<(&str, i64, u32)> = report
        .groups
        .iter()
        .map(|g| {
            (
                g.key[0].value.as_str(),
                g.measurement.total_tokens,
                g.measurement.runs_total,
            )
        })
        .collect();
    assert_eq!(groups, [("pr_review_guide", 205, 1), ("task_implementation", 110, 1)]);

    let mut by_product = window();
    by_product.group_by = vec![UsageDimension::Product];
    let report = build(&by_product, &recs);
    assert_eq!(report.groups.len(), 1, "the guide run takes its task's product");
    assert_eq!(report.groups[0].key[0].value, "prod_a");
    assert_eq!(report.groups[0].measurement.total_tokens, 315);
}

#[test]
fn a_review_guide_whose_task_is_gone_is_still_counted_as_taskless() {
    let recs = records(
        vec![
            tokens(
                guide_run("r_deleted", "e_deleted", Some("t_deleted"), BASE_EPOCH_S),
                7,
                1,
                0,
                0,
            ),
            tokens(guide_run("r_unowned", "e_unowned", None, BASE_EPOCH_S + 1), 9, 1, 0, 0),
        ],
        Vec::new(),
    );
    let report = build(&window(), &recs);
    assert!(report.tasks.is_empty());
    assert_eq!(report.taskless.len(), 2);
    assert!(report.taskless.iter().all(|e| e.kind == "pr_review_guide"));
    assert_eq!(report.overall.total_tokens, 18);
    assert_eq!(report.overall.runs_total, 2);
}

#[test]
fn end_reason_groups_and_filters_runs_with_human_readable_labels() {
    let mut delivered = tokens(run("r_del", "e_del", "t1", BASE_EPOCH_S), 100, 20, 0, 0);
    delivered.execution_run_done_outcome = Some("delivered".to_owned());

    let mut blocked = tokens(run("r_blk", "e_blk", "t2", BASE_EPOCH_S + 10), 200, 30, 0, 0);
    blocked.execution_status = "failed".to_owned();
    blocked.execution_run_done_outcome = Some("blocked".to_owned());

    let mut stale = tokens(run("r_stl", "e_stl", "t3", BASE_EPOCH_S + 20), 300, 40, 0, 0);
    stale.execution_status = "orphaned".to_owned();
    stale.execution_error_text = Some("stale-worker-reconcile: no hook event since 2026-11-28T00:00:00Z".to_owned());

    let mut redundant = tokens(run("r_red", "e_red", "t4", BASE_EPOCH_S + 30), 50, 10, 0, 0);
    redundant.execution_status = "abandoned".to_owned();
    redundant.execution_abandon_reason = Some("redundant_duplicate".to_owned());

    let recs = records(
        vec![delivered, blocked, stale, redundant],
        vec![
            task("t1", "t1", 1),
            task("t2", "t2", 1),
            task("t3", "t3", 1),
            task("t4", "t4", 1),
        ],
    );

    let mut q = window();
    q.group_by = vec![UsageDimension::EndReason];
    let report = build(&q, &recs);
    let groups: Vec<(&str, &str, i64)> = report
        .groups
        .iter()
        .map(|g| {
            (
                g.key[0].value.as_str(),
                g.key[0].label.as_str(),
                g.measurement.total_tokens,
            )
        })
        .collect();
    assert_eq!(
        groups,
        [
            (
                "orphaned:stale_worker_reconcile",
                "Orphaned: stale worker reconcile",
                340
            ),
            ("failed:declared_blocked", "Failed: declared blocked", 230),
            ("completed:delivered", "Completed: delivered", 120),
            ("abandoned:redundant_duplicate", "Abandoned: redundant duplicate", 60),
        ]
    );

    let mut filtered = window();
    filtered.filters = vec![filter(UsageDimension::EndReason, &["failed:declared_blocked"])];
    let filtered_report = build(&filtered, &recs);
    assert_eq!(filtered_report.overall.runs_total, 1);
    assert_eq!(filtered_report.overall.total_tokens, 230);
}

#[test]
fn overlapping_execution_caveat_marks_live_implementation_overlaps_only() {
    // 1. Overlapping implementation executions on `t_overlap`: [100, 300) and [200, 400).
    let mut ov_a = tokens(run("r_ov_a", "e_ov_a", "t_overlap", BASE_EPOCH_S + 100), 100, 10, 0, 0);
    ov_a.execution_started_at_epoch_s = Some(BASE_EPOCH_S + 100);
    ov_a.execution_finished_at_epoch_s = Some(BASE_EPOCH_S + 300);

    let mut ov_b = tokens(run("r_ov_b", "e_ov_b", "t_overlap", BASE_EPOCH_S + 200), 100, 10, 0, 0);
    ov_b.driver = RecordedDriver::LaunchTuple("codex".to_owned());
    ov_b.execution_started_at_epoch_s = Some(BASE_EPOCH_S + 200);
    ov_b.execution_finished_at_epoch_s = Some(BASE_EPOCH_S + 400);

    // 2. Sequential back-to-back executions on `t_seq`: [100, 200) and [200, 300) -> no overlap.
    let mut seq_a = tokens(run("r_seq_a", "e_seq_a", "t_seq", BASE_EPOCH_S + 100), 100, 10, 0, 0);
    seq_a.execution_started_at_epoch_s = Some(BASE_EPOCH_S + 100);
    seq_a.execution_finished_at_epoch_s = Some(BASE_EPOCH_S + 200);

    let mut seq_b = tokens(run("r_seq_b", "e_seq_b", "t_seq", BASE_EPOCH_S + 200), 100, 10, 0, 0);
    seq_b.execution_started_at_epoch_s = Some(BASE_EPOCH_S + 200);
    seq_b.execution_finished_at_epoch_s = Some(BASE_EPOCH_S + 300);

    // 3. Open-ended still-live execution on `t_live`: [100, None) overlapped by [150, 250).
    let mut live_a = tokens(run("r_live_a", "e_live_a", "t_live", BASE_EPOCH_S + 100), 100, 10, 0, 0);
    live_a.execution_status = "running".to_owned();
    live_a.execution_started_at_epoch_s = Some(BASE_EPOCH_S + 100);
    live_a.execution_finished_at_epoch_s = None;

    let mut live_b = tokens(run("r_live_b", "e_live_b", "t_live", BASE_EPOCH_S + 150), 100, 10, 0, 0);
    live_b.execution_started_at_epoch_s = Some(BASE_EPOCH_S + 150);
    live_b.execution_finished_at_epoch_s = Some(BASE_EPOCH_S + 250);

    // 4. Concurrent PR review executions on `t_review` -> NOT implementation, no overlap caveat.
    let mut rev_a = tokens(run("r_rev_a", "e_rev_a", "t_review", BASE_EPOCH_S + 100), 100, 10, 0, 0);
    rev_a.execution_kind = "pr_review".to_owned();
    rev_a.execution_started_at_epoch_s = Some(BASE_EPOCH_S + 100);
    rev_a.execution_finished_at_epoch_s = Some(BASE_EPOCH_S + 300);

    let mut rev_b = tokens(run("r_rev_b", "e_rev_b", "t_review", BASE_EPOCH_S + 150), 100, 10, 0, 0);
    rev_b.execution_kind = "pr_review".to_owned();
    rev_b.execution_started_at_epoch_s = Some(BASE_EPOCH_S + 150);
    rev_b.execution_finished_at_epoch_s = Some(BASE_EPOCH_S + 350);

    // 5. Never-started execution alongside a live one on `t_unstarted` -> no overlap caveat.
    let mut unstarted_a = tokens(
        run("r_un_a", "e_un_a", "t_unstarted", BASE_EPOCH_S + 100),
        100,
        10,
        0,
        0,
    );
    unstarted_a.execution_started_at_epoch_s = Some(BASE_EPOCH_S + 100);
    unstarted_a.execution_finished_at_epoch_s = Some(BASE_EPOCH_S + 300);

    let mut unstarted_b = tokens(run("r_un_b", "e_un_b", "t_unstarted", BASE_EPOCH_S + 150), 0, 0, 0, 0);
    unstarted_b.execution_status = "failed".to_owned();
    unstarted_b.execution_started_at_epoch_s = None;
    unstarted_b.execution_finished_at_epoch_s = Some(BASE_EPOCH_S + 150);

    // 6. Multi-run single execution on `t_multi` -> must never overlap itself.
    let mut multi_1 = tokens(run("r_m1", "e_multi", "t_multi", BASE_EPOCH_S + 100), 100, 10, 0, 0);
    multi_1.execution_started_at_epoch_s = Some(BASE_EPOCH_S + 100);
    multi_1.execution_finished_at_epoch_s = Some(BASE_EPOCH_S + 300);
    let mut multi_2 = tokens(run("r_m2", "e_multi", "t_multi", BASE_EPOCH_S + 200), 100, 10, 0, 0);
    multi_2.execution_started_at_epoch_s = Some(BASE_EPOCH_S + 100);
    multi_2.execution_finished_at_epoch_s = Some(BASE_EPOCH_S + 300);

    let recs = records(
        vec![
            ov_a,
            ov_b,
            seq_a,
            seq_b,
            live_a,
            live_b,
            rev_a,
            rev_b,
            unstarted_a,
            unstarted_b,
            multi_1,
            multi_2,
        ],
        vec![
            task("t_overlap", "t_overlap", 2),
            task("t_seq", "t_seq", 2),
            task("t_live", "t_live", 2),
            task("t_review", "t_review", 2),
            task("t_unstarted", "t_unstarted", 2),
            task("t_multi", "t_multi", 2),
        ],
    );

    let report = build(&window(), &recs);
    let overlap_detail = |run_id: &str| -> Option<String> {
        report
            .tasks
            .iter()
            .flat_map(|t| t.executions.iter())
            .flat_map(|e| e.runs.iter())
            .find(|r| r.run_id == run_id)
            .and_then(|r| r.caveats.iter().find(|c| c.code == caveat::OVERLAPPING_EXECUTION))
            .and_then(|c| c.detail.clone())
    };
    assert_eq!(overlap_detail("r_ov_a").as_deref(), Some("e_ov_b"));
    assert_eq!(overlap_detail("r_ov_b").as_deref(), Some("e_ov_a"));
    assert_eq!(overlap_detail("r_live_a").as_deref(), Some("e_live_b"));
    assert_eq!(overlap_detail("r_live_b").as_deref(), Some("e_live_a"));
    for non_overlapping in [
        "r_seq_a", "r_seq_b", "r_rev_a", "r_rev_b", "r_un_a", "r_un_b", "r_m1", "r_m2",
    ] {
        assert_eq!(
            overlap_detail(non_overlapping),
            None,
            "{non_overlapping} must not carry overlapping_execution"
        );
    }
    let count = report
        .coverage
        .by_caveat
        .iter()
        .find(|c| c.code == caveat::OVERLAPPING_EXECUTION)
        .map_or(0, |c| c.runs);
    assert_eq!(count, 4);

    // Filtering to Claude must still keep `r_ov_a`'s overlap against Codex `e_ov_b`.
    let mut filtered = window();
    filtered.filters = vec![filter(UsageDimension::Driver, &["claude"])];
    let filtered_report = build(&filtered, &recs);
    let ov_a_filtered = filtered_report
        .tasks
        .iter()
        .flat_map(|t| t.executions.iter())
        .flat_map(|e| e.runs.iter())
        .find(|r| r.run_id == "r_ov_a")
        .unwrap();
    assert_eq!(
        ov_a_filtered
            .caveats
            .iter()
            .find(|c| c.code == caveat::OVERLAPPING_EXECUTION)
            .and_then(|c| c.detail.as_deref()),
        Some("e_ov_b")
    );
}

#[path = "provenance_tests.rs"]
mod provenance;

#[path = "dimension_tests.rs"]
mod dimensions;

#[path = "coordinator_context_tests.rs"]
mod coordinator_context;

#[test]
fn large_codex_revision_record_counts_cache_reads_once() {
    // Stored classes from the completed revision on mono#4045, read via
    // `boss cost top --since 7d --limit 10 --json` on 2026-12-02.
    let run = with_driver(
        tokens(
            run("large", "revision", "family", BASE_EPOCH_S),
            64_042_623,
            103_078,
            0,
            63_717_632,
        ),
        Some("codex"),
    );
    let report = build(&window(), &records(vec![run], vec![task("family", "family", 1)]));
    assert_eq!(64_042_623 + 103_078 + 63_717_632, 127_863_333);
    assert_eq!(report.overall.total_tokens, 64_145_701);
}

#[test]
fn mixed_driver_rows_value_kiro_credits_in_dollars_and_keep_them_out_of_token_totals() {
    use boss_protocol::{DRIVER_SLUG_KIRO, PROVIDER_CREDIT_UNIT_KIRO, RunProviderCredits};

    struct PricedCredits(f64);
    impl UsdEstimator for PricedCredits {
        fn estimate_usd(&self, model: &str, _tokens: PricedTokens) -> Option<f64> {
            model.starts_with("claude").then_some(1.5)
        }
        fn credit_usd_per_unit(&self, unit: &str) -> Option<f64> {
            (unit == PROVIDER_CREDIT_UNIT_KIRO).then_some(self.0)
        }
    }

    let claude = with_model(
        tokens(run("r_claude", "e_claude", "t_claude", BASE_EPOCH_S), 100, 20, 10, 50),
        "claude-sonnet-5",
    );
    let mut kiro_full = with_model(
        with_driver(
            run("r_kiro_full", "e_kiro_1", "t_kiro", BASE_EPOCH_S + 1),
            Some(DRIVER_SLUG_KIRO),
        ),
        "claude-sonnet-5",
    );
    kiro_full.usage_unavailable = Some(crate::classify::DEFAULT_NO_TOKEN_USAGE_REASON.to_owned());
    kiro_full.provider_credits = Some(
        RunProviderCredits::builder()
            .unit(PROVIDER_CREDIT_UNIT_KIRO)
            .main(0.0891193294527363)
            .auxiliary(0.0058450264013267)
            .delegated(0.0)
            .basis("session_cumulative")
            .build(),
    );
    let mut kiro_aux = with_model(
        with_driver(
            run("r_kiro_aux", "e_kiro_2", "t_kiro", BASE_EPOCH_S + 2),
            Some(DRIVER_SLUG_KIRO),
        ),
        "claude-sonnet-5",
    );
    kiro_aux.provider_credits = Some(
        RunProviderCredits::builder()
            .unit(PROVIDER_CREDIT_UNIT_KIRO)
            .auxiliary(0.0125)
            .build(),
    );

    let input_records = || {
        records(
            vec![claude.clone(), kiro_full.clone(), kiro_aux.clone()],
            vec![task("t_claude", "t_claude", 1), task("t_kiro", "t_kiro", 2)],
        )
    };
    let report = build_usage_rows_report(&window(), &input_records(), Some(&PricedCredits(0.04)));

    let kiro_credits = 0.0891193294527363 + 0.0058450264013267 + 0.0125;
    let derived_usd = kiro_credits * 0.04;
    assert_eq!(report.overall.runs_total, 3);
    assert_eq!(report.overall.runs_measured, 1);
    assert_eq!(report.overall.runs_unmeasured, 0);
    assert_eq!(report.overall.runs_zero, 0);
    assert_eq!(report.overall.runs_excluded_credit_billed, 2);
    // Token totals are unchanged by Kiro runs.
    assert_eq!(report.overall.total_tokens, 180);
    assert!((report.overall.estimated_usd.unwrap() - (1.5 + derived_usd)).abs() < 1e-9);
    assert!(!report.overall.estimated_usd_partial);
    assert!(report.pricing_gaps.is_empty());
    assert_eq!(report.overall.credit_derived_usd.len(), 1);
    assert!((report.overall.credit_derived_usd[0].credits - kiro_credits).abs() < 1e-12);
    assert!((report.overall.credit_derived_usd[0].usd_per_credit - 0.04).abs() < 1e-12);
    assert!((report.overall.credit_derived_usd[0].usd - derived_usd).abs() < 1e-12);

    // Overriding the configured rate changes the derived dollars only.
    let overridden = build_usage_rows_report(&window(), &input_records(), Some(&PricedCredits(0.10)));
    let overridden_usd = kiro_credits * 0.10;
    assert!((overridden.overall.estimated_usd.unwrap() - (1.5 + overridden_usd)).abs() < 1e-9);
    assert_eq!(overridden.overall.total_tokens, 180);
    assert!((overridden.overall.credit_derived_usd[0].usd - overridden_usd).abs() < 1e-12);
    assert!((overridden.overall.credit_derived_usd[0].credits - kiro_credits).abs() < 1e-12);
    assert_eq!(report.coverage.runs_total, 1);
    assert_eq!(report.coverage.runs_complete, 1);
    assert_eq!(report.coverage.runs_unmeasured, 0);
    assert_eq!(report.coverage.runs_excluded_credit_billed, 2);
    assert!(
        report
            .coverage
            .notes
            .iter()
            .any(|n| n.code == note::CREDIT_BILLED_EXCLUDED)
    );

    let credits = &report.overall.provider_credits[0];
    assert_eq!(credits.unit, PROVIDER_CREDIT_UNIT_KIRO);
    assert_eq!(credits.runs_with_credits, 2);
    assert_eq!(credits.runs_with_main, 1);
    assert!(credits.main_partial());
    assert!((credits.main.unwrap() - 0.0891193294527363).abs() < 1e-12);
    assert_eq!(credits.runs_with_auxiliary, 2);
    assert!((credits.auxiliary.unwrap() - 0.0183450264013267).abs() < 1e-12);
    assert_eq!(credits.runs_with_delegated, 1);
    assert_eq!(credits.delegated, Some(0.0));

    let kiro_task = report.tasks.iter().find(|t| t.task_id == "t_kiro").unwrap();
    let kiro_row = &kiro_task.executions[0].runs[0];
    assert_eq!(kiro_row.tokens, None);
    assert_eq!(kiro_row.total_tokens, None);
    let row_credits = 0.0891193294527363 + 0.0058450264013267;
    assert!((kiro_row.estimated_usd.unwrap() - row_credits * 0.04).abs() < 1e-12);
    assert!(kiro_row.unpriceable_cause.is_none());
    let row_derived = kiro_row.credit_derived_usd.as_ref().unwrap();
    assert!((row_derived.credits - row_credits).abs() < 1e-12);
    assert!((row_derived.usd_per_credit - 0.04).abs() < 1e-12);
    assert_eq!(kiro_row.usage_unavailable, None);
    assert!(kiro_row.caveats.iter().any(|c| c.code == caveat::CREDIT_BILLED));
    assert!(!kiro_row.caveats.iter().any(|c| c.code == caveat::USAGE_UNAVAILABLE));
    assert_eq!(
        kiro_row.provider_credits.as_ref().unwrap().unit,
        PROVIDER_CREDIT_UNIT_KIRO
    );
}

#[test]
fn series_excludes_kiro_from_buckets_shares_and_ratios_and_reports_excluded_count_and_credits() {
    use boss_protocol::{DRIVER_SLUG_KIRO, PROVIDER_CREDIT_UNIT_KIRO, RunProviderCredits, UsageBucketWidth};

    let day0 = (BASE_EPOCH_S / DAY) * DAY;
    let mut claude_run = with_model(
        tokens(run("r_c", "e_c", "t_c", day0 + 60), 1_000, 200, 0, 0),
        "claude-sonnet-5",
    );
    claude_run.agent_active_ms = Some(3_600_000);
    let mut kiro_run = with_model(
        with_driver(run("r_k", "e_k", "t_k", day0 + 120), Some(DRIVER_SLUG_KIRO)),
        "claude-sonnet-5",
    );
    kiro_run.agent_active_ms = Some(3_600_000);
    kiro_run.provider_credits = Some(
        RunProviderCredits::builder()
            .unit(PROVIDER_CREDIT_UNIT_KIRO)
            .main(0.125)
            .auxiliary(0.01)
            .build(),
    );

    let mut t_c = task("t_c", "t_c", 1);
    t_c.completed_at_epoch_s = Some(day0 + 300);
    let mut t_k = task("t_k", "t_k", 1);
    t_k.completed_at_epoch_s = Some(day0 + 360);

    let finished_exec = |exec_id: &str, item_id: &str, driver: &str, pr_url: &str| {
        UsageExecutionRecord::builder()
            .execution_id(exec_id)
            .work_item_id(item_id)
            .execution_kind("task_implementation")
            .execution_status("completed")
            .execution_created_at_epoch_s(day0 + 60)
            .execution_finished_at_epoch_s(day0 + 240)
            .execution_pr_url(pr_url)
            .driver(RecordedDriver::LaunchTuple(driver.to_owned()))
            .build()
    };

    let series_query = UsageSeriesQuery::builder()
        .since_epoch_s(day0)
        .until_epoch_s(day0 + DAY)
        .generated_at_epoch_s(day0 + DAY)
        .capture_start_epoch_s(CAPTURE_START)
        .completed_at_start_epoch_s(CAPTURE_START)
        .retention_max_age_secs(RETENTION)
        .bucket(UsageBucketWidth::Day)
        .build();

    let report = build_usage_series_report(
        &series_query,
        &UsageSeriesRecords {
            runs: vec![claude_run, kiro_run],
            finished_executions: vec![
                finished_exec("e_c", "t_c", "claude", "https://example/pr/1"),
                finished_exec("e_k", "t_k", DRIVER_SLUG_KIRO, "https://example/pr/2"),
            ],
            tasks: vec![t_c, t_k],
        },
        Some(&priced_only_claude),
    );

    assert_eq!(report.buckets.len(), 1);
    let cell = &report.buckets[0].cells[0];
    assert_eq!(cell.measurement.runs_total, 2);
    assert_eq!(cell.measurement.runs_measured, 1);
    assert_eq!(cell.measurement.runs_excluded_credit_billed, 1);
    assert_eq!(cell.measurement.total_tokens, 1_200);
    assert_eq!(cell.executions_completed, 1);
    assert_eq!(cell.tasks_completed, 1);
    assert_eq!(cell.distinct_prs, 1);
    // Kiro never diluted any denominator as zero!
    assert_eq!(cell.ratios.tokens_per_run, Some(1_200.0));
    assert_eq!(cell.ratios.tokens_per_completed_execution, Some(1_200.0));
    assert_eq!(cell.ratios.tokens_per_active_hour, Some(1_200.0));
    assert_eq!(cell.ratios.tokens_per_completed_task, Some(1_200.0));
    assert_eq!(cell.ratios.tokens_per_pr, Some(1_200.0));

    assert_eq!(report.coverage.runs_excluded_credit_billed, 1);
    assert_eq!(report.coverage.executions_excluded_credit_billed, 1);
    assert_eq!(report.coverage.tasks_excluded_credit_billed, 1);
    assert!(
        report
            .coverage
            .notes
            .iter()
            .any(|n| n.code == note::CREDIT_BILLED_EXCLUDED)
    );
    assert_eq!(report.coverage.excluded_credit_totals.len(), 1);
    assert_eq!(report.coverage.excluded_credit_totals[0].main, Some(0.125));
    assert_eq!(report.coverage.excluded_credit_totals[0].auxiliary, Some(0.01));
    assert_eq!(report.coverage.excluded_credit_totals[0].delegated, None);
    assert!(report.pricing_gaps.is_empty());
}

#[test]
fn synthetic_observed_model_attributes_to_launch_model_while_preserving_observed_caveat() {
    let mut synthetic = with_model(
        tokens(run("r_synth", "e_synth", "t1", BASE_EPOCH_S), 1_000, 100, 0, 0),
        "<synthetic>",
    );
    synthetic.execution_model = Some("claude-opus".into());

    let mut query = window();
    query.group_by = vec![UsageDimension::Model];
    let report = build_usage_rows_report(
        &query,
        &records(vec![synthetic], vec![task("t1", "t1", 1)]),
        Some(&priced_only_claude),
    );
    assert_eq!(report.groups.len(), 1);
    assert_eq!(report.groups[0].key[0].value, "claude-opus");
    assert_eq!(report.overall.estimated_usd, Some(1.5));
    assert!(report.pricing_gaps.is_empty());
    let row = &report.groups[0].tasks[0].executions[0].runs[0];
    assert_eq!(row.model_observed.as_deref(), Some("<synthetic>"));
    assert!(row.caveats.iter().any(|c| c.code == caveat::SYNTHETIC_MODEL));
}

#[test]
fn codex_with_unreported_cache_creation_is_partial_and_still_reaches_model_pricing() {
    let mut codex = with_driver(run("r_codex", "e_codex", "t1", BASE_EPOCH_S), Some("codex"));
    codex.input_tokens = Some(16_400);
    codex.cache_read_tokens = Some(12_288);
    codex.output_tokens = Some(140);
    codex.cache_creation_tokens = None;
    codex.run_model = Some("gpt-5.6-terra".into());

    let report = build_usage_rows_report(
        &window(),
        &records(vec![codex], vec![task("t1", "t1", 1)]),
        Some(&priced_only_claude),
    );
    let row = only_run(&report);
    assert_eq!(row.coverage, RunCoverage::Partial);
    assert_eq!(
        row.caveats
            .iter()
            .find(|c| c.code == caveat::TOKENS_PARTIAL)
            .and_then(|c| c.detail.as_deref()),
        Some("not provided by driver: cache_creation")
    );
    assert_eq!(row.unpriceable_cause.as_deref(), Some(cause::UNKNOWN_MODEL));
}
