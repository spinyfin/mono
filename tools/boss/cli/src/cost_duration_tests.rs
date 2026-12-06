use super::*;
use boss_protocol::{
    DriverSource, DurationCoverage, DurationMetric, DurationSampleUnit, DurationStatistic, DurationWindowBasis,
    ExecutionDurationGroup, ExecutionDurationReport, UsageCaveatCount, UsageNote,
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
        .caveats(vec![UsageCaveatCount {
            code: "driver_inferred".into(),
            runs: 1,
        }])
        .build()
}

#[test]
fn duration_block_names_the_sample_unit_window_and_raw_wall_label() {
    let text = format_duration_report(&report());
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
    let text = format_duration_report(&report);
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
    let text = format_duration_report(&empty);
    assert!(text.contains("Raw wall: no measured samples"));
    assert!(text.contains("Complete active: no measured samples"));
    assert!(text.contains("0 measured / 0 eligible"));
    assert!(!text.contains("median 0s"));
}
