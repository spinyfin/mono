//! Execution-duration aggregation for `boss cost rows`.
//!
//! Sample unit is one `work_executions` row. Token-window run selection is
//! ignored: executions are those whose first start (or, if never started,
//! `created_at`) falls in `[since, until)`, and every recovered run of those
//! executions contributes to complete-active once.
//!
//! Driver is the recorded launch tuple. A slug filled from current routing is
//! unknown for duration, distinct from a launch-tuple slug.

use std::collections::{BTreeMap, HashMap, HashSet};

use boss_protocol::{
    DRIVER_SLUG_AGY, DRIVER_SLUG_AGY_3P, DRIVER_SLUG_GROK, DriverSource, DurationCoverage, DurationMetric,
    DurationSampleUnit, DurationStatistic, DurationWindowBasis, ExecutionDurationGroup, ExecutionDurationReport,
    ExecutionStatus, UsageCaveatCount, UsageDimension, UsageFilter, UsageNote,
};

use crate::classify::{DimensionSource, NONE_VALUE, dimension_value_of, spend_class};
use crate::dimensions::{experiment_value, pipeline_stage};
use crate::end_reason::{EndReasonInput, classify_end_reason};
use crate::record::{
    RecordedDriver, UsageDurationExecutionRecord, UsageDurationRunRecord, UsageTaskRecord, UsageWindowRecords,
};
use crate::rows::UsageRowsQuery;

/// Report-level notes on [`ExecutionDurationReport::notes`].
pub mod note {
    /// Sleep-excluded wall is not computed: no host-timing ledger exists yet.
    pub const SLEEP_CORRECTION_UNAVAILABLE: &str = "sleep_correction_unavailable";
}

/// Executions whose driver was filled from current routing rather than the
/// launch tuple. Orthogonal to eligibility counts.
pub const CAVEAT_DRIVER_INFERRED: &str = "driver_inferred";

/// Why a model or coverage filter cannot select an execution cohort.
pub fn duration_unavailable_reason(filters: &[UsageFilter]) -> Option<&'static str> {
    for filter in filters {
        if filter.values.is_empty() {
            continue;
        }
        match filter.dimension {
            UsageDimension::Model => {
                return Some(
                    "Duration is not reported for a model filter: one execution can have runs on more than one model, so the filter cannot name an execution cohort.",
                );
            }
            UsageDimension::Coverage => {
                return Some(
                    "Duration is not reported for a coverage filter: token coverage is a per-run state and does not select executions.",
                );
            }
            _ => {}
        }
    }
    None
}

/// Builds the duration section. `as_of` is [`UsageRowsQuery::generated_at_epoch_s`].
pub fn build_execution_duration_report(
    query: &UsageRowsQuery,
    records: &UsageWindowRecords,
) -> ExecutionDurationReport {
    let notes = vec![UsageNote {
        code: note::SLEEP_CORRECTION_UNAVAILABLE.to_owned(),
        detail: "Wall, excluding host sleep is not reported: host-timing evidence is not recorded. Raw wall includes host sleep.".into(),
    }];
    if let Some(reason) = duration_unavailable_reason(&query.filters) {
        return empty_report(query, Some(reason.to_owned()), notes);
    }

    let tasks: HashMap<&str, &UsageTaskRecord> =
        records.tasks.iter().map(|task| (task.task_id.as_str(), task)).collect();
    let mut runs_by_execution: HashMap<&str, Vec<&UsageDurationRunRecord>> = HashMap::new();
    let mut seen_runs: HashSet<(&str, &str)> = HashSet::new();
    for run in &records.duration_runs {
        if seen_runs.insert((run.execution_id.as_str(), run.run_id.as_str())) {
            runs_by_execution
                .entry(run.execution_id.as_str())
                .or_default()
                .push(run);
        }
    }

    let compiled_filters = compile_filters(&query.filters);
    let mut overall = Acc::default();
    let mut groups: BTreeMap<GroupKey, Acc> = BTreeMap::new();
    let mut inferred_driver = 0_u32;

    for exec in &records.duration_executions {
        let task = tasks.get(exec.task_key()).copied();
        let sample = Sample::from_execution(exec, task, query.experiment.as_deref(), &runs_by_execution);
        if !sample.passes(&compiled_filters) {
            continue;
        }
        if sample.driver_source == DriverSource::Resolved {
            inferred_driver += 1;
        }
        let classified = sample.classify(query.generated_at_epoch_s);
        overall.add(&classified);
        groups.entry(sample.group_key()).or_default().add(&classified);
    }

    let mut caveats = Vec::new();
    if inferred_driver > 0 {
        caveats.push(UsageCaveatCount {
            code: CAVEAT_DRIVER_INFERRED.to_owned(),
            runs: inferred_driver,
        });
    }

    ExecutionDurationReport::builder()
        .as_of_epoch_s(query.generated_at_epoch_s)
        .complete_active(overall.complete_active.finish(DurationMetric::CompleteActive))
        .sample_unit(DurationSampleUnit::Execution)
        .wall(overall.wall.finish(DurationMetric::RawWall))
        .window_basis(DurationWindowBasis::ExecutionFirstStart)
        .caveats(caveats)
        .censored_age(overall.censored_age.finish(DurationMetric::CensoredAge))
        .groups(groups.into_iter().map(|(key, acc)| key.into_group(acc)).collect())
        .notes(notes)
        .build()
}

fn empty_report(
    query: &UsageRowsQuery,
    unavailable_reason: Option<String>,
    notes: Vec<UsageNote>,
) -> ExecutionDurationReport {
    ExecutionDurationReport::builder()
        .as_of_epoch_s(query.generated_at_epoch_s)
        .complete_active(MetricAcc::default().finish(DurationMetric::CompleteActive))
        .sample_unit(DurationSampleUnit::Execution)
        .wall(MetricAcc::default().finish(DurationMetric::RawWall))
        .window_basis(DurationWindowBasis::ExecutionFirstStart)
        .censored_age(MetricAcc::default().finish(DurationMetric::CensoredAge))
        .notes(notes)
        .maybe_unavailable_reason(unavailable_reason)
        .build()
}

fn compile_filters(filters: &[UsageFilter]) -> Vec<(UsageDimension, HashSet<&str>)> {
    let mut by_dimension: BTreeMap<UsageDimension, HashSet<&str>> = BTreeMap::new();
    for filter in filters {
        if filter.values.is_empty() {
            continue;
        }
        by_dimension
            .entry(filter.dimension)
            .or_default()
            .extend(filter.values.iter().map(String::as_str));
    }
    by_dimension.into_iter().collect()
}

fn launch_driver(driver: &RecordedDriver) -> (Option<&str>, DriverSource) {
    match driver {
        RecordedDriver::LaunchTuple(slug) if !slug.is_empty() => (Some(slug.as_str()), DriverSource::LaunchTuple),
        RecordedDriver::Resolved(_) => (None, DriverSource::Resolved),
        _ => (None, DriverSource::Unknown),
    }
}

fn active_unsupported(driver: Option<&str>) -> bool {
    matches!(driver, Some(DRIVER_SLUG_GROK | DRIVER_SLUG_AGY | DRIVER_SLUG_AGY_3P))
}

fn is_terminal_status(status: &str, finished_at: Option<i64>) -> bool {
    match status.parse::<ExecutionStatus>() {
        Ok(status) => status.is_terminal(),
        Err(_) => finished_at.is_some(),
    }
}

fn wall_ms(started: i64, finished: i64) -> Option<i64> {
    if started < 0 || finished < 0 || finished < started {
        None
    } else {
        Some(finished.saturating_sub(started).saturating_mul(1000))
    }
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct Sample<'a> {
    exec: &'a UsageDurationExecutionRecord,
    task: Option<&'a UsageTaskRecord>,
    pipeline_stage: &'static str,
    experiment_arm: String,
    launch_slug: Option<&'a str>,
    driver_source: DriverSource,
    end_reason: crate::end_reason::EndReason,
    run_active_ms: Vec<Option<i64>>,
}

impl<'a> Sample<'a> {
    fn from_execution(
        exec: &'a UsageDurationExecutionRecord,
        task: Option<&'a UsageTaskRecord>,
        experiment: Option<&str>,
        runs_by_execution: &HashMap<&str, Vec<&'a UsageDurationRunRecord>>,
    ) -> Self {
        let (launch_slug, driver_source) = launch_driver(&exec.driver);
        let run_active_ms = runs_by_execution
            .get(exec.execution_id.as_str())
            .map(|runs| runs.iter().map(|run| run.agent_active_ms).collect())
            .unwrap_or_default();
        Self {
            pipeline_stage: pipeline_stage(&exec.execution_kind, exec.review_member_role.as_deref(), task),
            experiment_arm: experiment_value(exec.experiment_arms.as_deref(), experiment),
            end_reason: classify_end_reason(EndReasonInput {
                execution_status: &exec.execution_status,
                run_done_outcome: exec.execution_run_done_outcome.as_deref(),
                error_text: exec.execution_error_text.as_deref(),
                abandon_reason: exec.execution_abandon_reason.as_deref(),
                execution_started: exec.execution_started_at_epoch_s.is_some(),
                launch_failed: exec.execution_launch_failed,
            }),
            exec,
            task,
            launch_slug,
            driver_source,
            run_active_ms,
        }
    }

    fn dimension_source(&self) -> DimensionSource<'_> {
        DimensionSource {
            experiment_arm: Some(self.experiment_arm.as_str()),
            pipeline_stage: Some(self.pipeline_stage),
            end_reason: Some(self.end_reason),
            task: self.task,
            execution_kind: Some(self.exec.execution_kind.as_str()),
            execution_status: Some(self.exec.execution_status.as_str()),
            execution_effort: self.exec.execution_effort.as_deref(),
            execution_model: self.exec.execution_model.as_deref(),
            driver: self.launch_slug,
            driver_source: self.driver_source,
            run_model: None,
            coverage: None,
            host_id: self.exec.execution_host_id.as_deref(),
            spend_class: Some(spend_class(&self.exec.execution_kind)),
        }
    }

    fn passes(&self, filters: &[(UsageDimension, HashSet<&str>)]) -> bool {
        let src = self.dimension_source();
        filters.iter().all(|(dimension, values)| {
            let (value, _) = dimension_value_of(&src, *dimension);
            values.contains(value)
        })
    }

    fn group_key(&self) -> GroupKey {
        let (driver, driver_label, driver_source_rank) = match self.launch_slug {
            Some(slug) => (slug.to_owned(), slug.to_owned(), 0),
            None => (
                NONE_VALUE.to_owned(),
                "not recorded".to_owned(),
                match self.driver_source {
                    DriverSource::Resolved => 1,
                    _ => 2,
                },
            ),
        };
        GroupKey {
            driver,
            pipeline_stage: self.pipeline_stage.to_owned(),
            execution_kind: self.exec.execution_kind.clone(),
            experiment_arm: self.experiment_arm.clone(),
            driver_label,
            driver_source_rank,
        }
    }

    fn classify(&self, as_of_epoch_s: i64) -> Classified {
        let started = self.exec.execution_started_at_epoch_s;
        let finished = self.exec.execution_finished_at_epoch_s;
        let terminal = is_terminal_status(&self.exec.execution_status, finished);
        match started {
            None => Classified::never_started(),
            Some(started) if !terminal => Classified::censored(started, as_of_epoch_s),
            Some(started) => {
                let wall = match finished {
                    None => WallClass::Missing,
                    Some(finished) => match wall_ms(started, finished) {
                        Some(ms) => WallClass::Measured(ms),
                        None => WallClass::Invalid,
                    },
                };
                let active = classify_complete_active(self.launch_slug, &self.run_active_ms);
                Classified::eligible(wall, active)
            }
        }
    }
}

enum WallClass {
    Measured(i64),
    Missing,
    Invalid,
}

enum ActiveClass {
    Measured(i64),
    Partial(i64),
    Missing,
    Unsupported,
    Invalid,
}

fn classify_complete_active(driver: Option<&str>, runs: &[Option<i64>]) -> ActiveClass {
    if runs.iter().any(|value| matches!(value, Some(ms) if *ms < 0)) {
        return ActiveClass::Invalid;
    }
    let measured: Vec<i64> = runs.iter().copied().flatten().collect();
    if !runs.is_empty() && measured.len() == runs.len() {
        return ActiveClass::Measured(measured.iter().copied().sum());
    }
    if !measured.is_empty() {
        return ActiveClass::Partial(measured.iter().copied().sum());
    }
    if active_unsupported(driver) {
        ActiveClass::Unsupported
    } else {
        ActiveClass::Missing
    }
}

struct Classified {
    wall: Option<WallClass>,
    active: Option<ActiveClass>,
    censored_age_ms: Option<i64>,
    never_started: bool,
    censored: bool,
}

impl Classified {
    fn never_started() -> Self {
        Self {
            wall: None,
            active: None,
            censored_age_ms: None,
            never_started: true,
            censored: false,
        }
    }

    fn censored(started: i64, as_of_epoch_s: i64) -> Self {
        Self {
            wall: None,
            active: None,
            censored_age_ms: wall_ms(started, as_of_epoch_s),
            never_started: false,
            censored: true,
        }
    }

    fn eligible(wall: WallClass, active: ActiveClass) -> Self {
        Self {
            wall: Some(wall),
            active: Some(active),
            censored_age_ms: None,
            never_started: false,
            censored: false,
        }
    }
}

#[derive(Default, bon::Builder)]
struct MetricAcc {
    samples: Vec<i64>,
    eligible: u32,
    measured: u32,
    missing: u32,
    partial: u32,
    unsupported: u32,
    invalid: u32,
    censored: u32,
    never_started: u32,
    partial_sum: i64,
    partial_count: u32,
}

impl MetricAcc {
    fn finish(mut self, metric: DurationMetric) -> DurationStatistic {
        let (mean_ms, median_ms, p90_ms, sum_ms) = quantiles(&mut self.samples);
        DurationStatistic::builder()
            .coverage(
                DurationCoverage::builder()
                    .censored(self.censored)
                    .eligible(self.eligible)
                    .invalid(self.invalid)
                    .measured(self.measured)
                    .missing(self.missing)
                    .never_started(self.never_started)
                    .partial(self.partial)
                    .unsupported(self.unsupported)
                    .build(),
            )
            .metric(metric)
            .maybe_mean_ms(mean_ms)
            .maybe_median_ms(median_ms)
            .maybe_p90_ms(p90_ms)
            .maybe_partial_sum_ms((self.partial_count > 0).then_some(self.partial_sum))
            .maybe_sum_ms(sum_ms)
            .build()
    }
}

/// Mean, median (middle pair averaged), p90 (nearest-rank `ceil(0.9 * n)`), sum.
pub fn quantiles(samples: &mut [i64]) -> (Option<f64>, Option<f64>, Option<f64>, Option<i64>) {
    if samples.is_empty() {
        return (None, None, None, None);
    }
    samples.sort_unstable();
    let n = samples.len();
    let sum: i64 = samples.iter().copied().sum();
    let mean = sum as f64 / n as f64;
    let median = if n % 2 == 1 {
        samples[n / 2] as f64
    } else {
        (samples[n / 2 - 1] as f64 + samples[n / 2] as f64) / 2.0
    };
    let rank = ((0.9 * n as f64).ceil() as usize).clamp(1, n);
    let p90 = samples[rank - 1] as f64;
    (Some(mean), Some(median), Some(p90), Some(sum))
}

#[derive(Default)]
struct Acc {
    wall: MetricAcc,
    complete_active: MetricAcc,
    censored_age: MetricAcc,
}

impl Acc {
    fn add(&mut self, classified: &Classified) {
        if classified.never_started {
            self.wall.never_started += 1;
            self.complete_active.never_started += 1;
            return;
        }
        if classified.censored {
            self.wall.censored += 1;
            self.complete_active.censored += 1;
            self.censored_age.eligible += 1;
            match classified.censored_age_ms {
                Some(ms) => {
                    self.censored_age.measured += 1;
                    self.censored_age.samples.push(ms);
                }
                None => self.censored_age.invalid += 1,
            }
            return;
        }
        self.wall.eligible += 1;
        self.complete_active.eligible += 1;
        match classified.wall {
            Some(WallClass::Measured(ms)) => {
                self.wall.measured += 1;
                self.wall.samples.push(ms);
            }
            Some(WallClass::Missing) => self.wall.missing += 1,
            Some(WallClass::Invalid) | None => self.wall.invalid += 1,
        }
        match classified.active {
            Some(ActiveClass::Measured(ms)) => {
                self.complete_active.measured += 1;
                self.complete_active.samples.push(ms);
            }
            Some(ActiveClass::Partial(ms)) => {
                self.complete_active.partial += 1;
                self.complete_active.partial_sum = self.complete_active.partial_sum.saturating_add(ms);
                self.complete_active.partial_count += 1;
            }
            Some(ActiveClass::Missing) => self.complete_active.missing += 1,
            Some(ActiveClass::Unsupported) => self.complete_active.unsupported += 1,
            Some(ActiveClass::Invalid) | None => self.complete_active.invalid += 1,
        }
    }
}

#[derive(Clone, Eq, PartialEq, Ord, PartialOrd, bon::Builder)]
#[builder(on(String, into))]
struct GroupKey {
    driver: String,
    pipeline_stage: String,
    execution_kind: String,
    experiment_arm: String,
    driver_label: String,
    driver_source_rank: u8,
}

impl GroupKey {
    fn into_group(self, acc: Acc) -> ExecutionDurationGroup {
        let driver_source = match self.driver_source_rank {
            0 => DriverSource::LaunchTuple,
            1 => DriverSource::Resolved,
            _ => DriverSource::Unknown,
        };
        ExecutionDurationGroup::builder()
            .complete_active(acc.complete_active.finish(DurationMetric::CompleteActive))
            .driver(&self.driver)
            .driver_source(driver_source)
            .execution_kind(&self.execution_kind)
            .experiment_arm(&self.experiment_arm)
            .pipeline_stage(&self.pipeline_stage)
            .wall(acc.wall.finish(DurationMetric::RawWall))
            .driver_label(&self.driver_label)
            .build()
    }
}
