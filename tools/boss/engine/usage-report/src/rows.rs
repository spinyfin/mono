//! The rows builder: projected records in, the wire tree out.
//!
//! A pure function of [`UsageWindowRecords`] and a [`UsageRowsQuery`], so every
//! honesty rule is a unit test over plain data. The steps, in order:
//!
//! 1. keep runs created in `[since, until)` and classify each one;
//! 2. count each dimension's observed values (for filter chips);
//! 3. apply the filters;
//! 4. fold every surviving run into `overall`, coverage and notes;
//! 5. emit the task tree, once, or once per group when grouping.
//!
//! The run cap bounds only the *listing* in step 5: past it the tree lists the
//! most recent runs, and says so. Totals, coverage, notes and every group's
//! figures are folded over all matching runs, so a cap never undercounts them.
//!
//! Every sum is made by one [`RunFold`], the same accumulator `boss cost`
//! uses, so the NULL-versus-zero contract is implemented once.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use boss_engine_utils::iso8601::format_epoch_iso8601;
use boss_protocol::{
    COORDINATOR_USAGE_KIND, CallStats, CostBucket, CostMeasurement, DriverUsageCoverage, ExecutionUsageNode,
    ModelUsage, RunCoverage, RunUsageRow, SpendClass, TaskUsageNode, TokenUsageRowsReport, ToolCallStats,
    UsageCaveatCount, UsageCoverage, UsageDimension, UsageDimensionValue, UsageDimensionValues, UsageFilter,
    UsageGroup, UsageGroupKey, UsageNote, coordinator_session_label_for, is_coordinator_usage_kind,
    reported_effort_value,
};

use crate::classify::{
    ClassifyContext, RunFacts, UsdEstimator, classify, dimension_value, effective_run_model, finalize_kept,
    mark_overlapping_executions, price_run, run_tokens,
};
use crate::classify::{gap_label, known_total, token_classes};
use crate::coordinator_context::{
    bg_coordinator_context, coordinator_context, coordinator_context_for, coordinator_days,
};
use crate::driver_coverage::{DriverCoverageFold, DriverRun};
use crate::fold::{CallFold, RunFold, ToolCallFold, UsdOutcome};
use crate::measurement::{LaunchEvidence, never_launched};
use crate::record::{UsageRunRecord, UsageTaskRecord, UsageWindowRecords};
use crate::tool_class::run_tool_class;

/// The most runs one reply lists in its task tree. Past it the most recent
/// runs are listed and the reply says so; nothing is dropped silently. The cap
/// never applies to totals, coverage or group figures, which cover every
/// matching run.
///
/// Sized so a full reply stays around 12 MB of compact JSON (about 2.5 KB per
/// listed run); a larger cap costs seconds of engine CPU and a reply an app
/// cannot decode comfortably. Latency is not addressed by raising this cap; see
/// the design's Latency budget section.
pub const DEFAULT_RUN_CAP: u32 = 5_000;

/// Grouping depth the reply shape supports: the outer level and one subgroup level.
pub const MAX_GROUP_LEVELS: usize = 2;

/// Note codes on [`UsageCoverage::notes`] and [`boss_protocol::UsageSeriesCoverage::notes`].
pub mod note {
    /// The window starts before per-run token capture began.
    pub const CAPTURE_STARTED: &str = "capture_started";
    /// A grouped dimension or derived metric (`tasks.completed_at`) only has
    /// meaningful history starting at `epoch_s`.
    pub const DIMENSION_STARTED: &str = "dimension_started";
    /// The window starts before the never-started-execution retention bound.
    pub const RETENTION_BOUNDED: &str = "retention_bounded";
    /// A USD estimate left some models out.
    pub const PRICING_GAPS: &str = "pricing_gaps";
    /// The engine coarsened the requested or default bucket width to stay
    /// within the reply cell cap.
    pub const BUCKET_COARSENED: &str = "bucket_coarsened";
    /// The coarsest bucket width still produces more cells than the cap;
    /// every fact is kept and this note says the grid is over cap.
    pub const CELL_CAP_EXCEEDED: &str = "cell_cap_exceeded";
    /// One or more measured runs lacked `agent_active_ms` (e.g. Grok) and were
    /// excluded from both numerator and denominator of `tokens_per_active_hour`.
    pub const ACTIVE_TIME_MISSING: &str = "active_time_missing";
    /// Coordinator usage is included as UTC hourly/model slices in work volume
    /// and `tokens_per_active_hour`, and excluded from worker unit-of-work
    /// normalizers (`tokens_per_run`, `tokens_per_completed_execution`,
    /// `tokens_per_pr`).
    pub const COORDINATOR_HOUR_SLICES: &str = "coordinator_hour_slices";
    /// An experiment-arm comparison was read from a capped run set, so its
    /// token comparison covers only the retained runs while the observed
    /// experiment counts cover the whole window.
    pub const EXPERIMENT_COMPARISON_CAPPED: &str = "experiment_comparison_capped";
    /// More runs matched than the reply's run cap, so the task tree lists only
    /// the most recent runs. Totals, coverage and group figures still cover
    /// every matching run.
    pub const LISTING_CAPPED: &str = "listing_capped";
    /// One or more credit-billed runs (for example Kiro) are excluded from
    /// token totals, ratios and series instead of being counted as zero tokens.
    pub const CREDIT_BILLED_EXCLUDED: &str = "credit_billed_excluded";
}

/// What a rows request asks for, plus the engine constants the report
/// depends on (so this crate owns none of them).
#[derive(Debug, Clone, PartialEq, bon::Builder)]
#[builder(on(String, into))]
pub struct UsageRowsQuery {
    /// Client calendar-day zone. Older clients retain UTC buckets.
    pub time_zone: Option<String>,
    pub experiment: Option<String>,
    pub since_epoch_s: i64,
    pub until_epoch_s: i64,
    pub generated_at_epoch_s: i64,
    /// Before this instant no run has token data (`TOKEN_CAPTURE_START_EPOCH_S`).
    pub capture_start_epoch_s: i64,
    /// The age past which never-started failed, abandoned, orphaned and
    /// cancelled executions become eligible for pruning
    /// (`DEFAULT_RETENTION_MAX_AGE_SECS`); executions with a worker run are
    /// kept.
    pub retention_max_age_secs: i64,
    #[builder(default)]
    pub filters: Vec<UsageFilter>,
    #[builder(default)]
    pub group_by: Vec<UsageDimension>,
    #[builder(default = true)]
    pub roll_up_revisions: bool,
    #[builder(default = DEFAULT_RUN_CAP)]
    pub run_cap: u32,
}

impl UsageRowsQuery {
    /// Rejects a request the reply shape cannot express.
    pub fn validate(&self) -> Result<(), String> {
        crate::calendar_day::parse_zone(self.time_zone.as_deref())?;
        if self.group_by.len() > MAX_GROUP_LEVELS {
            return Err(format!(
                "group_by takes at most {MAX_GROUP_LEVELS} levels, got {}",
                self.group_by.len()
            ));
        }
        for (index, dimension) in self.group_by.iter().enumerate() {
            if self.group_by[..index].contains(dimension) {
                return Err(format!("group_by names {dimension} twice"));
            }
        }
        Ok(())
    }
}

/// Builds the rows report. `pricer` is `Some` exactly when the caller asked
/// for a USD estimate.
pub fn build_usage_rows_report(
    query: &UsageRowsQuery,
    records: &UsageWindowRecords,
    pricer: Option<&dyn UsdEstimator>,
) -> TokenUsageRowsReport {
    build_usage_rows_report_with_coverage(query, records, pricer, pricer)
}

/// [`build_usage_rows_report`] with the per-driver priced share counted
/// through `coverage_pricer`, so it is known even when the caller asked for no
/// USD amounts. Without one the per-driver breakdown is left empty.
pub fn build_usage_rows_report_with_coverage(
    query: &UsageRowsQuery,
    records: &UsageWindowRecords,
    pricer: Option<&dyn UsdEstimator>,
    coverage_pricer: Option<&dyn UsdEstimator>,
) -> TokenUsageRowsReport {
    let want_usd = pricer.is_some();
    let tasks: HashMap<&str, &UsageTaskRecord> =
        records.tasks.iter().map(|task| (task.task_id.as_str(), task)).collect();
    let classify_ctx = ClassifyContext {
        capture_start_epoch_s: query.capture_start_epoch_s,
        pricer,
    };

    // 1. The window is half-open on `work_runs.created_at`.
    let mut in_window = classify_in_window(query, records, &tasks);

    let observed_experiments = crate::dimensions::observed_experiments(in_window.iter());

    let mut in_window_per_task: HashMap<&str, u32> = HashMap::new();
    for facts in &in_window {
        *in_window_per_task.entry(facts.rec.task_key()).or_default() += 1;
    }

    // 2. Filter chips count what each value would add, so a dimension's own
    //    filter is left out of its own counts.
    let compiled_filters = compile_filters(&query.filters);
    let dimension_values = dimension_values(&in_window, &compiled_filters);

    // 3. Filters, then pricing and caveats on every surviving run: totals are
    //    never capped.
    let mut kept_mut: Vec<&mut RunFacts<'_>> = in_window
        .iter_mut()
        .filter(|facts| passes_filters(facts, &compiled_filters, None))
        .collect();
    for facts in &mut kept_mut {
        finalize_kept(facts, &classify_ctx);
    }
    let kept: Vec<&RunFacts<'_>> = kept_mut.into_iter().map(|facts| &*facts).collect();
    let runs_matched = kept.len();
    let truncated = runs_matched > query.run_cap as usize;
    // The run cap bounds the task tree listing only: the most recent runs win.
    let listed_run_ids: Option<HashSet<&str>> = truncated.then(|| {
        let mut newest: Vec<&RunFacts<'_>> = kept.clone();
        newest.sort_by(|a, b| {
            b.rec
                .run_created_at_epoch_s
                .cmp(&a.rec.run_created_at_epoch_s)
                .then_with(|| b.rec.run_id.cmp(&a.rec.run_id))
        });
        newest
            .into_iter()
            .take(query.run_cap as usize)
            .map(|facts| facts.rec.run_id.as_str())
            .collect()
    });
    let runs_listed = listed_run_ids.as_ref().map_or(runs_matched, HashSet::len);

    // 4. Totals, coverage, notes: over every matching run.
    let overall = measure(&kept);
    let overall_calls = call_stats(&kept);
    let overall_tool_calls = tool_call_stats(&kept);
    let coordinator_measurement = coordinator_measure(&kept);
    let coordinator_context = coordinator_context(&kept);
    let bg_coordinator_measurement = measure_kind(&kept, boss_protocol::BG_COORDINATOR_USAGE_KIND);
    let bg_coordinator_context = bg_coordinator_context(&kept);
    let gaps = pricing_gaps(&kept);
    let mut coverage = coverage(query, &kept, &gaps, want_usd);
    if let Some(coverage_pricer) = coverage_pricer {
        coverage.by_driver = driver_coverage(query.capture_start_epoch_s, &kept, coverage_pricer);
    }
    if truncated {
        coverage.notes.push(UsageNote {
            code: note::LISTING_CAPPED.to_owned(),
            detail: format!(
                "{runs_matched} runs matched; the task tree lists only the most recent {runs_listed}, so its per-task figures cover those runs. Totals, coverage and group figures cover all {runs_matched} matching runs."
            ),
        });
    }
    if truncated
        && (query.experiment.is_some()
            || query.group_by.contains(&UsageDimension::ExperimentArm)
            || query
                .filters
                .iter()
                .any(|f| f.dimension == UsageDimension::ExperimentArm))
    {
        coverage.notes.push(UsageNote {
            code: note::EXPERIMENT_COMPARISON_CAPPED.to_owned(),
            detail: "Arm comparisons read from the task tree cover only the most recent matching runs the reply lists; overall, coverage and group totals cover every matching run, and observed experiment counts cover the whole window before filters. Compare group totals, or narrow the window or filter to the pipeline stage being compared.".into(),
        });
    }

    // 5. The tree.
    let ctx = TreeCtx {
        tasks: &tasks,
        in_window_per_task: &in_window_per_task,
        roll_up: query.roll_up_revisions,
        time_zone: crate::calendar_day::parse_zone(query.time_zone.as_deref()).expect("validated time zone"),
        listed_run_ids: listed_run_ids.as_ref(),
    };
    let (task_nodes, taskless, groups) = if query.group_by.is_empty() {
        let (task_nodes, taskless) = build_tree(&ctx, &ctx.listed(&kept));
        (task_nodes, taskless, Vec::new())
    } else {
        (Vec::new(), Vec::new(), build_groups(&ctx, &kept, &query.group_by, &[]))
    };

    TokenUsageRowsReport::builder()
        .observed_experiments(observed_experiments)
        .capture_start_epoch_s(query.capture_start_epoch_s)
        .coverage(coverage)
        .generated_at_epoch_s(query.generated_at_epoch_s)
        .overall(overall)
        .overall_calls(overall_calls)
        .overall_tool_calls(overall_tool_calls)
        .run_cap(query.run_cap)
        .since_epoch_s(query.since_epoch_s)
        .spans_capture_boundary(query.since_epoch_s < query.capture_start_epoch_s)
        .truncated(truncated)
        .runs_matched(runs_matched as u32)
        .runs_listed(runs_listed as u32)
        .until_epoch_s(query.until_epoch_s)
        .dimension_values(dimension_values)
        .duration(crate::duration::build_execution_duration_report(query, records))
        .group_by(query.group_by.clone())
        .groups(groups)
        .pricing_gaps(gaps.into_iter().collect())
        .taskless(taskless)
        .tasks(task_nodes)
        .maybe_coordinator_measurement(coordinator_measurement)
        .maybe_coordinator_context(coordinator_context)
        .maybe_bg_coordinator_measurement(bg_coordinator_measurement)
        .maybe_bg_coordinator_context(bg_coordinator_context)
        .build()
}

/// Classifies every run created in `[since, until)`, with overlapping live
/// implementation executions marked over the whole window so a later filter
/// never hides an overlap. Shared by the rows and stage-breakdown builders so
/// both see the same runs.
pub(crate) fn classify_in_window<'a>(
    query: &UsageRowsQuery,
    records: &'a UsageWindowRecords,
    tasks: &HashMap<&'a str, &'a UsageTaskRecord>,
) -> Vec<RunFacts<'a>> {
    let mut in_window: Vec<RunFacts<'a>> = records
        .runs
        .iter()
        .filter(|run| {
            run.run_created_at_epoch_s >= query.since_epoch_s && run.run_created_at_epoch_s < query.until_epoch_s
        })
        .map(|run| classify(run, tasks.get(run.task_key()).copied()).select_experiment(query.experiment.as_deref()))
        .collect();
    mark_overlapping_executions(&mut in_window);
    in_window
}

// ── Accumulation ──────────────────────────────────────────────────────────

pub(crate) fn measure(runs: &[&RunFacts<'_>]) -> CostMeasurement {
    let mut fold = RunFold::default();
    for facts in runs {
        if !facts.contributes_token_coverage() {
            continue;
        }
        fold.add(&facts.sample());
    }
    fold.finish()
}

fn call_stats(runs: &[&RunFacts<'_>]) -> CallStats {
    let mut fold = CallFold::default();
    for facts in runs {
        fold.add(&facts.calls());
    }
    fold.finish()
}

fn tool_call_stats(runs: &[&RunFacts<'_>]) -> ToolCallStats {
    let mut fold = ToolCallFold::default();
    for facts in runs {
        fold.add(facts.tool_calls.as_ref());
        fold.add_tool_class(run_tool_class(facts).as_ref());
    }
    fold.finish()
}

fn coordinator_measure(runs: &[&RunFacts<'_>]) -> Option<CostMeasurement> {
    measure_kind(runs, COORDINATOR_USAGE_KIND)
}

fn measure_kind(runs: &[&RunFacts<'_>], kind: &str) -> Option<CostMeasurement> {
    let matching: Vec<&RunFacts<'_>> = runs
        .iter()
        .copied()
        .filter(|facts| facts.rec.execution_kind == kind)
        .collect();
    (!matching.is_empty()).then(|| measure(&matching))
}

fn spend_class_buckets(runs: &[&RunFacts<'_>]) -> Vec<CostBucket> {
    let mut by_class: BTreeMap<SpendClass, RunFold> = BTreeMap::new();
    for facts in runs {
        if !facts.contributes_token_coverage() {
            continue;
        }
        by_class.entry(facts.spend_class).or_default().add(&facts.sample());
    }
    let mut buckets: Vec<CostBucket> = by_class
        .into_iter()
        .map(|(class, acc)| CostBucket {
            label: class.as_str().to_owned(),
            measurement: acc.finish(),
        })
        .collect();
    buckets.sort_by(|a, b| {
        b.measurement
            .total_tokens
            .cmp(&a.measurement.total_tokens)
            .then_with(|| a.label.cmp(&b.label))
    });
    buckets
}

// ── Filters, dimension values, coverage ───────────────────────────────────

/// A filter with no values restricts nothing, so a client can send one chip
/// row per dimension without special-casing an empty selection. Several
/// filters on the same dimension union their values (OR within one
/// dimension), matching the wire contract and a client that sends one chip
/// row per value. Distinct dimensions still AND.
pub(crate) fn compile_filters(filters: &[UsageFilter]) -> Vec<(UsageDimension, HashSet<&str>)> {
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

pub(crate) fn passes_filters(
    facts: &RunFacts<'_>,
    filters: &[(UsageDimension, HashSet<&str>)],
    skip: Option<UsageDimension>,
) -> bool {
    filters.iter().all(|(dimension, values)| {
        if Some(*dimension) == skip {
            return true;
        }
        let (value, _) = dimension_value(facts, *dimension);
        values.contains(value)
    })
}

fn dimension_values(
    in_window: &[RunFacts<'_>],
    filters: &[(UsageDimension, HashSet<&str>)],
) -> Vec<UsageDimensionValues> {
    UsageDimension::ALL
        .into_iter()
        .map(|dimension| {
            let mut counts: HashMap<&str, (&str, u32)> = HashMap::new();
            for facts in in_window
                .iter()
                .filter(|facts| passes_filters(facts, filters, Some(dimension)))
            {
                let (value, label) = dimension_value(facts, dimension);
                counts.entry(value).or_insert((label, 0)).1 += 1;
            }
            let mut values: Vec<UsageDimensionValue> = counts
                .into_iter()
                .map(|(value, (label, runs))| UsageDimensionValue {
                    value: value.to_owned(),
                    label: label.to_owned(),
                    runs,
                })
                .collect();
            values.sort_by(|a, b| b.runs.cmp(&a.runs).then_with(|| a.value.cmp(&b.value)));
            UsageDimensionValues { dimension, values }
        })
        .collect()
}

/// Distinct models a requested USD estimate left out, among measured runs.
/// Credit-billed (`credit_billed_unpriced`) drivers are excluded by driver
/// rather than a pricing gap, so they are omitted. Unmeasured runs have no
/// tokens to price and are not pricing gaps.
pub(crate) fn pricing_gaps(runs: &[&RunFacts<'_>]) -> BTreeSet<String> {
    runs.iter()
        .filter(|facts| facts.coverage != RunCoverage::Unmeasured)
        .filter_map(|facts| match facts.usd {
            UsdOutcome::Unpriceable(why)
                if !crate::classify::is_driver_unpriced_cause(why) && why != crate::classify::cause::UNMEASURED =>
            {
                Some(gap_label(facts.rec, why))
            }
            _ => None,
        })
        .collect()
}

/// Priced share and measured classes per driver. Event-only coordinator slices
/// carry no usage of their own and are skipped, as in the token coverage.
pub(crate) fn driver_coverage(
    capture_start_epoch_s: i64,
    runs: &[&RunFacts<'_>],
    pricer: &dyn UsdEstimator,
) -> Vec<DriverUsageCoverage> {
    let mut fold = DriverCoverageFold::default();
    for facts in runs {
        let credit_billed = facts.is_credit_billed();
        if !credit_billed && !facts.contributes_token_coverage() {
            continue;
        }
        let rec = facts.rec;
        let evidence = LaunchEvidence::builder()
            .execution_kind(&rec.execution_kind)
            .execution_status(&rec.execution_status)
            .maybe_execution_model(rec.execution_model.as_deref())
            .maybe_run_model(rec.run_model.as_deref())
            .has_usage(credit_billed || run_tokens(rec).is_measured())
            .created_at_epoch_s(rec.run_created_at_epoch_s)
            .capture_start_epoch_s(capture_start_epoch_s)
            .build();
        fold.add(
            &DriverRun::builder()
                .maybe_driver(facts.driver)
                .maybe_model(effective_run_model(
                    rec.run_model.as_deref(),
                    rec.execution_model.as_deref(),
                ))
                .tokens(run_tokens(rec))
                .credit_billed(credit_billed)
                .never_launched(never_launched(evidence))
                .usd(price_run(rec, facts.driver, Some(pricer)))
                .build(),
        );
    }
    fold.finish()
}

pub(crate) fn coverage(
    query: &UsageRowsQuery,
    runs: &[&RunFacts<'_>],
    gaps: &BTreeSet<String>,
    want_usd: bool,
) -> UsageCoverage {
    let credit_billed_count = runs.iter().filter(|facts| facts.is_credit_billed()).count() as u32;
    let token_runs: Vec<&RunFacts<'_>> = runs
        .iter()
        .copied()
        .filter(|facts| facts.contributes_token_coverage() && !facts.is_credit_billed())
        .collect();
    let count = |state: RunCoverage| token_runs.iter().filter(|facts| facts.coverage == state).count() as u32;
    let mut by_caveat: BTreeMap<&str, u32> = BTreeMap::new();
    for facts in runs {
        for caveat in &facts.caveats {
            *by_caveat.entry(caveat.code.as_str()).or_default() += 1;
        }
    }
    let mut notes = Vec::new();
    if credit_billed_count > 0 {
        notes.push(UsageNote {
            code: note::CREDIT_BILLED_EXCLUDED.to_owned(),
            detail: format!(
                "{credit_billed_count} credit-billed run(s) are left out of token totals and token coverage (reported separately in credits, never counted as zero tokens)"
            ),
        });
    }
    if query.since_epoch_s < query.capture_start_epoch_s {
        notes.push(UsageNote {
            code: note::CAPTURE_STARTED.to_owned(),
            detail: format!(
                "the window starts before per-run token capture began ({}); earlier runs have no token data, so every figure is a floor",
                format_epoch_iso8601(query.capture_start_epoch_s)
            ),
        });
    }
    if query.since_epoch_s < query.generated_at_epoch_s.saturating_sub(query.retention_max_age_secs) {
        notes.push(UsageNote {
            code: note::RETENTION_BOUNDED.to_owned(),
            detail: format!(
                "the window starts more than {} days ago; never-started failed, abandoned, orphaned and cancelled executions older than that are pruned past a per-work-item floor, so older ranges can undercount those never-started rows. Executions that had a worker run are retained",
                query.retention_max_age_secs / 86_400
            ),
        });
    }
    if !gaps.is_empty() {
        notes.push(UsageNote {
            code: note::PRICING_GAPS.to_owned(),
            detail: format!(
                "the USD estimate leaves out runs it cannot price (unverified rates, gross input or unknown tokens); models: {}",
                gaps.iter().cloned().collect::<Vec<_>>().join(", ")
            ),
        });
    }
    UsageCoverage::builder()
        .runs_complete(count(RunCoverage::Measured))
        .runs_partial(count(RunCoverage::Partial))
        .runs_total(token_runs.len() as u32)
        .runs_unmeasured(count(RunCoverage::Unmeasured))
        .runs_zero(count(RunCoverage::Zero))
        .by_caveat(
            by_caveat
                .into_iter()
                .map(|(code, runs)| UsageCaveatCount {
                    code: code.to_owned(),
                    runs,
                })
                .collect(),
        )
        .notes(notes)
        .maybe_runs_priceable(want_usd.then(|| {
            token_runs
                .iter()
                .filter(|facts| matches!(facts.usd, UsdOutcome::Estimate { .. }))
                .count() as u32
        }))
        .runs_excluded_credit_billed(credit_billed_count)
        .build()
}

// ── The tree ──────────────────────────────────────────────────────────────

struct TreeCtx<'a> {
    tasks: &'a HashMap<&'a str, &'a UsageTaskRecord>,
    in_window_per_task: &'a HashMap<&'a str, u32>,
    roll_up: bool,
    time_zone: chrono_tz::Tz,
    /// Ids of the runs the task tree lists when the run cap truncated it;
    /// `None` lists every run.
    listed_run_ids: Option<&'a HashSet<&'a str>>,
}

impl<'a> TreeCtx<'a> {
    /// The runs of `runs` the task tree lists: all of them unless the run cap
    /// truncated the listing.
    fn listed<'r>(&self, runs: &[&'r RunFacts<'r>]) -> Vec<&'r RunFacts<'r>> {
        match self.listed_run_ids {
            Some(ids) => runs
                .iter()
                .copied()
                .filter(|facts| ids.contains(facts.rec.run_id.as_str()))
                .collect(),
            None => runs.to_vec(),
        }
    }
}

impl TreeCtx<'_> {
    /// The chain root a task nests under. A task whose resolved root has no
    /// record (it should not happen) is its own root rather than a dangling
    /// reference.
    fn root_of<'t>(&self, task: &'t UsageTaskRecord) -> &'t str {
        if task.chain_root_id != task.task_id && self.tasks.contains_key(task.chain_root_id.as_str()) {
            task.chain_root_id.as_str()
        } else {
            task.task_id.as_str()
        }
    }
}

fn build_groups(
    ctx: &TreeCtx<'_>,
    runs: &[&RunFacts<'_>],
    dims: &[UsageDimension],
    path: &[UsageGroupKey],
) -> Vec<UsageGroup> {
    let dimension = dims[0];
    let mut parts: HashMap<&str, (&str, Vec<&RunFacts<'_>>)> = HashMap::new();
    for facts in runs {
        let (value, label) = dimension_value(facts, dimension);
        parts.entry(value).or_insert_with(|| (label, Vec::new())).1.push(facts);
    }
    let mut groups: Vec<UsageGroup> = parts
        .into_iter()
        .map(|(value, (label, members))| {
            let mut key = path.to_vec();
            key.push(UsageGroupKey {
                dimension,
                value: value.to_owned(),
                label: label.to_owned(),
            });
            let measurement = measure(&members);
            let calls = call_stats(&members);
            let tool_calls = tool_call_stats(&members);
            let coordinator_measurement = coordinator_measure(&members);
            let coordinator_context = coordinator_context(&members);
            let bg_coordinator_measurement = measure_kind(&members, boss_protocol::BG_COORDINATOR_USAGE_KIND);
            let bg_coordinator_context = bg_coordinator_context(&members);
            if dims.len() > 1 {
                UsageGroup::builder()
                    .key(key.clone())
                    .measurement(measurement)
                    .calls(calls)
                    .tool_calls(tool_calls)
                    .subgroups(build_groups(ctx, &members, &dims[1..], &key))
                    .maybe_coordinator_measurement(coordinator_measurement)
                    .maybe_coordinator_context(coordinator_context)
                    .maybe_bg_coordinator_measurement(bg_coordinator_measurement)
                    .maybe_bg_coordinator_context(bg_coordinator_context)
                    .build()
            } else {
                let (tasks, taskless) = build_tree(ctx, &ctx.listed(&members));
                UsageGroup::builder()
                    .key(key)
                    .measurement(measurement)
                    .calls(calls)
                    .tool_calls(tool_calls)
                    .tasks(tasks)
                    .taskless(taskless)
                    .maybe_coordinator_measurement(coordinator_measurement)
                    .maybe_coordinator_context(coordinator_context)
                    .maybe_bg_coordinator_measurement(bg_coordinator_measurement)
                    .maybe_bg_coordinator_context(bg_coordinator_context)
                    .build()
            }
        })
        .collect();
    // Highest spend first; ties break on the value so output is deterministic.
    groups.sort_by(|a, b| {
        b.measurement
            .total_tokens
            .cmp(&a.measurement.total_tokens)
            .then_with(|| a.key.last().map(|k| &k.value).cmp(&b.key.last().map(|k| &k.value)))
    });
    groups
}

/// The task tree and the taskless executions for one set of runs.
fn build_tree(ctx: &TreeCtx<'_>, runs: &[&RunFacts<'_>]) -> (Vec<TaskUsageNode>, Vec<ExecutionUsageNode>) {
    let (task_runs, taskless_runs): (Vec<&RunFacts<'_>>, Vec<&RunFacts<'_>>) =
        runs.iter().copied().partition(|facts| facts.task.is_some());
    let taskless = execution_nodes(&taskless_runs, ctx.time_zone);

    let mut by_task: BTreeMap<&str, Vec<&RunFacts<'_>>> = BTreeMap::new();
    for facts in task_runs {
        by_task.entry(facts.rec.task_key()).or_default().push(facts);
    }
    // Chain root → the tasks of that chain that have runs here.
    let mut chains: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (task_id, members) in &by_task {
        let task = members[0].task.expect("task runs carry their task");
        chains.entry(ctx.root_of(task)).or_default().push(task_id);
    }

    let mut top: Vec<TaskUsageNode> = Vec::new();
    for (root_id, member_ids) in chains {
        let chain_runs: Vec<&RunFacts<'_>> = member_ids.iter().flat_map(|id| by_task[id].iter().copied()).collect();
        let inclusive = measure(&chain_runs);
        let inclusive_calls = call_stats(&chain_runs);
        let inclusive_tool_calls = tool_call_stats(&chain_runs);
        if ctx.roll_up {
            let root_record = ctx.tasks[root_id];
            let own: &[&RunFacts<'_>] = by_task.get(root_id).map(Vec::as_slice).unwrap_or(&[]);
            let mut node = task_node(ctx, root_record, own);
            node.inclusive = Some(inclusive);
            node.inclusive_calls = Some(inclusive_calls);
            node.inclusive_tool_calls = Some(inclusive_tool_calls);
            let mut revisions: Vec<(i64, TaskUsageNode)> = member_ids
                .iter()
                .filter(|id| **id != root_id)
                .map(|id| {
                    let members = &by_task[id];
                    let first = members.iter().map(|f| f.rec.run_created_at_epoch_s).min().unwrap_or(0);
                    (
                        first,
                        task_node(ctx, members[0].task.expect("task runs carry their task"), members),
                    )
                })
                .collect();
            revisions.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.task_id.cmp(&b.1.task_id)));
            node.revisions = revisions.into_iter().map(|(_, node)| node).collect();
            top.push(node);
        } else {
            for id in member_ids {
                let members = &by_task[id];
                let mut node = task_node(ctx, members[0].task.expect("task runs carry their task"), members);
                if id == root_id {
                    node.inclusive = Some(inclusive.clone());
                    node.inclusive_calls = Some(inclusive_calls.clone());
                    node.inclusive_tool_calls = Some(inclusive_tool_calls.clone());
                }
                top.push(node);
            }
        }
    }
    top.sort_by(|a, b| {
        let key = |node: &TaskUsageNode| node.inclusive.as_ref().unwrap_or(&node.direct).total_tokens;
        key(b).cmp(&key(a)).then_with(|| a.task_id.cmp(&b.task_id))
    });
    (top, taskless)
}

fn task_node(ctx: &TreeCtx<'_>, task: &UsageTaskRecord, runs: &[&RunFacts<'_>]) -> TaskUsageNode {
    let in_window = ctx.in_window_per_task.get(task.task_id.as_str()).copied().unwrap_or(0);
    TaskUsageNode::builder()
        .task_id(&task.task_id)
        .chain_root_id(ctx.root_of(task))
        .direct(measure(runs))
        .calls(call_stats(runs))
        .tool_calls(tool_call_stats(runs))
        .is_chain_root(ctx.root_of(task) == task.task_id)
        .kind(&task.kind)
        .name(&task.name)
        .product_id(&task.product_id)
        .runs_outside_window(task.run_count_all_time.saturating_sub(in_window))
        .status(&task.status)
        .by_spend_class(spend_class_buckets(runs))
        .executions(execution_nodes(runs, ctx.time_zone))
        .maybe_completed_at_epoch_s(task.completed_at_epoch_s)
        .maybe_effort_current(task.effort_level.clone())
        .maybe_pr_url(task.pr_url.clone())
        .maybe_project_id(task.project_id.clone())
        .maybe_reasoning_current(task.reasoning.clone())
        .maybe_short_id(task.short_id)
        .deleted(task.deleted)
        .maybe_created_via(task.created_via.clone())
        .created_via_origin(origin_of(task))
        .build()
}

fn origin_of(task: &UsageTaskRecord) -> &'static str {
    boss_protocol::created_via_origin(task.created_via.as_deref(), &task.name)
}

fn execution_nodes(runs: &[&RunFacts<'_>], time_zone: chrono_tz::Tz) -> Vec<ExecutionUsageNode> {
    let mut by_execution: BTreeMap<&str, Vec<&RunFacts<'_>>> = BTreeMap::new();
    for facts in runs {
        by_execution
            .entry(facts.rec.execution_id.as_str())
            .or_default()
            .push(facts);
    }
    let mut nodes: Vec<ExecutionUsageNode> = by_execution
        .into_values()
        .map(|mut members| {
            members.sort_by(|a, b| {
                a.rec
                    .run_created_at_epoch_s
                    .cmp(&b.rec.run_created_at_epoch_s)
                    .then_with(|| a.rec.run_id.cmp(&b.rec.run_id))
            });
            let first = members[0];
            let rec = first.rec;
            ExecutionUsageNode::builder()
                .execution_id(&rec.execution_id)
                .work_item_id(&rec.work_item_id)
                .created_at_epoch_s(rec.execution_created_at_epoch_s)
                .driver_source(rec.driver.source())
                .kind(&rec.execution_kind)
                .measurement(measure(&members))
                .calls(call_stats(&members))
                .tool_calls(tool_call_stats(&members))
                .spend_class(first.spend_class)
                .status(&rec.execution_status)
                .execution_status(&rec.execution_status)
                .end_reason(first.end_reason.value)
                .pipeline_stage(first.pipeline_stage)
                .maybe_deleted(first.task.map(|task| task.deleted))
                .maybe_created_via(first.task.and_then(|task| task.created_via.clone()))
                .maybe_created_via_origin(first.task.map(origin_of))
                .runs(members.iter().map(|facts| run_row(facts)).collect())
                .maybe_display_label(
                    is_coordinator_usage_kind(&rec.execution_kind)
                        .then(|| coordinator_session_label_for(&rec.execution_kind, &rec.execution_id)),
                )
                .maybe_experiment_arms(rec.experiment_arms.clone())
                .coordinator_days(if is_coordinator_usage_kind(&rec.execution_kind) {
                    coordinator_days(&members, time_zone)
                } else {
                    Vec::new()
                })
                .maybe_coordinator_context(
                    is_coordinator_usage_kind(&rec.execution_kind)
                        .then(|| coordinator_context_for(&members, &rec.execution_kind))
                        .flatten(),
                )
                .maybe_driver(first.driver.map(str::to_owned))
                .maybe_effort_launched(rec.execution_effort.clone())
                .maybe_effort_value(reported_effort_value(
                    rec.execution_effort_value.as_deref(),
                    rec.execution_effort_source.as_deref(),
                ))
                .maybe_effort_source(rec.execution_effort_source.clone())
                .maybe_finished_at_epoch_s(rec.execution_finished_at_epoch_s)
                .maybe_host_id(rec.execution_host_id.clone())
                .maybe_model_launched(rec.execution_model.clone())
                .maybe_pr_url(rec.execution_pr_url.clone())
                .maybe_started_at_epoch_s(rec.execution_started_at_epoch_s)
                .build()
        })
        .collect();
    nodes.sort_by(|a, b| {
        a.created_at_epoch_s
            .cmp(&b.created_at_epoch_s)
            .then_with(|| a.execution_id.cmp(&b.execution_id))
    });
    nodes
}

fn run_row(facts: &RunFacts<'_>) -> RunUsageRow {
    let rec: &UsageRunRecord = facts.rec;
    let tokens = token_classes(rec, facts.coverage);
    let models = rec
        .run_model
        .iter()
        .map(|model| ModelUsage {
            model: model.clone(),
            tokens: tokens.clone(),
        })
        .collect();
    let (estimated_usd, unpriceable_cause, credit_derived_usd) = match facts.usd {
        UsdOutcome::NotRequested => (None, None, None),
        UsdOutcome::Estimate {
            usd, credit_derived, ..
        } => (
            Some(usd),
            None,
            credit_derived.map(|derived| {
                derived.to_derivation(
                    rec.provider_credits
                        .as_ref()
                        .map(|credits| credits.unit.as_str())
                        .unwrap_or_default(),
                )
            }),
        ),
        UsdOutcome::Unpriceable(cause) => (None, Some(cause.to_owned()), None),
    };
    let usage_unavailable =
        crate::classify::effective_usage_unavailable(rec.usage_unavailable.as_deref(), facts.is_credit_billed())
            .map(str::to_owned);
    RunUsageRow::builder()
        .cost_attribution(rec.cost_attribution.clone())
        .run_id(&rec.run_id)
        .coverage(facts.coverage)
        .created_at_epoch_s(rec.run_created_at_epoch_s)
        .host_id(&rec.run_host_id)
        .input_convention(facts.convention)
        .status(&rec.run_status)
        .caveats(facts.caveats.clone())
        .models(models)
        .maybe_tokens(tokens)
        .maybe_agent_active_ms(rec.agent_active_ms)
        .maybe_finished_at_epoch_s(rec.run_finished_at_epoch_s)
        .maybe_first_call_cache_write_tokens(rec.first_call_cache_write_tokens)
        .maybe_first_call_context_tokens(rec.first_call_context_tokens)
        .maybe_compactions(rec.compactions)
        .maybe_peak_context_tokens(rec.peak_context_tokens.filter(|&peak| {
            // A coordinator slice made only of subagent calls stores a peak of
            // zero: it carries no coordinator prompt, so it shows no figure.
            !is_coordinator_usage_kind(&rec.execution_kind) || peak > 0
        }))
        .maybe_inbound_turns(rec.inbound_turns)
        .maybe_model_observed(rec.run_model.clone())
        .maybe_effort_value(reported_effort_value(
            rec.execution_effort_value.as_deref(),
            rec.execution_effort_source.as_deref(),
        ))
        .maybe_effort_source(rec.execution_effort_source.clone())
        .maybe_rounds(rec.rounds)
        .maybe_started_at_epoch_s(rec.run_started_at_epoch_s)
        .maybe_total_tokens(known_total(rec, facts.coverage))
        .maybe_usage_unavailable(usage_unavailable)
        .maybe_estimated_usd(estimated_usd)
        .maybe_unpriceable_cause(unpriceable_cause)
        .maybe_credit_derived_usd(credit_derived_usd)
        .maybe_tool_calls(facts.tool_calls.clone())
        .maybe_tool_class(run_tool_class(facts))
        .maybe_provider_credits(rec.provider_credits.clone())
        .maybe_active_timing(rec.active_timing.clone())
        .build()
}
