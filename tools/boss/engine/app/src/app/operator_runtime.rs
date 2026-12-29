//! Adapter connecting `boss_client_operator` and `client-grpc`'s local
//! admission callback to `ServerState`.

use std::sync::Arc;
use std::time::Duration;

use boss_client_grpc::{LocalOperationAdmission, Status};
use boss_client_operator::{OperatorRuntime, RetentionPassPolicy, RetentionPassReport, RetentionPassTarget};
use boss_execution_contracts::SendToAppError;
use boss_protocol::{CoordinatorAccess, EngineToAppRequest, EngineToAppResponse, FrontendEvent, FrontendRequest, WorkerTierDenial, WorkerTierDenialReason};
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

    fn host_provisioning_enabled(&self) -> bool {
        self.state
            .feature_flags
            .is_enabled(boss_feature_flags::OPERATOR_HOST_PROVISIONING_FLAG)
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

    fn retention_pass_enabled(&self) -> bool {
        self.state
            .feature_flags
            .is_enabled(boss_feature_flags::OPERATOR_RETENTION_PASS_FLAG)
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
        boss_engine_utils::heap_future::on_heap(|| super::dispatch::dispatch_request(ctx, request, false)).await;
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
    use crate::app::tests::test_server_state;
    use boss_work_db::WorkDbTestCreators;

    #[tokio::test]
    async fn dispatch_local_request_tails_stored_transcript_and_errors_on_unknown_run() {
        let (state, dir) = test_server_state();
        let product_id = boss_work_db::test_support::create_product(&state.work_db);
        let task = state
            .work_db
            .fixture_task(
                boss_work_db::CreateTaskInput::builder()
                    .product_id(product_id)
                    .name("Transcript test")
                    .autostart(false)
                    .build(),
            )
            .unwrap();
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
        let run = state
            .work_db
            .create_run(
                boss_work_db::CreateRunInput::builder()
                    .execution_id(execution.id)
                    .agent_id("worker-1")
                    .status("running")
                    .build(),
            )
            .unwrap();
        let transcript_path = dir.path().join("stored-transcript.jsonl");
        let line = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"from stored transcript"}]}}"#;
        std::fs::write(&transcript_path, format!("{line}\n")).unwrap();
        state
            .work_db
            .set_run_transcript_path(&run.id, transcript_path.to_str().unwrap())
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
}
