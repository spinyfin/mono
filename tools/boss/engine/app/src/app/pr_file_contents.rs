//! Read-admission owns the permit until the correlated contents reply arrives.

use super::*;

pub(super) async fn handle(ctx: Dispatch, req: FrontendRequest) {
    let FrontendRequest::GetPrFileContents { query } = req else {
        unreachable!()
    };
    if !ctx
        .server_state
        .feature_flags
        .is_enabled(boss_feature_flags::PR_FILE_CONTENTS_RPC_FLAG)
    {
        send_work_error(
            &ctx.sink,
            &ctx.request_id,
            "PR file contents fetching is disabled (pr_file_contents_rpc is off)",
        );
        return;
    }
    match boss_gh_telemetry::scope(
        boss_gh_telemetry::callers::REQUEST_HANDLER,
        ctx.server_state.pr_file_contents.get(&query),
    )
    .await
    {
        Ok(contents) => send_response(
            &ctx.sink,
            &ctx.request_id,
            FrontendEvent::PrFileContentsResult { contents },
        ),
        Err(error) => send_work_error(&ctx.sink, &ctx.request_id, &error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use boss_engine_pr_diff::{
        CanonicalPrId, PrContentsSource, PrDiffApiError, PrDiffService, PrDiffSource, PrFileContentsService,
        PrFileSource,
    };
    use boss_github::pr_files::{PrComparisonRevision, PrFileInventoryEntry};
    use boss_protocol::{PrFileContent, PrFileContentsQuery, PrFileContentsSides};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Source(AtomicUsize);

    #[async_trait]
    impl PrDiffSource for Source {
        async fn fetch_metadata(&self, _: &CanonicalPrId) -> Result<PrComparisonRevision, PrDiffApiError> {
            Ok(PrComparisonRevision {
                base_sha: "base".into(),
                head_sha: "head".into(),
                changed_files: 1,
            })
        }
        async fn fetch_files(
            &self,
            _: &CanonicalPrId,
            _: &PrComparisonRevision,
        ) -> Result<Vec<PrFileInventoryEntry>, PrDiffApiError> {
            Ok(vec![
                PrFileInventoryEntry::builder()
                    .filename("file.rs")
                    .status("modified")
                    .contents_ref("head")
                    .additions(1)
                    .deletions(1)
                    .build(),
            ])
        }
    }

    #[async_trait]
    impl PrFileSource for Source {
        async fn fetch_file(&self, _: &CanonicalPrId, _: &str, _: &str) -> Result<Option<Vec<u8>>, PrDiffApiError> {
            assert_eq!(
                boss_gh_telemetry::current_caller(),
                boss_gh_telemetry::callers::REQUEST_HANDLER
            );
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(Some(b"text".to_vec()))
        }
    }

    #[async_trait]
    impl PrContentsSource for Source {
        async fn merge_base(&self, _: &CanonicalPrId, _: &str, _: &str) -> Result<String, PrDiffApiError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok("merge".into())
        }
    }

    #[tokio::test]
    async fn correlated_reply_and_disabled_flag_prevents_all_contents_calls() {
        let source = Arc::new(Source(AtomicUsize::new(0)));
        let diff = Arc::new(PrDiffService::with_source(source.clone()));
        let url = "https://github.com/spinyfin/mono/pull/42";
        diff.get_pr_diff(url, false).await.unwrap();
        let contents = Arc::new(PrFileContentsService::with_source(diff.clone(), source.clone()));
        let (state, _dir) = crate::app::tests::test_server_state_with_overrides(
            ServerStateOverrides::builder()
                .pr_diff(diff)
                .pr_file_contents(contents)
                .build(),
        );
        for (enabled, request_id) in [(true, "on"), (false, "off")] {
            if !enabled {
                state
                    .feature_flags
                    .set(boss_feature_flags::PR_FILE_CONTENTS_RPC_FLAG, false)
                    .unwrap();
            }
            let (tx, _) = tokio::sync::oneshot::channel();
            let sink = Arc::new(SessionSink::new(tx, crate::app::frontend_metrics::test_registry()));
            let ctx = Dispatch {
                server_state: state.clone(),
                work_db: state.work_db.clone(),
                sink: sink.clone(),
                request_id: request_id.into(),
                session_id: "contents-test".into(),
                peer_pid: None,
                recv_instant: Instant::now(),
                decode_ms: 0.0,
            };
            handle(
                ctx,
                FrontendRequest::GetPrFileContents {
                    query: PrFileContentsQuery {
                        pr_url: url.into(),
                        base_sha: "base".into(),
                        head_sha: "head".into(),
                        path: "file.rs".into(),
                        sides: if enabled {
                            PrFileContentsSides::New
                        } else {
                            PrFileContentsSides::Both
                        },
                    },
                },
            )
            .await;
            sink.close();
            let event = sink.next().await.unwrap();
            assert_eq!(event.request_id.as_deref(), Some(request_id));
            match event.payload {
                FrontendEvent::PrFileContentsResult { contents } if enabled => {
                    assert_eq!(contents.new, Some(PrFileContent::Text { text: "text".into() }));
                    assert_eq!(contents.old, None);
                }
                FrontendEvent::WorkError { message } if !enabled => assert!(message.contains("pr_file_contents_rpc")),
                other => panic!("unexpected reply: {other:?}"),
            }
            assert!(sink.next().await.is_none());
            assert_eq!(source.0.load(Ordering::SeqCst), 1);
        }
    }
}
