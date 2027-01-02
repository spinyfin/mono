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

fn usage_execution(runs: Vec<boss_protocol::RunUsageRow>, driver: Option<&str>) -> boss_protocol::ExecutionUsageNode {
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

fn usage_task(id: &str, short_id: i64, revisions: Vec<boss_protocol::TaskUsageNode>) -> boss_protocol::TaskUsageNode {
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
        coordinator_context_cells(
            &summary(Some(173_801), Some(3), Some(5)),
            boss_protocol::COORDINATOR_USAGE_KIND
        ),
        ["max 173,801", "3, 5 inbound"]
    );
    assert_eq!(
        coordinator_context_cells(&summary(None, None, None), boss_protocol::COORDINATOR_USAGE_KIND),
        ["—", "—, — inbound"],
        "a peak or count unknown for any slice is a dash, never a partial max or sum"
    );
    assert_eq!(
        coordinator_context_cells(&summary(None, Some(2), Some(4)), boss_protocol::COORDINATOR_USAGE_KIND),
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
    assert_eq!(
        run_call_cells(&slice, boss_protocol::COORDINATOR_USAGE_KIND)[2],
        "2, 5 inbound"
    );
    assert_eq!(
        coordinator_context_cells(
            &summary(Some(40), Some(1), Some(3)),
            boss_protocol::BG_COORDINATOR_USAGE_KIND
        ),
        ["max 40", "1, 3 resolved"]
    );
    assert_eq!(
        run_call_cells(&slice, boss_protocol::BG_COORDINATOR_USAGE_KIND)[2],
        "2, 5 resolved"
    );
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
        Some(
            "$23.60, unsplit_cache_write ×1 — priced at short-retention cache-write rate (Claude 5m / OpenAI 30m) (ESTIMATE, not billing truth)"
        )
    );

    let mut partial_and_unsplit = unsplit.clone();
    partial_and_unsplit.estimated_usd_partial = true;
    partial_and_unsplit.unpriced_tokens = Some(80_000);
    assert_eq!(
        format_measurement_usd_summary(&partial_and_unsplit).as_deref(),
        Some(
            "≥ $23.60 (excl. 4.0% of tokens), unsplit_cache_write ×1 — priced at short-retention cache-write rate (Claude 5m / OpenAI 30m) (ESTIMATE, not billing truth)"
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

#[test]
fn series_table_rows_renders_agy_3p_driver_label() {
    let mut labels = std::collections::BTreeMap::new();
    labels.insert("agy-3p".to_owned(), "agy-3p".to_owned());
    let report = boss_protocol::TokenUsageSeriesReport::builder()
        .bucket_secs(86_400)
        .bucket_width(boss_protocol::UsageBucketWidth::Day)
        .capture_start_epoch_s(1_790_000_000)
        .coverage(boss_protocol::UsageSeriesCoverage::builder().build())
        .generated_at_epoch_s(1_790_121_600)
        .since_epoch_s(1_790_035_200)
        .spans_capture_boundary(false)
        .until_epoch_s(1_790_121_600)
        .group_by(boss_protocol::UsageDimension::Driver)
        .groups(vec!["agy-3p".into()])
        .group_labels(labels)
        .buckets(vec![boss_protocol::UsageBucket {
            start_epoch_s: 1_790_035_200,
            cells: vec![
                boss_protocol::UsageCell::builder()
                    .distinct_prs(1)
                    .executions_completed(1)
                    .group("agy-3p")
                    .measurement(measurement(300, 1, 0))
                    .ratios(boss_protocol::UsageRatios::default())
                    .tasks_completed(0)
                    .tasks_completed_cost(measurement(0, 0, 0))
                    .share_of_bucket_total_tokens(1.0)
                    .build(),
            ],
        }])
        .build();
    let tz = resolve_display_tz(true);
    let rows = series_table_rows(&report, true, &tz);
    assert_eq!(rows.len(), 1);
    let row = rows[0].join(" | ");
    assert!(row.contains("| agy-3p |"), "{row}");
    assert!(row.ends_with("| —"), "missing estimate stays unknown: {row}");
}

#[test]
fn a_capped_listing_is_announced_and_says_the_totals_are_complete() {
    let mut report = boss_protocol::TokenUsageRowsReport::builder()
        .capture_start_epoch_s(0)
        .coverage(
            boss_protocol::UsageCoverage::builder()
                .runs_complete(0)
                .runs_partial(0)
                .runs_total(6_150)
                .runs_unmeasured(6_150)
                .runs_zero(0)
                .build(),
        )
        .generated_at_epoch_s(3_000)
        .overall(
            boss_protocol::CostMeasurement::builder()
                .estimated_usd_partial(false)
                .runs_measured(0)
                .runs_total(6_150)
                .runs_unmeasured(6_150)
                .runs_zero(0)
                .total_tokens(0)
                .build(),
        )
        .run_cap(5_000)
        .since_epoch_s(1_000)
        .spans_capture_boundary(false)
        .truncated(true)
        .runs_matched(6_150)
        .runs_listed(5_000)
        .until_epoch_s(2_000)
        .build();

    let warning = listing_capped_warning(&report).expect("a capped listing warns");
    assert!(warning.contains("lists only the most recent 5000"), "{warning}");
    assert!(warning.contains("cover all 6150 matching runs"), "{warning}");

    report.truncated = false;
    assert_eq!(listing_capped_warning(&report), None);
}

#[test]
fn harness_and_model_vendor_dimensions_parse_in_cli_requests() {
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
        "--group-by",
        "harness,model_vendor",
        "--filter",
        "model_vendor=anthropic,openai",
    ])
    .unwrap();
    assert_eq!(
        rows.args.group_by,
        vec![
            boss_protocol::UsageDimension::Harness,
            boss_protocol::UsageDimension::ModelVendor
        ]
    );
    assert_eq!(
        rows.args.filters[0].dimension,
        boss_protocol::UsageDimension::ModelVendor
    );
    assert_eq!(rows.args.filters[0].values, ["anthropic", "openai"]);

    #[derive(Parser)]
    struct Series {
        #[command(flatten)]
        args: CostSeriesArgs,
    }
    let series = Series::try_parse_from(["series", "--since", "14d", "--group-by", "harness"]).unwrap();
    assert_eq!(series.args.group_by, Some(boss_protocol::UsageDimension::Harness));
}
