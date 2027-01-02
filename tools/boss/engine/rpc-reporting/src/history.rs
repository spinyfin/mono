//! `GetWorkItemHistory` RPC handler — thin fetch-then-build shim over
//! `WorkDb::work_item_history_snapshot` and `boss_work_item_history`.

use super::*;

pub async fn handle_get_work_item_history(
    ctx: Dispatch,
    req: rpc::GetWorkItemHistory,
) -> RpcResult<replies::WorkItemHistory> {
    let Dispatch { services, work_db, .. } = ctx;
    let rpc::GetWorkItemHistory {
        work_item_id,
        estimate_usd,
    } = req;

    let resolved_id = services.resolve_work_item_id(&work_item_id).await?;

    let snapshot = work_db.work_item_history_snapshot(&resolved_id)?;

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
    Ok(replies::WorkItemHistory {
        history: Box::new(history),
    })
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
        boss_rpc_handler_context::respond(ctx, (req).try_into().unwrap(), handle_get_work_item_history).await;
        sink.close();
        sink.next().await.expect("expected one response event").payload
    }

    #[tokio::test]
    async fn history_rpc_rejects_products() {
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
    }
}
