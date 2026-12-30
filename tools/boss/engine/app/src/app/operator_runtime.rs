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
        dispatch_retention_pass(
            &self.state.work_db,
            &self.state.attachment_store,
            target,
            policy,
            dry_run,
        )
        .await
    }
}

async fn dispatch_retention_pass(
    work_db: &Arc<boss_work_db::WorkDb>,
    attachment_store: &boss_engine_attachments::AttachmentStore,
    target: RetentionPassTarget,
    policy: Option<RetentionPassPolicy>,
    dry_run: bool,
) -> Result<RetentionPassReport, Box<Status>> {
    let work_db = work_db.clone();
    let attachment_store = attachment_store.clone();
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

#[cfg(test)]
mod tests {
    use super::*;
    use boss_engine_attachments::{AttachmentStore, IngestedImage};
    use boss_engine_runtime::driver::agy::AgyRuntimeState;
    use boss_engine_runtime::driver::codex::CodexRuntimeState;
    use boss_engine_runtime::driver::grok::GrokRuntimeState;
    use boss_protocol::{
        AttachmentMediaType, CreateChoreInput, CreateProductInput, DriverRuntimeState, RequestExecutionInput,
    };
    use boss_work_db::{SubmitAttachmentInput, WorkDbTestCreators};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    fn open_fixture() -> (tempfile::TempDir, Arc<WorkDb>, AttachmentStore, String) {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(WorkDb::open(dir.path().join("state.db")).unwrap());
        let store = AttachmentStore::at(dir.path().join("attachments"));
        let product = db
            .create_product(
                CreateProductInput::builder()
                    .name("Retention Dispatch Test")
                    .repo_remote_url("git@github.com:spinyfin/mono.git")
                    .build(),
            )
            .unwrap();
        let chore = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(product.id)
                    .name("Retention chore")
                    .autostart(false)
                    .build(),
            )
            .unwrap();
        (dir, db, store, chore.id)
    }

    fn seed_execution(
        db: &WorkDb,
        work_item_id: &str,
        status: &str,
        created_at: i64,
        state: Option<&DriverRuntimeState>,
    ) -> String {
        let execution = db
            .request_execution(RequestExecutionInput::builder().work_item_id(work_item_id).build())
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET status = ?2, created_at = ?3, finished_at = ?3, started_at = NULL WHERE id = ?1",
                rusqlite::params![execution.id, status, created_at.to_string()],
            )
            .unwrap();
        if let Some(state) = state {
            db.set_driver_runtime_state(&execution.id, Some(state)).unwrap();
        }
        execution.id
    }

    #[tokio::test]
    async fn dispatch_runs_all_five_targets_and_deletes_only_eligible_data() {
        let (_dir, db, store, chore_id) = open_fixture();
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let old = now - 200 * 24 * 60 * 60;
        let fresh = now - 60;

        // Executions: one old abandoned (eligible), one fresh abandoned (kept).
        let old_exec = seed_execution(&db, &chore_id, "abandoned", old, None);
        let fresh_exec = seed_execution(&db, &chore_id, "abandoned", fresh, None);

        let dry = dispatch_retention_pass(
            &db,
            &store,
            RetentionPassTarget::Executions,
            Some(RetentionPassPolicy {
                max_age_secs: 14 * 24 * 60 * 60,
                max_total_bytes: 0,
                keep_per_work_item: 0,
            }),
            true,
        )
        .await
        .unwrap();
        assert_eq!(dry.deleted, 1);
        assert!(db.get_execution(&old_exec).is_ok());

        let live = dispatch_retention_pass(
            &db,
            &store,
            RetentionPassTarget::Executions,
            Some(RetentionPassPolicy {
                max_age_secs: 14 * 24 * 60 * 60,
                max_total_bytes: 0,
                keep_per_work_item: 0,
            }),
            false,
        )
        .await
        .unwrap();
        assert_eq!(live.deleted, 1);
        assert!(db.get_execution(&old_exec).is_err());
        assert!(db.get_execution(&fresh_exec).is_ok());

        // Attachments: one old blob (reclaimed), one fresh blob (kept).
        let old_att_exec = seed_execution(&db, &chore_id, "completed", old, None);
        let fresh_att_exec = seed_execution(&db, &chore_id, "completed", fresh, None);
        let image = |digest: &str| IngestedImage {
            content_digest: digest.to_owned(),
            media_type: AttachmentMediaType::Png,
            pixel_width: 10,
            pixel_height: 10,
            size_bytes: 4,
            source_name: "shot.png".to_owned(),
        };
        let old_att = db
            .submit_work_attachment(SubmitAttachmentInput {
                execution_id: &old_att_exec,
                work_item_id: &chore_id,
                image: &image("old_digest"),
                caption: "",
            })
            .unwrap()
            .unwrap()
            .attachment
            .id;
        let fresh_att = db
            .submit_work_attachment(SubmitAttachmentInput {
                execution_id: &fresh_att_exec,
                work_item_id: &chore_id,
                image: &image("fresh_digest"),
                caption: "",
            })
            .unwrap()
            .unwrap()
            .attachment
            .id;
        store
            .write_blob("old_digest", AttachmentMediaType::Png, b"data")
            .unwrap();
        store
            .write_blob("fresh_digest", AttachmentMediaType::Png, b"data")
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_attachments SET created_at = ?2 WHERE id = ?1",
                rusqlite::params![old_att, old.to_string()],
            )
            .unwrap();
        let att_report = dispatch_retention_pass(
            &db,
            &store,
            RetentionPassTarget::Attachments,
            Some(RetentionPassPolicy {
                max_age_secs: 90 * 24 * 60 * 60,
                max_total_bytes: u64::MAX,
                keep_per_work_item: 0,
            }),
            false,
        )
        .await
        .unwrap();
        assert_eq!(att_report.scanned, 2);
        assert_eq!(att_report.reclaimed_rows, 1);
        assert_eq!(att_report.deleted_blobs, 1);
        assert!(db.get_work_attachment(&old_att).unwrap().unwrap().is_reclaimed());
        assert!(!db.get_work_attachment(&fresh_att).unwrap().unwrap().is_reclaimed());
        assert!(!store.blob_path("old_digest", AttachmentMediaType::Png).exists());
        assert!(store.blob_path("fresh_digest", AttachmentMediaType::Png).exists());

        // Driver homes: seed one recorded row per harness and run dry-run through dispatch.
        let codex_state = CodexRuntimeState {
            codex_home: PathBuf::from("/tmp/nonexistent-codex-home"),
            auth_source_path: PathBuf::from("/tmp/source-auth.json"),
            auth_fingerprint: "fp".into(),
            auth_policy: "SnapshotWithRefreshAdoption".into(),
        }
        .to_driver_runtime_state();
        let grok_state = GrokRuntimeState::builder()
            .grok_home(PathBuf::from("/tmp/nonexistent-grok/grok-home"))
            .process_home(PathBuf::from("/tmp/nonexistent-grok/process-home"))
            .auth_source_path(PathBuf::from("/tmp/source-auth.json"))
            .session_id("11111111-1111-4111-8111-111111111111")
            .workspace_path(PathBuf::from("/tmp/ws"))
            .build()
            .to_driver_runtime_state();
        let agy_state = AgyRuntimeState::builder()
            .process_home(PathBuf::from("/tmp/nonexistent-agy/process-home"))
            .control_dir(PathBuf::from("/tmp/nonexistent-agy/control"))
            .session_settings_path(PathBuf::from("/tmp/nonexistent-agy/control/session-settings.json"))
            .log_file(PathBuf::from("/tmp/nonexistent-agy/control/agy.log"))
            .workspace_path(PathBuf::from("/tmp/ws"))
            .agy_binary(PathBuf::from("/tmp/agy"))
            .build()
            .to_driver_runtime_state();
        seed_execution(&db, &chore_id, "completed", old, Some(&codex_state));
        seed_execution(&db, &chore_id, "completed", old, Some(&grok_state));
        seed_execution(&db, &chore_id, "completed", old, Some(&agy_state));

        let home_policy = Some(RetentionPassPolicy {
            max_age_secs: 14 * 24 * 60 * 60,
            max_total_bytes: 500 * 1024 * 1024,
            keep_per_work_item: 0,
        });
        for target in [
            RetentionPassTarget::CodexHomes,
            RetentionPassTarget::GrokHomes,
            RetentionPassTarget::AgyHomes,
        ] {
            let report = dispatch_retention_pass(&db, &store, target, home_policy.clone(), true)
                .await
                .unwrap();
            assert_eq!(report.scanned, 1, "{target:?}: {report:?}");
            assert_eq!(report.already_absent, 1, "{target:?}: {report:?}");
        }
    }

    #[tokio::test]
    async fn dispatch_waits_for_in_progress_serialized_pass() {
        let (_dir, db, store, _chore_id) = open_fixture();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let finished = Arc::new(AtomicBool::new(false));
        let finished_clone = finished.clone();

        let blocker = tokio::spawn(boss_engine_runtime::retention_pass::run_serialized(async move {
            let _ = entered_tx.send(());
            let _ = release_rx.await;
        }));
        entered_rx.await.unwrap();

        let operator = tokio::spawn(async move {
            let report = dispatch_retention_pass(&db, &store, RetentionPassTarget::Executions, None, true)
                .await
                .unwrap();
            finished_clone.store(true, Ordering::SeqCst);
            report
        });

        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !finished.load(Ordering::SeqCst),
            "operator retention pass must wait for active run_serialized holder"
        );

        let _ = release_tx.send(());
        blocker.await.unwrap();
        let report = operator.await.unwrap();
        assert_eq!(report.deleted, 0);
        assert!(finished.load(Ordering::SeqCst));
    }
}
