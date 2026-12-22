//! Shared fixtures for dispatch coordinator integration suites.
//!
//! Re-exports the coordinator, contract, storage, and test-support vocabulary
//! so independent test suites can pull the whole fixture surface in with
//! `use boss_engine_test_support::coordinator::*;`.

pub use boss_engine_runtime::coordinator::*;

// Items the coordinator module uses internally but does not re-export; the
// integration tests name them directly.
pub use boss_engine_storage_values::Host;
pub use boss_engine_storage_values::pool_policy::{
    AUTOMATION_WORKER_ID_PREFIX, PROGRESSION_WORKER_ID_PREFIX, REVIEW_WORKER_ID_PREFIX,
};
pub use boss_event_bus::{Event, EventKind, TopicFilter};
pub use boss_execution_contracts::{HostAdapter, HostAdapterProvider, LocalHostAdapterProvider};
pub use boss_protocol::{ExecutionKind, PauseReason};
pub use std::path::Path;
pub use tokio::sync::Semaphore;

pub use boss_engine_runtime::dispatch_inflight::InflightDispatches;
pub use boss_engine_runtime::effort::PoolModelTier;
pub use boss_engine_runtime::host_adapter::LocalHostAdapter;

pub use crate::*;
pub use boss_coordinator_fixtures::*;
pub use std::future::pending;
pub use std::path::PathBuf;
pub use std::sync::Arc;
pub use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
pub use std::time::Duration;

pub use anyhow::{Result, anyhow};
pub use async_trait::async_trait;
pub use tempfile::tempdir;
pub use tokio::sync::Mutex;
pub use tokio::time::sleep;

pub use boss_protocol::{CreateRunInput, EngineToAppError, ExecutionStatus};

pub use boss_execution_contracts::{ExecutionRunner, RunAttention, RunOutcome, RunWaitState};
pub use boss_work_db::{
    AddDependencyInput, CreateChoreInput, CreateExecutionInput, CreateProductInput, CreateProjectInput,
    CreateTaskInput, DispatchClaimOutcome, FinishExecutionRunInput, RequestExecutionInput, TaskStatus, WorkDb,
    WorkExecution, WorkItem, WorkItemPatch,
};

/// Recorded args for each `run` call:
/// `(worker_id, execution_id, workspace_path, cube_change_id)`.
pub type RunnerCall = (String, String, String, Option<String>);

#[derive(bon::Builder)]
pub struct FakeExecutionRunner {
    #[builder(default)]
    pub calls: Mutex<Vec<RunnerCall>>,
    #[builder(default)]
    pub fail: bool,
    #[builder(default)]
    pub record_admission_on_failure: bool,
    /// When `fail` is set, the error text `run_execution` returns.
    /// Defaults to `"worker prompt failed"` so existing spawn-failure
    /// tests keep their original message.
    pub fail_message: Option<String>,
    /// When `fail` is set and this is `Some`, wrap `fail_message` as the
    /// inner cause under this outer context (`anyhow!(msg).context(ctx)`),
    /// so tests can assert `{err:#}` persistence of the cause chain.
    pub fail_context: Option<String>,
    /// Typed spawn-confirmation cause. When set, `run_execution` returns
    /// this error (so the coordinator can downcast it) instead of a
    /// string-only `fail_message`.
    pub fail_source: Option<boss_execution_contracts::SpawnConfirmationError>,
    /// When `true`, `run_execution` fails with a typed
    /// `BlockingDialogOnScreen` so the coordinator's spawn-failure arm
    /// can downcast it the same way a real pane-spawn refusal does.
    #[builder(default)]
    pub fail_blocking_dialog: bool,
    #[builder(default)]
    pub fail_credentials: bool,
    #[builder(default = "claude")]
    pub credential_driver: &'static str,
    /// Fail this many `run_execution` calls (with `fail_message`), then
    /// behave as otherwise configured. Unlike the all-or-nothing `fail`, this lets one
    /// runner model a spawn path that is broken and then recovers — the
    /// shape a pre-start failure streak and its resolving success take.
    #[builder(default)]
    pub fail_remaining: std::sync::atomic::AtomicUsize,
    /// When `true`, `run_execution` fails with a `SlotBusy` viewer
    /// rejection (wrapped the same way `spawn_flow` wraps it) instead
    /// of the generic `fail` error, so tests can exercise the
    /// hold-slot / requeue-instead-of-fail path distinctly from a
    /// genuine spawn failure. Takes priority over `fail`.
    #[builder(default)]
    pub slot_busy: bool,
    #[builder(default)]
    pub viewer_abort_failed: bool,
    /// When `Some`, the runner fails the way the codex-driver outage of
    /// 2026-08-06/07 did: a real
    /// [`boss_engine_runtime::spawn_flow::StartWorkerError::ProgressIngress`]
    /// carrying the precondition text the ingress preparer rejected, wrapped
    /// in the same `spawning worker pane for run <id>` context `pane_spawn.rs`
    /// applies. Reproducing the concrete error type (rather than a bare
    /// `anyhow!`) is what exercises the classification the dispatch event, the
    /// attention body, and `bossctl dispatch diagnose` all read. Takes
    /// priority over `fail`.
    pub progress_ingress_failure: Option<String>,
    #[builder(default)]
    pub pending: bool,
    /// If `Some`, the runner reports this slot id back to the
    /// coordinator in the `RunOutcome`, simulating a successful
    /// tmux worker spawn. Used to verify that the
    /// coordinator stamps the slot-based agent_id onto the run
    /// record.
    pub slot_id: Option<u8>,
    /// Resolved spawn knobs the fake runner reports back. `None`
    /// matches the default fake-runner contract (no effort/model
    /// resolution happened). Production `PaneSpawnRunner` always
    /// fills this in — tests that want to assert on the
    /// dispatcher's effort/model surfacing set it explicitly.
    pub spawn_config: Option<boss_engine_runtime::effort::SpawnConfig>,
    /// When `true`, simulate a mid-spawn cancel: cancel the
    /// execution row (via `work_db`, mirroring the real cancel path
    /// that ran while the spawn was in flight) and report
    /// `RunWaitState::CancelledDuringSpawn`. The coordinator must
    /// then release the deferred lease and skip completion recording.
    #[builder(default)]
    pub cancelled_during_spawn: bool,
    /// Handle used by the `cancelled_during_spawn` path to cancel the
    /// row before returning. `None` for the default fake.
    pub work_db: Option<Arc<WorkDb>>,
    /// Overrides the default outcome's `wait_state` (`WaitingHuman`).
    /// Used by teardown-wiring tests that need a `Terminal` /
    /// `WaitingDependency` outcome to drive the coordinator down the
    /// workspace-release path.
    pub wait_state: Option<RunWaitState>,
    /// Fail spawn with a typed launch-time provider wait.
    #[builder(default)]
    pub fail_driver_wait: bool,
}

impl Default for FakeExecutionRunner {
    fn default() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            fail: false,
            record_admission_on_failure: false,
            fail_message: None,
            fail_context: None,
            fail_source: None,
            fail_blocking_dialog: false,
            fail_credentials: false,
            credential_driver: "claude",
            fail_remaining: std::sync::atomic::AtomicUsize::new(0),
            slot_busy: false,
            viewer_abort_failed: false,
            progress_ingress_failure: None,
            pending: false,
            slot_id: None,
            spawn_config: None,
            cancelled_during_spawn: false,
            work_db: None,
            wait_state: None,
            fail_driver_wait: false,
        }
    }
}

#[async_trait]
impl ExecutionRunner for FakeExecutionRunner {
    async fn run_execution(
        &self,
        worker_id: &str,
        execution: &WorkExecution,
        work_item: &WorkItem,
        workspace_path: &std::path::Path,
        cube_change_id: Option<&str>,
    ) -> Result<RunOutcome> {
        self.calls.lock().await.push((
            worker_id.to_owned(),
            execution.id.clone(),
            workspace_path.display().to_string(),
            cube_change_id.map(str::to_owned),
        ));
        if self.pending {
            pending::<()>().await;
        }
        // The failure budget is spent before any other configured outcome,
        // so a runner can model "one genuine failure, then <whatever else
        // this runner does>" — including `slot_busy`.
        let fail_this_call = self
            .fail_remaining
            .try_update(
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
                |remaining| remaining.checked_sub(1),
            )
            .is_ok();
        if fail_this_call {
            return Err(anyhow!(
                "{}",
                self.fail_message.as_deref().unwrap_or("worker prompt failed")
            ));
        }
        if self.viewer_abort_failed {
            // A rejected viewer can leave behind a worker whose identity was
            // recorded while the execution was still running.
            let db = self.work_db.as_ref().expect("viewer abort fixture requires a database");
            assert!(
                db.record_tmux_spawn_intent_for_execution(&execution.id, "boss", "boss-unreaped", "tok-unreaped",)
                    .unwrap()
            );
            return Err(
                anyhow::Error::new(boss_engine_runtime::spawn_flow::StartWorkerError::ViewerAbortFailed {
                    error: EngineToAppError::SlotBusy {
                        occupying_run_id: Some("live-occupant".into()),
                    },
                    reason: "injected tmux teardown failure".into(),
                })
                .context("spawning worker pane"),
            );
        }
        if self.slot_busy {
            let root = EngineToAppError::SlotBusy {
                occupying_run_id: Some("exec_other_occupant".to_owned()),
            };
            return Err(anyhow::Error::new(root).context("failed to spawn worker pane"));
        }
        if let Some(source) = self.fail_source.clone() {
            return Err(anyhow::Error::from(source));
        }
        if self.fail_credentials {
            return Err(
                anyhow::Error::new(boss_engine_runtime::driver::DriverCredentialsUnavailable::new(
                    self.credential_driver,
                    "CLI requested sign-in",
                ))
                .context("provisioning worker home"),
            );
        }
        if self.fail_blocking_dialog {
            return Err(anyhow::Error::new(boss_tmux::BlockingDialogOnScreen {
                marker: "Do you want to proceed?".into(),
            })
            .context("spawn confirmation failed"));
        }
        if let Some(detail) = &self.progress_ingress_failure {
            let root = boss_engine_runtime::spawn_flow::StartWorkerError::ProgressIngress(detail.clone());
            return Err(anyhow::Error::new(root).context(format!("spawning worker pane for run {}", execution.id)));
        }
        if self.fail_driver_wait {
            return Err(anyhow::Error::new(
                boss_work_db::DriverAllocationWait::builder()
                    .drivers(vec!["claude".to_owned()])
                    .until_epoch_s(boss_engine_utils::epoch_time::now_epoch_secs() + 3600)
                    .build(),
            ));
        }
        if self.fail {
            if self.record_admission_on_failure {
                self.work_db
                    .as_ref()
                    .unwrap()
                    .record_driver_cli_admission("claude", Some("launch-time refusal awaiting recheck"))?;
            }
            let err = anyhow!("{}", self.fail_message.as_deref().unwrap_or("worker prompt failed"));
            return Err(match &self.fail_context {
                Some(context) => err.context(context.clone()),
                None => err,
            });
        }

        if self.cancelled_during_spawn {
            // Mirror the real race: the cancel landed while the
            // spawn round-trip was in flight, marking the row
            // cancelled. The runner (having reaped the pane) reports
            // CancelledDuringSpawn so the coordinator releases the
            // lease the cancel path left held.
            if let Some(db) = &self.work_db {
                db.cancel_running_execution(&execution.id)
                    .expect("cancel row in fake mid-spawn cancel");
            }
            return Ok(RunOutcome {
                wait_state: RunWaitState::CancelledDuringSpawn,
                result_summary: Some("cancelled during spawn".to_owned()),
                attention: None,
                slot_id: None,
                spawn_config: None,
            });
        }

        Ok(RunOutcome {
            wait_state: self.wait_state.unwrap_or(RunWaitState::WorkerPaneAlive),
            result_summary: Some(format!("finished {}", execution.kind)),
            attention: Some(RunAttention {
                kind: "worker_escalation".to_owned(),
                title: format!("Review {}", execution.kind),
                body_markdown: format!("Review {}", test_work_item_name(work_item)),
            }),
            slot_id: self.slot_id,
            spawn_config: self.spawn_config.clone(),
        })
    }
}

/// Configure a shared jj test repository with `main` exported as `origin`.
pub fn configure_recovery_origin(shared: &std::path::Path) {
    use boss_engine_test_git::jj::JjRepo;
    JjRepo::run(
        shared,
        &["config", "set", "--repo", "revset-aliases.\"trunk()\"", "main"],
    );
    JjRepo::run(shared, &["bookmark", "set", "main", "-r", "@"]);
    JjRepo::run(shared, &["git", "export"]);
    JjRepo::run(
        shared,
        &[
            "git",
            "remote",
            "add",
            "origin",
            shared.join(".jj/repo/store/git").to_str().unwrap(),
        ],
    );
}

/// Preserve unpublished work from `workspace` for execution `id` and record its tip in `db`.
pub async fn preserve_work(db: &WorkDb, id: &str, workspace: &Path) {
    use boss_engine_recovery::execution_bookmark::{LocalJj, preserve};
    let record = db.execution_bookmark(id).unwrap();
    let saved = preserve(&LocalJj, &record, workspace, None, None).await.unwrap();
    if let Some(tip) = saved.tip {
        db.record_preserved_tip(id, &tip).unwrap();
    }
}
