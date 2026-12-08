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
    DRIVER_SLUG_AGY, DRIVER_SLUG_AGY_3P, DRIVER_SLUG_GROK, DriverSource, DurationCaveatCount, DurationCorrection,
    DurationCoverage, DurationMetric, DurationSampleUnit, DurationStatistic, DurationWindowBasis,
    ExecutionDurationGroup, ExecutionDurationOutcome, ExecutionDurationReport, ExecutionDurationTimingRow,
    ExecutionStatus, TimingQuality, UsageDimension, UsageFilter, UsageNote,
};

use crate::classify::{DimensionSource, NONE_VALUE, dimension_value_of, spend_class};
use crate::dimensions::{experiment_value, pipeline_stage};
use crate::end_reason::{EndReason, EndReasonInput, classify_end_reason};
use crate::record::{
    RecordedDriver, UsageDurationExecutionRecord, UsageDurationRunRecord, UsageTaskRecord, UsageWindowRecords,
};
use crate::rows::UsageRowsQuery;

/// Report-level notes on [`ExecutionDurationReport::notes`].
pub mod note {
    /// No host-timing coverage start was supplied.
    pub const SLEEP_CORRECTION_UNAVAILABLE: &str = "sleep_correction_unavailable";
    /// Non-null `agent_active_ms` without per-run turn-completeness evidence is
    /// classified as partial (lower bound) rather than complete-active.
    pub const ACTIVE_COMPLETENESS_UNPROVEN: &str = "active_completeness_unproven";
    /// Driver filter excluded executions whose driver came only from current-routing inference.
    pub const DRIVER_FILTER_EXCLUDED_INFERRED: &str = "driver_filter_excluded_inferred";
}

/// Executions whose driver was filled from current routing rather than the
/// launch tuple. Orthogonal to eligibility counts.
pub const CAVEAT_DRIVER_INFERRED: &str = "driver_inferred";

/// Executions excluded by a `driver` filter because their slug came only from
/// current-routing inference rather than a recorded launch tuple.
pub const CAVEAT_DRIVER_INFERRED_EXCLUDED: &str = "driver_inferred_excluded";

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
    let mut notes = Vec::new();
    if records.host_timing_since_epoch_s.is_none() {
        notes.push(UsageNote {
            code: note::SLEEP_CORRECTION_UNAVAILABLE.to_owned(),
            detail: "Host-timing coverage start is unknown; missing evidence is never a zero correction. Raw wall includes host sleep.".into(),
        });
    }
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
    let mut inferred_driver_excluded = 0_u32;
    let mut unproven_active_executions = 0_u32;
    let mut timing = Vec::new();

    for exec in &records.duration_executions {
        let task = tasks.get(exec.task_key()).copied();
        let sample = Sample::from_execution(exec, task, query.experiment.as_deref(), &runs_by_execution);
        if !sample.passes(&compiled_filters) {
            if sample.excluded_only_because_driver_inferred(&compiled_filters) {
                inferred_driver_excluded += 1;
            }
            continue;
        }
        if sample.driver_source == DriverSource::Resolved {
            inferred_driver += 1;
        }
        let classified = sample.classify(query.generated_at_epoch_s);
        if matches!(
            classified,
            Classified::Eligible {
                active_completeness_unproven: true,
                ..
            }
        ) {
            unproven_active_executions += 1;
        }
        if let Classified::Eligible {
            wall: WallClass::Measured(ms),
            ..
        } = &classified
            && let Some(evidence) = &exec.timing
        {
            timing.push(ExecutionDurationTimingRow {
                execution_id: exec.execution_id.clone(),
                execution_wall_ms: *ms,
                timing: evidence.clone(),
            });
        }
        overall.add(
            &classified,
            &sample.exec.execution_status,
            sample.end_reason,
            exec.timing.as_ref(),
        );
        groups.entry(sample.group_key()).or_default().add(
            &classified,
            &sample.exec.execution_status,
            sample.end_reason,
            exec.timing.as_ref(),
        );
    }

    let mut caveats = Vec::new();
    if inferred_driver > 0 {
        caveats.push(DurationCaveatCount {
            code: CAVEAT_DRIVER_INFERRED.to_owned(),
            executions: inferred_driver,
        });
    }
    if inferred_driver_excluded > 0 {
        caveats.push(DurationCaveatCount {
            code: CAVEAT_DRIVER_INFERRED_EXCLUDED.to_owned(),
            executions: inferred_driver_excluded,
        });
        notes.push(UsageNote {
            code: note::DRIVER_FILTER_EXCLUDED_INFERRED.to_owned(),
            detail: format!(
                "{inferred_driver_excluded} execution(s) matched the driver filter only via current-routing inference (not launch tuple) and were excluded from duration statistics."
            ),
        });
    }
    if unproven_active_executions > 0 {
        notes.push(UsageNote {
            code: note::ACTIVE_COMPLETENESS_UNPROVEN.to_owned(),
            detail: format!(
                "{unproven_active_executions} execution(s) have non-null agent_active_ms without per-run turn-completeness evidence (a non-null total can omit open, truncated, or untimed turns); they are classified as partial lower bounds rather than complete-active."
            ),
        });
    }

    ExecutionDurationReport::builder()
        .as_of_epoch_s(query.generated_at_epoch_s)
        .complete_active(overall.complete_active.finish(DurationMetric::CompleteActive))
        .sample_unit(DurationSampleUnit::Execution)
        .wall(overall.wall.finish(DurationMetric::RawWall))
        .wall_excl_sleep(overall.wall_excl_sleep.finish(DurationMetric::WallExclSleep))
        .wall_excl_sleep_and_engine_down(
            overall
                .wall_excl_sleep_and_engine_down
                .finish(DurationMetric::WallExclSleepAndEngineDown),
        )
        .maybe_host_timing_since_epoch_s(records.host_timing_since_epoch_s)
        .timing(timing)
        .window_basis(DurationWindowBasis::ExecutionFirstStart)
        .caveats(caveats)
        .censored_age(overall.censored_age.finish(DurationMetric::CensoredAge))
        .groups(groups.into_iter().map(|(key, acc)| key.into_group(acc)).collect())
        .notes(notes)
        .outcomes(finish_outcomes(overall.outcomes))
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
    end_reason: EndReason,
    run_active: Vec<(Option<i64>, Option<bool>)>,
}

impl<'a> Sample<'a> {
    fn from_execution(
        exec: &'a UsageDurationExecutionRecord,
        task: Option<&'a UsageTaskRecord>,
        experiment: Option<&str>,
        runs_by_execution: &HashMap<&str, Vec<&'a UsageDurationRunRecord>>,
    ) -> Self {
        let (launch_slug, driver_source) = launch_driver(&exec.driver);
        let run_active = runs_by_execution
            .get(exec.execution_id.as_str())
            .map(|runs| {
                runs.iter()
                    .map(|run| (run.agent_active_ms, run.active_time_complete))
                    .collect()
            })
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
            run_active,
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

    /// True when this execution failed the filter ONLY because a `driver`
    /// filter matched its routing-inferred slug while launch-tuple attribution
    /// withheld it.
    fn excluded_only_because_driver_inferred(&self, filters: &[(UsageDimension, HashSet<&str>)]) -> bool {
        if self.driver_source != DriverSource::Resolved {
            return false;
        }
        let Some(resolved_slug) = self.exec.driver.slug() else {
            return false;
        };
        let mut matched_driver_filter = false;
        let src = self.dimension_source();
        for (dimension, values) in filters {
            if *dimension == UsageDimension::Driver {
                if !values.contains(resolved_slug) {
                    return false;
                }
                matched_driver_filter = true;
            } else {
                let (value, _) = dimension_value_of(&src, *dimension);
                if !values.contains(value) {
                    return false;
                }
            }
        }
        matched_driver_filter
    }

    fn group_key(&self) -> GroupKey {
        let (driver, driver_label, driver_source_rank) = match self.launch_slug {
            Some(slug) => (slug.to_owned(), slug.to_owned(), 0),
            None => match self.driver_source {
                DriverSource::Resolved => (
                    NONE_VALUE.to_owned(),
                    "not recorded (inferred from routing)".to_owned(),
                    1,
                ),
                _ => (NONE_VALUE.to_owned(), "not recorded (unknown)".to_owned(), 2),
            },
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
            None if terminal => Classified::never_started(),
            None => Classified::pending(),
            Some(started) if !terminal => Classified::censored(started, as_of_epoch_s),
            Some(started) => {
                let wall = match finished {
                    None => WallClass::Missing,
                    Some(finished) => match wall_ms(started, finished) {
                        Some(ms) => WallClass::Measured(ms),
                        None => WallClass::Invalid,
                    },
                };
                let (active, active_completeness_unproven) =
                    classify_complete_active(self.launch_slug, &self.run_active);
                Classified::eligible(wall, active, active_completeness_unproven)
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

fn classify_complete_active(driver: Option<&str>, runs: &[(Option<i64>, Option<bool>)]) -> (ActiveClass, bool) {
    if runs.iter().any(|(value, _)| matches!(value, Some(ms) if *ms < 0)) {
        return (ActiveClass::Invalid, false);
    }
    let measured_sum: i64 = runs
        .iter()
        .filter_map(|(value, _)| *value)
        .fold(0_i64, i64::saturating_add);
    let measured_count = runs.iter().filter(|(value, _)| value.is_some()).count();
    let all_proven_complete =
        !runs.is_empty() && measured_count == runs.len() && runs.iter().all(|(_, complete)| *complete == Some(true));
    if all_proven_complete {
        return (ActiveClass::Measured(measured_sum), false);
    }
    if measured_count > 0 {
        let unproven = runs
            .iter()
            .any(|(value, complete)| value.is_some() && complete.is_none());
        return (ActiveClass::Partial(measured_sum), unproven);
    }
    let class = if active_unsupported(driver) {
        ActiveClass::Unsupported
    } else {
        ActiveClass::Missing
    };
    (class, false)
}

enum Classified {
    NeverStarted,
    Pending,
    Censored {
        age_ms: Option<i64>,
    },
    Eligible {
        wall: WallClass,
        active: ActiveClass,
        active_completeness_unproven: bool,
    },
}

impl Classified {
    fn never_started() -> Self {
        Self::NeverStarted
    }

    fn pending() -> Self {
        Self::Pending
    }

    fn censored(started: i64, as_of_epoch_s: i64) -> Self {
        Self::Censored {
            age_ms: wall_ms(started, as_of_epoch_s),
        }
    }

    fn eligible(wall: WallClass, active: ActiveClass, active_completeness_unproven: bool) -> Self {
        Self::Eligible {
            wall,
            active,
            active_completeness_unproven,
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
    pending: u32,
    partial_sum: i64,
    partial_count: u32,
}

impl MetricAcc {
    fn add_correction(&mut self, classified: &Classified, correction: Option<&DurationCorrection>) {
        match classified {
            Classified::NeverStarted => self.never_started += 1,
            Classified::Pending => self.pending += 1,
            Classified::Censored { .. } => self.censored += 1,
            Classified::Eligible { wall, .. } => {
                self.eligible += 1;
                match wall {
                    WallClass::Invalid => {
                        self.invalid += 1;
                        return;
                    }
                    WallClass::Missing => {
                        self.missing += 1;
                        return;
                    }
                    WallClass::Measured(_) => {}
                }
                let Some(correction) = correction else {
                    self.missing += 1;
                    return;
                };
                match (
                    correction.quality,
                    correction.point_ms.and_then(|ms| i64::try_from(ms).ok()),
                ) {
                    (TimingQuality::Measured, Some(ms)) => {
                        self.measured += 1;
                        self.samples.push(ms);
                    }
                    (TimingQuality::Discontinuity, _) => self.invalid += 1,
                    (TimingQuality::Missing | TimingQuality::BeforeCoverage, _) => self.missing += 1,
                    _ => self.partial += 1,
                }
            }
        }
    }

    fn add_wall(&mut self, classified: &Classified) {
        match classified {
            Classified::NeverStarted => self.never_started += 1,
            Classified::Pending => self.pending += 1,
            Classified::Censored { .. } => self.censored += 1,
            Classified::Eligible { wall, .. } => {
                self.eligible += 1;
                match wall {
                    WallClass::Measured(ms) => {
                        self.measured += 1;
                        self.samples.push(*ms);
                    }
                    WallClass::Missing => self.missing += 1,
                    WallClass::Invalid => self.invalid += 1,
                }
            }
        }
    }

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
                    .pending(self.pending)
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
    let Some(median) = crate::fold::median(samples) else {
        return (None, None, None, None);
    };
    let n = samples.len();
    let sum: i64 = samples.iter().copied().sum();
    let mean = sum as f64 / n as f64;
    let rank = ((0.9 * n as f64).ceil() as usize).clamp(1, n);
    let p90 = samples[rank - 1] as f64;
    (Some(mean), Some(median), Some(p90), Some(sum))
}

#[derive(Clone, Eq, PartialEq, Ord, PartialOrd)]
struct OutcomeKey {
    status: String,
    end_reason: &'static str,
    end_reason_label: &'static str,
}

#[derive(Default)]
struct OutcomeAcc {
    executions: u32,
    wall: MetricAcc,
}

fn finish_outcomes(outcomes: BTreeMap<OutcomeKey, OutcomeAcc>) -> Vec<ExecutionDurationOutcome> {
    outcomes
        .into_iter()
        .map(|(key, acc)| {
            ExecutionDurationOutcome::builder()
                .end_reason(key.end_reason)
                .end_reason_label(key.end_reason_label)
                .status(key.status)
                .executions(acc.executions)
                .wall(acc.wall.finish(DurationMetric::RawWall))
                .build()
        })
        .collect()
}

#[derive(Default, bon::Builder)]
struct Acc {
    wall: MetricAcc,
    wall_excl_sleep: MetricAcc,
    wall_excl_sleep_and_engine_down: MetricAcc,
    complete_active: MetricAcc,
    censored_age: MetricAcc,
    outcomes: BTreeMap<OutcomeKey, OutcomeAcc>,
}

impl Acc {
    fn add(
        &mut self,
        classified: &Classified,
        status: &str,
        end_reason: EndReason,
        timing: Option<&boss_protocol::ExecutionDurationTiming>,
    ) {
        self.wall_excl_sleep
            .add_correction(classified, timing.map(|t| &t.wall_excl_sleep));
        self.wall_excl_sleep_and_engine_down
            .add_correction(classified, timing.map(|t| &t.wall_excl_sleep_and_engine_down));
        let outcome = self
            .outcomes
            .entry(OutcomeKey {
                status: status.to_owned(),
                end_reason: end_reason.value,
                end_reason_label: end_reason.label,
            })
            .or_default();
        outcome.executions += 1;
        outcome.wall.add_wall(classified);

        self.wall.add_wall(classified);
        match classified {
            Classified::NeverStarted => {
                self.complete_active.never_started += 1;
            }
            Classified::Pending => {
                self.complete_active.pending += 1;
            }
            Classified::Censored { age_ms } => {
                self.complete_active.censored += 1;
                self.censored_age.eligible += 1;
                self.censored_age.censored += 1;
                match age_ms {
                    Some(ms) => {
                        self.censored_age.measured += 1;
                        self.censored_age.samples.push(*ms);
                    }
                    None => self.censored_age.invalid += 1,
                }
            }
            Classified::Eligible { active, .. } => {
                self.complete_active.eligible += 1;
                match active {
                    ActiveClass::Measured(ms) => {
                        self.complete_active.measured += 1;
                        self.complete_active.samples.push(*ms);
                    }
                    ActiveClass::Partial(ms) => {
                        self.complete_active.partial += 1;
                        self.complete_active.partial_sum = self.complete_active.partial_sum.saturating_add(*ms);
                        self.complete_active.partial_count += 1;
                    }
                    ActiveClass::Missing => self.complete_active.missing += 1,
                    ActiveClass::Unsupported => self.complete_active.unsupported += 1,
                    ActiveClass::Invalid => self.complete_active.invalid += 1,
                }
            }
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
            .wall_excl_sleep(acc.wall_excl_sleep.finish(DurationMetric::WallExclSleep))
            .wall_excl_sleep_and_engine_down(
                acc.wall_excl_sleep_and_engine_down
                    .finish(DurationMetric::WallExclSleepAndEngineDown),
            )
            .driver_label(&self.driver_label)
            .outcomes(finish_outcomes(acc.outcomes))
            .build()
    }
}
