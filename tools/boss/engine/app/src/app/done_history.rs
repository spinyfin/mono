//! Read-only history resources never enter the live board's projection/delta caches.
use super::*;

fn history_enabled(ctx: &Dispatch) -> bool {
    ctx.server_state
        .feature_flags
        .is_enabled(boss_feature_flags::PAGED_DONE_HISTORY_FLAG)
}

pub(super) async fn handle_get_done_history(ctx: Dispatch, req: rpc::GetDoneHistory) {
    let Dispatch {
        work_db,
        sink,
        request_id,
        ..
    } = &ctx;
    if !history_enabled(&ctx) {
        return send_work_error(
            sink,
            request_id,
            "Paged history is disabled (paged_done_history is off).",
        );
    }
    let rpc::GetDoneHistory { query } = req;
    match work_db.done_history_page(&query) {
        Ok(page) => send_response(sink, request_id, FrontendEvent::DoneHistoryPage { page }),
        Err(err) => send_work_error(sink, request_id, err.to_string()),
    }
}

pub(super) async fn handle_get_work_repository_urls(ctx: Dispatch, req: rpc::GetWorkRepositoryUrls) {
    let Dispatch {
        work_db,
        sink,
        request_id,
        ..
    } = &ctx;
    if !history_enabled(&ctx) {
        return send_work_error(
            sink,
            request_id,
            "Paged history is disabled (paged_done_history is off).",
        );
    }
    let rpc::GetWorkRepositoryUrls { product_id } = req;
    match work_db.work_repository_urls(&product_id) {
        Ok(urls) => send_response(sink, request_id, FrontendEvent::WorkRepositoryUrls { product_id, urls }),
        Err(err) => send_work_error(sink, request_id, err.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{make_session_sink, test_server_state};
    use super::*;

    async fn request(state: &Arc<ServerState>, sink: &Arc<SessionSink>, req: FrontendRequest) -> FrontendEvent {
        let ctx = Dispatch::builder()
            .server_state(state.clone())
            .work_db(state.work_db.clone())
            .sink(sink.clone())
            .request_id("history-read")
            .session_id("history-session")
            .recv_instant(Instant::now())
            .decode_ms(0.0)
            .build();
        dispatch::dispatch_request(ctx, req, false).await;
        sink.next().await.unwrap().payload
    }

    #[tokio::test]
    async fn history_and_repository_reads_preserve_the_live_board_baseline_and_obey_kill_switch() {
        let (state, _dir) = test_server_state();
        let product = boss_engine_runtime::test_support::create_test_product_named(&state.work_db, "history");
        let sink = make_session_sink();
        let board = || FrontendRequest::GetWorkTree {
            product_id: product.id.clone(),
            delta: true,
            fetch_seq: None,
            done_sections: Some(boss_protocol::DoneSectionSelection::for_local_day(
                1_797_480_000,
                0,
                1,
                [],
            )),
        };
        let FrontendEvent::WorkTreeUpdate { update: initial } = request(&state, &sink, board()).await else {
            panic!("expected initial board");
        };
        let history = || FrontendRequest::GetDoneHistory {
            query: boss_protocol::DoneHistoryQuery::builder()
                .product_id(product.id.clone())
                .build(),
        };
        assert!(matches!(
            request(&state, &sink, history()).await,
            FrontendEvent::DoneHistoryPage { .. }
        ));
        assert!(matches!(
            request(
                &state,
                &sink,
                FrontendRequest::GetWorkRepositoryUrls {
                    product_id: product.id.clone(),
                }
            )
            .await,
            FrontendEvent::WorkRepositoryUrls { .. }
        ));
        let FrontendEvent::WorkTreeUpdate { update: next } = request(&state, &sink, board()).await else {
            panic!("expected board delta");
        };
        assert_eq!(next.base_sequence, Some(initial.sequence));
        assert_eq!(next.changes, serde_json::json!({}));
        state
            .feature_flags
            .set(boss_feature_flags::PAGED_DONE_HISTORY_FLAG, false)
            .unwrap();
        assert!(matches!(
            request(&state, &sink, history()).await,
            FrontendEvent::WorkError { .. }
        ));
    }
    #[tokio::test]
    async fn cli_history_kill_switch_reaches_the_registered_app() {
        let (state, _dir) = test_server_state();
        let app = make_session_sink();
        state.register_app_session("history-app".into(), app.clone()).await;
        let cli = make_session_sink();
        let name = boss_feature_flags::PAGED_DONE_HISTORY_FLAG;
        for enabled in [false, true] {
            assert!(matches!(
                request(
                    &state,
                    &cli,
                    FrontendRequest::SetFeatureFlag {
                        name: name.into(),
                        enabled,
                        source: Some("cli".into()),
                    }
                )
                .await,
                FrontendEvent::FeatureFlagSet { .. }
            ));
            let push = app.queue.lock().unwrap().pop_front().expect("live app flag update");
            let FrontendEvent::FeatureFlagsList { flags, .. } = push.payload else {
                panic!("expected flag snapshot");
            };
            assert_eq!(flags.iter().find(|flag| flag.name == name).unwrap().enabled, enabled);
        }
    }
}
