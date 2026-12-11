use super::*;
use boss_protocol::{
    DriverSource, DurationCaveatCount, DurationCoverage, DurationMetric, DurationSampleUnit, DurationStatistic,
    DurationWindowBasis, ExecutionDurationGroup, ExecutionDurationOutcome, ExecutionDurationReport, FrontendEvent,
    UsageNote,
};

fn coverage(measured: u32, eligible: u32) -> DurationCoverage {
    DurationCoverage::builder()
        .measured(measured)
        .eligible(eligible)
        .build()
}

fn stat(metric: DurationMetric, median_ms: Option<f64>, measured: u32, eligible: u32) -> DurationStatistic {
    DurationStatistic::builder()
        .coverage(coverage(measured, eligible))
        .metric(metric)
        .maybe_median_ms(median_ms)
        .maybe_p90_ms(median_ms)
        .maybe_mean_ms(median_ms)
        .maybe_sum_ms(median_ms.map(|ms| ms as i64))
        .build()
}

fn report() -> ExecutionDurationReport {
    ExecutionDurationReport::builder()
        .as_of_epoch_s(3_000)
        .complete_active(stat(DurationMetric::CompleteActive, Some(8_000.0), 2, 3))
        .sample_unit(DurationSampleUnit::Execution)
        .wall(stat(DurationMetric::RawWall, Some(60_000.0), 2, 3))
        .window_basis(DurationWindowBasis::ExecutionFirstStart)
        .censored_age(stat(DurationMetric::CensoredAge, Some(120_000.0), 1, 1))
        .groups(vec![
            ExecutionDurationGroup::builder()
                .complete_active(stat(DurationMetric::CompleteActive, Some(8_000.0), 2, 2))
                .driver("claude")
                .driver_source(DriverSource::LaunchTuple)
                .execution_kind("task_implementation")
                .experiment_arm("not_recorded")
                .pipeline_stage("filed_work")
                .wall(stat(DurationMetric::RawWall, Some(60_000.0), 2, 2))
                .driver_label("claude")
                .build(),
        ])
        .notes(vec![UsageNote {
            code: "sleep_correction_unavailable".into(),
            detail: "host-timing evidence is not recorded".into(),
        }])
        .caveats(vec![DurationCaveatCount {
            code: "driver_inferred".into(),
            executions: 1,
        }])
        .build()
}

#[test]
fn duration_block_names_the_sample_unit_window_and_raw_wall_label() {
    let text = format_duration_report(&report(), UsageDepth::Execution);
    assert!(text.contains("one execution per sample"));
    assert!(text.contains("window: first start"));
    assert!(text.contains("includes host sleep"));
    assert!(text.contains("Raw wall: median 1m"));
    assert!(text.contains("Complete active: median 8s"));
    assert!(text.contains("2 measured / 3 eligible"));
    assert!(text.contains("Censored age (still running): median 2m"));
    assert!(text.contains("Wall, excluding host sleep: not reported (no host-timing evidence)"));
    assert!(text.contains("claude / filed_work / task_implementation / not_recorded"));
    assert!(text.contains("NOTE (sleep_correction_unavailable)"));
    assert!(text.contains("Caveat driver_inferred: 1 execution(s)"));
}

#[test]
fn unavailable_duration_prints_the_reason_and_not_zero_samples() {
    let mut report = report();
    report.unavailable_reason = Some("Duration is not reported for a model filter.".into());
    report.wall = stat(DurationMetric::RawWall, None, 0, 0);
    let text = format_duration_report(&report, UsageDepth::Execution);
    assert!(text.contains("Unavailable: Duration is not reported for a model filter."));
    assert!(!text.contains("Raw wall:"));
    assert!(!text.contains("median 1m"));
}

#[test]
fn empty_measured_set_prints_no_measured_samples_not_zero() {
    let empty = ExecutionDurationReport::builder()
        .as_of_epoch_s(1)
        .complete_active(stat(DurationMetric::CompleteActive, None, 0, 0))
        .sample_unit(DurationSampleUnit::Execution)
        .wall(stat(DurationMetric::RawWall, None, 0, 0))
        .window_basis(DurationWindowBasis::ExecutionFirstStart)
        .censored_age(stat(DurationMetric::CensoredAge, None, 0, 0))
        .build();
    let text = format_duration_report(&empty, UsageDepth::Execution);
    assert!(text.contains("Raw wall: no measured samples"));
    assert!(text.contains("Complete active: no measured samples"));
    assert!(text.contains("0 measured / 0 eligible"));
    assert!(!text.contains("median 0s"));
}

#[test]
fn per_group_lines_render_coverage_and_distinguish_resolved_from_unknown_drivers() {
    let report = ExecutionDurationReport::builder()
        .as_of_epoch_s(3_000)
        .complete_active(stat(DurationMetric::CompleteActive, None, 0, 50))
        .sample_unit(DurationSampleUnit::Execution)
        .wall(stat(DurationMetric::RawWall, Some(60_000.0), 11, 50))
        .window_basis(DurationWindowBasis::ExecutionFirstStart)
        .censored_age(stat(DurationMetric::CensoredAge, None, 0, 0))
        .outcomes(vec![
            ExecutionDurationOutcome::builder()
                .end_reason("completed:delivered")
                .end_reason_label("Completed: delivered")
                .status("completed")
                .executions(10)
                .wall(stat(DurationMetric::RawWall, Some(60_000.0), 10, 10))
                .build(),
            ExecutionDurationOutcome::builder()
                .end_reason("failed:pre_start")
                .end_reason_label("Failed: pre-start")
                .status("failed")
                .executions(2)
                .wall(
                    DurationStatistic::builder()
                        .coverage(DurationCoverage::builder().never_started(2).build())
                        .metric(DurationMetric::RawWall)
                        .build(),
                )
                .build(),
        ])
        .groups(vec![
            ExecutionDurationGroup::builder()
                .complete_active(stat(DurationMetric::CompleteActive, None, 0, 40))
                .driver("claude")
                .driver_source(DriverSource::LaunchTuple)
                .execution_kind("task_implementation")
                .experiment_arm("not_recorded")
                .pipeline_stage("filed_work")
                .wall(stat(DurationMetric::RawWall, Some(30_000.0), 1, 40))
                .driver_label("claude")
                .build(),
            ExecutionDurationGroup::builder()
                .complete_active(stat(DurationMetric::CompleteActive, Some(5_000.0), 10, 10))
                .driver("codex")
                .driver_source(DriverSource::LaunchTuple)
                .execution_kind("task_implementation")
                .experiment_arm("not_recorded")
                .pipeline_stage("filed_work")
                .wall(stat(DurationMetric::RawWall, Some(120_000.0), 10, 10))
                .driver_label("codex")
                .build(),
            ExecutionDurationGroup::builder()
                .complete_active(stat(DurationMetric::CompleteActive, None, 0, 3))
                .driver("(none)")
                .driver_source(DriverSource::Resolved)
                .execution_kind("task_implementation")
                .experiment_arm("not_recorded")
                .pipeline_stage("filed_work")
                .wall(stat(DurationMetric::RawWall, Some(45_000.0), 3, 3))
                .driver_label("not recorded (inferred from routing)")
                .build(),
            ExecutionDurationGroup::builder()
                .complete_active(stat(DurationMetric::CompleteActive, None, 0, 2))
                .driver("(none)")
                .driver_source(DriverSource::Unknown)
                .execution_kind("task_implementation")
                .experiment_arm("not_recorded")
                .pipeline_stage("filed_work")
                .wall(stat(DurationMetric::RawWall, Some(90_000.0), 2, 2))
                .driver_label("not recorded (unknown)")
                .build(),
        ])
        .build();

    let text = format_duration_report(&report, UsageDepth::Execution);
    assert!(text.contains("By outcome:"));
    assert!(text.contains("completed:delivered (Completed: delivered): 10 exec(s)"));
    assert!(text.contains("failed:pre_start (Failed: pre-start): 2 exec(s)"));

    let claude_pos = text.find("claude / filed_work").expect("claude group");
    let codex_pos = text.find("codex / filed_work").expect("codex group");
    let resolved_pos = text
        .find("not recorded (inferred from routing) / filed_work")
        .expect("resolved group");
    let unknown_pos = text.find("not recorded (unknown) / filed_work").expect("unknown group");
    assert!(text[claude_pos..codex_pos].contains("1 measured / 40 eligible"));
    assert!(text[codex_pos..resolved_pos].contains("10 measured / 10 eligible"));
    assert!(text[resolved_pos..unknown_pos].contains("3 measured / 3 eligible"));
    assert!(text[unknown_pos..].contains("2 measured / 2 eligible"));
}

#[test]
fn censored_age_line_renders_when_all_running_executions_have_invalid_age() {
    let report = ExecutionDurationReport::builder()
        .as_of_epoch_s(1_000)
        .complete_active(stat(DurationMetric::CompleteActive, None, 0, 0))
        .sample_unit(DurationSampleUnit::Execution)
        .wall(
            DurationStatistic::builder()
                .coverage(DurationCoverage::builder().censored(2).build())
                .metric(DurationMetric::RawWall)
                .build(),
        )
        .window_basis(DurationWindowBasis::ExecutionFirstStart)
        .censored_age(
            DurationStatistic::builder()
                .coverage(DurationCoverage::builder().eligible(2).censored(2).invalid(2).build())
                .metric(DurationMetric::CensoredAge)
                .build(),
        )
        .build();
    let text = format_duration_report(&report, UsageDepth::Execution);
    assert!(text.contains("Censored age (still running): no measured samples (0 measured / 2 running, 2 invalid)"));
}

#[test]
fn wire_token_usage_rows_event_round_trips_duration_into_cli_formatter() {
    let report = boss_protocol::TokenUsageRowsReport::builder()
        .capture_start_epoch_s(0)
        .coverage(
            boss_protocol::UsageCoverage::builder()
                .runs_complete(0)
                .runs_partial(0)
                .runs_total(0)
                .runs_unmeasured(0)
                .runs_zero(0)
                .build(),
        )
        .generated_at_epoch_s(3_000)
        .overall(
            boss_protocol::CostMeasurement::builder()
                .estimated_usd_partial(false)
                .runs_measured(0)
                .runs_total(0)
                .runs_unmeasured(0)
                .runs_zero(0)
                .total_tokens(0)
                .build(),
        )
        .run_cap(10_000)
        .since_epoch_s(1_000)
        .spans_capture_boundary(false)
        .truncated(false)
        .until_epoch_s(2_000)
        .duration(report())
        .build();
    let wire = serde_json::to_string(&FrontendEvent::TokenUsageRows { report }).unwrap();
    let decoded: FrontendEvent = serde_json::from_str(&wire).unwrap();
    let FrontendEvent::TokenUsageRows { report: decoded } = decoded else {
        panic!("expected TokenUsageRows");
    };
    let text = format_duration_report(
        decoded.duration.as_ref().expect("duration decoded"),
        UsageDepth::Execution,
    );
    assert!(text.contains("Raw wall: median 1m"));
    assert!(text.contains("Caveat driver_inferred: 1 execution(s)"));
}

#[test]
fn corrected_rows_render_measured_zero_and_uncertainty_without_inventing_crash_time() {
    use boss_protocol::{DurationCorrection, ExecutionDurationTiming, ExecutionDurationTimingRow, TimingQuality};
    let mut report = report();
    report.wall_excl_sleep = Some(stat(DurationMetric::WallExclSleep, Some(0.0), 1, 3));
    report.wall_excl_sleep_and_engine_down = Some(stat(DurationMetric::WallExclSleepAndEngineDown, None, 0, 3));
    report.groups[0].wall_excl_sleep = report.wall_excl_sleep.clone();
    report.host_timing_since_epoch_s = Some(1000);
    report.timing = vec![ExecutionDurationTimingRow {
        execution_id: "execution".into(),
        execution_wall_ms: 60_000,
        timing: ExecutionDurationTiming::builder()
            .host_id("local")
            .coverage_start_epoch_s(1000)
            .covered_ms(60_000)
            .uncovered_ms(0)
            .resolution_ms(1000)
            .wall_excl_sleep(DurationCorrection {
                quality: TimingQuality::Measured,
                point_ms: Some(0),
                lower_bound_ms: Some(0),
                upper_bound_ms: Some(0),
            })
            .wall_excl_sleep_and_engine_down(DurationCorrection {
                quality: TimingQuality::UncertainExit,
                point_ms: None,
                lower_bound_ms: Some(0),
                upper_bound_ms: Some(5000),
            })
            .engine_unavailable_min_ms(0)
            .engine_unavailable_max_ms(60_000)
            .build(),
        active_timing: None,
    }];
    let wire = serde_json::to_string(&report).unwrap();
    let decoded: ExecutionDurationReport = serde_json::from_str(&wire).unwrap();
    assert_eq!(decoded, report);
    let text = format_duration_report(&decoded, UsageDepth::Execution);
    assert_eq!(text.matches("Wall, excluding host sleep: median 0s").count(), 2);
    assert!(text.contains("Wall, excluding sleep and engine downtime (diagnostic): no measured samples"));
    assert!(text.contains("Host-timing coverage starts at epoch 1000"));
    assert!(text.contains("uncertain_exit; point unknown ms; bounds [0, 5000] ms"));
    assert!(text.contains("engine unavailable: [0, 60000] ms"));
    assert!(text.contains("resolution 1000 ms"));
}

#[test]
fn corrected_statistics_remain_decodable_by_clients_with_the_reserved_legacy_field() {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "snake_case")]
    enum LegacyMetric {
        RawWall,
    }
    #[derive(serde::Deserialize)]
    struct LegacyStatistic {
        metric: LegacyMetric,
    }
    #[derive(serde::Deserialize)]
    struct LegacyReport {
        wall: LegacyStatistic,
        wall_excl_sleep: Option<LegacyStatistic>,
    }

    let mut report = report();
    report.wall_excl_sleep = Some(stat(DurationMetric::WallExclSleep, Some(40_000.0), 1, 3));
    report.groups[0].wall_excl_sleep = report.wall_excl_sleep.clone();
    let wire = serde_json::to_value(&report).unwrap();
    assert_eq!(wire["wall_excl_host_sleep"]["metric"], "wall_excl_sleep");
    assert!(wire.get("wall_excl_sleep").is_none());
    assert!(wire["groups"][0].get("wall_excl_sleep").is_none());
    assert_eq!(wire["groups"][0]["wall_excl_host_sleep"]["median_ms"], 40_000.0);
    let legacy: LegacyReport = serde_json::from_value(wire).unwrap();
    assert!(matches!(legacy.wall.metric, LegacyMetric::RawWall));
    assert!(legacy.wall_excl_sleep.is_none());
}

#[test]
fn correction_diagnostics_respect_depth_and_bound_execution_depth_output() {
    use boss_protocol::{DurationCorrection, ExecutionDurationTiming, ExecutionDurationTimingRow, TimingQuality};

    let mut report = report();
    let total = MAX_DURATION_TIMING_DIAGNOSTICS + 3;
    report.timing = (0..total)
        .map(|i| ExecutionDurationTimingRow {
            execution_id: format!("exec-{i:02}"),
            execution_wall_ms: 60_000,
            timing: ExecutionDurationTiming::builder()
                .host_id("local")
                .coverage_start_epoch_s(1000)
                .covered_ms(60_000)
                .uncovered_ms(0)
                .resolution_ms(1000)
                .wall_excl_sleep(DurationCorrection {
                    quality: TimingQuality::Measured,
                    point_ms: Some(60_000),
                    lower_bound_ms: Some(60_000),
                    upper_bound_ms: Some(60_000),
                })
                .wall_excl_sleep_and_engine_down(DurationCorrection {
                    quality: TimingQuality::Measured,
                    point_ms: Some(60_000),
                    lower_bound_ms: Some(60_000),
                    upper_bound_ms: Some(60_000),
                })
                .engine_unavailable_min_ms(0)
                .engine_unavailable_max_ms(0)
                .build(),
            active_timing: None,
        })
        .collect();

    let task_text = format_duration_report(&report, UsageDepth::Task);
    assert!(!task_text.contains("Correction diagnostics"));
    assert!(!task_text.contains("exec-00"));

    let exec_text = format_duration_report(&report, UsageDepth::Execution);
    assert!(exec_text.contains("Correction diagnostics"));
    assert!(exec_text.contains("exec-00 / host local"));
    assert!(exec_text.contains(&format!("exec-{:02} / host local", MAX_DURATION_TIMING_DIAGNOSTICS - 1)));
    assert!(!exec_text.contains(&format!("exec-{MAX_DURATION_TIMING_DIAGNOSTICS:02} / host local")));
    assert!(exec_text.contains(&format!(
        "3 more execution(s) omitted (pass --depth run or --json for all {total})"
    )));

    let run_text = format_duration_report(&report, UsageDepth::Run);
    assert!(run_text.contains(&format!("exec-{:02} / host local", total - 1)));
    assert!(!run_text.contains("omitted"));
}

#[test]
fn sleep_clean_active_and_active_timing_caveats_render_separately_from_raw_complete_active() {
    use boss_protocol::{
        ActiveSleepOverlap, ActiveTimingSummary, ActiveTimingUnknownReason, DurationCorrection, ExecutionActiveTiming,
        ExecutionDurationTiming, ExecutionDurationTimingRow, TimingQuality,
    };

    let sleep_clean_stat = DurationStatistic::builder()
        .coverage(
            DurationCoverage::builder()
                .measured(1)
                .eligible(4)
                .excluded(1)
                .missing(1)
                .partial(1)
                .build(),
        )
        .metric(DurationMetric::SleepCleanActive)
        .median_ms(6_000.0)
        .p90_ms(6_000.0)
        .mean_ms(6_000.0)
        .sum_ms(6_000)
        .build();
    let summary = ActiveTimingSummary::builder()
        .executions_sleep_clean(1)
        .executions_sleep_overlap_confirmed(1)
        .executions_sleep_overlap_unknown(1)
        .executions_incomplete_turns(1)
        .turns_measured(5)
        .turns_sleep_clean(2)
        .turns_sleep_overlap_confirmed(1)
        .turns_sleep_overlap_unknown(2)
        .turns_absent_bounds(1)
        .turns_partial_sleep_bracket(1)
        .turns_incomplete(1)
        .turns_nested(2)
        .build();

    let mut report = report();
    report.complete_active = stat(DurationMetric::CompleteActive, Some(20_000.0), 3, 4);
    report.sleep_clean_active = Some(sleep_clean_stat.clone());
    report.active_timing = Some(summary.clone());
    report.groups[0].sleep_clean_active = Some(sleep_clean_stat);
    report.groups[0].active_timing = Some(summary);
    report.timing = vec![ExecutionDurationTimingRow {
        execution_id: "exec-sleep".into(),
        execution_wall_ms: 90_000,
        timing: ExecutionDurationTiming::builder()
            .host_id("local")
            .coverage_start_epoch_s(1000)
            .covered_ms(90_000)
            .uncovered_ms(0)
            .resolution_ms(1000)
            .wall_excl_sleep(DurationCorrection {
                quality: TimingQuality::Measured,
                point_ms: Some(60_000),
                lower_bound_ms: Some(60_000),
                upper_bound_ms: Some(60_000),
            })
            .wall_excl_sleep_and_engine_down(DurationCorrection {
                quality: TimingQuality::Measured,
                point_ms: Some(60_000),
                lower_bound_ms: Some(60_000),
                upper_bound_ms: Some(60_000),
            })
            .engine_unavailable_min_ms(0)
            .engine_unavailable_max_ms(0)
            .build(),
        active_timing: Some(
            ExecutionActiveTiming::builder()
                .raw_active_ms(45_000)
                .complete(true)
                .sleep_overlap(ActiveSleepOverlap::Confirmed)
                .turns_measured(2)
                .turns_sleep_clean(1)
                .turns_sleep_overlap_confirmed(1)
                .turns_nested(1)
                .unknown_reasons(vec![ActiveTimingUnknownReason::PartialSleepBracket])
                .build(),
        ),
    }];

    let wire = serde_json::to_string(&report).unwrap();
    let decoded: ExecutionDurationReport = serde_json::from_str(&wire).unwrap();
    assert_eq!(decoded, report);

    let text = format_duration_report(&decoded, UsageDepth::Execution);
    assert!(text.contains("Complete active: median 20s"));
    assert!(text.contains("Sleep-clean active (complete, unflagged): median 6s"));
    assert!(text.contains("1 measured / 4 eligible, 1 excluded (sleep overlap)"));
    assert!(text.contains(
        "Active timing: 1 sleep-clean, 1 sleep-overlap confirmed (excluded from sleep-clean), 1 sleep-overlap unknown, 1 incomplete turns (1 turn(s)) (turns: 1 absent bounds, 1 partial sleep bracket, 2 nested)"
    ));
    assert!(text.contains("sleep-clean active: median 6s"));
    assert!(text.contains("active timing: raw 45000 ms; complete; sleep_overlap confirmed; turns: 2 measured (1 clean, 1 sleep, 0 unknown), 1 nested; reasons: partial_sleep_bracket"));
}

#[test]
fn legacy_report_without_active_timing_fields_decodes_cleanly() {
    let legacy = serde_json::json!({
        "sample_unit": "execution",
        "window_basis": "execution_first_start",
        "as_of_epoch_s": 3000,
        "wall": {
            "metric": "raw_wall",
            "coverage": {
                "measured": 1,
                "eligible": 1
            },
            "median_ms": 60000.0
        },
        "complete_active": {
            "metric": "complete_active",
            "coverage": {
                "measured": 1,
                "eligible": 1
            },
            "median_ms": 8000.0
        },
        "censored_age": {
            "metric": "censored_age",
            "coverage": {}
        }
    });
    let decoded: ExecutionDurationReport = serde_json::from_value(legacy).unwrap();
    assert!(decoded.sleep_clean_active.is_none());
    assert!(decoded.active_timing.is_none());
    assert_eq!(decoded.complete_active.coverage.excluded, 0);
    let text = format_duration_report(&decoded, UsageDepth::Execution);
    assert!(text.contains("Sleep-clean active (complete, unflagged): not reported (no turn-timing evidence)"));
}
