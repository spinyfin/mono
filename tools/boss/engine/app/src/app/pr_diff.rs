//! `FrontendRequest::GetPrDiff` handler — read-only cached PR diff fetch from
//! GitHub backed by [`boss_engine_pr_diff::PrDiffService`].
//!
//! Awaits its correlated response inline so read-admission permits cover the
//! full fetch. Respects the default-on `pr_diff_rpc` kill switch before
//! touching the service or GitHub.

use super::*;

pub(super) async fn handle_get_pr_diff(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::GetPrDiff { pr_url, refresh } = req else {
        unreachable!()
    };

    if !server_state
        .feature_flags
        .is_enabled(boss_feature_flags::PR_DIFF_RPC_FLAG)
    {
        send_work_error(
            &sink,
            &request_id,
            format!(
                "PR diff fetching is disabled (`{}` feature flag is off)",
                boss_feature_flags::PR_DIFF_RPC_FLAG
            ),
        );
        return;
    }

    match boss_gh_telemetry::scope(
        boss_gh_telemetry::callers::REQUEST_HANDLER,
        server_state.pr_diff.get_pr_diff(&pr_url, refresh),
    )
    .await
    {
        Ok(diff) => send_response(&sink, &request_id, FrontendEvent::PrDiffResult { diff }),
        Err(err) => send_work_error(&sink, &request_id, &err),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex as StdMutex};

    use async_trait::async_trait;
    use boss_engine_pr_diff::{CanonicalPrId, PrDiffApiError, PrDiffApiErrorKind, PrDiffService, PrDiffSource};
    use boss_github::pr_files::{PrComparisonRevision, PrFileInventoryEntry};
    use tokio::sync::oneshot;

    use super::*;

    const PR_URL: &str = "https://github.com/spinyfin/mono/pull/42";
    const PATCH: &str = "@@ -1,1 +1,2 @@\n a\n+b";

    struct FakePrDiffSource {
        metadata_calls: AtomicUsize,
        files_calls: AtomicUsize,
        error: StdMutex<Option<PrDiffApiError>>,
    }

    impl FakePrDiffSource {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                metadata_calls: AtomicUsize::new(0),
                files_calls: AtomicUsize::new(0),
                error: StdMutex::new(None),
            })
        }
    }

    #[async_trait]
    impl PrDiffSource for FakePrDiffSource {
        async fn fetch_metadata(&self, _pr: &CanonicalPrId) -> Result<PrComparisonRevision, PrDiffApiError> {
            assert_eq!(
                boss_gh_telemetry::current_caller(),
                boss_gh_telemetry::callers::REQUEST_HANDLER
            );
            self.metadata_calls.fetch_add(1, Ordering::SeqCst);
            if let Some(err) = self.error.lock().unwrap().clone() {
                return Err(err);
            }
            Ok(PrComparisonRevision {
                base_sha: "base1".to_owned(),
                head_sha: "head1".to_owned(),
                changed_files: 1,
            })
        }

        async fn fetch_files(
            &self,
            _pr: &CanonicalPrId,
            _revision: &PrComparisonRevision,
        ) -> Result<Vec<PrFileInventoryEntry>, PrDiffApiError> {
            self.files_calls.fetch_add(1, Ordering::SeqCst);
            if let Some(err) = self.error.lock().unwrap().clone() {
                return Err(err);
            }
            Ok(vec![
                PrFileInventoryEntry::builder()
                    .filename("src/lib.rs")
                    .contents_ref("head1")
                    .status("modified")
                    .additions(1)
                    .deletions(0)
                    .patch(PATCH)
                    .build(),
            ])
        }
    }

    fn make_sink() -> Arc<SessionSink> {
        let (shutdown_tx, _shutdown_rx) = oneshot::channel::<()>();
        Arc::new(SessionSink::new(
            shutdown_tx,
            crate::app::frontend_metrics::test_registry(),
        ))
    }

    async fn drain(sink: &SessionSink) -> Vec<FrontendEventEnvelope> {
        sink.close();
        let mut out = Vec::new();
        while let Some(env) = sink.next().await {
            out.push(env);
        }
        out
    }

    fn test_server_state(source: Arc<FakePrDiffSource>) -> (Arc<ServerState>, tempfile::TempDir) {
        crate::app::tests::test_server_state_with_overrides(
            ServerStateOverrides::builder()
                .pr_diff(Arc::new(PrDiffService::with_source(source)))
                .build(),
        )
    }

    fn make_ctx(state: &Arc<ServerState>, sink: &Arc<SessionSink>, request_id: &str) -> Dispatch {
        Dispatch {
            server_state: state.clone(),
            work_db: state.work_db.clone(),
            sink: sink.clone(),
            request_id: request_id.to_owned(),
            session_id: "sess_pr_diff".to_owned(),
            peer_pid: None,
            recv_instant: Instant::now(),
            decode_ms: 0.0,
        }
    }

    #[tokio::test]
    async fn handler_returns_correlated_diff_and_respects_feature_flag_kill_switch() {
        let source = FakePrDiffSource::new();
        let (state, _dir) = test_server_state(source.clone());

        // Default-on flag serves the diff and correlates request_id.
        let sink = make_sink();
        handle_get_pr_diff(
            make_ctx(&state, &sink, "req-1"),
            FrontendRequest::GetPrDiff {
                pr_url: PR_URL.to_owned(),
                refresh: false,
            },
        )
        .await;
        let events = drain(&sink).await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].request_id.as_deref(), Some("req-1"));
        match &events[0].payload {
            FrontendEvent::PrDiffResult { diff } => {
                assert_eq!(diff.pr_url, PR_URL);
                assert_eq!(diff.base_sha, "base1");
                assert_eq!(diff.head_sha, "head1");
                assert_eq!(diff.files.len(), 1);
                assert_eq!(diff.files[0].patch.as_deref(), Some(PATCH));
            }
            other => panic!("expected PrDiffResult, got {other:?}"),
        }
        assert_eq!(source.files_calls.load(Ordering::SeqCst), 1);

        // Disable the feature flag -> correlated WorkError and zero additional GitHub calls.
        state
            .feature_flags
            .set(boss_feature_flags::PR_DIFF_RPC_FLAG, false)
            .unwrap();
        let sink_off = make_sink();
        handle_get_pr_diff(
            make_ctx(&state, &sink_off, "req-2"),
            FrontendRequest::GetPrDiff {
                pr_url: PR_URL.to_owned(),
                refresh: true,
            },
        )
        .await;
        let events_off = drain(&sink_off).await;
        assert_eq!(events_off.len(), 1);
        assert_eq!(events_off[0].request_id.as_deref(), Some("req-2"));
        match &events_off[0].payload {
            FrontendEvent::WorkError { message } => {
                assert!(message.contains(boss_feature_flags::PR_DIFF_RPC_FLAG), "got: {message}");
            }
            other => panic!("expected correlated WorkError, got {other:?}"),
        }
        assert_eq!(source.files_calls.load(Ordering::SeqCst), 1);
        assert_eq!(source.metadata_calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn handler_returns_correlated_work_error_on_upstream_failure_and_traffic_pause() {
        let source = FakePrDiffSource::new();
        let (state, _dir) = test_server_state(source.clone());

        // Traffic paused -> correlated WorkError, zero upstream calls.
        let sink_paused = make_sink();
        boss_github::with_github_traffic_enabled_for_test(false, async {
            handle_get_pr_diff(
                make_ctx(&state, &sink_paused, "req-paused"),
                FrontendRequest::GetPrDiff {
                    pr_url: PR_URL.to_owned(),
                    refresh: false,
                },
            )
            .await;
        })
        .await;
        let events_paused = drain(&sink_paused).await;
        assert_eq!(events_paused.len(), 1);
        assert_eq!(events_paused[0].request_id.as_deref(), Some("req-paused"));
        assert!(matches!(events_paused[0].payload, FrontendEvent::WorkError { .. }));
        assert_eq!(source.metadata_calls.load(Ordering::SeqCst), 0);

        // Rate limit -> correlated WorkError, never an empty PrDiffResult.
        *source.error.lock().unwrap() = Some(PrDiffApiError::new(
            PrDiffApiErrorKind::RateLimited,
            "API rate limit exceeded",
        ));
        let sink_rl = make_sink();
        handle_get_pr_diff(
            make_ctx(&state, &sink_rl, "req-rl"),
            FrontendRequest::GetPrDiff {
                pr_url: PR_URL.to_owned(),
                refresh: false,
            },
        )
        .await;
        let events_rl = drain(&sink_rl).await;
        assert_eq!(events_rl.len(), 1);
        assert_eq!(events_rl[0].request_id.as_deref(), Some("req-rl"));
        match &events_rl[0].payload {
            FrontendEvent::WorkError { message } => {
                assert!(message.contains("rate limit"), "got: {message}");
            }
            other => panic!("expected correlated WorkError, got {other:?}"),
        }
    }
}
