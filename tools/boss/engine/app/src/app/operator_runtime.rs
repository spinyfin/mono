//! Adapter connecting `boss_client_operator` and `client-grpc`'s local
//! admission callback to `ServerState`.

use std::sync::Arc;
use std::time::Duration;

use boss_client_grpc::{LocalOperationAdmission, Status};
use boss_client_operator::{OperatorRuntime, RetentionPassPolicy, RetentionPassReport, RetentionPassTarget};
use boss_execution_contracts::SendToAppError;
use boss_protocol::{
    CoordinatorAccess, EngineToAppRequest, EngineToAppResponse, FrontendEvent, FrontendRequest, WorkerTierDenial,
    WorkerTierDenialReason,
};
use boss_work_db::WorkDb;

use super::{Dispatch, ServerState, SessionSink};

/// Engine-side implementation of [`OperatorRuntime`] and
/// [`LocalOperationAdmission`].
#[derive(Clone)]
pub(super) struct AppOperatorRuntime {
    pub(super) state: Arc<ServerState>,
}

impl LocalOperationAdmission for AppOperatorRuntime {
    fn admit(&self, peer_pid: Option<i32>, verb: &str, access: CoordinatorAccess, is_read: bool) -> Result<(), String> {
        match admit_local_operation(&self.state, peer_pid, verb, access, is_read) {
            None => Ok(()),
            Some(denial) => Err(denial.message),
        }
    }
}

/// Admission check for local callers on operator gRPC operations that do not
/// carry a [`boss_protocol::FrontendRequest`]. Agents are refused outright; the
/// coordinator decision is the one the frontend socket uses.
fn admit_local_operation(
    state: &ServerState,
    peer_pid: Option<libc::pid_t>,
    verb: &str,
    access: CoordinatorAccess,
    is_read: bool,
) -> Option<WorkerTierDenial> {
    let peer = state.classify_peer(peer_pid);
    if peer.is_agent() {
        return Some(WorkerTierDenial::closed(
            verb.to_owned(),
            WorkerTierDenialReason::RuntimeIsolation,
        ));
    }
    state.coordinator_access_denial(
        state.coordinator_presence(&peer, peer_pid),
        verb.to_owned(),
        access,
        // The unattended coordinator has no event actions on this surface, only
        // ordinary reads; being a read never opens a human-only operation.
        is_read && access == CoordinatorAccess::Allow,
    )
}

#[async_trait::async_trait]
impl OperatorRuntime for AppOperatorRuntime {
    fn host_db(&self) -> WorkDb {
        self.state.work_db.as_ref().clone()
    }

    async fn provision_host(&self, id: &str, ssh_target: &str) -> boss_protocol::WrapperPushOutcome {
        let outcome = boss_engine_runtime::host_provisioning::provision_remote_host(id, ssh_target).await;
        super::hosts::wrapper_outcome_from_remote(outcome)
    }

    fn read_db(&self) -> Result<WorkDb, Box<Status>> {
        self.state.work_db.query_connection().map_err(|error| {
            tracing::error!(%error, "failed to open read connection for operator gRPC");
            Box::new(Status::internal("work database is unavailable"))
        })
    }
    fn admit_local_request(&self, peer_pid: Option<i32>, request: &FrontendRequest) -> Result<(), Box<Status>> {
        let peer_class = self.state.classify_peer(peer_pid);
        match self.state.admit_local_request(&peer_class, peer_pid, request) {
            None => Ok(()),
            Some(denial) => Err(Box::new(Status::permission_denied(denial.message))),
        }
    }

    async fn send_to_app(
        &self,
        request: EngineToAppRequest,
        wait: Duration,
    ) -> Result<EngineToAppResponse, Box<Status>> {
        match self.state.send_to_app(request, wait).await {
            Ok(response) => Ok(response),
            Err(SendToAppError::NotRegistered) => Err(Box::new(Status::failed_precondition(format!(
                "{} — launch (or relaunch) the Boss app (`open -a Boss`) and try again",
                boss_protocol::NO_APP_SESSION_MESSAGE
            )))),
            Err(SendToAppError::Timeout) => Err(Box::new(Status::deadline_exceeded(
                "the Boss app did not answer the update request; this build is too old to support `bossctl update`",
            ))),
            Err(SendToAppError::AppDisconnected) => {
                Err(Box::new(Status::unavailable("app disconnected before responding")))
            }
            Err(SendToAppError::SessionWedged) => Err(Box::new(Status::unavailable(
                "app session outbound queue is saturated; request could not be delivered",
            ))),
            Err(SendToAppError::ResponseKindMismatch(kind)) => Err(Box::new(Status::internal(format!(
                "app returned unexpected response kind {kind}"
            )))),
        }
    }

    fn engine_version(&self) -> String {
        boss_engine_runtime::build_info::version().to_owned()
    }
    fn live_metrics(&self) -> Vec<boss_protocol::MetricLiveEntry> {
        super::metrics::live_metric_entries(&self.state.metrics)
    }

    fn reset_live_metrics(&self, name: Option<&str>) -> (u64, u64) {
        super::metrics::reset_live_metrics(&self.state.metrics, name)
    }

    async fn run_retention_pass(
        &self,
        target: RetentionPassTarget,
        policy: Option<RetentionPassPolicy>,
        dry_run: bool,
    ) -> Result<RetentionPassReport, Box<Status>> {
        boss_engine_runtime::retention_pass::dispatch(
            &self.state.work_db,
            &self.state.attachment_store,
            target,
            policy,
            dry_run,
        )
        .await
        .map_err(|error| Box::new(Status::internal(format!("{error:#}"))))
    }

    async fn dispatch_local_request(
        &self,
        peer_pid: Option<i32>,
        request: FrontendRequest,
    ) -> Result<FrontendEvent, Box<Status>> {
        self.admit_local_request(peer_pid, &request)?;
        let (closed_tx, _closed_rx) = tokio::sync::oneshot::channel();
        let sink = Arc::new(SessionSink::new(closed_tx, self.state.metrics.clone()));
        let session_id = self.state.allocate_session_id();
        let request_id = format!("grpc-{session_id}");
        let ctx = Dispatch::builder()
            .server_state(self.state.clone())
            .work_db(self.state.work_db.clone())
            .sink(sink.clone())
            .session_id(session_id)
            .request_id(request_id)
            .maybe_peer_pid(peer_pid)
            .recv_instant(std::time::Instant::now())
            .decode_ms(0.0)
            .build();
        // The caller's future is dropped when its client disconnects. Run the
        // handler on an engine task so that stops only the wait: a mutation
        // that has started runs to completion, as it does on the socket.
        boss_task_scope::spawn(async move {
            boss_engine_utils::heap_future::on_heap(|| super::dispatch::dispatch_request(ctx, request, false)).await;
        })
        .await
        .map_err(|error| {
            tracing::error!(%error, "engine handler task failed");
            Box::new(Status::internal("engine handler failed"))
        })?;
        sink.close();
        sink.next_laned()
            .await
            .map(|(_, envelope)| envelope.payload)
            .ok_or_else(|| Box::new(Status::internal("engine handler returned no response")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::tests::{make_session_sink, test_server_state};

    #[tokio::test]
    async fn dispatch_local_request_tails_stored_transcript_and_errors_on_unknown_run() {
        let (state, dir) = test_server_state();
        let product_id = boss_work_db::test_support::create_product(&state.work_db);
        let task = boss_work_db::test_support::create_test_chore(&state.work_db, &product_id, "Transcript test");
        let execution = state
            .work_db
            .create_execution(
                boss_work_db::CreateExecutionInput::builder()
                    .work_item_id(task.id)
                    .kind(boss_protocol::ExecutionKind::TaskImplementation)
                    .status(boss_protocol::ExecutionStatus::Running)
                    .build(),
            )
            .unwrap();
        let transcript_path = dir.path().join("stored-transcript.jsonl");
        let line = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"from stored transcript"}]}}"#;
        std::fs::write(&transcript_path, format!("{line}\n")).unwrap();
        let run = state
            .work_db
            .create_run(
                boss_work_db::CreateRunInput::builder()
                    .execution_id(execution.id)
                    .agent_id("worker-1")
                    .status("running")
                    .transcript_path(transcript_path.to_str().unwrap())
                    .build(),
            )
            .unwrap();

        let runtime = AppOperatorRuntime { state };
        let event = runtime
            .dispatch_local_request(
                None,
                FrontendRequest::TailRunTranscript {
                    run_id: run.id.clone(),
                    lines: 0,
                },
            )
            .await
            .unwrap();
        match event {
            FrontendEvent::RunTranscriptTail {
                run_id,
                transcript_path: got_path,
                lines,
                truncated,
                ..
            } => {
                assert_eq!(run_id, run.id);
                assert_eq!(got_path, transcript_path.to_str().unwrap());
                assert_eq!(lines, vec![line.to_owned()]);
                assert!(!truncated);
            }
            other => panic!("expected RunTranscriptTail, got {other:?}"),
        }

        let missing = runtime
            .dispatch_local_request(
                None,
                FrontendRequest::TailRunTranscript {
                    run_id: "run_does_not_exist".to_owned(),
                    lines: 0,
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(missing, FrontendEvent::WorkError { .. } | FrontendEvent::Error { .. }),
            "expected error event for unknown run, got {missing:?}"
        );
    }

    const APP_SESSION: &str = "session-app";

    /// The id of the next request the engine sends to the app.
    async fn next_app_request(app: &SessionSink) -> String {
        loop {
            let (_, envelope) = tokio::time::timeout(Duration::from_secs(5), app.next_laned())
                .await
                .expect("the engine sent no app request")
                .expect("app sink closed");
            if let FrontendEvent::EngineRequest { request_id, .. } = envelope.payload {
                return request_id;
            }
        }
    }

    async fn answer_reveal(state: &ServerState, request_id: &str) {
        state
            .deliver_app_response(
                APP_SESSION,
                request_id,
                EngineToAppResponse::RevealWorkItem {
                    result: Ok(Default::default()),
                },
            )
            .await;
    }

    #[tokio::test]
    async fn reveal_replies_reach_the_api_caller() {
        let (state, _dir) = test_server_state();
        let first = boss_work_db::test_support::create_test_product_named(&state.work_db, "Boss");
        let second = boss_work_db::test_support::create_test_product_named(&state.work_db, "flunge");
        let task = boss_work_db::test_support::create_test_chore(&state.work_db, &first.id, "first row");
        let tied = boss_work_db::test_support::create_test_chore(&state.work_db, &second.id, "second row");
        assert_eq!(task.short_id, tied.short_id);
        let app = make_session_sink();
        state.register_app_session(APP_SESSION.into(), app.clone()).await;
        let runtime = AppOperatorRuntime { state: state.clone() };

        let (event, ()) = tokio::join!(
            runtime.dispatch_local_request(None, FrontendRequest::RevealWorkItem { id: task.id.clone() }),
            async {
                let request_id = next_app_request(&app).await;
                answer_reveal(&state, &request_id).await;
            },
        );
        match event.unwrap() {
            FrontendEvent::WorkItemRevealed { id } => assert_eq!(id, task.id),
            other => panic!("expected WorkItemRevealed, got {other:?}"),
        }

        let selector = boss_protocol::short_id_wire_form(task.short_id.unwrap());
        let event = runtime
            .dispatch_local_request(None, FrontendRequest::RevealWorkItem { id: selector })
            .await
            .unwrap();
        match event {
            FrontendEvent::WorkItemRevealAmbiguous { candidates, .. } => assert_eq!(candidates.len(), 2),
            other => panic!("expected WorkItemRevealAmbiguous, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn dropping_the_api_request_does_not_cancel_its_handler() {
        let (state, _dir) = test_server_state();
        let product = boss_work_db::test_support::create_product(&state.work_db);
        let task = boss_work_db::test_support::create_test_chore(&state.work_db, &product, "row");
        let app = make_session_sink();
        state.register_app_session(APP_SESSION.into(), app.clone()).await;
        let runtime = AppOperatorRuntime { state: state.clone() };

        // Hold the lock the handler takes first, so the request is dropped
        // while the handler is suspended with its work still ahead of it.
        let held = state.app_session.lock().await;
        let mut call = runtime.dispatch_local_request(None, FrontendRequest::RevealWorkItem { id: task.id });
        tokio::select! {
            biased;
            reply = &mut call => panic!("answered while the handler was blocked: {reply:?}"),
            () = std::future::ready(()) => {}
        }
        drop(call);
        drop(held);

        let request_id = next_app_request(&app).await;
        answer_reveal(&state, &request_id).await;
    }
}
