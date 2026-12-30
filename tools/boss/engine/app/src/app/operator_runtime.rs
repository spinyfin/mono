//! Adapter connecting `boss_client_operator` and `client-grpc`'s local
//! admission callback to `ServerState`.

use std::sync::Arc;
use std::time::Duration;

use boss_client_grpc::{LocalOperationAdmission, Status};
use boss_client_operator::{OperatorRuntime, RetentionPassPolicy, RetentionPassReport, RetentionPassTarget};
use boss_execution_contracts::SendToAppError;
use boss_protocol::{
    CoordinatorAccess, EngineToAppRequest, EngineToAppResponse, FrontendRequest, WorkerTierDenial,
    WorkerTierDenialReason,
};
use boss_work_db::WorkDb;

use super::ServerState;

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
        let work_db = self.state.work_db.clone();
        let attachment_store = self.state.attachment_store.clone();
        boss_engine_runtime::retention_pass::run_serialized(async move {
            match target {
                RetentionPassTarget::Executions => {
                    let policy = policy.unwrap_or(RetentionPassPolicy {
                        max_age_secs: boss_work_db::DEFAULT_RETENTION_MAX_AGE_SECS,
                        max_total_bytes: 0,
                        keep_per_work_item: boss_work_db::DEFAULT_RETENTION_KEEP_PER_WORK_ITEM,
                    });
                    let now_epoch = boss_engine_utils::epoch_time::now_epoch_secs();
                    let outcome = work_db
                        .prune_terminal_executions(
                            boss_work_db::ExecutionRetentionPolicy {
                                max_age_secs: policy.max_age_secs,
                                keep_per_work_item: policy.keep_per_work_item,
                            },
                            now_epoch,
                            dry_run,
                        )
                        .map_err(|error| Box::new(Status::internal(format!("{error:#}"))))?;
                    Ok(RetentionPassReport {
                        deleted: outcome.deleted,
                        driver_homes_reclaimed: outcome.driver_homes_reclaimed,
                        ..RetentionPassReport::default()
                    })
                }
                RetentionPassTarget::Attachments => {
                    let policy = match policy {
                        Some(policy) => boss_engine_attachments::AttachmentRetentionPolicy::new(
                            duration_from_secs(policy.max_age_secs),
                            policy.max_total_bytes,
                        ),
                        None => boss_engine_attachments::AttachmentRetentionPolicy::default(),
                    };
                    let outcome = boss_engine_runtime::attachment_retention_sweep::run_one_pass_with_policy(
                        &work_db,
                        &attachment_store,
                        &policy,
                        dry_run,
                    )
                    .await;
                    Ok(RetentionPassReport {
                        scanned: outcome.scanned,
                        reclaimed_rows: outcome.reclaimed_rows,
                        deleted_blobs: outcome.deleted_blobs,
                        reclaimed_bytes: outcome.reclaimed_bytes,
                        skipped_live: outcome.skipped_live,
                        kept_in_policy: outcome.kept_in_policy,
                        orphans_deleted: outcome.orphans_deleted,
                        errors: outcome.errors,
                        ..RetentionPassReport::default()
                    })
                }
                RetentionPassTarget::CodexHomes => {
                    run_harness_retention(&work_db, boss_engine_runtime::driver::HARNESS_CODEX, policy, dry_run).await
                }
                RetentionPassTarget::GrokHomes => {
                    run_harness_retention(&work_db, boss_engine_runtime::driver::HARNESS_GROK, policy, dry_run).await
                }
                RetentionPassTarget::AgyHomes => {
                    run_harness_retention(&work_db, boss_engine_runtime::driver::HARNESS_AGY, policy, dry_run).await
                }
            }
        })
        .await
    }
}

async fn run_harness_retention(
    work_db: &boss_work_db::WorkDb,
    harness: &str,
    policy: Option<RetentionPassPolicy>,
    dry_run: bool,
) -> Result<RetentionPassReport, Box<Status>> {
    let spec = boss_engine_runtime::home_retention_sweep::spec_for_harness(harness)
        .ok_or_else(|| Box::new(Status::internal(format!("unknown home retention harness: {harness}"))))?;
    let policy = match policy {
        Some(policy) => boss_engine_runtime::driver_home_retention::RetentionPolicy::new(
            duration_from_secs(policy.max_age_secs),
            policy.max_total_bytes,
        ),
        None => spec.policy_from_env(),
    };
    let outcome =
        boss_engine_runtime::home_retention_sweep::run_harness_pass_with_policy(work_db, spec, &policy, dry_run).await;
    Ok(RetentionPassReport {
        scanned: outcome.scanned,
        deleted: outcome.deleted,
        already_absent: outcome.already_absent,
        deleted_bytes: outcome.deleted_bytes,
        skipped_live: outcome.skipped_live,
        kept_in_policy: outcome.kept_in_policy,
        errors: outcome.errors,
        kept_for_transcripts: outcome.kept_for_transcripts,
        kept_for_transcripts_bytes: outcome.kept_for_transcripts_bytes,
        ..RetentionPassReport::default()
    })
}

fn duration_from_secs(secs: i64) -> std::time::Duration {
    std::time::Duration::from_secs(u64::try_from(secs).unwrap_or(0))
}
