//! `GetWorkItemHistory` RPC handler — thin fetch-then-build shim over
//! `WorkDb::work_item_history_snapshot` and `boss_work_item_history`.

use super::*;

pub async fn handle_get_work_item_history(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        services,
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

    if !services
        .feature_flags()
        .is_enabled(boss_feature_flags::WORK_ITEM_HISTORY_RPC_FLAG)
    {
        return send_work_error(
            &sink,
            &request_id,
            "work-item history RPC is disabled (`work_item_history_rpc` is off)",
        );
    }

    let resolved_id = match services.resolve_work_item_id(&work_item_id).await {
        Ok(id) => id,
        Err(err) => return send_work_error(&sink, &request_id, &err),
    };

    let snapshot = match work_db.work_item_history_snapshot(&resolved_id) {
        Ok(snapshot) => snapshot,
        Err(err) => return send_work_error(&sink, &request_id, &err),
    };

    let generated_at_epoch_s = boss_engine_utils::epoch_time::now_epoch_secs();
    let attempt_story = services
        .feature_flags()
        .is_enabled(boss_feature_flags::WORK_ITEM_HISTORY_ATTEMPT_STORY_FLAG);
    let plain_timeline = services
        .feature_flags()
        .is_enabled(boss_feature_flags::WORK_ITEM_HISTORY_PLAIN_TIMELINE_FLAG);
    let history = boss_work_item_history::build_work_item_history_with(
        &snapshot,
        boss_work_item_history::WorkItemHistoryBuildOptions {
            estimate_usd,
            generated_at_epoch_s,
            attempt_story,
            plain_timeline,
        },
    );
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
    use super::super::tests::{make_session_sink, test_services};
    use super::*;

    async fn run_history_request(state: &Arc<TestServices>, req: FrontendRequest) -> FrontendEvent {
        let sink = make_session_sink();
        let ctx = Dispatch::builder()
            .services(state.clone())
            .work_db(state.work_db.clone())
            .sink(sink.clone())
            .request_id("req_hist")
            .session_id("sess_hist")
            .build();
        handle_get_work_item_history(ctx, req).await;
        sink.close();
        sink.next().await.expect("expected one response event").payload
    }

    #[tokio::test]
    async fn kill_switch_disables_history_rpc_and_rejects_products() {
        let (state, _dir) = test_services();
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
            .feature_flags()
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
