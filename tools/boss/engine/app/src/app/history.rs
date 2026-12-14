//! `GetWorkItemHistory` RPC handler — thin fetch-then-build shim over
//! `WorkDb::work_item_history_snapshot` and `boss_work_item_history`.

use super::*;

pub(super) async fn handle_get_work_item_history(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::GetWorkItemHistory {
        work_item_id,
        estimate_usd,
    } = req
    else {
        unreachable!()
    };

    if !server_state
        .feature_flags
        .is_enabled(boss_feature_flags::WORK_ITEM_HISTORY_RPC_FLAG)
    {
        return send_work_error(
            &sink,
            &request_id,
            "work-item history RPC is disabled (`work_item_history_rpc` is off)",
        );
    }

    let resolved_id = match server_state.resolve_work_item_id(&work_item_id).await {
        Ok(id) => id,
        Err(err) => return send_work_error(&sink, &request_id, &err),
    };

    let snapshot = match work_db.work_item_history_snapshot(&resolved_id) {
        Ok(snapshot) => snapshot,
        Err(err) => return send_work_error(&sink, &request_id, &err),
    };

    let generated_at_epoch_s = boss_engine_utils::epoch_time::now_epoch_secs();
    let history = boss_work_item_history::build_work_item_history(&snapshot, estimate_usd, generated_at_epoch_s);
    send_response(
        &sink,
        &request_id,
        FrontendEvent::WorkItemHistory {
            history: Box::new(history),
        },
    );
}

#[cfg(test)]
mod tests {
    use super::super::tests::{make_session_sink, test_server_state};
    use super::*;
    use boss_protocol::{WorkItemHistoryEventKind, WorkItemHistoryLinkKind};

    async fn run_history_request(state: &Arc<ServerState>, req: FrontendRequest) -> FrontendEvent {
        let sink = make_session_sink();
        let ctx = Dispatch::builder()
            .server_state(state.clone())
            .work_db(state.work_db.clone())
            .sink(sink.clone())
            .request_id("req_hist")
            .session_id("sess_hist")
            .recv_instant(std::time::Instant::now())
            .decode_ms(0.0)
            .build();
        dispatch::dispatch_request(ctx, req, false).await;
        sink.close();
        sink.next().await.expect("expected one response event").payload
    }

    #[tokio::test]
    async fn unified_history_includes_family_pr_guide_views_and_cost() {
        let (state, _dir) = test_server_state();
        let conn = state.work_db.connect().unwrap();
        conn.execute_batch(
            "INSERT INTO products (id, name, slug, status, created_at, updated_at)
               VALUES ('p1', 'Mono', 'mono', 'active', '1790000000', '1790000000');
             INSERT INTO tasks (id, short_id, product_id, kind, name, status, created_at, updated_at, created_via)
               VALUES ('wrk_root', 101, 'p1', 'task', 'Unified history', 'active', '1790000000', '1790000000', 'cli');
             UPDATE tasks
               SET pr_url = 'https://github.com/spinyfin/mono/pull/777',
                   pr_head_sha = 'deadbeef12345678',
                   ci_required_state = 'passed',
                   status = 'in_review'
               WHERE id = 'wrk_root';
             INSERT INTO tasks (id, short_id, product_id, kind, parent_task_id, name, status, created_at, updated_at, completed_at, created_via)
               VALUES ('wrk_rev', 102, 'p1', 'revision', 'wrk_root', 'Fix lint', 'done', '1790000500', '1790000900', '1790000900', 'review');
             INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, created_at, started_at, finished_at, driver, model, run_done_outcome)
               VALUES ('exec_1', 'wrk_root', 'task_implementation', 'completed', 'u', '1790000100', '1790000100', '1790000400', 'claude', 'claude-sonnet-5-5', 'delivered');
             INSERT INTO work_runs (id, execution_id, agent_id, status, created_at, started_at, finished_at, model, transcript_path, input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens)
               VALUES ('run_1', 'exec_1', 'w1', 'completed', '1790000100', '1790000100', '1790000400', 'claude-sonnet-5-5', '/tmp/run1.jsonl', 500000, 50000, 0, 0);
             INSERT INTO pr_review_guide_source_series (id, root_task_id, canonical_pr_url, latest_observation_sequence, created_at, updated_at)
               VALUES ('series_1', 'wrk_root', 'https://github.com/spinyfin/mono/pull/777', 1, '1790000450', '1790000450');
             INSERT INTO pr_review_guide_source_comparisons (id, series_id, observation_sequence, observed_base_sha, merge_base_sha, head_sha, trigger, packet_hash, complete, captured_at)
               VALUES ('comp_1', 'series_1', 1, 'base', 'base', 'deadbeef12345678', 'creation', 'hash', 1, '1790000450');
             INSERT INTO pr_review_guide_attempts (id, series_id, comparison_id, request_epoch, ordinal, status, prompt_version, driver, model, created_at, finished_at)
               VALUES ('att_1', 'series_1', 'comp_1', 1, 1, 'completed', 'v1', 'claude', 'claude-sonnet-5-5', '1790000450', '1790000480');
             INSERT INTO pr_review_guide_versions (id, series_id, comparison_id, attempt_id, markdown, raw_output, content_hash, prompt_version, generated_at)
               VALUES ('rgv_1', 'series_1', 'comp_1', 'att_1', '# Guide', '# Guide', 'ch1', 'v1', '1790000480');",
        )
        .unwrap();
        drop(conn);

        // Opening the review guide records a durable review_guide_viewed observation.
        let guide_reply = run_history_request(
            &state,
            FrontendRequest::GetReviewGuideContent {
                version_id: "rgv_1".to_owned(),
                on_open: true,
            },
        )
        .await;
        assert!(matches!(guide_reply, FrontendEvent::ReviewGuideContent { .. }));

        // Querying by the revision ID returns the unified family history rooted at wrk_root.
        let reply = run_history_request(
            &state,
            FrontendRequest::GetWorkItemHistory {
                work_item_id: "wrk_rev".to_owned(),
                estimate_usd: true,
            },
        )
        .await;
        let FrontendEvent::WorkItemHistory { history } = reply else {
            panic!("expected WorkItemHistory, got {reply:?}");
        };
        assert_eq!(history.work_item_id, "wrk_rev");
        assert_eq!(history.root_work_item_id, "wrk_root");
        assert_eq!(
            history.pr_url.as_deref(),
            Some("https://github.com/spinyfin/mono/pull/777")
        );
        assert_eq!(history.summary.run_count, 1);
        assert_eq!(history.summary.revision_count, 1);
        assert_eq!(history.summary.cost.revisions_included, 1);
        assert_eq!(history.summary.cost.overall.total_tokens, 550_000);
        assert!(history.summary.cost.overall.estimated_usd.is_some());

        let has_kind = |k: WorkItemHistoryEventKind| history.events.iter().any(|e| e.kind == k);
        assert!(has_kind(WorkItemHistoryEventKind::WorkItemCreated));
        assert!(has_kind(WorkItemHistoryEventKind::RunStarted));
        assert!(has_kind(WorkItemHistoryEventKind::RunFinished));
        assert!(has_kind(WorkItemHistoryEventKind::PrOpened));
        assert!(has_kind(WorkItemHistoryEventKind::PrHeadUpdated));
        assert!(has_kind(WorkItemHistoryEventKind::CiResult));
        assert!(has_kind(WorkItemHistoryEventKind::RevisionCreated));
        assert!(has_kind(WorkItemHistoryEventKind::RevisionDelivered));
        assert!(has_kind(WorkItemHistoryEventKind::ReviewGuideGenerated));
        let viewed = history
            .events
            .iter()
            .find(|e| e.kind == WorkItemHistoryEventKind::ReviewGuideViewed)
            .expect("review guide view observation must be recorded");
        assert!(
            viewed
                .links
                .iter()
                .any(|l| l.kind == WorkItemHistoryLinkKind::ReviewGuide && l.target == "rgv_1")
        );
    }

    #[tokio::test]
    async fn kill_switch_disables_history_rpc_and_rejects_products() {
        let (state, _dir) = test_server_state();
        state
            .work_db
            .connect()
            .unwrap()
            .execute_batch(
                "INSERT INTO products (id, name, slug, status, created_at, updated_at)
                   VALUES ('p1', 'Mono', 'mono', 'active', '1790000000', '1790000000');",
            )
            .unwrap();

        let err = run_history_request(
            &state,
            FrontendRequest::GetWorkItemHistory {
                work_item_id: "p1".to_owned(),
                estimate_usd: false,
            },
        )
        .await;
        assert!(matches!(err, FrontendEvent::WorkError { .. }));

        state
            .feature_flags
            .set(boss_feature_flags::WORK_ITEM_HISTORY_RPC_FLAG, false)
            .unwrap();
        let disabled = run_history_request(
            &state,
            FrontendRequest::GetWorkItemHistory {
                work_item_id: "p1".to_owned(),
                estimate_usd: false,
            },
        )
        .await;
        match disabled {
            FrontendEvent::WorkError { message } => assert!(message.contains("work_item_history_rpc")),
            other => panic!("expected WorkError when kill switch is off, got {other:?}"),
        }
    }
}
