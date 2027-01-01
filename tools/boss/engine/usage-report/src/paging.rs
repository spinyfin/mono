//! Paged replies for the rows request: the built report, cut down to what a
//! window draws.
//!
//! Every function here is a projection over the report
//! [`crate::build_usage_rows_report`] produced, so a paged figure and a full
//! one are the same value and cannot disagree. Nothing is re-summed: totals,
//! coverage, groups and per-row measurements are copied, rows are sorted and
//! sliced, and [`UsageRowDigest`] records the facts a client would otherwise
//! have read off the rows it was not sent.
//!
//! [`UsagePageCache`] keeps the last built tree so that opening a row does not
//! read the database and rebuild the report again.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use boss_protocol::{
    BG_COORDINATOR_USAGE_KIND, COORDINATOR_USAGE_KIND, CallStats, CoordinatorContextSummary, CostMeasurement,
    ExecutionDurationReport, ExecutionUsageNode, InputConvention, TaskUsageNode, TokenUsageRowsReport,
    UsageCaveatCount, UsageDriverRef, UsageGroup, UsageKindStub, UsageListing, UsageNodeRef, UsagePage,
    UsagePageRequest, UsageRowDigest, UsageSortColumn,
};

use crate::rows::UsageRowsQuery;

/// The most rows one page holds, whatever the request asks for.
pub const MAX_PAGE_ROWS: u32 = 500;

/// How many per-execution timing rows a paged reply keeps: the number the
/// duration view lists. The reply says how many there were.
pub const LISTED_TIMING_ROWS: usize = 10;

/// How long an unused tree is kept.
pub const PAGE_CACHE_IDLE: Duration = Duration::from_secs(300);

/// Records which build a reply was cut from.
fn stamp(reply: &mut TokenUsageRowsReport, snapshot: u64) {
    if let Some(listing) = &mut reply.listing {
        listing.snapshot = snapshot;
    }
    if let Some(page) = &mut reply.page {
        page.snapshot = snapshot;
    }
}

/// The reply to `page` over a fully built report.
pub fn project(full: &TokenUsageRowsReport, page: &UsagePageRequest) -> TokenUsageRowsReport {
    match &page.node {
        Some(node) => node_page(full, page, node),
        None => overview(full, page),
    }
}

/// Totals, groups and the first page of task rows.
fn overview(full: &TokenUsageRowsReport, page: &UsagePageRequest) -> TokenUsageRowsReport {
    let mut reply = header(full);
    reply.dimension_values = full.dimension_values.clone();
    reply.duration = full.duration.as_ref().map(listed_duration);
    if full.group_by.is_empty() {
        reply.tasks = first_tasks(&full.tasks, page);
        reply.listing = Some(leaf_listing(&full.tasks, &full.taskless));
    } else {
        reply.groups = full.groups.iter().map(summarize_group).collect();
        let mut digest = Digest::default();
        full.groups.iter().for_each(|group| digest.add_group(group));
        reply.listing = Some(UsageListing {
            digest: digest.finish(None),
            ..UsageListing::default()
        });
    }
    reply
}

/// One page of the rows under `node`. A node the report does not have yields
/// an empty page.
fn node_page(full: &TokenUsageRowsReport, page: &UsagePageRequest, node: &UsageNodeRef) -> TokenUsageRowsReport {
    let offset = page.offset as usize;
    let limit = page.limit.min(MAX_PAGE_ROWS) as usize;
    let mut tasks = Vec::new();
    let mut executions = Vec::new();
    let total = match node {
        UsageNodeRef::Tasks { group } => {
            let all = leaf(full, group).map_or(&[][..], |(tasks, _)| tasks);
            tasks = sorted_tasks(all, page)
                .into_iter()
                .skip(offset)
                .take(limit)
                .map(listed_task)
                .collect();
            all.len()
        }
        UsageNodeRef::Executions { group, task_id } => {
            let all = leaf(full, group)
                .and_then(|(tasks, _)| find_task(tasks, task_id))
                .map_or(&[][..], |task| &task.executions);
            executions = execution_page(all.iter().collect(), page, offset, limit);
            all.len()
        }
        UsageNodeRef::Kind { group, execution_kind } => {
            let all: Vec<&ExecutionUsageNode> = leaf(full, group)
                .map_or(&[][..], |(_, taskless)| taskless)
                .iter()
                .filter(|execution| execution.kind == *execution_kind)
                .collect();
            let total = all.len();
            executions = execution_page(all, page, offset, limit);
            total
        }
        UsageNodeRef::Run { run_id } => {
            executions = find_run(full, run_id).into_iter().cloned().collect();
            executions.len()
        }
    };
    let mut reply = header(full);
    reply.page = Some(UsagePage {
        node: node.clone(),
        offset: page.offset,
        snapshot: 0,
        total: total as u32,
        tasks,
        executions,
    });
    reply
}

/// The report's scalar fields, with every list empty. A struct literal on
/// purpose: a new report field has to be placed here before this compiles.
fn header(full: &TokenUsageRowsReport) -> TokenUsageRowsReport {
    TokenUsageRowsReport {
        observed_experiments: full.observed_experiments.clone(),
        capture_start_epoch_s: full.capture_start_epoch_s,
        coverage: full.coverage.clone(),
        generated_at_epoch_s: full.generated_at_epoch_s,
        overall: full.overall.clone(),
        overall_calls: full.overall_calls.clone(),
        overall_tool_calls: full.overall_tool_calls.clone(),
        run_cap: full.run_cap,
        since_epoch_s: full.since_epoch_s,
        spans_capture_boundary: full.spans_capture_boundary,
        truncated: full.truncated,
        runs_matched: full.runs_matched,
        runs_listed: full.runs_listed,
        until_epoch_s: full.until_epoch_s,
        dimension_values: Vec::new(),
        duration: None,
        group_by: full.group_by.clone(),
        groups: Vec::new(),
        pricing_gaps: full.pricing_gaps.clone(),
        taskless: Vec::new(),
        tasks: Vec::new(),
        coordinator_measurement: full.coordinator_measurement.clone(),
        coordinator_context: full.coordinator_context.clone(),
        bg_coordinator_measurement: full.bg_coordinator_measurement.clone(),
        bg_coordinator_context: full.bg_coordinator_context.clone(),
        listing: None,
        page: None,
    }
}

fn listed_duration(full: &ExecutionDurationReport) -> ExecutionDurationReport {
    ExecutionDurationReport {
        as_of_epoch_s: full.as_of_epoch_s,
        complete_active: full.complete_active.clone(),
        sample_unit: full.sample_unit,
        wall: full.wall.clone(),
        window_basis: full.window_basis,
        caveats: full.caveats.clone(),
        censored_age: full.censored_age.clone(),
        groups: full.groups.clone(),
        notes: full.notes.clone(),
        outcomes: full.outcomes.clone(),
        unavailable_reason: full.unavailable_reason.clone(),
        wall_excl_sleep: full.wall_excl_sleep.clone(),
        wall_excl_sleep_and_engine_down: full.wall_excl_sleep_and_engine_down.clone(),
        sleep_clean_active: full.sleep_clean_active.clone(),
        active_timing: full.active_timing.clone(),
        host_timing_since_epoch_s: full.host_timing_since_epoch_s,
        timing: full.timing.iter().take(LISTED_TIMING_ROWS).cloned().collect(),
        timing_total: Some(full.timing.len() as u32),
    }
}

/// A group without its rows.
fn summarize_group(group: &UsageGroup) -> UsageGroup {
    let listing = if group.subgroups.is_empty() {
        leaf_listing(&group.tasks, &group.taskless)
    } else {
        let mut digest = Digest::default();
        digest.add_group(group);
        let convention = single(group.subgroups.iter().map(group_convention));
        UsageListing {
            snapshot: 0,
            tasks_total: 0,
            digest: digest.finish(convention),
            kinds: Vec::new(),
        }
    };
    UsageGroup {
        key: group.key.clone(),
        measurement: group.measurement.clone(),
        calls: group.calls.clone(),
        tool_calls: group.tool_calls.clone(),
        subgroups: group.subgroups.iter().map(summarize_group).collect(),
        tasks: Vec::new(),
        taskless: Vec::new(),
        coordinator_measurement: group.coordinator_measurement.clone(),
        coordinator_context: group.coordinator_context.clone(),
        bg_coordinator_measurement: group.bg_coordinator_measurement.clone(),
        bg_coordinator_context: group.bg_coordinator_context.clone(),
        listing: Some(listing),
    }
}

/// The input convention a group's row reports: the one its child rows agree on.
/// The children are subgroups, or the coordinator rows and the task rows. The
/// task-less section reports none.
fn group_convention(group: &UsageGroup) -> Option<InputConvention> {
    if group.subgroups.is_empty() {
        leaf_convention(&group.tasks, &group.taskless)
    } else {
        single(group.subgroups.iter().map(group_convention))
    }
}

fn leaf_convention(tasks: &[TaskUsageNode], taskless: &[ExecutionUsageNode]) -> Option<InputConvention> {
    let coordinators = [COORDINATOR_USAGE_KIND, BG_COORDINATOR_USAGE_KIND]
        .into_iter()
        .map(|kind| row_convention(taskless.iter().filter(|execution| execution.kind == kind)));
    single(coordinators.chain(tasks.iter().map(|task| row_convention(task.executions.iter()))))
}

/// The input convention of a row over `executions`: what their first runs
/// agree on.
fn row_convention<'a>(executions: impl Iterator<Item = &'a ExecutionUsageNode>) -> Option<InputConvention> {
    single(executions.map(|execution| execution.runs.first().map(|run| run.input_convention)))
}

/// The one distinct value present, if there is exactly one.
fn single(values: impl Iterator<Item = Option<InputConvention>>) -> Option<InputConvention> {
    let mut found = None;
    for value in values.flatten() {
        if found.is_some_and(|seen| seen != value) {
            return None;
        }
        found = Some(value);
    }
    found
}

fn leaf_listing(tasks: &[TaskUsageNode], taskless: &[ExecutionUsageNode]) -> UsageListing {
    let mut digest = Digest::default();
    tasks.iter().for_each(|task| digest.add_task(task));
    taskless.iter().for_each(|execution| digest.add_execution(execution));

    let mut by_kind: BTreeMap<&str, Vec<&ExecutionUsageNode>> = BTreeMap::new();
    for execution in taskless {
        by_kind.entry(&execution.kind).or_default().push(execution);
    }
    let kinds = by_kind
        .into_iter()
        .map(|(kind, executions)| UsageKindStub {
            kind: kind.to_owned(),
            total: executions.len() as u32,
            active: executions.iter().any(|execution| execution.status == "active"),
            digest: digest_of(executions.into_iter()),
        })
        .collect();

    UsageListing {
        snapshot: 0,
        tasks_total: tasks.len() as u32,
        digest: digest.finish(leaf_convention(tasks, taskless)),
        kinds,
    }
}

fn digest_of<'a>(executions: impl Iterator<Item = &'a ExecutionUsageNode> + Clone) -> UsageRowDigest {
    let mut digest = Digest::default();
    executions.clone().for_each(|execution| digest.add_execution(execution));
    digest.finish(row_convention(executions))
}

#[derive(Default, bon::Builder)]
struct Digest {
    drivers: Vec<UsageDriverRef>,
    models: BTreeSet<String>,
    conventions: Vec<InputConvention>,
    contains_gross: bool,
    has_credits: bool,
    caveat_runs: BTreeMap<String, u32>,
    run_causes: BTreeSet<String>,
}

impl Digest {
    fn add_group(&mut self, group: &UsageGroup) {
        group.subgroups.iter().for_each(|subgroup| self.add_group(subgroup));
        group.tasks.iter().for_each(|task| self.add_task(task));
        group
            .taskless
            .iter()
            .for_each(|execution| self.add_execution(execution));
    }

    fn add_task(&mut self, task: &TaskUsageNode) {
        task.executions
            .iter()
            .for_each(|execution| self.add_execution(execution));
        task.revisions.iter().for_each(|revision| self.add_task(revision));
    }

    fn add_execution(&mut self, execution: &ExecutionUsageNode) {
        let driver = UsageDriverRef {
            driver: execution.driver.clone(),
            source: execution.driver_source,
        };
        if !self.drivers.contains(&driver) {
            self.drivers.push(driver);
        }
        self.models.extend(execution.model_launched.clone());
        let measurement = &execution.measurement;
        self.has_credits |= measurement.runs_excluded_credit_billed > 0 || !measurement.provider_credits.is_empty();
        for run in &execution.runs {
            self.models.extend(run.model_observed.clone());
            if !self.conventions.contains(&run.input_convention) {
                self.conventions.push(run.input_convention);
            }
            self.contains_gross |= run.input_convention == InputConvention::Gross;
            let codes: BTreeSet<&str> = run.caveats.iter().map(|caveat| caveat.code.as_str()).collect();
            self.has_credits |= codes.contains("credit_billed") || run.provider_credits.is_some();
            for code in codes {
                *self.caveat_runs.entry(code.to_owned()).or_default() += 1;
            }
            self.run_causes
                .insert(run.unpriceable_cause.clone().unwrap_or_default());
        }
    }

    fn finish(self, input_convention: Option<InputConvention>) -> UsageRowDigest {
        UsageRowDigest {
            drivers: self.drivers,
            models: self.models.into_iter().collect(),
            input_convention,
            conventions: self.conventions,
            contains_gross: self.contains_gross,
            has_credits: self.has_credits,
            caveat_runs: self
                .caveat_runs
                .into_iter()
                .map(|(code, runs)| UsageCaveatCount { code, runs })
                .collect(),
            run_causes: self.run_causes.into_iter().collect(),
        }
    }
}

/// A task row without its executions; revisions likewise.
fn listed_task(task: &TaskUsageNode) -> TaskUsageNode {
    let mut row = task.clone();
    row.executions.clear();
    row.detail = Some(digest_of(task.executions.iter()));
    row.revisions = task.revisions.iter().map(listed_task).collect();
    row
}

/// The first page of an ungrouped overview, plus the focused work item's row
/// when it sorts beyond that page.
fn first_tasks(tasks: &[TaskUsageNode], page: &UsagePageRequest) -> Vec<TaskUsageNode> {
    let limit = page.limit.min(MAX_PAGE_ROWS) as usize;
    if limit == 0 {
        return Vec::new();
    }
    let sorted = sorted_tasks(tasks, page);
    let focused = page.focus_work_item_id.as_deref().and_then(|focus| {
        sorted
            .iter()
            .skip(limit)
            .find(|task| task.task_id == focus || find_task(&task.revisions, focus).is_some())
    });
    sorted
        .iter()
        .take(limit)
        .chain(focused)
        .map(|task| listed_task(task))
        .collect()
}

fn find_task<'a>(tasks: &'a [TaskUsageNode], task_id: &str) -> Option<&'a TaskUsageNode> {
    tasks.iter().find_map(|task| {
        if task.task_id == task_id {
            Some(task)
        } else {
            find_task(&task.revisions, task_id)
        }
    })
}

/// The task and task-less rows of the leaf group at `path`, or of the report
/// itself when it is not grouped.
fn leaf<'a>(
    full: &'a TokenUsageRowsReport,
    path: &[String],
) -> Option<(&'a [TaskUsageNode], &'a [ExecutionUsageNode])> {
    if full.group_by.is_empty() {
        return path.is_empty().then_some((&full.tasks[..], &full.taskless[..]));
    }
    let mut groups = &full.groups;
    let mut found = None;
    for depth in 1..=path.len() {
        let group = groups
            .iter()
            .find(|group| group.key.iter().map(|key| &key.value).eq(&path[..depth]))?;
        groups = &group.subgroups;
        found = Some(group);
    }
    found
        .filter(|group| group.subgroups.is_empty())
        .map(|group| (&group.tasks[..], &group.taskless[..]))
}

fn find_run<'a>(full: &'a TokenUsageRowsReport, run_id: &str) -> Option<&'a ExecutionUsageNode> {
    fn holds<'a>(executions: &'a [ExecutionUsageNode], run_id: &str) -> Option<&'a ExecutionUsageNode> {
        executions
            .iter()
            .find(|execution| execution.runs.iter().any(|run| run.run_id == run_id))
    }
    fn in_tasks<'a>(tasks: &'a [TaskUsageNode], run_id: &str) -> Option<&'a ExecutionUsageNode> {
        tasks
            .iter()
            .find_map(|task| holds(&task.executions, run_id).or_else(|| in_tasks(&task.revisions, run_id)))
    }
    fn in_groups<'a>(groups: &'a [UsageGroup], run_id: &str) -> Option<&'a ExecutionUsageNode> {
        groups.iter().find_map(|group| {
            in_groups(&group.subgroups, run_id)
                .or_else(|| in_tasks(&group.tasks, run_id))
                .or_else(|| holds(&group.taskless, run_id))
        })
    }
    in_tasks(&full.tasks, run_id)
        .or_else(|| holds(&full.taskless, run_id))
        .or_else(|| in_groups(&full.groups, run_id))
}

fn execution_page(
    executions: Vec<&ExecutionUsageNode>,
    page: &UsagePageRequest,
    offset: usize,
    limit: usize,
) -> Vec<ExecutionUsageNode> {
    sorted(executions, page, |execution| SortRow::of_execution(execution))
        .into_iter()
        .skip(offset)
        .take(limit)
        .cloned()
        .collect()
}

fn sorted_tasks<'a>(tasks: &'a [TaskUsageNode], page: &UsagePageRequest) -> Vec<&'a TaskUsageNode> {
    sorted(tasks.iter().collect(), page, |task| SortRow::of_task(task))
}

/// Stable, so rows that tie keep the report's own order in either direction.
fn sorted<'a, T>(rows: Vec<&'a T>, page: &UsagePageRequest, row: impl Fn(&T) -> SortRow<'_>) -> Vec<&'a T> {
    let mut keyed: Vec<(SortValue, &'a T)> = rows
        .into_iter()
        .map(|item| (row(item).value(page.sort), item))
        .collect();
    keyed.sort_by(|(a, _), (b, _)| if page.ascending { a.compare(b) } else { b.compare(a) });
    keyed.into_iter().map(|(_, item)| item).collect()
}

enum SortValue {
    Text(String),
    Int(i64),
    Float(f64),
}

impl SortValue {
    fn compare(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Text(a), Self::Text(b)) => natural_compare(a, b),
            (Self::Int(a), Self::Int(b)) => a.cmp(b),
            (Self::Float(a), Self::Float(b)) => a.total_cmp(b),
            // One column always yields one variant.
            _ => Ordering::Equal,
        }
    }
}

/// Case-insensitive, with runs of digits compared as numbers, so `a9` sorts
/// before `a10` as it does in the window.
fn natural_compare(a: &str, b: &str) -> Ordering {
    let (mut a, mut b) = (a.chars().peekable(), b.chars().peekable());
    loop {
        let (Some(&x), Some(&y)) = (a.peek(), b.peek()) else {
            return a.peek().is_some().cmp(&b.peek().is_some());
        };
        let ordering = if x.is_ascii_digit() && y.is_ascii_digit() {
            let digits = |chars: &mut std::iter::Peekable<std::str::Chars<'_>>| {
                let mut run = String::new();
                while let Some(digit) = chars.next_if(char::is_ascii_digit) {
                    run.push(digit);
                }
                run
            };
            let (x, y) = (digits(&mut a), digits(&mut b));
            let (x, y) = (x.trim_start_matches('0'), y.trim_start_matches('0'));
            x.len().cmp(&y.len()).then_with(|| x.cmp(y))
        } else {
            a.next();
            b.next();
            x.to_lowercase().cmp(y.to_lowercase())
        };
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
}

/// What a row shows in each sortable column.
#[derive(bon::Builder)]
#[builder(on(String, into))]
struct SortRow<'a> {
    name: String,
    driver: String,
    model: String,
    effort: &'a str,
    reasoning: &'a str,
    status: &'a str,
    measurement: &'a CostMeasurement,
    calls: &'a CallStats,
    context: Option<&'a CoordinatorContextSummary>,
}

impl<'a> SortRow<'a> {
    fn of_task(task: &'a TaskUsageNode) -> Self {
        Self {
            name: match task.short_id {
                Some(short_id) => format!("T{short_id}  {}", task.name),
                None => task.name.clone(),
            },
            driver: unique(task.executions.iter().filter_map(|e| e.driver.as_deref())),
            model: unique(task.executions.iter().flat_map(execution_models)),
            effort: task.effort_current.as_deref().unwrap_or_default(),
            reasoning: task.reasoning_current.as_deref().unwrap_or_default(),
            status: &task.status,
            measurement: &task.direct,
            calls: &task.calls,
            context: None,
        }
    }

    fn of_execution(execution: &'a ExecutionUsageNode) -> Self {
        Self {
            name: execution
                .display_label
                .clone()
                .unwrap_or_else(|| execution.kind.clone()),
            driver: execution.driver.clone().unwrap_or_default(),
            model: unique(execution_models(execution)),
            effort: execution.effort_launched.as_deref().unwrap_or_default(),
            reasoning: execution.reasoning_launched.as_deref().unwrap_or_default(),
            status: &execution.status,
            measurement: &execution.measurement,
            calls: &execution.calls,
            context: execution.coordinator_context.as_ref(),
        }
    }

    fn value(self, column: UsageSortColumn) -> SortValue {
        use SortValue::{Float, Int, Text};
        use UsageSortColumn as Column;
        let tokens = |value: Option<i64>| Int(value.unwrap_or(i64::MIN));
        let ratio = |value: Option<f64>| Float(value.unwrap_or(-1.0));
        let (measurement, calls) = (self.measurement, self.calls);
        match column {
            Column::Name => Text(self.name),
            Column::Driver => Text(self.driver),
            Column::Model => Text(self.model),
            Column::Effort => Text(self.effort.to_owned()),
            Column::Reasoning => Text(self.reasoning.to_owned()),
            Column::Status => Text(self.status.to_owned()),
            Column::Runs => Int(i64::from(measurement.runs_total)),
            Column::Input => tokens(measurement.input_tokens),
            Column::Output => tokens(measurement.output_tokens),
            Column::CacheWrite => tokens(measurement.cache_creation_tokens),
            Column::CacheRead => tokens(measurement.cache_read_tokens),
            Column::Total => tokens((measurement.runs_measured > 0).then_some(measurement.total_tokens)),
            Column::Credits => ratio(
                measurement
                    .provider_credits
                    .first()
                    .and_then(|credits| credits.main)
                    .or_else(|| (measurement.runs_excluded_credit_billed > 0).then_some(0.0)),
            ),
            Column::Active => tokens(measurement.agent_active_ms),
            Column::Usd => ratio(measurement.estimated_usd),
            Column::Rounds => ratio(calls.rounds_per_run),
            Column::TokensPerRound => ratio(calls.tokens_per_round),
            Column::FirstContext => ratio(calls.median_first_call_context),
            Column::MedianPeak => ratio(calls.median_peak_context),
            Column::PeakContext => tokens(match self.context {
                Some(context) => context.peak_context_tokens,
                None => calls.max_peak_context,
            }),
            Column::Compactions => ratio(match self.context {
                Some(context) => context.compactions.map(|count| count as f64),
                None => (calls.runs_with_compactions_recorded > 0)
                    .then(|| f64::from(calls.runs_compacted) / f64::from(calls.runs_with_compactions_recorded)),
            }),
            Column::InboundTurns => tokens(self.context.and_then(|context| context.inbound_turns)),
            // Only run rows have a coverage value.
            Column::Coverage => Text(String::new()),
        }
    }
}

fn execution_models(execution: &ExecutionUsageNode) -> impl Iterator<Item = &str> {
    execution
        .runs
        .iter()
        .filter_map(|run| run.model_observed.as_deref())
        .chain(execution.model_launched.as_deref())
}

fn unique<'a>(values: impl Iterator<Item = &'a str>) -> String {
    let distinct: BTreeSet<&str> = values.collect();
    match distinct.len() {
        0 => String::new(),
        1 => distinct.into_iter().collect(),
        _ => "mixed".to_owned(),
    }
}

/// The last tree a paged request built, so a page of it, or a re-sort while no
/// usage has been recorded since, costs no database read.
///
/// One entry: a second window or a changed query replaces it, and a page for a
/// query that is not held rebuilds. Each tree has a snapshot id, carried on
/// every reply cut from it, so a client can tell that a page belongs to a
/// different build than the overview it has.
#[derive(Default)]
pub struct UsagePageCache {
    entry: Mutex<Option<CacheEntry>>,
    builds: AtomicU64,
}

#[derive(bon::Builder)]
struct CacheEntry {
    query: UsageRowsQuery,
    estimate_usd: bool,
    snapshot: u64,
    usage_generation: u64,
    report: Arc<TokenUsageRowsReport>,
    /// What an overview carries. `report` is held without its durations.
    duration: Option<ExecutionDurationReport>,
    used_at: Instant,
}

impl UsagePageCache {
    /// Answers `page` for `query`, calling `build` when the rows must be read
    /// again. `usage_generation` is the store's change counter, read before the
    /// build.
    ///
    /// A page of rows reads the tree its overview built, so the two agree. An
    /// overview rebuilds, so it is current, unless it names the held snapshot
    /// (the client only wants it re-ordered) and no usage has changed.
    pub fn reply<E>(
        &self,
        query: &UsageRowsQuery,
        estimate_usd: bool,
        page: &UsagePageRequest,
        usage_generation: u64,
        now: Instant,
        build: impl FnOnce() -> Result<TokenUsageRowsReport, E>,
    ) -> Result<TokenUsageRowsReport, E> {
        // The reading of the clock is not part of what was asked.
        let query = UsageRowsQuery {
            generated_at_epoch_s: 0,
            ..query.clone()
        };
        let held = self.lock().as_mut().and_then(|entry| {
            let reusable = entry.query == query
                && entry.estimate_usd == estimate_usd
                && (page.node.is_some()
                    || (page.snapshot == Some(entry.snapshot) && entry.usage_generation == usage_generation));
            reusable.then(|| {
                entry.used_at = now;
                let duration = page.node.is_none().then(|| entry.duration.clone()).flatten();
                (Arc::clone(&entry.report), entry.snapshot, duration)
            })
        });
        if let Some((report, snapshot, duration)) = held {
            let mut reply = project(&report, page);
            if page.node.is_none() {
                reply.duration = duration;
            }
            stamp(&mut reply, snapshot);
            return Ok(reply);
        }
        let mut full = build()?;
        let mut reply = project(&full, page);
        // An aggregates-only request asks for no rows, so it leaves whatever
        // tree a window is paging through in place.
        if page.node.is_some() || page.limit > 0 {
            // Unique across engine restarts as well as within one.
            let sequence = self.builds.fetch_add(1, AtomicOrdering::Relaxed);
            let snapshot = ((full.generated_at_epoch_s.max(0) as u64) << 20) | (sequence & 0xF_FFFF);
            stamp(&mut reply, snapshot);
            // Node pages carry no duration section, and its per-execution rows
            // are the largest part of a report.
            let duration = full.duration.take().as_ref().map(listed_duration);
            *self.lock() = Some(CacheEntry {
                query,
                estimate_usd,
                snapshot,
                usage_generation,
                report: Arc::new(full),
                duration,
                used_at: now,
            });
        }
        Ok(reply)
    }
    /// Drops a tree nobody has read for [`PAGE_CACHE_IDLE`].
    pub fn evict_idle(&self, now: Instant) {
        let mut entry = self.lock();
        if entry
            .as_ref()
            .is_some_and(|held| now.saturating_duration_since(held.used_at) >= PAGE_CACHE_IDLE)
        {
            *entry = None;
        }
    }

    fn lock(&self) -> MutexGuard<'_, Option<CacheEntry>> {
        // The entry is replaced whole, so a poisoned lock holds a usable value.
        self.entry.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
