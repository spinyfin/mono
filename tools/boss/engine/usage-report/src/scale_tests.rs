//! A production-shaped window: tens of thousands of runs over a few thousand
//! tasks, with coordinator sessions, host-timing evidence and the default run
//! cap. Compares the reply a window receives per refresh, whole against paged,
//! and prints both.

use std::time::Instant;

use boss_protocol::{
    DurationCorrection, ExecutionDurationTiming, RunToolCalls, TimingQuality, TokenUsageRowsReport,
    ToolCallClassSummary, UsageDimension, UsageNodeRef, UsagePageRequest, UsageSortColumn,
};

use crate::paging::project;
use crate::record::{UsageDurationExecutionRecord, UsageDurationRunRecord};
use crate::{
    RecordedDriver, UsageRowsQuery, UsageRunRecord, UsageTaskRecord, UsageWindowRecords, build_usage_rows_report,
};

const SINCE: i64 = 1_790_000_000;
const UNTIL: i64 = SINCE + 14 * 86_400;
const WORKER_RUNS: usize = 36_000;
const COORDINATOR_RUNS: usize = 1_500;
const TASKS: usize = 9_000;
/// What the app asks for in an overview.
const APP_PAGE: u32 = 50;

pub(crate) fn window() -> UsageRowsQuery {
    UsageRowsQuery::builder()
        .since_epoch_s(SINCE)
        .until_epoch_s(UNTIL)
        .generated_at_epoch_s(UNTIL)
        .capture_start_epoch_s(1_785_144_180)
        .retention_max_age_secs(14 * 86_400)
        .build()
}

fn tool_calls_json(seed: usize) -> String {
    let n = (seed % 17) as i64;
    let class = |calls: i64, result_bytes: i64| ToolCallClassSummary { calls, result_bytes };
    let calls = RunToolCalls::builder()
        .file_read(class(7 + n, 4_000 * n))
        .edit(class(n, 100 * n))
        .build_or_test(class(3 + n, 2_000 * n))
        .other(class(11 + n, 900 * n))
        .build();
    serde_json::to_string(&calls).expect("tool calls serialise")
}

fn worker_run(index: usize, total: usize, tasks: usize) -> UsageRunRecord {
    // Three executions per task, four runs per three executions.
    let execution = index * 3 / 4;
    let task = execution % tasks;
    let (driver, model) = match task % 5 {
        0 => ("codex", "gpt-5.3-codex"),
        _ => ("claude", "claude-opus-4-8"),
    };
    let created = SINCE + (index as i64 * (UNTIL - SINCE - 1)) / total as i64;
    UsageRunRecord::builder()
        .run_id(format!("run_18f1ef4e{index:08x}_{index}"))
        .run_status("completed")
        .run_created_at_epoch_s(created)
        .run_started_at_epoch_s(created + 2)
        .run_finished_at_epoch_s(created + 900)
        .run_host_id("host_local")
        .execution_id(format!("exec_18f1ef4e{execution:08x}_{execution}"))
        .work_item_id(format!("task_18b0000{task:08x}_{task}"))
        .execution_kind(["chore_implementation", "pr_review", "ci_fix"][execution % 3])
        .execution_status("completed")
        .execution_created_at_epoch_s(created)
        .execution_started_at_epoch_s(created + 1)
        .execution_finished_at_epoch_s(created + 960)
        .execution_pr_url(format!("https://github.com/example/repository/pull/{task}"))
        .execution_host_id("host_local")
        .run_model(model)
        .execution_model(model)
        .execution_effort("medium")
        .execution_effort_value("high")
        .execution_effort_source("launch")
        .execution_run_done_outcome("delivered")
        .driver(RecordedDriver::LaunchTuple(driver.to_owned()))
        .input_tokens(12_000 + (index as i64 % 977))
        .output_tokens(4_000 + (index as i64 % 491))
        .cache_creation_tokens(30_000)
        .cache_creation_5m_tokens(20_000)
        .cache_creation_1h_tokens(10_000)
        .cache_read_tokens(900_000 + index as i64)
        .first_call_context_tokens(41_000)
        .first_call_cache_write_tokens(38_000)
        .peak_context_tokens(152_000)
        .compactions(i64::from(index.is_multiple_of(40)))
        .rounds(42)
        .agent_active_ms(610_000)
        .tool_calls_json(tool_calls_json(index))
        .build()
}

fn coordinator_run(index: usize, total: usize) -> UsageRunRecord {
    let session = index / 25;
    let created = SINCE + (index as i64 * (UNTIL - SINCE - 1)) / total as i64;
    UsageRunRecord::builder()
        .run_id(format!("coord_18f1ef4e{index:08x}_{index}"))
        .run_status("completed")
        .run_created_at_epoch_s(created)
        .run_host_id("host_local")
        .execution_id(format!("coordsession_{session:08x}"))
        .work_item_id(format!("coordinator_{session:08x}"))
        .execution_kind(boss_protocol::COORDINATOR_USAGE_KIND)
        .execution_status("completed")
        .execution_created_at_epoch_s(created)
        .run_model("claude-opus-4-8")
        .driver(RecordedDriver::LaunchTuple("claude".to_owned()))
        .input_tokens(2_000)
        .output_tokens(900)
        .cache_creation_tokens(5_000)
        .cache_read_tokens(400_000)
        .peak_context_tokens(180_000)
        .inbound_turns(3)
        .build()
}

fn task(index: usize) -> UsageTaskRecord {
    let id = format!("task_18b0000{index:08x}_{index}");
    UsageTaskRecord::builder()
        .task_id(&id)
        .name(format!(
            "Fix the flaky reconciliation sweep that drops rows under load ({index})"
        ))
        .kind("chore")
        .status("done")
        .product_id("prod_18b0000000000001_1")
        .product_name("Boss")
        .project_id("proj_18b0000000000002_2")
        .project_name("Token Usage window")
        .chain_root_id(&id)
        .run_count_all_time(4)
        .short_id(1_000 + index as i64)
        .pr_url(format!("https://github.com/example/repository/pull/{index}"))
        .created_via("cli")
        .completed_at_epoch_s(SINCE + 86_400)
        .effort_level("medium")
        .reasoning("high")
        .build()
}

fn duration_execution(run: &UsageRunRecord) -> UsageDurationExecutionRecord {
    let correction = || DurationCorrection {
        quality: TimingQuality::Measured,
        point_ms: Some(959_000),
        lower_bound_ms: Some(959_000),
        upper_bound_ms: Some(959_000),
    };
    let timing = ExecutionDurationTiming::builder()
        .host_id("host_local")
        .coverage_start_epoch_s(SINCE)
        .covered_ms(959_000_u64)
        .uncovered_ms(0_u64)
        .resolution_ms(1_000_u64)
        .wall_excl_sleep(correction())
        .wall_excl_sleep_and_engine_down(correction())
        .engine_unavailable_min_ms(0_u64)
        .engine_unavailable_max_ms(0_u64)
        .build();
    UsageDurationExecutionRecord::builder()
        .timing(timing)
        .execution_id(&run.execution_id)
        .work_item_id(&run.work_item_id)
        .execution_kind(&run.execution_kind)
        .execution_status(&run.execution_status)
        .execution_created_at_epoch_s(run.execution_created_at_epoch_s)
        .maybe_execution_started_at_epoch_s(run.execution_started_at_epoch_s)
        .maybe_execution_finished_at_epoch_s(run.execution_finished_at_epoch_s)
        .driver(run.driver.clone())
        .build()
}

pub(crate) fn records_of(worker_runs: usize, coordinator_runs: usize, tasks: usize) -> UsageWindowRecords {
    let mut runs: Vec<UsageRunRecord> = (0..worker_runs)
        .map(|index| worker_run(index, worker_runs, tasks))
        .collect();
    let mut duration_executions: Vec<UsageDurationExecutionRecord> = Vec::new();
    let mut duration_runs = Vec::new();
    for run in &runs {
        if duration_executions
            .last()
            .is_none_or(|last| last.execution_id != run.execution_id)
        {
            duration_executions.push(duration_execution(run));
        }
        duration_runs.push(
            UsageDurationRunRecord::builder()
                .execution_id(&run.execution_id)
                .run_id(&run.run_id)
                .maybe_agent_active_ms(run.agent_active_ms)
                .active_time_complete(true)
                .build(),
        );
    }
    runs.extend((0..coordinator_runs).map(|index| coordinator_run(index, coordinator_runs)));
    UsageWindowRecords {
        host_timing_since_epoch_s: Some(SINCE),
        runs,
        tasks: (0..tasks).map(task).collect(),
        duration_executions,
        duration_runs,
        chain_executions: Vec::new(),
    }
}

fn json_len(report: &TokenUsageRowsReport) -> usize {
    serde_json::to_vec(report).expect("serialise").len()
}

fn overview_request() -> UsagePageRequest {
    UsagePageRequest::builder()
        .limit(APP_PAGE)
        .sort(UsageSortColumn::Name)
        .build()
}

#[test]
fn paged_overview_of_a_production_window_is_small_and_keeps_every_total() {
    let records = records_of(WORKER_RUNS, COORDINATOR_RUNS, TASKS);
    for group_by in [Vec::new(), vec![UsageDimension::Driver]] {
        let grouped = !group_by.is_empty();
        let query = UsageRowsQuery { group_by, ..window() };
        let started = Instant::now();
        let full = build_usage_rows_report(&query, &records, None);
        let full_bytes = json_len(&full);
        let full_elapsed = started.elapsed();

        let started = Instant::now();
        let overview = project(&full, &overview_request());
        let overview_bytes = json_len(&overview);
        let overview_elapsed = started.elapsed();
        println!(
            "grouped={grouped}: full {full_bytes} bytes ({full_elapsed:?} build+serialise); paged overview \
             {overview_bytes} bytes (+{overview_elapsed:?} project+serialise)"
        );
        if !grouped {
            let task = overview.tasks.first().expect("a task row");
            let page = UsagePageRequest {
                node: Some(UsageNodeRef::Executions {
                    group: Vec::new(),
                    task_id: task.task_id.clone(),
                }),
                ..overview_request()
            };
            println!("one task's executions: {} bytes", json_len(&project(&full, &page)));
        }

        assert!(overview_bytes < 400_000, "{overview_bytes} bytes");
        assert_eq!(overview.overall, full.overall);
        assert_eq!(overview.overall_calls, full.overall_calls);
        assert_eq!(overview.overall_tool_calls, full.overall_tool_calls);
        assert_eq!(overview.coverage, full.coverage);
        assert_eq!(overview.coordinator_measurement, full.coordinator_measurement);
        assert_eq!(overview.dimension_values, full.dimension_values);
        assert_eq!(overview.runs_listed, full.runs_listed);
        assert_eq!(overview.groups.len(), full.groups.len());
        for (summary, group) in overview.groups.iter().zip(&full.groups) {
            assert_eq!(summary.measurement, group.measurement);
            assert_eq!(summary.calls, group.calls);
            let listing = summary.listing.as_ref().expect("a group summary has a listing");
            assert_eq!(listing.tasks_total as usize, group.tasks.len());
        }
        let listing = overview.listing.as_ref().expect("a paged overview has a listing");
        assert_eq!(listing.tasks_total as usize, full.tasks.len());
        for row in &overview.tasks {
            let task = full
                .tasks
                .iter()
                .find(|task| task.task_id == row.task_id)
                .expect("row of the full tree");
            assert_eq!(row.direct, task.direct);
            assert_eq!(row.inclusive, task.inclusive);
        }
    }
}
