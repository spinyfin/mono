//! Every cost request reports a review guide's runs: under its own execution
//! kind, with the tokens the run recorded, and against the task that owns the
//! PR the guide explains. Runs of an execution with no task are reported too.

use super::super::tests::{make_session_sink, test_server_state};
use super::*;
use boss_protocol::{RunCoverage, UsageDimension};

const SINCE: i64 = 1_000;
const UNTIL: i64 = 9_000;

/// One task with an implementation run (18 tokens), a completed review guide
/// run (450 tokens once its 200 cached tokens, which Codex already counts in its input, are taken out), a failed guide attempt whose run recorded no usage, and
/// an answer agent run that belongs to no task (10 tokens).
const SEED: &str = "
    INSERT INTO products (id, name, slug, status, created_at, updated_at)
      VALUES ('p', 'P', 'p', 'active', '1', '1');
    INSERT INTO tasks (id, product_id, kind, name, status, created_at, updated_at, completed_at, pr_url)
      VALUES ('task_owner', 'p', 'chore', 'Fix cursor flicker', 'done', '1', '1', '3500',
              'https://github.com/org/repo/pull/1');
    INSERT INTO pr_review_guide_source_series
        (id, root_task_id, canonical_pr_url, latest_observation_sequence, created_at, updated_at)
      VALUES ('series_1', 'task_owner', 'https://github.com/org/repo/pull/1', 1, '2000', '2000');
    INSERT INTO pr_review_guide_source_comparisons
        (id, series_id, observation_sequence, observed_base_sha, merge_base_sha, head_sha, trigger,
         packet_hash, complete, captured_at)
      VALUES ('prgc_1', 'series_1', 1, 'base', 'base', 'head', 'creation', 'hash', 1, '2000');
    INSERT INTO work_executions
        (id, work_item_id, kind, status, repo_remote_url, created_at, finished_at, driver, model, effort_level,
         owner_task_id)
      VALUES ('e_impl', 'task_owner', 'chore_implementation', 'completed', 'u', '2000', '2400', 'claude', 'opus', 'medium', NULL),
             ('e_guide', 'prgc_1', 'pr_review_guide', 'completed', 'u', '2500', '2600', 'codex', 'gpt-6-astra', 'high', 'task_owner'),
             ('e_guide_failed', 'prgc_1', 'pr_review_guide', 'failed', 'u', '2700', '2800', 'codex', 'gpt-6-astra', 'high', 'task_owner'),
             ('e_answer', 'comment_1', 'answer_agent', 'completed', 'u', '2900', '3000', 'claude', 'sonnet', 'medium', NULL);
    INSERT INTO work_runs
        (id, execution_id, agent_id, status, created_at, model, input_tokens, output_tokens,
         cache_creation_tokens, cache_read_tokens)
      VALUES ('r_impl', 'e_impl', 'w', 'completed', '2000', 'claude-opus-5-5', 10, 5, 1, 2),
             ('r_guide', 'e_guide', 'w', 'completed', '2500', 'gpt-6-astra', 400, 50, 0, 200),
             ('r_guide_failed', 'e_guide_failed', 'w', 'failed', '2700', NULL, NULL, NULL, NULL, NULL),
             ('r_answer', 'e_answer', 'w', 'completed', '2900', 'claude-sonnet-5-5', 7, 3, 0, 0);
";

fn seeded_state() -> (Arc<ServerState>, impl Sized) {
    let (state, dir) = test_server_state();
    state.work_db.connect().unwrap().execute_batch(SEED).unwrap();
    (state, dir)
}

/// Runs one request through `handler` and returns its single reply.
async fn reply<F, Fut>(state: &Arc<ServerState>, handler: F, request: FrontendRequest) -> FrontendEvent
where
    F: FnOnce(Dispatch, FrontendRequest) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let sink = make_session_sink();
    let dispatch = Dispatch::builder()
        .server_state(state.clone())
        .work_db(state.work_db.clone())
        .sink(sink.clone())
        .session_id("session-cost-guide")
        .request_id("req-cost-guide")
        .recv_instant(std::time::Instant::now())
        .decode_ms(0.0)
        .build();
    handler(dispatch, request).await;
    sink.close();
    let envelope = sink.next().await.expect("the handler sends a reply");
    assert!(sink.next().await.is_none(), "the handler sends exactly one reply");
    envelope.payload
}

#[tokio::test]
async fn the_window_report_counts_review_guide_runs_under_their_own_kind() {
    let (state, _dir) = seeded_state();
    let payload = reply(
        &state,
        handle_get_cost_window_report,
        FrontendRequest::GetCostWindowReport {
            since_epoch_s: SINCE,
            until_epoch_s: UNTIL,
            estimate_usd: false,
        },
    )
    .await;
    let FrontendEvent::CostWindowReport { report } = payload else {
        panic!("expected CostWindowReport, got {payload:?}");
    };

    let kind = |label: &str| {
        &report
            .by_kind
            .iter()
            .find(|bucket| bucket.label == label)
            .unwrap_or_else(|| panic!("no {label} bucket in {:?}", report.by_kind))
            .measurement
    };
    let guide = kind("pr_review_guide");
    // Stored as 400 input (200 of them cache reads) + 50 output + 200 cache
    // reads: the Codex cache reads count once, so 200 + 50 + 200.
    assert_eq!(guide.total_tokens, 450);
    assert_eq!(
        (
            guide.runs_total,
            guide.runs_measured,
            guide.runs_unmeasured,
            guide.runs_zero
        ),
        (2, 1, 1, 0),
        "the guide run with no recorded usage is counted as unknown, not as zero"
    );
    assert_eq!(kind("answer_agent").total_tokens, 10);
    assert_eq!(kind("chore_implementation").total_tokens, 18);

    assert_eq!(report.overall.runs_total, 4);
    assert_eq!(report.overall.total_tokens, 18 + 450 + 10);
    let driver = |label: &str| report.by_driver.iter().find(|bucket| bucket.label == label).unwrap();
    assert_eq!(driver("codex").measurement.total_tokens, 450);
    assert_eq!(
        report.by_model.iter().map(|b| b.measurement.runs_total).sum::<u32>(),
        4,
        "every breakdown covers every run"
    );
}

#[tokio::test]
async fn the_top_report_ranks_review_guide_runs_against_their_owning_task() {
    let (state, _dir) = seeded_state();
    let payload = reply(
        &state,
        handle_get_top_cost_consumers,
        FrontendRequest::GetTopCostConsumers {
            since_epoch_s: SINCE,
            until_epoch_s: UNTIL,
            limit: 10,
            estimate_usd: false,
        },
    )
    .await;
    let FrontendEvent::TopCostConsumers { report } = payload else {
        panic!("expected TopCostConsumers, got {payload:?}");
    };
    assert_eq!(
        report.rows.iter().map(|row| row.run_id.as_str()).collect::<Vec<_>>(),
        ["r_guide", "r_impl", "r_answer", "r_guide_failed"]
    );
    let row_at = |id: &str| report.rows.iter().find(|row| row.run_id == id).unwrap();
    let guide = row_at("r_guide");
    assert_eq!(guide.kind, "pr_review_guide");
    assert_eq!(guide.work_item_id, "task_owner");
    assert_eq!(guide.name, "Fix cursor flicker");
    assert_eq!(guide.total_tokens, Some(450));
    assert!(!guide.unmeasured);
    let impl_row = row_at("r_impl");
    assert_eq!(impl_row.kind, "chore_implementation");
    assert_eq!(impl_row.work_item_id, "task_owner");
    assert_eq!(impl_row.name, "Fix cursor flicker");
    assert_eq!(impl_row.total_tokens, Some(18));
    assert!(!impl_row.unmeasured);
    let answer = row_at("r_answer");
    assert_eq!(answer.kind, "answer_agent");
    assert_eq!(answer.work_item_id, "comment_1");
    assert_eq!(answer.name, "(no task)");
    assert_eq!(answer.total_tokens, Some(10));
    assert!(!answer.unmeasured);
    let failed = row_at("r_guide_failed");
    assert_eq!(failed.kind, "pr_review_guide");
    assert_eq!(failed.work_item_id, "task_owner");
    assert_eq!(failed.name, "Fix cursor flicker");
    assert!(failed.total_tokens.is_none());
    assert!(failed.unmeasured);
    assert_eq!(
        report.rows[0].driver.as_deref(),
        Some("codex"),
        "a ranked run carries the driver it launched under"
    );
    assert_eq!(failed.driver.as_deref(), Some("codex"));
    assert_eq!(impl_row.input_convention, boss_protocol::InputConvention::Net);
    assert!(
        impl_row.caveats.iter().any(|c| c.code == "subagents_excluded"),
        "a Claude ranked run must carry subagents_excluded, got {:?}",
        impl_row.caveats
    );
    assert_eq!(guide.input_convention, boss_protocol::InputConvention::Net);
    assert!(
        guide.caveats.iter().all(|c| c.code != "gross_input"),
        "a Codex ranked run is normalised, so it carries no gross_input, got {:?}",
        guide.caveats
    );
}

#[tokio::test]
async fn a_tasks_cost_report_includes_the_review_guides_generated_for_its_pr() {
    let (state, _dir) = seeded_state();
    let payload = reply(
        &state,
        handle_get_work_item_cost_report,
        FrontendRequest::GetWorkItemCostReport {
            work_item_id: "task_owner".into(),
            estimate_usd: false,
            include_revisions: false,
        },
    )
    .await;
    let FrontendEvent::WorkItemCostReport { report } = payload else {
        panic!("expected WorkItemCostReport, got {payload:?}");
    };
    let executions: Vec<(&str, &str, i64, u32)> = report
        .by_execution
        .iter()
        .map(|row| {
            (
                row.execution_id.as_str(),
                row.kind.as_str(),
                row.measurement.total_tokens,
                row.measurement.runs_unmeasured,
            )
        })
        .collect();
    assert_eq!(
        executions,
        [
            ("e_impl", "chore_implementation", 18, 0),
            ("e_guide", "pr_review_guide", 450, 0),
            ("e_guide_failed", "pr_review_guide", 0, 1),
        ]
    );
    assert_eq!(report.overall.total_tokens, 18 + 450);
    assert_eq!((report.overall.runs_total, report.overall.runs_unmeasured), (3, 1));
    assert!(
        !report.overall.contains_gross,
        "the item includes a Codex guide run, but its input is normalised"
    );
    assert_eq!(report.first_run_created_at_epoch_s, Some(2000));
    assert_eq!(report.last_run_created_at_epoch_s, Some(2700));
    assert_eq!(report.revisions_included, 0);
}

#[tokio::test]
async fn usage_rows_list_review_guide_executions_under_their_owning_task() {
    let (state, _dir) = seeded_state();
    let request = |group_by: Vec<UsageDimension>| {
        FrontendRequest::GetTokenUsageRows(boss_protocol::TokenUsageRowsRequest {
            since_epoch_s: SINCE,
            until_epoch_s: UNTIL,
            filters: Vec::new(),
            group_by,
            experiment: None,
            roll_up_revisions: true,
            estimate_usd: false,
        })
    };
    let payload = reply(&state, handle_get_token_usage_rows, request(Vec::new())).await;
    let FrontendEvent::TokenUsageRows { report } = payload else {
        panic!("expected TokenUsageRows, got {payload:?}");
    };
    assert_eq!(report.overall.runs_total, 4);
    assert_eq!(report.overall.total_tokens, 18 + 450 + 10);
    assert_eq!(report.tasks.len(), 1);
    let task = &report.tasks[0];
    assert_eq!(task.task_id, "task_owner");
    let kinds: Vec<&str> = task.executions.iter().map(|e| e.kind.as_str()).collect();
    assert_eq!(kinds, ["chore_implementation", "pr_review_guide", "pr_review_guide"]);
    assert_eq!(task.direct.total_tokens, 18 + 450);
    let failed = &task.executions[2].runs[0];
    assert_eq!(failed.coverage, RunCoverage::Unmeasured);
    assert_eq!(failed.total_tokens, None, "unknown, never zero");
    let taskless: Vec<&str> = report.taskless.iter().map(|e| e.kind.as_str()).collect();
    assert_eq!(taskless, ["answer_agent"]);

    let payload = reply(
        &state,
        handle_get_token_usage_rows,
        request(vec![UsageDimension::ExecutionKind]),
    )
    .await;
    let FrontendEvent::TokenUsageRows { report } = payload else {
        panic!("expected TokenUsageRows, got {payload:?}");
    };
    let guide = report
        .groups
        .iter()
        .find(|group| group.key[0].value == "pr_review_guide")
        .expect("review guides form their own execution-kind group");
    assert_eq!((guide.measurement.total_tokens, guide.measurement.runs_total), (450, 2));
}

#[tokio::test]
async fn the_usage_series_counts_review_guide_runs_and_charges_them_to_the_completed_task() {
    let (state, _dir) = seeded_state();
    let payload = reply(
        &state,
        handle_get_token_usage_series,
        FrontendRequest::GetTokenUsageSeries(
            boss_protocol::TokenUsageSeriesRequest::builder()
                .since_epoch_s(SINCE)
                .until_epoch_s(UNTIL)
                .bucket(boss_protocol::UsageBucketWidth::Day)
                .group_by(UsageDimension::ExecutionKind)
                .build(),
        ),
    )
    .await;
    let FrontendEvent::TokenUsageSeries { report } = payload else {
        panic!("expected TokenUsageSeries, got {payload:?}");
    };
    assert_eq!(report.buckets.len(), 1);
    let index = report
        .groups
        .iter()
        .position(|group| group == "pr_review_guide")
        .unwrap_or_else(|| panic!("no pr_review_guide group in {:?}", report.groups));
    let guide = &report.buckets[0].cells[index];
    assert_eq!(guide.measurement.total_tokens, 450);
    assert_eq!(
        (guide.measurement.runs_total, guide.measurement.runs_unmeasured),
        (2, 1)
    );
    assert_eq!(guide.executions_completed, 1, "only the completed guide execution");

    let cells = &report.buckets[0].cells;
    assert_eq!(
        cells.iter().map(|c| c.measurement.total_tokens).sum::<i64>(),
        18 + 450 + 10
    );
    assert_eq!(
        cells.iter().map(|c| c.tasks_completed_cost.total_tokens).sum::<i64>(),
        18 + 450,
        "the completed task's cost includes its guides and not the answer agent"
    );
}

#[tokio::test]
async fn a_ranked_run_with_a_null_launch_tuple_carries_the_resolved_driver() {
    let (state, _dir) = seeded_state();
    state
        .work_db
        .connect()
        .unwrap()
        .execute_batch(
            "
            INSERT INTO work_executions
                (id, work_item_id, kind, status, repo_remote_url, created_at, finished_at, driver, model,
                 effort_level, owner_task_id)
              VALUES ('e_guide_unresolved', 'prgc_1', 'pr_review_guide', 'completed', 'u', '2550', '2580',
                      NULL, 'gpt-6-astra', 'high', 'task_owner');
            INSERT INTO work_runs
                (id, execution_id, agent_id, status, created_at, model, input_tokens, output_tokens,
                 cache_creation_tokens, cache_read_tokens)
              VALUES ('r_guide_unresolved', 'e_guide_unresolved', 'w', 'completed', '2550', 'gpt-6-astra',
                      300, 40, 0, 100);
            ",
        )
        .unwrap();

    let payload = reply(
        &state,
        handle_get_top_cost_consumers,
        FrontendRequest::GetTopCostConsumers {
            since_epoch_s: SINCE,
            until_epoch_s: UNTIL,
            limit: 10,
            estimate_usd: false,
        },
    )
    .await;
    let FrontendEvent::TopCostConsumers { report } = payload else {
        panic!("expected TopCostConsumers, got {payload:?}");
    };
    let unresolved = report
        .rows
        .iter()
        .find(|row| row.run_id == "r_guide_unresolved")
        .unwrap_or_else(|| panic!("expected r_guide_unresolved in {:?}", report.rows));
    assert_eq!(
        unresolved.driver.as_deref(),
        Some("codex"),
        "a NULL launch tuple on a review guide resolves to the same slug the Breakdown shows"
    );
    assert_eq!(unresolved.input_convention, boss_protocol::InputConvention::Net);
    assert!(
        unresolved.caveats.iter().all(|c| c.code != "gross_input"),
        "resolved Codex is normalised, so it carries no gross_input, got {:?}",
        unresolved.caveats
    );
}

#[tokio::test]
async fn a_work_item_cost_report_folds_in_revision_runs_only_when_asked() {
    let (state, _dir) = test_server_state();
    state
        .work_db
        .connect()
        .unwrap()
        .execute_batch(
            "
            INSERT INTO products (id, name, slug, status, created_at, updated_at)
              VALUES ('p', 'P', 'p', 'active', '1', '1');
            INSERT INTO tasks (id, product_id, kind, name, status, created_at, updated_at, parent_task_id)
              VALUES ('task_root', 'p', 'chore', 'Root item', 'done', '1', '1', NULL),
                     ('task_rev', 'p', 'revision', 'Revision of root', 'done', '2', '2', 'task_root');
            INSERT INTO work_executions
                (id, work_item_id, kind, status, repo_remote_url, created_at, finished_at, driver, model,
                 effort_level)
              VALUES ('e_root', 'task_root', 'chore_implementation', 'completed', 'u', '2000', '2400', 'claude',
                      'opus', 'medium'),
                     ('e_rev', 'task_rev', 'revision_implementation', 'completed', 'u', '3000', '3400', 'claude',
                      'opus', 'medium');
            INSERT INTO work_runs
                (id, execution_id, agent_id, status, created_at, model, input_tokens, output_tokens,
                 cache_creation_tokens, cache_read_tokens)
              VALUES ('r_root', 'e_root', 'w', 'completed', '2000', 'claude-opus-5-5', 10, 5, 0, 0),
                     ('r_rev', 'e_rev', 'w', 'completed', '3000', 'claude-opus-5-5', 40, 10, 0, 0);
            ",
        )
        .unwrap();

    let ask = |include_revisions: bool| FrontendRequest::GetWorkItemCostReport {
        work_item_id: "task_root".into(),
        estimate_usd: false,
        include_revisions,
    };

    let payload = reply(&state, handle_get_work_item_cost_report, ask(true)).await;
    let FrontendEvent::WorkItemCostReport { report } = payload else {
        panic!("expected WorkItemCostReport, got {payload:?}");
    };
    assert_eq!(
        report.overall.runs_total, 2,
        "the revision's run is folded into the total"
    );
    assert_eq!(report.overall.total_tokens, 15 + 50);
    assert_eq!(report.revisions_included, 1);
    assert_eq!(report.first_run_created_at_epoch_s, Some(2000));
    assert_eq!(report.last_run_created_at_epoch_s, Some(3000));

    let payload = reply(&state, handle_get_work_item_cost_report, ask(false)).await;
    let FrontendEvent::WorkItemCostReport { report } = payload else {
        panic!("expected WorkItemCostReport, got {payload:?}");
    };
    assert_eq!(report.overall.runs_total, 1);
    assert_eq!(report.overall.total_tokens, 15);
    assert_eq!(report.revisions_included, 0);
}

#[tokio::test]
async fn window_prices_null_launch_tuples_and_normalises_codex_input() {
    let (state, _dir) = seeded_state();
    state
        .work_db
        .connect()
        .unwrap()
        .execute_batch("UPDATE work_executions SET driver = NULL WHERE id IN ('e_impl', 'e_guide');")
        .unwrap();
    let payload = reply(
        &state,
        handle_get_cost_window_report,
        FrontendRequest::GetCostWindowReport {
            since_epoch_s: SINCE,
            until_epoch_s: UNTIL,
            estimate_usd: true,
        },
    )
    .await;
    let FrontendEvent::CostWindowReport { report } = payload else {
        panic!("expected CostWindowReport, got {payload:?}");
    };
    let implementation = &report
        .by_kind
        .iter()
        .find(|b| b.label == "chore_implementation")
        .unwrap()
        .measurement;
    assert!((implementation.estimated_usd.unwrap() - 0.0001454).abs() < 1e-12);
    assert!(!implementation.estimated_usd_partial);
    assert!(!report.pricing_gaps.iter().any(|m| m == "claude-opus-5-5"));
    assert!(!report.overall.contains_gross);
    assert_eq!(
        report
            .by_driver
            .iter()
            .find(|b| b.label == "codex")
            .unwrap()
            .measurement
            .total_tokens,
        450
    );
}

#[tokio::test]
async fn top_pricing_gaps_resolve_null_launch_tuples_outside_the_limit() {
    let (state, _dir) = seeded_state();
    state
        .work_db
        .connect()
        .unwrap()
        .execute_batch("UPDATE work_executions SET driver = NULL WHERE id = 'e_impl';")
        .unwrap();
    let payload = reply(
        &state,
        handle_get_top_cost_consumers,
        FrontendRequest::GetTopCostConsumers {
            since_epoch_s: SINCE,
            until_epoch_s: UNTIL,
            limit: 1,
            estimate_usd: true,
        },
    )
    .await;
    let FrontendEvent::TopCostConsumers { report } = payload else {
        panic!("expected TopCostConsumers, got {payload:?}");
    };
    assert_eq!(
        report
            .rows
            .iter()
            .filter(|row| !row.unmeasured)
            .map(|row| row.run_id.as_str())
            .collect::<Vec<_>>(),
        ["r_guide"]
    );
    assert!(
        report
            .rows
            .iter()
            .any(|row| row.run_id == "r_guide_failed" && row.unmeasured)
    );
    assert!(!report.pricing_gaps.iter().any(|m| m == "claude-opus-5-5"));
}

#[tokio::test]
async fn usage_rows_handler_reports_duration_across_real_dispatch_resume_and_finish() {
    let (state, _dir) = seeded_state();
    let db = &state.work_db;
    let product = db
        .create_product(
            boss_protocol::CreateProductInput::builder()
                .name("duration-handler-product")
                .build(),
        )
        .unwrap();
    let task = db
        .create_chore(
            boss_protocol::CreateChoreInput::builder()
                .product_id(product.id.clone())
                .name("resumed duration handler test")
                .repo_remote_url("https://github.com/org/repo.git")
                .build(),
        )
        .unwrap();
    let execution = db
        .request_execution(
            boss_protocol::RequestExecutionInput::builder()
                .work_item_id(task.id.clone())
                .build(),
        )
        .unwrap();
    db.record_execution_launch_config(&execution.id, "claude", "opus", None)
        .unwrap();

    // First run start via the real dispatch writer.
    let (started_exec, first_run) = db
        .start_execution_run(&execution.id, "worker-1", "mono", "lease-1", "ws-1", "/tmp/ws-1")
        .unwrap();
    let initial_started: i64 = started_exec
        .started_at
        .as_deref()
        .expect("first start sets started_at")
        .parse()
        .unwrap();
    // Anchor first start 120s earlier so we verify the second start_execution_run
    // preserves started_at (COALESCE) and wall spans first start -> final finish.
    let first_started = initial_started - 120;
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET started_at = ?2, created_at = ?2 WHERE id = ?1",
            rusqlite::params![&execution.id, first_started.to_string()],
        )
        .unwrap();

    // Pause run 1 into waiting_human, requeue to ready, and resume run 2 through
    // the real start_execution_run writer.
    db.finish_execution_run(
        boss_work_db::FinishExecutionRunInput::builder()
            .execution_id(execution.id.clone())
            .run_id(first_run.id)
            .execution_status(boss_protocol::ExecutionStatus::WaitingHuman)
            .run_status("completed")
            .clear_workspace_lease(false)
            .build(),
    )
    .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'ready' WHERE id = ?1",
            rusqlite::params![&execution.id],
        )
        .unwrap();
    let (resumed_exec, second_run) = db
        .start_execution_run(&execution.id, "worker-2", "mono", "lease-2", "ws-2", "/tmp/ws-2")
        .unwrap();
    assert_eq!(
        resumed_exec.started_at.as_deref(),
        Some(first_started.to_string().as_str()),
        "resumed start_execution_run must preserve first started_at"
    );

    // Final finish via the real finish_execution_run writer.
    let (finished_exec, _run, _attn) = db
        .finish_execution_run(
            boss_work_db::FinishExecutionRunInput::builder()
                .execution_id(execution.id.clone())
                .run_id(second_run.id)
                .execution_status(boss_protocol::ExecutionStatus::Completed)
                .run_status("completed")
                .build(),
        )
        .unwrap();
    let final_finished: i64 = finished_exec
        .finished_at
        .as_deref()
        .expect("finish_execution_run stamps finished_at")
        .parse()
        .unwrap();
    let expected_wall_ms = (final_finished - first_started) * 1_000;
    assert!(
        expected_wall_ms >= 120_000,
        "wall must include the 120s elapsed since first start"
    );

    let payload = reply(
        &state,
        handle_get_token_usage_rows,
        FrontendRequest::GetTokenUsageRows(boss_protocol::TokenUsageRowsRequest {
            since_epoch_s: first_started - 10,
            until_epoch_s: final_finished + 10,
            filters: vec![boss_protocol::UsageFilter {
                dimension: UsageDimension::Driver,
                values: vec!["claude".to_owned()],
            }],
            group_by: Vec::new(),
            experiment: None,
            roll_up_revisions: true,
            estimate_usd: false,
        }),
    )
    .await;

    // Round-trip through JSON wire encoding just as the CLI does.
    let wire = serde_json::to_string(&payload).unwrap();
    let decoded: FrontendEvent = serde_json::from_str(&wire).unwrap();
    let FrontendEvent::TokenUsageRows { report } = decoded else {
        panic!("expected TokenUsageRows, got {decoded:?}");
    };
    let duration = report.duration.as_ref().expect("handler must populate duration");
    assert_eq!(duration.wall.coverage.eligible, 1);
    assert_eq!(duration.wall.coverage.measured, 1);
    assert_eq!(duration.wall.median_ms, Some(expected_wall_ms as f64));
    assert_eq!(duration.groups.len(), 1);
    assert_eq!(duration.groups[0].driver, "claude");
    assert_eq!(duration.outcomes.len(), 1);
    assert_eq!(duration.outcomes[0].executions, 1);
    assert_eq!(duration.outcomes[0].status, "completed");
}
