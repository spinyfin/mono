//! Paged replies against the full report they are cut from.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::time::Instant;

use boss_protocol::{
    ExecutionUsageNode, InputConvention, TaskUsageNode, TokenUsageRowsReport, UsageDimension, UsageNodeRef, UsagePage,
    UsagePageRequest, UsageSortColumn,
};

use crate::paging::{PAGE_CACHE_IDLE, UsagePageCache, project};
use crate::record::UsageWindowRecords;
use crate::scale_tests::{records_of, window};
use crate::{RecordedDriver, UsageRowsQuery, build_usage_rows_report};

/// Forty tasks, some of them revisions of another, plus coordinator sessions
/// and a few executions with no task.
fn records() -> UsageWindowRecords {
    let mut records = records_of(200, 60, 40);
    for index in (0..40).step_by(8) {
        let root = records.tasks[index].task_id.clone();
        records.tasks[index + 1].chain_root_id = root;
    }
    for run in records
        .runs
        .iter_mut()
        .filter(|run| run.execution_kind == "ci_fix")
        .take(6)
    {
        run.work_item_id = "answer_agent".to_owned();
    }
    records
}

fn full(group_by: Vec<UsageDimension>) -> TokenUsageRowsReport {
    let query = UsageRowsQuery { group_by, ..window() };
    build_usage_rows_report(&query, &records(), None)
}

fn request(node: Option<UsageNodeRef>, offset: u32, limit: u32) -> UsagePageRequest {
    UsagePageRequest {
        offset,
        ..UsagePageRequest::builder().maybe_node(node).limit(limit).build()
    }
}

/// Every page under `node`, joined.
fn all_pages(full: &TokenUsageRowsReport, node: UsageNodeRef) -> (Vec<TaskUsageNode>, Vec<ExecutionUsageNode>) {
    let (mut tasks, mut executions) = (Vec::new(), Vec::new());
    let mut offset = 0;
    loop {
        let UsagePage {
            total,
            tasks: page_tasks,
            executions: page_executions,
            ..
        } = project(full, &request(Some(node.clone()), offset, 3))
            .page
            .expect("a node request is answered with a page");
        tasks.extend(page_tasks);
        executions.extend(page_executions);
        offset += 3;
        if offset >= total {
            assert_eq!(total as usize, tasks.len() + executions.len());
            return (tasks, executions);
        }
    }
}

fn by_id(executions: Vec<ExecutionUsageNode>) -> BTreeMap<String, ExecutionUsageNode> {
    executions.into_iter().map(|e| (e.execution_id.clone(), e)).collect()
}

/// Puts each listed row's executions back, fetched a page at a time.
fn filled(full: &TokenUsageRowsReport, group: &[String], mut row: TaskUsageNode) -> TaskUsageNode {
    let node = UsageNodeRef::Executions {
        group: group.to_vec(),
        task_id: row.task_id.clone(),
    };
    let mut executions = all_pages(full, node).1;
    executions.sort_by(|a, b| (a.created_at_epoch_s, &a.execution_id).cmp(&(b.created_at_epoch_s, &b.execution_id)));
    row.executions = executions;
    row.detail = None;
    row.revisions = row
        .revisions
        .into_iter()
        .map(|revision| filled(full, group, revision))
        .collect();
    row
}

fn assert_leaf_round_trips(
    full: &TokenUsageRowsReport,
    group: &[String],
    tasks: &[TaskUsageNode],
    taskless: &[ExecutionUsageNode],
) {
    let listed = all_pages(full, UsageNodeRef::Tasks { group: group.to_vec() }).0;
    let rebuilt: BTreeMap<String, TaskUsageNode> = listed
        .into_iter()
        .map(|row| (row.task_id.clone(), filled(full, group, row)))
        .collect();
    let expected: BTreeMap<String, TaskUsageNode> = tasks.iter().map(|t| (t.task_id.clone(), t.clone())).collect();
    assert_eq!(rebuilt, expected);

    let kinds: std::collections::BTreeSet<&str> = taskless.iter().map(|e| e.kind.as_str()).collect();
    let fetched: Vec<ExecutionUsageNode> = kinds
        .into_iter()
        .flat_map(|kind| {
            let node = UsageNodeRef::Kind {
                group: group.to_vec(),
                execution_kind: kind.to_owned(),
            };
            all_pages(full, node).1
        })
        .collect();
    assert_eq!(by_id(fetched), by_id(taskless.to_vec()));
}

#[test]
fn pages_join_back_into_the_full_tree() {
    let report = full(Vec::new());
    assert!(report.tasks.iter().any(|task| !task.revisions.is_empty()));
    assert!(report.taskless.iter().any(|e| e.kind == "ci_fix"));
    assert_leaf_round_trips(&report, &[], &report.tasks, &report.taskless);
}

#[test]
fn pages_of_a_grouped_report_join_back_into_each_leaf() {
    let report = full(vec![UsageDimension::Driver, UsageDimension::ExecutionKind]);
    let mut leaves = 0;
    for group in &report.groups {
        for leaf in &group.subgroups {
            let path: Vec<String> = leaf.key.iter().map(|key| key.value.clone()).collect();
            assert_leaf_round_trips(&report, &path, &leaf.tasks, &leaf.taskless);
            leaves += 1;
        }
    }
    assert!(leaves > 2);
}

#[test]
fn an_unexpanded_row_carries_the_labels_its_runs_would_give_it() {
    let mut records = records_of(8, 0, 1);
    records.runs[0].driver = RecordedDriver::LaunchTuple("codex".to_owned());
    records.runs[0].run_model = Some("gpt-5.3-codex".to_owned());
    records.runs[0].execution_model = Some("gpt-5.3-codex".to_owned());
    for run in &mut records.runs[1..] {
        run.driver = RecordedDriver::LaunchTuple("claude".to_owned());
        run.run_model = Some("claude-opus-4-8".to_owned());
        run.execution_model = Some("claude-opus-4-8".to_owned());
    }
    let report = build_usage_rows_report(&window(), &records, None);
    let overview = project(&report, &request(None, 0, 10));
    let detail = overview.tasks[0].detail.as_ref().expect("a listed row has a digest");
    assert!(overview.tasks[0].executions.is_empty());
    let drivers: Vec<&str> = detail.drivers.iter().filter_map(|d| d.driver.as_deref()).collect();
    assert_eq!(drivers.len(), 2);
    assert_eq!(detail.models, ["claude-opus-4-8", "gpt-5.3-codex"]);
    assert_eq!(detail.input_convention, Some(InputConvention::Net));
    assert!(!detail.contains_gross);
    assert!(!detail.has_credits);
}

#[test]
fn the_first_page_follows_the_sort_and_keeps_a_focused_row() {
    let report = full(Vec::new());
    let names = |page: &UsagePageRequest| -> Vec<i64> {
        project(&report, page).tasks.iter().filter_map(|t| t.short_id).collect()
    };
    // Numeric order, not the lexical order of the displayed short ids.
    let ascending = names(&request(None, 0, 3));
    let mut listed: Vec<i64> = report.tasks.iter().filter_map(|t| t.short_id).collect();
    listed.sort_unstable();
    assert_eq!(ascending, listed[..3]);

    let by_total = UsagePageRequest {
        sort: UsageSortColumn::Total,
        ascending: false,
        ..request(None, 0, 3)
    };
    let top: Vec<String> = project(&report, &by_total)
        .tasks
        .into_iter()
        .map(|t| t.task_id)
        .collect();
    let mut spend: Vec<&TaskUsageNode> = report.tasks.iter().collect();
    spend.sort_by_key(|task| std::cmp::Reverse(task.direct.total_tokens));
    let expected: Vec<&str> = spend.iter().take(3).map(|t| t.task_id.as_str()).collect();
    assert_eq!(top, expected, "the row's own total, which is what the column shows");

    let revision = report
        .tasks
        .iter()
        .rev()
        .find_map(|t| t.revisions.first())
        .expect("a revision");
    let focused = UsagePageRequest {
        focus_work_item_id: Some(revision.task_id.clone()),
        ..request(None, 0, 1)
    };
    let rows = project(&report, &focused).tasks;
    assert_eq!(rows.len(), 2);
    assert!(rows[1].revisions.iter().any(|r| r.task_id == revision.task_id));
}

#[test]
fn a_run_page_holds_the_execution_that_has_it() {
    let report = full(vec![UsageDimension::Driver]);
    let execution = &report.groups[0].tasks[0].executions[0];
    let node = UsageNodeRef::Run {
        run_id: execution.runs[0].run_id.clone(),
    };
    let page = project(&report, &request(Some(node), 0, 1)).page.expect("page");
    assert_eq!(page.executions, std::slice::from_ref(execution));
}

#[test]
fn the_cache_rebuilds_for_an_overview_and_reads_pages_from_it() {
    let builds = Cell::new(0);
    let cache = UsagePageCache::default();
    let start = Instant::now();
    let ask = |query: &UsageRowsQuery, page: &UsagePageRequest, now: Instant| {
        cache
            .reply(query, false, page, 0, now, || {
                builds.set(builds.get() + 1);
                Ok::<_, Infallible>(build_usage_rows_report(query, &records(), None))
            })
            .expect("infallible")
    };
    let overview = request(None, 0, 5);
    let tasks = request(Some(UsageNodeRef::Tasks { group: Vec::new() }), 0, 5);

    ask(&window(), &overview, start);
    // A later clock reading is the same query.
    let later = UsageRowsQuery {
        generated_at_epoch_s: window().generated_at_epoch_s + 60,
        ..window()
    };
    assert_eq!(ask(&later, &tasks, start).page.expect("page").tasks.len(), 5);
    assert_eq!(builds.get(), 1);

    // An overview is always current, and an aggregates-only one for another
    // query leaves the tree a window is paging through.
    ask(&window(), &overview, start);
    let other = UsageRowsQuery {
        group_by: vec![UsageDimension::Driver],
        ..window()
    };
    ask(&other, &request(None, 0, 0), start);
    ask(&window(), &tasks, start);
    assert_eq!(builds.get(), 3);

    ask(&other, &tasks, start);
    assert_eq!(builds.get(), 4, "a page of a query that is not held rebuilds");

    cache.evict_idle(start + PAGE_CACHE_IDLE);
    ask(&other, &tasks, start + PAGE_CACHE_IDLE);
    assert_eq!(builds.get(), 5);
}

#[test]
fn a_re_sort_reuses_the_held_build_until_usage_changes() {
    let builds = Cell::new(0);
    let cache = UsagePageCache::default();
    let now = Instant::now();
    let ask = |page: &UsagePageRequest, generation: u64| {
        cache
            .reply(&window(), false, page, generation, now, || {
                builds.set(builds.get() + 1);
                Ok::<_, Infallible>(build_usage_rows_report(&window(), &records(), None))
            })
            .expect("infallible")
    };
    let first = ask(&request(None, 0, 5), 7);
    let snapshot = first.listing.as_ref().expect("listing").snapshot;
    assert_ne!(snapshot, 0);

    let resort = UsagePageRequest {
        sort: UsageSortColumn::Total,
        ascending: false,
        snapshot: Some(snapshot),
        ..request(None, 0, 5)
    };
    let sorted = ask(&resort, 7);
    assert_eq!(builds.get(), 1);
    assert_eq!(sorted.listing.as_ref().expect("listing").snapshot, snapshot);
    assert_eq!(sorted.duration, first.duration);
    let tasks = request(Some(UsageNodeRef::Tasks { group: Vec::new() }), 0, 5);
    assert_eq!(ask(&tasks, 8).page.expect("page").snapshot, snapshot);
    assert_eq!(builds.get(), 1, "pages follow their overview, not the store");

    let rebuilt = ask(&resort, 8);
    assert_eq!(builds.get(), 2);
    assert_ne!(rebuilt.listing.expect("listing").snapshot, snapshot);

    cache.evict_idle(now + PAGE_CACHE_IDLE);
    assert_ne!(ask(&tasks, 8).page.expect("page").snapshot, snapshot);
}
