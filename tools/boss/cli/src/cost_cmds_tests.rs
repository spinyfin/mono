//! Tests for `cost_cmds`.

use super::*;

#[test]
fn parse_epoch_bound_accepts_relative_durations_case_insensitively() {
    let now = 2_000_000_000;
    assert_eq!(parse_epoch_bound("7d", now).unwrap(), now - 7 * 86_400);
    assert_eq!(parse_epoch_bound("2W", now).unwrap(), now - 2 * 604_800);
    assert_eq!(parse_epoch_bound("24H", now).unwrap(), now - 24 * 3_600);
}

#[test]
fn parse_epoch_bound_accepts_rfc3339() {
    assert_eq!(parse_epoch_bound("2026-07-01T00:00:00Z", 0).unwrap(), 1_782_864_000);
}

#[test]
fn parse_epoch_bound_rejects_unparseable_input() {
    let err = parse_epoch_bound("yesterday-ish", 0).unwrap_err();
    assert!(err.to_string().contains("could not parse"));
}

#[test]
fn resolve_window_rejects_empty_or_reversed_ranges() {
    let err = resolve_window("0h", Some("0h")).unwrap_err();
    assert!(err.to_string().contains("--until must be after --since"));
}

#[test]
fn experiment_and_pipeline_dimensions_parse_in_cli_requests() {
    use clap::Parser;
    #[derive(Parser)]
    struct Rows {
        #[command(flatten)]
        args: CostRowsArgs,
    }
    let rows = Rows::try_parse_from([
        "rows",
        "--since",
        "14d",
        "--experiment",
        "batched_search",
        "--group-by",
        "experiment_arm,pipeline_stage",
        "--filter",
        "pipeline_stage=ci_fix_revision",
        "--filter",
        "experiment_arm=treatment,control",
    ])
    .unwrap();
    assert_eq!(rows.args.experiment.as_deref(), Some("batched_search"));
    assert_eq!(
        rows.args.group_by,
        vec![
            boss_protocol::UsageDimension::ExperimentArm,
            boss_protocol::UsageDimension::PipelineStage
        ]
    );
    assert_eq!(rows.args.filters[1].values, ["treatment", "control"]);
    #[derive(Parser)]
    struct Series {
        #[command(flatten)]
        args: CostSeriesArgs,
    }
    let series = Series::try_parse_from([
        "series",
        "--since",
        "14d",
        "--experiment",
        "batched_search",
        "--group-by",
        "experiment_arm",
    ])
    .unwrap();
    assert_eq!(series.args.experiment.as_deref(), Some("batched_search"));
    assert_eq!(series.args.group_by, Some(boss_protocol::UsageDimension::ExperimentArm));
    let set = parse_usage_filter(r#"experiment_arm={"zeta":"control","alpha":"treatment"}"#).unwrap();
    assert_eq!(set.values, [r#"{"alpha":"treatment","zeta":"control"}"#]);

    let by_end_reason = Rows::try_parse_from([
        "rows",
        "--since",
        "7d",
        "--group-by",
        "end_reason",
        "--filter",
        "end_reason=failed:declared_blocked,orphaned:stale_worker_reconcile",
    ])
    .unwrap();
    assert_eq!(
        by_end_reason.args.group_by,
        vec![boss_protocol::UsageDimension::EndReason]
    );
    assert_eq!(
        by_end_reason.args.filters[0].dimension,
        boss_protocol::UsageDimension::EndReason
    );
    assert_eq!(
        by_end_reason.args.filters[0].values,
        ["failed:declared_blocked", "orphaned:stale_worker_reconcile"]
    );
}

#[test]
fn parse_usage_filter_accepts_dimension_and_values() {
    let filter = parse_usage_filter("driver=claude, codex").unwrap();
    assert_eq!(filter.dimension, boss_protocol::UsageDimension::Driver);
    assert_eq!(filter.values, ["claude", "codex"]);
    assert!(parse_usage_filter("driver").unwrap_err().contains("DIMENSION=VALUE"));
    assert!(
        parse_usage_filter("driver=")
            .unwrap_err()
            .contains("at least one value")
    );
    assert!(
        parse_usage_filter("flavour=x")
            .unwrap_err()
            .contains("unknown usage dimension")
    );
}

fn measurement(runs_total: u32, runs_measured: u32, total_tokens: i64) -> CostMeasurement {
    CostMeasurement::builder()
        .agent_active_ms(0)
        .estimated_usd_partial(false)
        .runs_measured(runs_measured)
        .runs_total(runs_total)
        .runs_unmeasured(runs_total - runs_measured)
        .runs_zero(0)
        .total_tokens(total_tokens)
        .maybe_input_tokens((runs_measured > 0).then_some(total_tokens))
        .build()
}

fn usage_run(
    id: &str,
    coverage: boss_protocol::RunCoverage,
    total: Option<i64>,
    caveat: &str,
) -> boss_protocol::RunUsageRow {
    boss_protocol::RunUsageRow::builder()
        .run_id(id)
        .coverage(coverage)
        .created_at_epoch_s(1)
        .host_id("local")
        .input_convention(boss_protocol::InputConvention::Net)
        .status("completed")
        .caveats(vec![boss_protocol::UsageCaveat {
            code: caveat.to_owned(),
            detail: None,
        }])
        .maybe_total_tokens(total)
        .build()
}

fn usage_execution(
    runs: Vec<boss_protocol::RunUsageRow>,
    driver: Option<&str>,
) -> boss_protocol::ExecutionUsageNode {
    boss_protocol::ExecutionUsageNode::builder()
        .execution_id("exec_1")
        .work_item_id("task_1")
        .created_at_epoch_s(1)
        .driver_source(boss_protocol::DriverSource::LaunchTuple)
        .kind("chore_implementation")
        .measurement(measurement(runs.len() as u32, 1, 40))
        .spend_class(boss_protocol::SpendClass::Implementation)
        .status("completed")
        .runs(runs)
        .maybe_driver(driver.map(str::to_owned))
        .build()
}

fn usage_task(
    id: &str,
    short_id: i64,
    revisions: Vec<boss_protocol::TaskUsageNode>,
) -> boss_protocol::TaskUsageNode {
    let chain = !revisions.is_empty();
    boss_protocol::TaskUsageNode::builder()
        .task_id(id)
        .chain_root_id(id)
        .direct(measurement(2, 1, 40))
        .is_chain_root(true)
        .kind("chore")
        .name("Fix cursor flicker")
        .product_id("prod_1")
        .runs_outside_window(3)
        .status("done")
        .executions(vec![usage_execution(
            vec![
                usage_run(
                    "run_known",
                    boss_protocol::RunCoverage::Partial,
                    Some(40),
                    "tokens_partial",
                ),
                usage_run(
                    "run_unknown",
                    boss_protocol::RunCoverage::Unmeasured,
                    None,
                    "pre_capture",
                ),
            ],
            None,
        )])
        .revisions(revisions)
        .maybe_inclusive(chain.then(|| measurement(3, 2, 70)))
        .short_id(short_id)
        .build()
}

#[test]
fn usage_rows_show_unknown_never_zero_and_the_chain_total_beside_direct() {
    let revision = usage_task("task_rev", 8, Vec::new());
    let root = usage_task("task_root", 7, vec![revision]);
    let rows = usage_tree_rows(&[root], &[], UsageDepth::Run, false);
    let cells: Vec<String> = rows.iter().map(|row| row.join(" | ")).collect();

    // Task row: direct tokens, the chain's inclusive total, and the runs outside the window.
    assert!(
        cells[0].contains("40") && cells[0].contains("(70 incl. revisions)"),
        "{}",
        cells[0]
    );
    assert!(cells[0].contains("1/2 (+3 outside window)"), "{}", cells[0]);
    // The execution has no recorded driver: it says so rather than guessing.
    assert!(cells[1].contains("not recorded"), "{}", cells[1]);
    // A partial run's total is a floor; an unmeasured run is unknown and never 0.
    assert!(
        cells[2].contains("40 (partial)") && cells[2].contains("tokens_partial"),
        "{}",
        cells[2]
    );
    assert!(
        cells[3].contains("unknown") && cells[3].contains("pre_capture"),
        "{}",
        cells[3]
    );
    assert!(!cells[3].contains("| 0 |"), "{}", cells[3]);
    // The revision nests under its root.
    assert!(cells[4].contains("↳") && cells[4].contains("T8"), "{}", cells[4]);
}

#[test]
fn a_chain_root_with_no_runs_of_its_own_prints_a_dash_not_zero() {
    let mut root = usage_task("task_root", 7, vec![usage_task("task_rev", 8, Vec::new())]);
    root.direct = measurement(0, 0, 0);
    root.executions.clear();
    let rows = usage_tree_rows(&[root], &[], UsageDepth::Task, false);
    assert!(
        rows[0][5].starts_with("—") && rows[0][5].contains("incl. revisions"),
        "{:?}",
        rows[0]
    );
}

#[test]
fn usage_rows_stop_at_the_requested_depth_and_label_taskless_executions() {
    let taskless = usage_execution(
        vec![usage_run(
            "run_guide",
            boss_protocol::RunCoverage::Measured,
            Some(5),
            "gross_input",
        )],
        Some("codex"),
    );
    let at_task = usage_tree_rows(&[usage_task("task_a", 1, Vec::new())], &[], UsageDepth::Task, false);
    assert_eq!(at_task.len(), 1);
    let at_execution = usage_tree_rows(
        &[usage_task("task_a", 1, Vec::new())],
        std::slice::from_ref(&taskless),
        UsageDepth::Execution,
        false,
    );
    assert_eq!(
        at_execution.len(),
        4,
        "task, its execution, the no-task header, that execution"
    );
    assert!(
        at_execution[2][0].starts_with("(no task) task_1"),
        "{:?}",
        at_execution[2]
    );
    assert!(!at_execution.iter().any(|row| row[0].contains("run ")));

    let mut coord_exec = usage_execution(
        vec![usage_run(
            "coord_run_1",
            boss_protocol::RunCoverage::Measured,
            Some(50),
            "estimate_only",
        )],
        Some("claude"),
    );
    coord_exec.execution_id = "coord_sess_abcd1234-5678-90ab-cdef-1234567890ab".into();
    coord_exec.work_item_id = "coordinator:abcd1234-5678-90ab-cdef-1234567890ab".into();
    coord_exec.kind = boss_protocol::COORDINATOR_USAGE_KIND.into();
    coord_exec.spend_class = boss_protocol::SpendClass::Overhead;
    coord_exec.display_label = Some(boss_protocol::coordinator_session_label(&coord_exec.execution_id));
    let coord_rows = usage_tree_rows(&[], &[coord_exec], UsageDepth::Execution, false);
    assert_eq!(coord_rows[0][0], "Coordinator session abcd1234");
}

#[test]
fn call_columns_show_each_run_figure_and_a_dash_for_one_the_driver_did_not_expose() {
    let exposed = boss_protocol::RunUsageRow::builder()
        .run_id("run_exposed")
        .coverage(boss_protocol::RunCoverage::Measured)
        .created_at_epoch_s(1)
        .host_id("local")
        .input_convention(boss_protocol::InputConvention::Net)
        .status("completed")
        .rounds(41)
        .peak_context_tokens(173_801)
        .compactions(2)
        .build();
    let hidden = boss_protocol::RunUsageRow::builder()
        .run_id("run_hidden")
        .coverage(boss_protocol::RunCoverage::Partial)
        .created_at_epoch_s(1)
        .host_id("local")
        .input_convention(boss_protocol::InputConvention::Net)
        .status("completed")
        .rounds(3)
        .build();
    let rows = usage_tree_rows(
        &[],
        &[usage_execution(vec![exposed, hidden], Some("claude"))],
        UsageDepth::Run,
        false,
    );
    // [0] is the no-task header, [1] the execution, [2] and [3] the runs.
    assert_eq!(rows[2][7..10], ["41", "173,801", "2"]);
    assert_eq!(
        rows[3][7..10],
        ["3", "—", "—"],
        "a peak or compaction count that was not recorded is a dash, never 0"
    );
}

#[test]
fn coordinator_rows_show_peak_compactions_and_inbound_turns_and_never_a_partial_sum() {
    let summary = |peak, compactions, inbound| boss_protocol::CoordinatorContextSummary {
        peak_context_tokens: peak,
        compactions,
        inbound_turns: inbound,
        sessions: 1,
    };
    assert_eq!(
        coordinator_context_cells(&summary(Some(173_801), Some(3), Some(5))),
        ["max 173,801", "3, 5 inbound"]
    );
    assert_eq!(
        coordinator_context_cells(&summary(None, None, None)),
        ["—", "—, — inbound"],
        "a peak or count unknown for any slice is a dash, never a partial max or sum"
    );
    assert_eq!(
        coordinator_context_cells(&summary(None, Some(2), Some(4))),
        ["—", "2, 4 inbound"],
        "an unknown peak renders as a dash even when counts are known"
    );
    let slice = boss_protocol::RunUsageRow::builder()
        .run_id("slice")
        .coverage(boss_protocol::RunCoverage::Measured)
        .created_at_epoch_s(1)
        .host_id("local")
        .input_convention(boss_protocol::InputConvention::Net)
        .status("completed")
        .compactions(2)
        .inbound_turns(5)
        .build();
    assert_eq!(run_call_cells(&slice)[2], "2, 5 inbound");
}

#[test]
fn coordinator_sessions_print_a_per_utc_day_line() {
    let mut coord_exec = usage_execution(
        vec![usage_run(
            "coord_run_1",
            boss_protocol::RunCoverage::Measured,
            Some(50),
            "estimate_only",
        )],
        Some("claude"),
    );
    coord_exec.kind = boss_protocol::COORDINATOR_USAGE_KIND.into();
    coord_exec.spend_class = boss_protocol::SpendClass::Overhead;
    coord_exec.coordinator_context = Some(boss_protocol::CoordinatorContextSummary {
        peak_context_tokens: Some(173_801),
        compactions: Some(3),
        inbound_turns: Some(5),
        sessions: 1,
    });
    coord_exec.coordinator_days = vec![
        boss_protocol::CoordinatorDayUsage::builder()
            .day_start_epoch_s(1_790_035_200)
            .peak_context_tokens(173_801)
            .compactions(1)
            .inbound_turns(2)
            .build(),
    ];
    let rows = usage_tree_rows(&[], &[coord_exec], UsageDepth::Execution, false);
    let day = rows
        .iter()
        .find(|row| row[0].contains("day 2026-09-22 UTC"))
        .expect("a per-UTC-day line under the coordinator session");
    assert_eq!(day[8], "max 173,801");
    assert_eq!(day[9], "1, 2 inbound");
}

#[test]
fn node_call_columns_average_rounds_and_count_compacted_runs_over_those_that_record_them() {
    let calls = boss_protocol::CallStats::builder()
        .runs_with_rounds(4)
        .rounds(52)
        .rounds_per_run(13.0)
        .max_peak_context(220_000)
        .runs_with_compactions_recorded(3)
        .runs_compacted(1)
        .build();
    assert_eq!(node_call_cells(&calls), ["13.0/run", "max 220,000", "1/3 runs"]);
    assert_eq!(
        node_call_cells(&boss_protocol::CallStats::default()),
        ["—", "—", "—"],
        "no run recorded anything: dashes, not zeros"
    );
}

#[test]
fn call_stats_line_names_the_runs_each_figure_is_over_and_says_unknown_for_the_rest() {
    let calls = boss_protocol::CallStats::builder()
        .runs_with_rounds(4)
        .rounds(52)
        .rounds_per_run(13.0)
        .tokens_per_round(47_213.4)
        .runs_with_first_call_context(2)
        .median_first_call_context(24_500.0)
        .runs_with_peak_context(3)
        .median_peak_context(180_000.0)
        .max_peak_context(220_000)
        .runs_with_compactions_recorded(3)
        .runs_compacted(1)
        .build();
    assert_eq!(
        format_call_stats(&calls),
        "52 rounds over 4 runs (13.0/run), 47,213 tokens/round; \
         first-call context median 24,500 (2 runs); \
         peak context median 180,000, max 220,000 (3 runs); 1 of 3 runs compacted"
    );
    assert_eq!(
        format_call_stats(&boss_protocol::CallStats::default()),
        "rounds unknown; first-call context unknown; peak context unknown; compactions unknown"
    );
}

#[test]
fn tool_call_columns_show_run_counts_node_averages_and_dashes_for_null() {
    use boss_protocol::{RunToolCalls, ToolCallClassAverage, ToolCallClassSummary, ToolCallStats};

    let recorded = boss_protocol::RunUsageRow::builder()
        .run_id("run_with_tools")
        .coverage(boss_protocol::RunCoverage::Measured)
        .created_at_epoch_s(1)
        .host_id("local")
        .input_convention(boss_protocol::InputConvention::Net)
        .status("completed")
        .tool_calls(
            RunToolCalls::builder()
                .file_read(ToolCallClassSummary {
                    calls: 12,
                    result_bytes: 20_480,
                })
                .search(ToolCallClassSummary {
                    calls: 5,
                    result_bytes: 4_096,
                })
                .poll(ToolCallClassSummary {
                    calls: 3,
                    result_bytes: 900,
                })
                .wait(ToolCallClassSummary {
                    calls: 1,
                    result_bytes: 0,
                })
                .ci_watch(ToolCallClassSummary {
                    calls: 2,
                    result_bytes: 1_200,
                })
                .build(),
        )
        .build();
    let unrecorded = boss_protocol::RunUsageRow::builder()
        .run_id("run_without_tools")
        .coverage(boss_protocol::RunCoverage::Partial)
        .created_at_epoch_s(1)
        .host_id("local")
        .input_convention(boss_protocol::InputConvention::Net)
        .status("completed")
        .build();
    let rows = usage_tree_rows(
        &[],
        &[usage_execution(vec![recorded, unrecorded], Some("claude"))],
        UsageDepth::Run,
        false,
    );
    assert_eq!(rows[2][10..13], ["23", "12/5", "3/1/2"]);
    assert_eq!(
        rows[3][10..13],
        ["—", "—", "—"],
        "unrecorded tool calls print as dashes, never 0"
    );

    let stats = ToolCallStats::builder()
        .runs_with_tool_calls(2)
        .calls_per_run(11.5)
        .file_read(ToolCallClassAverage {
            calls: 12,
            calls_per_run: Some(6.0),
            result_bytes: 20_480,
            result_bytes_per_run: Some(10_240.0),
        })
        .search(ToolCallClassAverage {
            calls: 5,
            calls_per_run: Some(2.5),
            result_bytes: 4_096,
            result_bytes_per_run: Some(2_048.0),
        })
        .poll(ToolCallClassAverage {
            calls: 3,
            calls_per_run: Some(1.5),
            result_bytes: 900,
            result_bytes_per_run: Some(450.0),
        })
        .wait(ToolCallClassAverage {
            calls: 1,
            calls_per_run: Some(0.5),
            result_bytes: 0,
            result_bytes_per_run: Some(0.0),
        })
        .ci_watch(ToolCallClassAverage {
            calls: 2,
            calls_per_run: Some(1.0),
            result_bytes: 1_200,
            result_bytes_per_run: Some(600.0),
        })
        .runs_with_poll_yield(1)
        .poll_requested_yield_ms(90_000)
        .poll_requested_yield_ms_per_run(90_000.0)
        .runs_with_poll_wall_gap(1)
        .poll_wall_gap_ms(32_500)
        .poll_wall_gap_ms_per_run(32_500.0)
        .shell_classes_approximate(true)
        .build();
    assert_eq!(node_tool_call_cells(&stats), ["11.5/run", "6.0/2.5", "1.5/0.5/1.0"]);
    assert_eq!(node_tool_call_cells(&ToolCallStats::default()), ["—", "—", "—"]);

    let line = format_tool_call_stats(&stats);
    assert!(line.starts_with("11.5/run over 2 runs ("), "{line}");
    assert!(line.contains("read 6.0 [10.0 KB]"), "{line}");
    assert!(
        line.contains("poll yield 90.0s/run (1 run), wall gap 32.5s/run (1 run)"),
        "{line}"
    );
    assert!(line.contains("shell classes approx"), "{line}");
    assert_eq!(format_tool_call_stats(&ToolCallStats::default()), "unknown");
}

#[test]
fn a_tiny_priced_run_never_prints_as_zero_dollars() {
    assert_eq!(format_usd_estimate(0.0018), "<$0.01");
    assert_eq!(format_usd_estimate(0.0), "$0.00", "only a priced zero prints as zero");
    assert_eq!(format_usd_estimate(15.54366), "$15.54");
}

#[test]
fn usd_summaries_label_unsplit_cache_writes_for_task_window_and_top() {
    let mut clean = measurement(1, 1, 1_000_000);
    clean.estimated_usd = Some(13.60);
    assert_eq!(
        format_measurement_usd_summary(&clean).as_deref(),
        Some("$13.60 (ESTIMATE, not billing truth)")
    );

    let mut unsplit = measurement(2, 2, 2_000_000);
    unsplit.estimated_usd = Some(23.60);
    unsplit.unsplit_cache_write_runs = 1;
    assert_eq!(
        format_measurement_usd_summary(&unsplit).as_deref(),
        Some("$23.60, unsplit_cache_write ×1 — priced at single 5m cache-write rate (ESTIMATE, not billing truth)")
    );

    let mut partial_and_unsplit = unsplit.clone();
    partial_and_unsplit.estimated_usd_partial = true;
    assert_eq!(
        format_measurement_usd_summary(&partial_and_unsplit).as_deref(),
        Some(
            "$23.60, PARTIAL — see pricing gaps; unsplit_cache_write ×1 — priced at single 5m cache-write rate (ESTIMATE, not billing truth)"
        )
    );

    let top_row = |estimated_usd: Option<f64>, unsplit_cache_write: bool| {
        boss_protocol::CostTopRow::builder()
            .execution_id("e1")
            .run_id("r1")
            .work_item_id("t1")
            .kind("chore_implementation")
            .name("Test")
            .status("completed")
            .total_tokens(1_000_000)
            .maybe_estimated_usd(estimated_usd)
            .unsplit_cache_write(unsplit_cache_write)
            .build()
    };
    assert_eq!(format_top_row_usd(&top_row(Some(13.60), false)), "$13.60");
    assert_eq!(
        format_top_row_usd(&top_row(Some(10.00), true)),
        "$10.00 (unsplit_cache_write)"
    );
    assert_eq!(format_top_row_usd(&top_row(None, false)), "—");
}

#[test]
fn display_helpers_format_tokens() {
    assert_eq!(format_tokens(0), "0");
    assert_eq!(format_tokens(1_000_000), "1,000,000");
    assert_eq!(format_tokens(-1234), "-1,234");
    assert_eq!(format_optional_tokens(None), "unknown");
    assert_eq!(format_optional_tokens(Some(0)), "0");
    assert_eq!(format_token_total(12, true), "12 (partial)");
}

#[test]
fn series_table_renders_unknown_and_missing_ratios_as_dashes_never_zero() {
    let mut partial_m = measurement(2, 2, 3_000);
    partial_m.tokens_partial = true;
    let unmeasured_m = measurement(1, 0, 0);
    let report = boss_protocol::TokenUsageSeriesReport::builder()
        .bucket_secs(86_400)
        .bucket_width(boss_protocol::UsageBucketWidth::Day)
        .capture_start_epoch_s(1_785_144_180)
        .coverage(boss_protocol::UsageSeriesCoverage::builder().build())
        .generated_at_epoch_s(1_790_121_600)
        .since_epoch_s(1_790_035_200)
        .spans_capture_boundary(false)
        .until_epoch_s(1_790_121_600)
        .group_by(boss_protocol::UsageDimension::Driver)
        .groups(vec!["claude".into(), "grok".into()])
        .buckets(vec![boss_protocol::UsageBucket {
            start_epoch_s: 1_790_035_200,
            cells: vec![
                boss_protocol::UsageCell::builder()
                    .distinct_prs(1)
                    .executions_completed(2)
                    .group("claude")
                    .measurement(partial_m)
                    .ratios(
                        boss_protocol::UsageRatios::builder()
                            .tokens_per_run(1_500.0)
                            .tokens_per_completed_execution(1_500.0)
                            .tokens_per_pr(3_000.0)
                            .build(),
                    )
                    .tasks_completed(0)
                    .tasks_completed_cost(measurement(0, 0, 0))
                    .share_of_bucket_total_tokens(1.0)
                    .build(),
                boss_protocol::UsageCell::builder()
                    .distinct_prs(0)
                    .executions_completed(0)
                    .group("grok")
                    .measurement(unmeasured_m)
                    .ratios(boss_protocol::UsageRatios::default())
                    .tasks_completed(0)
                    .tasks_completed_cost(measurement(0, 0, 0))
                    .build(),
            ],
        }])
        .build();
    let tz = resolve_display_tz(true);
    let rows = series_table_rows(&report, false, &tz);
    assert_eq!(rows.len(), 2);
    let claude = rows[0].join(" | ");
    assert!(claude.contains("3,000 (partial)"), "{claude}");
    assert!(claude.contains("100.0%"), "{claude}");
    assert!(claude.contains("—"), "missing ratios print as dash: {claude}");
    let grok = rows[1].join(" | ");
    assert!(grok.contains("unknown"), "unmeasured bucket prints unknown: {grok}");
    assert!(
        !grok.contains("| 0.0%"),
        "unmeasured group never gets 0.0% share: {grok}"
    );
}

fn outcome_metrics(families: u64, merged: u64, tokens: Option<f64>) -> boss_protocol::FamilyOutcomeMetrics {
    boss_protocol::FamilyOutcomeMetrics::builder()
        .families(families)
        .merged_families(merged)
        .maybe_merge_rate((families > 0).then(|| merged as f64 / families as f64))
        .ci_observed_families(families)
        .first_attempt_ci_passes(families / 2)
        .ci_fix_loops(families)
        .revisions_before_merge(0)
        .revisions(families * 2)
        .review_batches(0)
        .review_findings(0)
        .post_merge_followups(0)
        .merged_cost(measurement(0, 0, 0))
        .maybe_first_attempt_ci_pass_rate((families > 0).then_some(0.5))
        .maybe_ci_fix_loops_per_family((families > 0).then_some(1.0))
        .maybe_median_ci_fix_loops_per_family((families > 0).then_some(1.0))
        .maybe_median_time_to_merge_secs((merged > 0).then_some(900.0))
        .maybe_revisions_per_family((families > 0).then_some(2.0))
        .maybe_revisions_per_merged_pr((merged > 0).then_some(1.5))
        .maybe_tokens_per_merged_family(tokens)
        .maybe_median_tokens_per_merged_family(tokens.map(|tokens| tokens / 2.0))
        .maybe_trimmed_mean_tokens_per_merged_family(tokens.map(|tokens| tokens * 0.75))
        .stage_tokens(
            tokens
                .map(|tokens| {
                    vec![boss_protocol::StageTokens {
                        stage: "filed_work".to_owned(),
                        total_tokens: tokens as u64,
                        mean_tokens_per_merged_family: Some(tokens),
                        median_tokens_per_merged_family: Some(tokens / 2.0),
                    }]
                })
                .unwrap_or_default(),
        )
        .merged_families_tokens_unmeasured(if tokens.is_none() { merged } else { 0 })
        .maybe_output_tokens_per_merged_family(tokens.map(|t| (t * 0.05).round()))
        .merged_families_output_tokens_unmeasured(if tokens.is_none() { merged } else { 0 })
        .maybe_cache_read_tokens_per_merged_family(tokens.map(|t| (t * 0.80).round()))
        .merged_families_cache_read_tokens_unmeasured(if tokens.is_none() { merged } else { 0 })
        .build()
}

fn experiment_report(experiment: Option<&str>, master: bool) -> boss_protocol::ExperimentOutcomesReport {
    let entry = |key: &str, state: &str| {
        boss_protocol::ExperimentListEntry::builder()
            .key(key)
            .state(state)
            .splits(true)
    };
    boss_protocol::ExperimentOutcomesReport {
        master_switch_on: master,
        experiments: vec![
            entry("batched_search", "split").lane("worker_prompt").build(),
            entry("delta_rereview", "waiting")
                .lane("pre_merge_review")
                .requires(vec!["review_batch_fanout".into()])
                .waiting_on(vec!["review_batch_fanout".into()])
                .build(),
            entry("slim_worker_brief", "held")
                .lane("worker_prompt")
                .held_by("batched_search")
                .build(),
            entry("min_review_changed_lines", "off").build(),
        ],
        outcomes: boss_protocol::ExperimentOutcomes::builder()
            .maybe_experiment(experiment.map(str::to_owned))
            .arms(vec![boss_protocol::ArmOutcomes {
                arm: if experiment.is_some() { "treatment" } else { "all" }.to_owned(),
                outcomes: outcome_metrics(10, 4, Some(1_234_567.0)),
                by_driver: vec![
                    boss_protocol::DriverOutcomes {
                        driver: "claude".to_owned(),
                        outcomes: outcome_metrics(6, 2, Some(100.0)),
                    },
                    boss_protocol::DriverOutcomes {
                        driver: "codex".to_owned(),
                        outcomes: outcome_metrics(4, 2, None),
                    },
                ],
            }])
            .mixed_families(3)
            .stopped_families(1)
            .not_enrolled_families(5)
            .not_applicable_families(4)
            .not_recorded_families(2)
            .comparable(false)
            .min_comparable_families(15)
            .maybe_not_comparable_reason(
                experiment
                    .map(|_| "treatment has 10 families and control has 0 families; need 15 per arm".to_owned()),
            )
            .notes(vec!["A note.".to_owned()])
            .build(),
    }
}

#[test]
fn the_experiment_listing_names_each_state_and_what_it_waits_on() {
    let lines = experiment_outcome_lines(
        &experiment_report(Some("batched_search"), true),
        &resolve_display_tz(true),
    )
    .join("\n");
    assert!(lines.contains("`token_experiments` is on"), "{lines}");
    assert!(
        lines.contains("batched_search") && lines.contains("split  (lane worker_prompt, splits)"),
        "{lines}"
    );
    assert!(lines.contains("waiting on review_batch_fanout"), "{lines}");
    assert!(lines.contains("held by batched_search"), "{lines}");
    assert!(
        lines.contains("min_review_changed_lines  off  (no lane, splits)"),
        "{lines}"
    );
}

#[test]
fn a_switched_off_master_is_said_before_anything_else_is() {
    let lines = experiment_outcome_lines(&experiment_report(None, false), &resolve_display_tz(true));
    assert!(lines[0].contains("is off: every experiment is off"), "{}", lines[0]);
}

#[test]
fn an_experiment_prints_each_arm_by_driver_and_what_was_left_out() {
    let lines = experiment_outcome_lines(
        &experiment_report(Some("batched_search"), true),
        &resolve_display_tz(true),
    );
    let text = lines.join("\n");
    assert!(text.contains("Outcomes of batched_search:"), "{text}");
    assert!(
        text.contains("treatment: 10 families, 4 merged (40.0%); first CI passes 5/10 (50.0%); CI-fix loops/family 1.00 (median 1.00); median time to merge 15m; revisions/family 2.00; revisions/merged PR 1.50"),
        "{text}"
    );
    assert!(text.contains("tokens/merged family 1,234,567"), "{text}");
    assert!(text.contains("(median 617,284, trimmed mean 925,925)"), "{text}");
    assert!(text.contains("output tokens/merged family 61,728"), "{text}");
    assert!(text.contains("cache-read tokens/merged family 987,654"), "{text}");
    assert!(
        text.contains("tokens/merged family by stage: filed_work 1,234,567 (median 617,284)"),
        "{text}"
    );
    assert!(text.contains("first launch on claude: 6 families"), "{text}");
    assert!(
        text.contains("Not comparable: treatment has 10 families and control has 0 families; need 15 per arm."),
        "{text}"
    );
    assert!(
        text.contains(
            "Left out: 3 mixed families, 1 stopped family, 5 not enrolled, 4 not applicable, 2 not recorded."
        ),
        "{text}"
    );
    // A family count with nothing to divide by is unknown, never 0.00.
    assert!(text.contains("review batches/PR unknown"), "{text}");
    // Merged families with no measured cost say so beside the figure.
    assert!(
        text.contains("tokens/merged family unknown (2 merged unmeasured)"),
        "{text}"
    );
    assert!(
        text.contains("output tokens/merged family unknown (2 merged unmeasured)"),
        "{text}"
    );
    assert!(
        text.contains("cache-read tokens/merged family unknown (2 merged unmeasured)"),
        "{text}"
    );
}

#[test]
fn a_comparable_experiment_prints_window_and_treatment_minus_control_deltas() {
    let mut report = experiment_report(Some("batched_search"), true);
    report.outcomes.since_epoch_s = Some(1_790_035_200);
    report.outcomes.until_epoch_s = Some(1_790_121_600);
    report.outcomes.comparable = true;
    report.outcomes.not_comparable_reason = None;
    report.outcomes.primary_stage = Some("filed_work".to_owned());
    report.outcomes.deltas = Some(
        boss_protocol::ExperimentOutcomeDeltas::builder()
            .merge_rate(0.125)
            .first_attempt_ci_pass_rate(-0.05)
            .ci_fix_loops_per_family(-0.5)
            .median_ci_fix_loops_per_family(-1.0)
            .median_time_to_merge_secs(-400.0)
            .revisions_per_family(-0.25)
            .revisions_per_merged_pr(-0.5)
            .review_batches_per_pr(0.0)
            .review_findings_per_pr(-1.25)
            .post_merge_followups_per_merged_pr(-0.1)
            .tokens_per_merged_family(-250_000.0)
            .median_tokens_per_merged_family(-300_000.0)
            .trimmed_mean_tokens_per_merged_family(-280_000.0)
            .output_tokens_per_merged_family(-15_000.0)
            .cache_read_tokens_per_merged_family(-210_000.0)
            .stage_tokens(vec![
                boss_protocol::StageTokensDelta {
                    stage: "filed_work".to_owned(),
                    mean_tokens_per_merged_family: Some(-200_000.0),
                    median_tokens_per_merged_family: Some(-250_000.0),
                },
                boss_protocol::StageTokensDelta {
                    stage: "pre_merge_review".to_owned(),
                    mean_tokens_per_merged_family: Some(-50_000.0),
                    median_tokens_per_merged_family: None,
                },
            ])
            .build(),
    );
    report.outcomes.by_driver = vec![
        boss_protocol::DriverComparison {
            driver: "claude".to_owned(),
            comparable: true,
            not_comparable_reason: None,
            deltas: Some(
                boss_protocol::ExperimentOutcomeDeltas::builder()
                    .merge_rate(0.10)
                    .tokens_per_merged_family(-100_000.0)
                    .build(),
            ),
        },
        boss_protocol::DriverComparison {
            driver: "codex".to_owned(),
            comparable: false,
            not_comparable_reason: Some("control has 2 families; need 15".to_owned()),
            deltas: None,
        },
    ];
    report.outcomes.applicable_drivers = vec!["claude".to_owned(), "codex".to_owned()];
    let text = experiment_outcome_lines(&report, &resolve_display_tz(true)).join("\n");
    assert!(text.contains("Applicable drivers: claude, codex"), "{text}");
    assert!(text.contains("Window:"), "{text}");
    assert!(
        text.contains(
            "Delta (treatment - control): merge rate +12.5pp; first CI -5.0pp; CI-fix loops/family -0.50 (median -1.00); median time to merge -6m 40s; revisions/family -0.25; revisions/merged PR -0.50; review batches/PR +0.00; findings/PR -1.25; post-merge follow-ups/merged PR -0.10; tokens/merged family -250,000 (median -300,000, trimmed mean -280,000); output tokens/merged family -15,000; cache-read tokens/merged family -210,000"
        ),
        "{text}"
    );
    // The experiment's own stage leads, ahead of the whole-family deltas.
    let primary = text
        .find("Primary stage filed_work (treatment - control): tokens/merged family -200,000 (median -250,000)")
        .unwrap_or_else(|| panic!("{text}"));
    assert!(primary < text.find("Delta (treatment - control)").unwrap(), "{text}");
    assert!(
        text.contains(
            "Delta by stage, tokens/merged family: filed_work -200,000 (median -250,000); pre_merge_review -50,000 (median unknown)"
        ),
        "{text}"
    );
    assert!(
        text.contains("first launch on claude: Delta (treatment - control): merge rate +10.0pp"),
        "{text}"
    );
    assert!(
        text.contains("first launch on codex: Not comparable: control has 2 families; need 15."),
        "{text}"
    );
}

#[test]
fn the_all_families_figure_has_no_exclusion_or_comparability_line() {
    let text = experiment_outcome_lines(&experiment_report(None, true), &resolve_display_tz(true)).join("\n");
    assert!(text.contains("Outcomes of every PR family:"), "{text}");
    assert!(text.contains("  all: 10 families"), "{text}");
    assert!(!text.contains("Left out"), "{text}");
    assert!(!text.contains("Not comparable"), "{text}");
    assert!(!text.contains("Delta"), "{text}");
}

#[test]
fn resolve_optional_window_handles_all_time_one_sided_and_rejects_reversed() {
    assert_eq!(resolve_optional_window(None, None).unwrap(), (None, None));
    let (since, until) = resolve_optional_window(Some("2026-07-01T00:00:00Z"), None).unwrap();
    assert!(since.is_some());
    assert_eq!(until, None);
    let (since, until) = resolve_optional_window(None, Some("2026-07-02T00:00:00Z")).unwrap();
    assert_eq!(since, None);
    assert!(until.is_some());
    let err = resolve_optional_window(Some("2026-07-02T00:00:00Z"), Some("2026-07-01T00:00:00Z")).unwrap_err();
    assert!(err.to_string().contains("--until must be after --since"), "{err:?}");
}

#[test]
fn cost_experiment_args_parse_optional_key_and_window_flags() {
    use clap::Parser;
    #[derive(Parser)]
    struct Exp {
        #[command(flatten)]
        args: CostExperimentArgs,
    }
    let bare = Exp::try_parse_from(["experiment"]).unwrap().args;
    assert_eq!(bare.key, None);
    assert_eq!(bare.since, None);
    assert_eq!(bare.until, None);
    assert!(!bare.utc);

    let full = Exp::try_parse_from([
        "experiment",
        "batched_search",
        "--since",
        "7d",
        "--until",
        "1d",
        "--utc",
    ])
    .unwrap()
    .args;
    assert_eq!(full.key.as_deref(), Some("batched_search"));
    assert_eq!(full.since.as_deref(), Some("7d"));
    assert_eq!(full.until.as_deref(), Some("1d"));
    assert!(full.utc);
}
