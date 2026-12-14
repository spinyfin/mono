use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use boss_event_bus::{Event, EventBus, EventKind, TopicFilter};
use boss_timer_wheel::TimerWheel;
use tokio::net::{UnixListener, UnixStream};
use tokio::process::Command as TokioCommand;
use tokio::sync::{Mutex, Notify, oneshot};

use async_trait::async_trait;
use boss_engine_completion::{
    BranchVerifier, CommandPrDetector, PaneReleaseOutcome, PrDetector, ProbeQueuer, WorkerCompletionHandler,
    WorkerPaneReleaser,
};
use boss_engine_dispatch::coordinator::{ExecutionCoordinator, pause_bypass_decision};
use boss_engine_driver::AgentDriver;
use boss_engine_live_status_runtime::live_status_loop::{
    DispatcherStats, LiveStatusBroadcaster, LiveStatusManager, LiveStatusRun, TranscriptPathCache,
    TranscriptPathResolver, Trigger,
};
use boss_engine_live_worker_state::LiveWorkerStateRegistry;
use boss_engine_merge_poller::{
    CommandMergeProbe, MergePollerPrPollStateWriter, MergePollerQueueTimeline, MergeProbe,
    spawn_loop as spawn_merge_poller,
};
use boss_engine_runtime::agent_jsonl_progress::{AgentJsonlProgressManager, IngressCheckpointStore};
use boss_engine_runtime::audit_effort;
use boss_engine_runtime::cli::Cli;
use boss_engine_runtime::config::RuntimeConfig;
use boss_engine_runtime::cube_client::CommandCubeClient;
use boss_engine_runtime::events_socket::{bind_events_socket, peer_pid};
use boss_engine_runtime::external_tracker::WorkDbOrgStateSink;
use boss_engine_runtime::external_tracker::auth_forwarder::run_auth_forwarder;
use boss_engine_runtime::external_tracker::github_oauth::{
    DeviceFlow, GitHubAuthController, GitHubAuthState, KeychainTokenStore, probe_and_record_org_state,
};
use boss_engine_runtime::host_adapter::LocalHostAdapter;
use boss_engine_runtime::ipc_log::IpcLogger;
use boss_engine_runtime::merge_when_ready;
use boss_engine_runtime::repo_slug;
use boss_engine_runtime::worker_registry::WorkerRegistry;
use boss_execution_contracts::ExecutionRunner;
use boss_execution_contracts::{CubeClient, ExecutionPublisher, LifecycleServices, WorkerPool};
use boss_protocol::{
    DispatchAdmissionEntryPoint, EngineToAppError, EngineToAppRequest, EngineToAppResponse, FocusWorkerPaneInput,
    FrontendEvent, FrontendEventEnvelope, FrontendRequest, GitHubAuthStateDto, HostedPaneState, HostedPaneStatus,
    InvalidationClass, ListHostedPanesInput, OpenDocumentInput, OrgAuthState, RequestExecutionInput,
    RevealWorkItemInput, TOPIC_DRIVER_TRAFFIC_SPLIT, TOPIC_ENGINE_HEALTH, TOPIC_GITHUB_AUTH, TOPIC_WORK_PRODUCTS,
    TOPIC_WORKER_LIVE_STATES, TopicEventPayload, comment_topic, editorial_actions_topic, probe_topic,
    work_product_topic,
};
use boss_rpc_reporting::{attention_report, cost, history};
use boss_rpc_work_catalog::{dependencies, design_docs, ideas, products, projects};
use boss_work_db::{
    ANSWER_AGENT_RUN_STATUS_FAILED, ActionedAttentionGroup, DuplicateTaskError, ExecutionKind, ExecutionStatus,
    GhPrStateChecker, INTENT_QUESTION, ProducerConflictInsertInput, ReviseDocOutcome, SetRunTranscriptPathOutcome,
    Task, TaskStatus, WorkComment, WorkDb, WorkItem,
};
use tokio::time::{Duration, timeout};

/// How long the engine waits for the app to acknowledge detaching a viewer.
/// An unacknowledged detach retains a terminal execution's pool claim until
/// the claim sweep can reconcile it.
const PANE_RELEASE_ACK_TIMEOUT: Duration = Duration::from_secs(20);

/// Storage supplied by the engine facade, shared by auth handlers and API readers.
pub struct Credentials {
    pub github: Arc<dyn boss_credential_store::CredentialStore>,
    pub trunk: Arc<dyn boss_credential_store::CredentialStore>,
}

mod acp_workers;
mod agent_launch_guard;
mod app_session;
mod approval_prompt;
pub(crate) mod attachments;
mod attentions;
mod automations;
mod background_confinement;
mod background_state;
mod bedrock_throttle_sweep;
mod bg_coordinator;
mod blocking_dialog;
mod board_progress;
mod broadcasts;
#[cfg(test)]
mod broadcasts_private_tests;
mod broker_publisher;
mod candidates;
pub(crate) mod capture;
mod ci_jobs;
mod ci_log_scope;
mod ci_remediation;
mod clear_predecessor;
mod comments;
mod conditions;
mod conflict_resolution;
mod conflict_rules;
mod context;
mod coordinator_auto_upgrade;
mod coordinator_chat;
mod coordinator_conversation;
mod coordinator_guidance;
mod coordinator_handoff;
mod coordinator_history;
mod coordinator_state;
mod coordinator_thread_followup;
mod coordinator_thread_reconciliation;
mod coordinator_threads;
mod coordinator_threads_cli;
mod cost_runtime;
mod critical_requests;
mod decision_notifications;
mod decisions;
#[cfg(test)]
mod design_doc_socket_tests;
mod dispatch;
mod dispatch_focus;
mod doing_sections;
mod done_history;
mod driver_availability;
mod effort;
mod engine_meta;
mod events_accept;
mod executions;
mod external_tracker;
pub(super) mod finding_decision;
mod frontend_connection;
pub(crate) use boss_rpc_session_queue::frontend_metrics;
mod gatekeeper;
mod gatekeeper_pr_files;
mod github_auth;
pub(crate) mod handler_helpers;
mod handoff;
mod hook_derived_events;
mod hosts;
mod hung_wait_probe;
/// Public so `tests/isolation_guard.rs` can drive `IsolationPaths::derive*`
/// directly.
pub mod isolation;
mod kiro_resume;
mod launch_environment;
mod live_status;
mod live_worker_board_projection;
mod live_worker_broadcast;
mod merge_click_history;
mod metrics;
#[cfg(test)]
mod mod_order_test;
mod native_boundary;
mod non_blocking_review_routing;
mod pane_delivery;
mod pane_ops;
mod pane_provider_limit;
mod pane_state;
mod pane_viewers;
mod panes;
mod panic_hook;
mod park_wake;
mod parked_delivery;
mod pid_file;
mod planner_ops;
mod pr_diff;
mod pr_file_contents;
mod pr_status;
mod probe_deadline;
mod probe_dispatch;
mod probe_interrupt;
mod probe_reply_text;
pub(crate) mod probes;
mod process_signals;
mod project_postmortem_ops;
pub(crate) mod proposals;
mod queued_dispatch;
mod quota_calibration;
#[cfg(test)]
#[path = "app/quota_credit_tests.rs"]
mod quota_credit_tests;
#[path = "app/read_admission_app.rs"]
mod read_admission;
pub(crate) mod readoption;
mod republish_coalescer;
mod review;
mod review_ci_rebase;
mod review_conflict_merge;
mod review_guide;
mod review_start;
mod rpc_handlers;
mod run_writes;
mod selected_product;
mod server;
mod server_post_bind;
#[path = "app/session_peer.rs"]
mod session_end;
use boss_rpc_session_queue::session_queue;
use boss_rpc_session_queue::session_write;
mod session_writer;
mod sessions;
mod shutdown;
mod spoke_installation;
#[cfg(test)]
mod spoke_probe_tests;
mod spoke_probes;
mod spoke_projection;
mod subscriptions;
mod task_update_notice;
mod terminal_preparation;
#[cfg(any(test, feature = "test-support"))]
pub mod test_api;
#[cfg(test)]
mod tests;
mod tmux_health;
mod tmux_state;
mod tmux_teardown;
mod token_usage_push;
mod transcript_persist;
mod trunk_auth;
mod trust;
mod unpark;
mod viewer_reconcile;
mod wait_resume;
mod work_items;
mod work_tree_loads;
mod worker_conversation;
mod worker_events;

// Re-export public items from server module for external callers.
pub use capture::{CaptureRuntime, CaptureSubmitSpec, CaptureTransportError};
pub use server::{
    BgCoordinatorOverrides, ServeDependencies, ServeOverrides, process_is_alive, run, serve_with_overrides,
};

use background_state::BackgroundState;
use coordinator_state::CoordinatorState;
use pane_state::{DeliveryWaiter, PaneState};
use tmux_state::TmuxState;
// Re-import so child modules can access IsolationPaths via `use super::*`.
use isolation::IsolationPaths;

// Re-import shared token comparison and process-signal helpers so child modules can access them via `use super::*`.
use boss_engine_utils::token::constant_time_eq;
use process_signals::{
    current_parent_pid, is_descendant_of_any, reap_worker_process_tree, register_app_session_trust_ok,
    resolve_status_actor, resolve_write_basis, signal_shell_pids,
};

// Re-import worker event dispatch functions so child modules can access them via `use super::*`.
use worker_events::{dispatch_codex_unobserved_command_on_notification, dispatch_probe_now};

// Production ingress paths converge on `dispatch_staged_worker_event_fanout`
// (via `dispatch_worker_event_fanout`, or via the events socket's
// `dispatch_hook_events` after it stages markers), which calls these in order. Only the test modules name them individually, to drive
// one handler at a time — so outside `#[cfg(test)]` this import is dead, the
// same situation as the `pane_ops` import above.
#[cfg(test)]
use worker_events::{
    dispatch_live_worker_state, dispatch_probe_on_post_tool_use, dispatch_probe_on_stop, dispatch_probe_reply_on_stop,
    dispatch_worker_event_fanout,
};

// Re-import verified pane-injection types so child modules can access them via `use super::*`.
use pane_delivery::{PaneInjectOutcome, PaneInjectRequest, PaneInputPosture, PaneSendFailure};

// Re-import the split-out `ServerState` submodules' items so `app.rs` and every
// child module can reach them via `use super::*`. `RpcTier` and `SendToAppError`
// keep their public `boss_engine::app::` paths.
pub use app_session::SendToAppError;
use app_session::{APP_CHANNEL_UNHEALTHY_STREAK, AppSessionHandle};
pub use app_session::{AppChannelHealth, AppChannelHealthSnapshot};
use probes::{ProbeDispatchOutcome, ServerStateProbeQueuer};
pub use trust::{PeerClass, RpcTier};

// The worker exposure boundary: the verb policy `trust::worker_tier_denial`
// consults, and the row sanitizer the writer task applies. Both are pure
// functions over the wire types — see the crate docs for why they live
// outside `boss-engine`.
use boss_engine_worker_policy::{sanitize_event_for_worker, variant_name};
use boss_protocol::{
    ProbeDeliveryExpectation, ProbeDeliveryState, ProbeResumeEvidence, WorkerTierDenial, WorkerTierDenialReason,
};

// Re-import handler helpers so all handler submodules can access them via `use super::*`.
use handler_helpers::METADATA_KEY_AUTOMATION_PAUSE_REASON;
use handler_helpers::METADATA_KEY_AUTOMATION_PAUSED;
use handler_helpers::METADATA_KEY_AUTOMATION_PAUSED_SINCE;
use handler_helpers::METADATA_KEY_DISPATCH_CONCURRENCY_LIMIT;
use handler_helpers::METADATA_KEY_DISPATCH_PAUSE_ORIGIN;
use handler_helpers::METADATA_KEY_DISPATCH_PAUSE_REASON;
use handler_helpers::METADATA_KEY_DISPATCH_PAUSE_SCOPE;
use handler_helpers::METADATA_KEY_DISPATCH_PAUSED;
use handler_helpers::METADATA_KEY_DISPATCH_PAUSED_SINCE;
use handler_helpers::TRANSCRIPT_NOT_YET_AVAILABLE_PREFIX;
use handler_helpers::TranscriptResolution;
use handler_helpers::active_chore_run_id;
use handler_helpers::active_to_todo_execution;
use handler_helpers::build_chore_update_message;
use handler_helpers::build_effort_audit_report;
#[cfg(test)]
use handler_helpers::build_engine_health_report;
use handler_helpers::build_engine_health_report_with_post_start;
use handler_helpers::build_live_status_debug_report;
use handler_helpers::duplicate_or_work_error;
use handler_helpers::handle_create_many;
use handler_helpers::in_review_chore_execution;
use handler_helpers::live_execution_for_task_id;
use handler_helpers::load_automation_paused_state;
use handler_helpers::load_dispatch_concurrency_limit;
use handler_helpers::load_live_status_disabled_slots;
use handler_helpers::persist_live_status_disabled_slots;
use handler_helpers::publish_comment_invalidation;
use handler_helpers::publish_runtime_work_invalidation;
use handler_helpers::publish_work_invalidation;
use handler_helpers::read_transcript_tail;
use handler_helpers::resolve_transcript_for_tail;
use handler_helpers::restore_persisted_dispatch_pause;
use handler_helpers::segment_to_wire;
use handler_helpers::send_push;
use handler_helpers::send_response;
use handler_helpers::send_response_with_revision;
use handler_helpers::send_work_error;
use handler_helpers::tail_lines_from_content;
use handler_helpers::task_transitioned_to_active;
use handler_helpers::terminal_chore_execution;
use handler_helpers::transport_default_created_via;
use handler_helpers::validate_external_tracker_config;
use handler_helpers::work_item_id;
use handler_helpers::work_item_needs_dispatch;
use terminal_preparation::{TerminalPreparation, open_review_terminal_async};

/// Per-request handler context: the connection-scoped state every
/// [`FrontendRequest`] handler needs. Built once per request in
/// [`handle_frontend_connection`] and consumed by the dispatched handler.
/// Bundling these into one struct keeps the dispatch match a thin
/// alphabetical table of `Variant => module::handler(ctx, r)` arms so
/// concurrent PRs adding new requests don't all collide at the tail.
#[derive(bon::Builder)]
#[builder(
    on(String, into),
    builder_type(vis = "pub(in crate::app)"),
    start_fn(vis = "pub(in crate::app)")
)]
pub struct Dispatch {
    server_state: Arc<ServerState>,
    pub work_db: Arc<WorkDb>,
    pub sink: Arc<SessionSink>,
    pub session_id: String,
    pub request_id: String,
    pub peer_pid: Option<libc::pid_t>,
    /// When this request's line was received off the socket, before decode.
    /// Seeds the population-timing `total` window and, with `decode_ms`, the
    /// `decode` segment. Cheap to carry on every request; only the
    /// `get_work_tree` handler reads it.
    recv_instant: Instant,
    /// Wall-clock ms spent deserializing this request's envelope.
    decode_ms: f64,
}

pub use isolation::{LEGACY_PID_PATH, LEGACY_SOCKET_PATH, default_pid_path, default_socket_path};

/// Milliseconds since the Unix epoch, used to seed [`ServerState::boot_id`].
/// Saturates rather than panics on a clock set before 1970 — an id
/// collision on a broken clock is not this function's problem to solve.
fn boot_id_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[async_trait]
impl LiveStatusBroadcaster for ServerState {
    async fn broadcast_live_worker_states(&self) {
        // Disambiguate against the trait method of the same name —
        // call the inherent publisher directly via UFCS so this
        // doesn't recurse.
        ServerState::broadcast_live_worker_states(self).await;
    }
}

#[async_trait]
impl boss_engine_runtime::spawn_flow::WorkerSpawner for ServerState {
    async fn send_to_app_request(
        &self,
        request: EngineToAppRequest,
        timeout: Duration,
    ) -> Result<EngineToAppResponse, SendToAppError> {
        // Ghostty surface allocation must stay serialized even though the
        // worker processes are already running independently in tmux.
        if let EngineToAppRequest::AttachWorkerPane(input) = request {
            return self.attach_worker_viewer(input, timeout).await;
        }
        self.send_to_app(request, timeout).await
    }

    async fn abort_worker_spawn(&self, run_id: &str) -> Result<(), String> {
        // Close any attached ACP controller before reaping the tmux process so
        // an aborted spawn never leaks a live controller or client socket.
        self.close_acp_worker_session(run_id).await;
        // The rejected slot belongs to another viewer. Reap only our tmux
        // process; release_worker_pane would also detach by slot.
        let outcome = self.reap_tmux_worker(run_id).await;
        self.agent_jsonl_progress_manager.stop_run(run_id);
        if outcome != tmux_teardown::TmuxTeardownOutcome::Reaped {
            return Err("token-verified tmux teardown refused; retaining workspace for recovery".into());
        }
        // The process is gone and this path never reaches `release_worker_pane`,
        // so drop its pid entry here rather than leave it resolvable.
        self.worker_registry.forget_run_pids(run_id);
        Ok(())
    }

    fn worker_registry(&self) -> &WorkerRegistry {
        &self.worker_registry
    }

    fn work_db(&self) -> Option<&WorkDb> {
        Some(&self.work_db)
    }

    fn design_docs(&self) -> Option<Arc<boss_engine_design_docs::DesignDocsService>> {
        Some(self.design_docs.clone())
    }

    async fn reap_worker_pane(&self, run_id: &str) {
        // Delegate to the inherent reaper, discarding the outcome — the
        // spawn-completion path already knows the worker came up (it just
        // returned a pid); it calls this purely to kill it.
        let _ = ServerState::release_worker_pane(self, run_id).await;
    }

    fn live_worker_state_registry(&self) -> Option<&LiveWorkerStateRegistry> {
        Some(&self.live_worker_states)
    }

    async fn publish_live_worker_states(&self) {
        self.broadcast_live_worker_states().await;
    }

    async fn note_worker_viewer_attach_failed(&self, run_id: &str) {
        tracing::info!(
            run_id,
            "spawn-time viewer attach failed; scheduling the bounded worker pane re-attach"
        );
        // Give a newly spawned worker a fresh retry budget.
        self.pane.viewer_reattach_retry_attempt.store(0, Ordering::Relaxed);
        self.schedule_worker_viewer_reattach_retry().await;
    }

    fn start_live_status_slot(&self, slot_id: u8, run_id: &str, driver: Arc<dyn AgentDriver>) {
        let Some(arc_self) = self._self_weak.upgrade() else {
            tracing::debug!(slot_id, "start_live_status_slot: ServerState already dropped",);
            return;
        };
        // Hand the slot the engine's utility-model provider rather than a
        // bare key: the provider owns endpoint, model and credential together,
        // and is resolved once at startup for the same reason the key used to
        // be snapshotted here — none of it changes for the worker's lifetime.
        let utility = arc_self.utility_model.clone();
        let broadcaster: Arc<dyn LiveStatusBroadcaster> = arc_self.clone();
        let resolver: Arc<dyn TranscriptPathResolver> = arc_self.clone();
        self.live_status_manager.start_slot(
            slot_id,
            LiveStatusRun::new(run_id, driver),
            utility,
            self.live_worker_states.clone(),
            broadcaster,
            resolver,
        );
    }

    fn prepare_progress_ingress(
        &self,
        run_id: &str,
        driver: Arc<dyn AgentDriver>,
        ingress: boss_engine_driver::ProgressIngress,
    ) -> Result<(), String> {
        let boss_engine_driver::ProgressIngress::AgentJsonlFile(ingress) = ingress else {
            // Recorded, not skipped. Readoption reads this row to decide what
            // to re-establish, and "no row" has to keep meaning "no engine
            // ever armed an ingress here" rather than doubling as "this
            // driver doesn't tail a file".
            if let Err(err) = self.work_db.store_ingress_checkpoint(
                run_id,
                &boss_engine_runtime::agent_jsonl_progress::IngressCheckpoint::NotFileIngress,
            ) {
                tracing::warn!(
                    run_id,
                    %err,
                    "progress ingress: could not record that this run has no file ingress",
                );
            }
            return Ok(());
        };
        let Some(arc_self) = self._self_weak.upgrade() else {
            return Err("ServerState already dropped".to_owned());
        };
        self.agent_jsonl_progress_manager.prepare_run(
            run_id,
            driver,
            ingress,
            worker_events::ServerEventSink(arc_self),
            self.work_db.clone(),
        )
    }

    fn activate_progress_ingress(&self, run_id: &str) {
        self.agent_jsonl_progress_manager.activate_run(run_id);
        self.start_native_control_watch(run_id);
    }

    fn stop_progress_ingress(&self, run_id: &str) {
        self.agent_jsonl_progress_manager.stop_run(run_id);
    }

    async fn reestablish_progress_ingress(
        &self,
        execution: &boss_work_db::WorkExecution,
        driver: Option<Arc<dyn AgentDriver>>,
    ) -> boss_engine_runtime::spawn_flow::IngressReadoption {
        self.readopt_progress_ingress(execution, driver).await
    }

    async fn start_acp_worker(
        &self,
        run_id: &str,
        launch: boss_engine_driver::AcpWorkerLaunch,
        initial_prompt: String,
    ) -> Result<(), String> {
        self.start_acp_worker_session(run_id, launch, initial_prompt).await
    }

    fn draft_pr_mode(&self) -> bool {
        self.settings.is_enabled("default_pr_draft_mode")
    }

    fn non_opus_auto_mode(&self) -> bool {
        self.settings.is_enabled("workers.non_opus_permission_mode")
    }

    fn agent_bazel_config_enabled(&self) -> bool {
        self.feature_flags
            .is_enabled(boss_feature_flags::AGENT_BAZEL_CONFIG_FLAG)
    }
}

#[async_trait]
impl boss_engine_runtime::stale_worker_sweep::StaleWorkerReaper for ServerState {
    /// Route the stale-worker reconcile through the exact teardown
    /// `bossctl agents stop` performs: `release_worker_pane` tears down
    /// the token-verified tmux session, detaches the app viewer, and fires
    /// the `reap_worker_process_tree`
    /// SIGTERM/SIGKILL ladder at the worker's process group, releases the
    /// pool slot, and drops the live-state entry. This is what was
    /// missing — the sweep used to free the pool slot without ever
    /// killing the `claude` process, so a redispatch could re-lease the
    /// still-occupied workspace.
    async fn reap_worker(&self, execution_id: &str) {
        let _ = ServerState::release_worker_pane(self, execution_id).await;
    }

    async fn reap_worker_with_outcome(
        &self,
        execution_id: &str,
    ) -> boss_engine_runtime::stale_worker_sweep::StaleReapCleanupOutcome {
        match ServerState::release_worker_pane(self, execution_id).await {
            PaneReleaseOutcome::Reaped => boss_engine_runtime::stale_worker_sweep::StaleReapCleanupOutcome::Cleaned,
            PaneReleaseOutcome::NoLiveWorker => {
                boss_engine_runtime::stale_worker_sweep::StaleReapCleanupOutcome::Failed {
                    detail: "pane_teardown_unconfirmed".to_owned(),
                }
            }
        }
    }
}

#[async_trait]
impl boss_engine_runtime::transient_recovery::TransientRecoveryReaper for ServerState {
    /// Route transient-recovery's slot handback through the same
    /// confirmed-teardown path every other retire uses. `release_slot`
    /// used to call `release_worker_and_kick` without ever asking the
    /// app to tear the pane down, so the next dispatch claimed a slot
    /// the app still hosted and died `SlotBusy`. Reports the teardown's
    /// outcome: the caller preserves the run's work and returns its cube
    /// lease only on `Reaped`.
    async fn reap_worker(&self, execution_id: &str) -> PaneReleaseOutcome {
        // Resume insertion terminalizes the run only after preservation.
        // Keep an unacknowledged viewer's pool claim during that interval.
        let outcome = self
            .release_worker_pane_with_teardown_policy(execution_id, false, true)
            .await;
        if outcome != PaneReleaseOutcome::Reaped {
            return outcome;
        }
        // A successfully reaped worker may have lost its run-to-slot mapping
        // before teardown. Clear any remaining live-state entry so the pool
        // sweep can hand back its terminal claim.
        if let Some(slot_id) = self.live_worker_states.release_slot_for_run(execution_id) {
            tracing::warn!(
                execution_id,
                slot_id,
                "transient-recovery: release_worker_pane found no slot mapping for this run; \
                 dropped its orphaned live-state entry so pool_claim_sweep can reconcile the \
                 held claim",
            );
        }
        outcome
    }
}

use tmux_teardown::ServerStatePaneReleaser;

/// Optional collaborators tests (and [`server::serve_with_overrides`]) inject
/// instead of production ones when constructing [`ServerState`].
///
/// Bundled so an additive override does not grow a positional argument list
/// or require `#[allow(clippy::too_many_arguments)]`. Production passes
/// [`ServerStateOverrides::default`].
#[derive(Default, bon::Builder)]
#[builder(on(String, into))]
pub struct ServerStateOverrides {
    /// An independent, already initialized fixture database. `None` runs
    /// production database startup at the configured path.
    pub work_db: Option<WorkDb>,
    pub design_docs: Option<Arc<boss_engine_design_docs::DesignDocsService>>,
    pub pr_diff: Option<Arc<boss_engine_pr_diff::PrDiffService>>,
    pub pr_file_contents: Option<Arc<boss_engine_pr_diff::PrFileContentsService>>,
    pub pr_file_source: Option<Arc<dyn boss_engine_pr_diff::PrFileSource>>,
    pub read_admission: Option<Arc<read_admission::ReadAdmission>>,
    pub live_read_admission: Option<Arc<read_admission::ReadAdmission>>,
    /// Fake provider quota cache. `None` uses the production probes.
    pub driver_quota: Option<Arc<boss_engine_driver_quota::QuotaCache>>,
    /// Run-cost capture override; `None` uses `transcript_persist::run_cost_capture_for_app`.
    pub run_cost_capture: Option<Arc<boss_engine_runtime::run_cost::RunCostCapture>>,
    /// Global limiter for on-demand coordinator guidance fetches. `None` uses
    /// `coordinator_guidance::MAX_CONCURRENT_FETCHES` permits.
    pub guidance_fetches: Option<Arc<tokio::sync::Semaphore>>,
    #[builder(skip)]
    pub(in crate::app) org_recheck: Option<Arc<github_auth::OrgRecheck>>,
    /// Fake live-CI probe. `None` uses `CommandMergeProbe`.
    pub merge_probe: Option<Arc<dyn MergeProbe>>,
    /// Fake CI log reader / job retry factory. `None` uses `boss_ci_log_reader::reader_for`.
    #[builder(skip)]
    pub ci_log_reader: Option<ci_jobs::DynamicCiLogReaderFactory>,
    /// Fake Trunk token store. `None` uses `boss_trunk_auth::TrunkTokenStore`.
    #[builder(skip)]
    pub(in crate::app) trunk_token_store: Option<Arc<dyn trunk_auth::TrunkTokenSource>>,
    /// Fake Trunk REST client. `None` builds a production `TrunkClient`.
    pub trunk_client: Option<boss_trunk_client::TrunkClient>,
    /// Fake Direct-merge executor. `None` uses `CommandDirectMergeExecutor`.
    pub direct_merge_executor: Option<Arc<dyn merge_when_ready::DirectMergeExecutor>>,
    /// Fake cube client. `None` uses `CommandCubeClient`. Tests inject
    /// [`boss_engine_runtime::test_support::AlwaysSucceedsCube`] to claim without a real cube.
    pub cube_client: Option<Arc<dyn CubeClient>>,
    /// Fake execution runner. `None` uses `PaneSpawnRunner`. Tests inject
    /// [`boss_engine_runtime::test_support::AlwaysSucceedsRunner`] to skip a real pane.
    pub execution_runner: Option<Arc<dyn ExecutionRunner>>,
    pub host_adapter_provider: Option<Arc<dyn boss_execution_contracts::HostAdapterProvider>>,
    /// Shared worker pid map so a test can register its process as a
    /// worker shell before a subprocess `boss` call is attributed.
    pub worker_registry: Option<WorkerRegistry>,
    /// Fake branch verifier for the completion handler. `None` uses
    /// `CommandBranchVerifier` (shells out to `gh pr view`). Tests inject a
    /// stub here to fail the GitHub head-fetch deterministically.
    pub branch_verifier: Option<Arc<dyn BranchVerifier>>,
    /// Workspace evidence for tests using a temporary directory instead of jj.
    pub workspace_diff_verifier: Option<Arc<dyn boss_engine_completion::WorkspaceDiffVerifier>>,
    /// Test-injected source-packet collector. `None` uses the GitHub-backed
    /// default on the completion handler.
    pub source_packet_collector: Option<boss_engine_completion::review_guide_capture::SourcePacketCollector>,
    /// Fake PR detector. `None` uses `CommandPrDetector` (shells out to `gh`).
    pub pr_detector: Option<Arc<dyn PrDetector>>,
    /// Fake PR lifecycle checker for completion and comment revision handlers. `None` uses the
    /// `gh`-backed default.
    pub pr_state_checker: Option<Arc<dyn boss_work_db::PrStateChecker>>,
    /// Coordinator-reset handoff wait. `None` uses the production timeout.
    pub coordinator_handoff_timeout: Option<std::time::Duration>,
    pub coordinator_handoff_delivery: Option<Arc<dyn boss_engine_runtime::coordinator_tmux::inbox::HandoffDelivery>>,
    /// Chat backend delivery timeout override for tests. `None` uses `DELIVERY_TIMEOUT`.
    pub coordinator_chat_delivery_timeout: Option<std::time::Duration>,
    /// Tmux handle used for worker tmux operations (boot-time adoption,
    /// teardown, live inspection). `None` resolves the system `tmux` binary.
    pub tmux: Option<boss_tmux::Tmux>,
    /// Tmux handle used for every coordinator lifecycle path (app-registration
    /// attach, supervisor, UI-confirmed reset). `None` resolves the preflighted
    /// executable.
    pub coordinator_tmux: Option<boss_tmux::Tmux>,
    /// Prepared coordinator session directory. `None` uses the production
    /// directory under Application Support.
    pub coordinator_working_directory: Option<PathBuf>,
    pub coordinator_usage_recorder: Option<Arc<boss_engine_runtime::coordinator_usage::CoordinatorUsageRecorder>>,
    /// Skip hub binding and its startup guard, for a test that rebuilds a server
    /// over spoke hosts without hub configuration. Injecting a database alone does not.
    #[builder(default)]
    pub skip_hub_installation: bool,
    /// Stable-bin-dir candidate for spawn-time `boss-event` resolution.
    /// Production passes the state-root `bin`; fixture engines pass `None`
    /// so workers resolve the checkout's build instead of the installed
    /// engine's shim under the inherited `$HOME`. `None` in tests.
    pub boss_event_stable_bin_dir: Option<PathBuf>,
    /// Fake utility-model provider. `None` uses `cfg.utility_model()`.
    pub utility_model: Option<Arc<dyn boss_engine_utility_model::UtilityModel>>,
    /// Test override for the `claude` executable invoked by short propose-agent runs.
    pub propose_agent_program: Option<PathBuf>,
    /// Local flag and experiment registries for tests that must not borrow
    /// production entries as fixtures. `None` uses the compiled-in registries.
    pub feature_flag_registries: Option<(
        Vec<boss_feature_flags::FeatureFlagSpec>,
        Vec<boss_feature_flags::ExperimentSpec>,
    )>,
    /// Fake capture router. `None` constructs from the installed endpoint
    /// manifest and trust bundle under the state root, or reports not-configured.
    #[builder(skip)]
    capture_runtime: Option<Arc<dyn capture::CaptureRuntime>>,
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct ServerState {
    #[builder(default = Arc::new(read_admission::ReadAdmission::default()))]
    read_admission: Arc<read_admission::ReadAdmission>,
    #[builder(default = Arc::new(read_admission::ReadAdmission::live()))]
    live_read_admission: Arc<read_admission::ReadAdmission>,

    work_db: Arc<WorkDb>,
    /// Shared hub stream manager handle. `None` when the hub listener is
    /// inert (listen/credentials/TLS not all configured, or a fixture
    /// refused production identity). No host adapter routes dispatch
    /// through it.
    #[builder(default)]
    hub_stream: StdMutex<Option<boss_engine_runtime::hub::HubStream>>,
    /// Where each spoke-supervised worker is in its turn. A spoke run has no
    /// local slot, so the slot's live activity cannot say whether it is parked.
    /// Filled by hook events the hub projects from a spoke's journal (see
    /// `spoke_projection`) as they take the ordinary worker-event fan-out.
    #[builder(default)]
    spoke_turns: spoke_probes::SpokeTurns,
    execution_coordinator: Arc<ExecutionCoordinator>,
    completion_handler: Arc<WorkerCompletionHandler>,
    /// Direct handle to the cube client, used by control verbs that
    /// don't otherwise go through the execution coordinator (e.g.
    /// `WorkspacePoolSummary`).
    cube_client: Arc<dyn CubeClient>,
    /// Shared event publisher. The execution coordinator and
    /// completion handler each hold their own `Arc` clones; this
    /// field exists so background tasks spawned out of `Self::new`
    /// (the merge poller, etc.) can publish work-item invalidations
    /// without standing up a second broker.
    publisher: Arc<dyn ExecutionPublisher>,
    /// Live-CI probe shared by the `MarkCiRemediationNoop` and
    /// `MarkCiRemediationSucceededViaRebase` validation gates (postmortem,
    /// PR spinyfin/mono#2023). Both handlers read this
    /// instead of constructing their own `CommandMergeProbe`, so tests can
    /// inject a fake and exercise the green/pending/red classification
    /// without shelling out to `gh`. Defaults to `CommandMergeProbe::new()`
    /// in production (see [`Self::new_arc_with_credentials`]).
    merge_probe: Arc<dyn MergeProbe>,
    /// Shared PR-head observations for worker request handlers and the merge poller.
    ci_observations: boss_observation_contracts::ci_observations::CiObservations,
    /// Provider log reader / per-job retry factory for `ReadCiJobLog` and `RetryCiJob`.
    #[builder(default = ci_jobs::default_ci_log_reader_factory())]
    ci_log_reader: ci_jobs::DynamicCiLogReaderFactory,
    /// Engine-wide bound on `boss pr status --refresh` live probes — see
    /// [`pr_status::PrStatusRefreshBudget`]. Defaults to an empty (fresh)
    /// window via `#[builder(default)]`; not threaded through the
    /// `ServerState::builder()` call site.
    #[builder(default)]
    pr_status_refresh_budget: pr_status::PrStatusRefreshBudget,
    /// Executes the Direct merge-mechanism side effect (`gh pr merge --auto
    /// --squash`) for `handle_merge_when_ready`'s `MergeMechanism::Direct`
    /// branch. Defaults to `CommandDirectMergeExecutor` in production (see
    /// [`Self::new_arc_with_credentials`]); tests inject a fake
    /// so exercising the Direct routing decision never shells out to a real
    /// `gh` process.
    direct_merge_executor: Arc<dyn merge_when_ready::DirectMergeExecutor>,
    /// Shared dispatch-event sink. The execution coordinator emits
    /// the per-stage events into this sink during dispatch; the
    /// `UpdateWorkItem` handler emits a `StatusTransition` event
    /// before dispatch even gets a chance to fire, which is the
    /// only signal we have when the auto-dispatch gate decides to
    /// skip (the "I dragged it and nothing happened" symptom).
    dispatch_events: Arc<dyn boss_dispatch_events::DispatchEventSink>,
    /// Root path the dispatch-event sink writes under. Surfaced on
    /// `ServerState` so the stage-stalled detector (spawned out of
    /// `serve`) can run [`boss_dispatch_reader::pending_stalls`]
    /// against the same files the sink populates.
    dispatch_event_root: PathBuf,
    topic_broker: Arc<TopicBroker>,
    /// In-process typed event bus (design:
    /// `tools/boss/docs/designs/engine-event-bus-event-driven-reconcilers-via-an-in-process-message-queue.md`).
    /// The events-socket accept loop publishes the hook-observable
    /// transitions onto it. The merge poller subscribes to the
    /// `PrReconcileRequested{pr_url}` topic here as the keyed companion to
    /// the broad `pr_reconciler_kick` sweep; `orphan_sweep::spawn_event_subscriber`
    /// is another subscriber, wired in `app::server::serve`. The envelope-watch
    /// timer subscriber consumes the `Timer` topic fed by `timer_wheel` below —
    /// every producer and consumer shares this exact instance instead of
    /// each standing up a private bus nothing else can reach.
    #[builder(default = Arc::new(EventBus::new()))]
    event_bus: Arc<EventBus>,
    worker_registry: WorkerRegistry,
    /// Active engine-local short propose-agent runs (`finding-decision`, etc.).
    #[builder(default)]
    propose_runs: boss_engine_propose_agent::ProposeRunRegistry,
    /// Live frontend Unix socket path once bound by `serve`, or `None` in
    /// in-process test servers (which bind a run-scoped socket on demand).
    #[builder(default)]
    frontend_socket_path: StdMutex<Option<PathBuf>>,
    /// Optional test override for the `claude` executable used by short propose-agent runs.
    propose_agent_program: Option<PathBuf>,
    /// Live runtime state per allocated worker slot. Updated as hook
    /// events arrive on the events socket; surfaced to bossctl/UI via
    /// `ListWorkerLiveStates` and pushed on the
    /// `worker.live_states` topic whenever any slot changes.
    live_worker_states: Arc<LiveWorkerStateRegistry>,
    /// Operator-placed holds (`bossctl agents hold`/`release-hold`) that
    /// exempt a live run from the idle-park and auto-reap sweeps. Shared
    /// with the completion handler (idle-park) and the stale-worker sweep
    /// (auto-reap) so both consult the same holds. See
    /// [`boss_engine_completion::hold_registry`].
    #[builder(default)]
    hold_registry: Arc<boss_engine_completion::hold_registry::HoldRegistry>,
    /// Worker-declared waits (`boss propose wait`) that hold the produce-a-PR
    /// nudge ladder until expiry. Shared with the completion handler so Stop
    /// and the recurring recheck consult the same grants. See
    /// [`boss_engine_completion::wait_registry`].
    #[builder(default)]
    wait_registry: Arc<boss_engine_completion::wait_registry::WaitRegistry>,
    /// Newest accepted hook, including connections not yet dispatched.
    #[builder(default)]
    accepted_hook_seq: Arc<AtomicU64>,
    /// In-flight completion-teardown marks, shared with the completion
    /// handler so [`boss_engine_runtime::terminal_work_sweep`] (wired in
    /// `app::server::serve`) never reclaims a pane whose own teardown is
    /// still running. See [`boss_engine_completion::teardown_registry`].
    #[builder(default)]
    teardown_registry: Arc<boss_engine_completion::teardown_registry::TeardownRegistry>,
    /// Cross-work-item spawn-capability circuit breaker. Fed by the periodic
    /// [`boss_engine_runtime::spawn_ack_sweep`]; when too many DISTINCT work items fail to
    /// spawn a shell in a short window it pauses dispatch and raises one loud
    /// attention item. Shared with the sweep loop (wired in
    /// `app::server::serve`). See [`boss_engine_runtime::spawn_health`].
    spawn_health: Arc<boss_engine_runtime::spawn_health::SpawnHealthTracker>,
    /// Per-driver provider quota readings and re-probe policy. App reads are
    /// lazy; a kill-switched 15-minute background sampler probes token-free
    /// drivers. Probes are short-lived child processes or HTTPS requests owned
    /// by the cache and never allocate worker slots or execution rows.
    driver_quota: Arc<boss_engine_driver_quota::QuotaCache>,
    /// Progression's launch backoff, published by the progression sweep.
    #[builder(default = boss_engine_runtime::progression_sweep::launch_backoff_signal())]
    progression_launch_backoff: Arc<boss_engine_runtime::progression_sweep::LaunchBackoffSignal>,
    /// Set by the merge poller while its full detection passes are being
    /// abandoned at their time budget; cleared by the next pass that finishes.
    #[builder(default = boss_engine_merge_poller::detection_stall_signal())]
    merge_detection_stall: Arc<boss_engine_merge_poller::DetectionStallSignal>,
    /// Set by the merge poller while CI checks are not moving across open PRs
    /// (gated by `ci_stall_detection`); cleared when any check moves or the flag turns off.
    #[builder(default = boss_engine_merge_poller::ci_stall_signal())]
    ci_stall: Arc<boss_engine_merge_poller::CiStallSignal>,
    /// Tails live Bedrock workers' HTTP 429 telemetry for the retry banner and
    /// the `driver_throttling_storm` condition (gated by `bedrock_throttle_telemetry`).
    #[builder(default)]
    bedrock_throttle: Arc<boss_bedrock_throttle::BedrockThrottleMonitor>,
    /// Deny-by-default runs whose last approval prompt has not closed.
    #[builder(default)]
    outstanding_approval_prompts: StdMutex<HashMap<String, approval_prompt::RunApprovalWatch>>,
    /// What the startup pass that retries pre-start-failed review guides
    /// did. Set once the background recovery task finishes; empty until then.
    #[builder(default)]
    review_guide_reenqueue: Arc<std::sync::RwLock<Option<boss_work_db::ReviewGuideReenqueueReport>>>,
    /// Completed post-bind startup ledger (frontend socket bind through
    /// accept-loop start). Empty until that phase finishes in this process.
    #[builder(default)]
    post_bind_startup: Arc<std::sync::RwLock<Option<boss_protocol::StartupTimingLedger>>>,
    /// Live background-heal ledger, measured from spawn through gate lift.
    #[builder(default)]
    background_startup: Arc<std::sync::RwLock<Option<boss_engine_runtime::startup_timing::StartupTimeline>>>,
    /// Coordinator session lifecycle, chat, handoff, and usage state.
    #[builder(default)]
    coordinator: CoordinatorState,
    /// Worker pane, viewer, pane-delivery, and probe state.
    #[builder(default)]
    pane: PaneState,
    tmux: TmuxState,
    /// Background-coordinator trust roots, completion staging caches, queued-dispatch
    /// refresh machinery, and id counters.
    #[builder(default)]
    background: BackgroundState,
    /// Queued-card dispatch order last pushed in a live-worker board snapshot,
    /// so a ready-queue change re-pushes the board only when the order moved.
    #[builder(default)]
    published_queued_dispatch: StdMutex<std::collections::BTreeMap<String, boss_protocol::QueuedDispatch>>,
    /// Per-slot trigger fan-in for the live-status summarizer. Started
    /// when `spawn_flow` calls `start_live_status_slot`; torn down
    /// in `release_worker_pane`.
    live_status_manager: Arc<LiveStatusManager>,
    /// Test-only override for Grok's pre-reap `turn_completed` settle window.
    /// Production leaves this `None` and uses `GROK_TEARDOWN_SETTLE_WINDOW`.
    #[cfg(any(test, feature = "test-support"))]
    #[builder(default)]
    grok_teardown_settle_window_override: std::sync::Mutex<Option<Duration>>,
    /// Test-only separate budget for Grok's `spawn_blocking` driver lookup.
    /// When set, lookup runs under this budget and the settle window starts
    /// after lookup completes so short-window tests do not race `spawn_blocking`.
    /// Production leaves this uncompiled and uses a single deadline covering
    /// lookup, poll, interrupt, and ingest.
    #[cfg(any(test, feature = "test-support"))]
    #[builder(default)]
    grok_teardown_lookup_budget_override: std::sync::Mutex<Option<Duration>>,
    /// Test-only separate budget for Grok's initial transcript poll.
    /// When set, the first poll runs under this budget and the short settle
    /// window starts after the first poll completes.
    #[cfg(any(test, feature = "test-support"))]
    #[builder(default)]
    grok_teardown_first_poll_budget_override: std::sync::Mutex<Option<Duration>>,
    /// Test-only handshake so Grok driver lookup can be paused deterministically.
    #[cfg(any(test, feature = "test-support"))]
    #[builder(default)]
    grok_lookup_gate: std::sync::Mutex<Option<(std::sync::mpsc::SyncSender<()>, std::sync::mpsc::Receiver<()>)>>,
    /// Test-only handshake so Grok's initial transcript poll can be paused deterministically.
    #[cfg(any(test, feature = "test-support"))]
    #[builder(default)]
    grok_first_poll_gate: std::sync::Mutex<Option<(std::sync::mpsc::SyncSender<()>, std::sync::mpsc::Receiver<()>)>>,
    /// Test-only diagnostic snapshot of the most recent Grok pre-reap settle.
    #[cfg(any(test, feature = "test-support"))]
    #[builder(default)]
    grok_teardown_settle_diag: std::sync::Mutex<Option<tmux_teardown::GrokTeardownSettleDiag>>,
    /// Test-only handshake so Grok ingest can be stalled after driver lookup.
    /// `started` fires when the detached ingest task begins; ingest then waits
    /// on `proceed` so the test can take an exclusive DB lock first.
    #[cfg(any(test, feature = "test-support"))]
    #[builder(default)]
    grok_ingest_gate: std::sync::Mutex<Option<(std::sync::mpsc::SyncSender<()>, std::sync::mpsc::Receiver<()>)>>,
    /// One prepared/active run-correlated JSONL file source per execution.
    /// Prepared before Ghostty launch, activated after live-slot
    /// registration, and cancelled through `release_worker_pane`.
    #[builder(default = Arc::new(AgentJsonlProgressManager::new()))]
    agent_jsonl_progress_manager: Arc<AgentJsonlProgressManager>,
    /// Live ACP worker controllers, keyed by execution id. Populated at
    /// spawn/readoption for drivers whose control verbs are ACP-native.
    #[builder(default)]
    acp_workers: acp_workers::AcpWorkerRegistry,
    /// Engine-wide counters for the hook-event dispatcher. Surfaced
    /// by the `bossctl live-status debug` verb so an operator can
    /// see at a glance whether hooks are arriving, whether their
    /// payloads carry `transcript_path`, and whether the persist
    /// call into `work_runs` succeeded. Added as the visibility
    /// surface that PR #366 did not have — without it, a stalled
    /// pipeline looked indistinguishable from a healthy one.
    dispatcher_stats: Arc<DispatcherStats>,
    /// Per-run in-memory `transcript_path` cache. The dispatcher
    /// populates this whenever a hook payload carries the field and
    /// uses it as a fallback whenever a subsequent hook for the same
    /// run lacks the field. See [`TranscriptPathCache`] for why this
    /// is the structural fix for the 2026-05-12 incident.
    transcript_path_cache: Arc<TranscriptPathCache>,
    #[builder(default = Arc::new(boss_engine_completion::agy_background_task::BackgroundTaskScanCache::new()))]
    agy_background_tasks: Arc<boss_engine_completion::agy_background_task::BackgroundTaskScanCache>,
    /// Shared by periodic and on-demand liveness reconciliation.
    #[builder(default)]
    hung_workers: std::sync::Mutex<broadcasts::HungWorkerSnapshot>,
    /// Per-run hung-wait probe episode state (in-flight/delivered dedup,
    /// retry backoff after failed delivery, and bounded escalation).
    #[builder(default)]
    hung_probe_states: std::sync::Mutex<HashMap<String, hung_wait_probe::HungProbeEpisodeState>>,
    /// Incremental transcript tails and cumulative raw usage per execution.
    /// The dispatcher snapshots these counters to `work_runs` before any
    /// completion gate, preserving spend for runs that become orphaned.
    run_cost_capture: Arc<boss_engine_runtime::run_cost::RunCostCapture>,
    /// Reads product markdown trees and documents from GitHub for the
    /// Designs tab. Holds the HEAD-validated per-repo listing cache and
    /// the revalidating body cache, so it lives on `ServerState`
    /// (process lifetime) rather than being constructed per request.
    design_docs: Arc<boss_engine_design_docs::DesignDocsService>,
    /// Bounded in-memory cached PR diff fetcher backed by GitHub.
    pr_diff: Arc<boss_engine_pr_diff::PrDiffService>,
    /// Paged reads of pull request files for the background coordinator, with
    /// a record of which pages its current turn has been given.
    pr_files: Arc<boss_engine_pr_diff::PrFileReader>,
    pr_file_contents: Arc<boss_engine_pr_diff::PrFileContentsService>,
    /// In-flight auto-retry ladders for design-doc revalidation, keyed
    /// by `(repo, path, ref)`. One ladder per triple — a later open or
    /// Retry restarts the existing schedule instead of stacking another.
    #[builder(default)]
    design_doc_revalidation: Arc<design_docs::RevalidationRegistry>,
    /// Bounds concurrent on-demand coordinator guidance fetches across all
    /// connections.
    #[builder(default = Arc::new(tokio::sync::Semaphore::new(coordinator_guidance::MAX_CONCURRENT_FETCHES)))]
    guidance_fetches: Arc<tokio::sync::Semaphore>,
    /// Serializes and coalesces all org/SSO probes.
    #[builder(default)]
    org_recheck: Arc<github_auth::OrgRecheck>,
    /// Per-execution deny counter for the editorial PreToolUse loop guard
    /// (design R3). State is in-memory only; a restart resets it to zero,
    /// which is the safe direction (worst case a worker gets three fresh
    /// denies rather than an indefinite block).
    editorial_deny_tracker: Arc<boss_engine_runtime::editorial_hook::DenyTracker>,
    /// Execution ids that have already logged the post-hoc-interception
    /// loss-of-guards `warn!` (unregistered driver slug, or a registered
    /// driver on the `AbsenceDisposition::Degrade` path). A long-running
    /// worker on a hookless driver fires `PostToolUse` once per tool call —
    /// without this, every one of those calls would repeat the identical
    /// warning. First occurrence per execution stays a `warn!`; the rest
    /// downgrade to `debug!`. In-memory only; a restart re-warns once, which
    /// is the safe direction.
    #[builder(default)]
    post_hoc_interception_warned: StdMutex<std::collections::HashSet<String>>,
    /// Native boundaries waiting for the final transcript row to flush.
    #[builder(default)]
    deferred_native_boundaries: StdMutex<HashMap<String, (u64, boss_engine_runtime::events_socket::IncomingHookEvent)>>,
    /// Runs with an active `start_native_control_watch` loop.
    #[builder(default)]
    native_control_watches: StdMutex<std::collections::HashSet<String>>,
    /// Snapshot of the Anthropic API key captured at engine startup.
    /// Reported (as a presence bit only) by the health verb and the
    /// live-status debug verb. The engine's own inference calls no longer
    /// read it directly — they go through [`Self::utility_model`], which is
    /// seeded from this same snapshot.
    anthropic_api_key: Option<String>,
    /// Why the cube command could not be resolved at startup, if it could not.
    /// Reported by the health verb as `cube_unresolved`.
    #[builder(default)]
    cube_resolution_error: Arc<std::sync::RwLock<Option<String>>>,
    /// Where the engine's *own* short inference calls — live status, pane
    /// title, attentions backstop, comment intent, Planner — get their
    /// endpoint, model and credential.
    ///
    /// An orthogonal axis to any work item's driver, configured independently
    /// (`BOSS_UTILITY_MODEL_PROVIDER`): a work item dispatched on a non-Claude
    /// driver still gets its live status summarised by whatever this points
    /// at. See `boss_engine_utility_model`'s crate docs.
    utility_model: Arc<dyn boss_engine_utility_model::UtilityModel>,
    /// Live pool sizes clamped at engine startup. Pushed to the macOS
    /// app as `EnginePoolConfig` on every `RegisterAppSession` so the
    /// app's `WorkersWorkspaceModel` slot ranges always mirror the
    /// engine's actual allocation limits, not independently-maintained
    /// constants that drift when pool sizes change.
    worker_pool_size: u8,
    automation_pool_size: u8,
    review_pool_size: u8,
    /// Shared verdict from the `syspolicyd` CPU monitor. The sampler loop
    /// (spawned in `serve`) writes it; [`build_engine_health_report`]
    /// reads it to raise a banner when the daemon wedges and stalls all
    /// builds. See [`boss_engine_runtime::syspolicyd_monitor`].
    syspolicyd_health: Arc<boss_engine_runtime::syspolicyd_monitor::SyspolicydHealth>,
    /// Millisecond epoch timestamp captured once at engine construction.
    /// [`Self::allocate_session_id`] mints ids as `session-<boot_id>-<n>`
    /// so restarting the engine — which always resets `next_session_id`
    /// back to 1 — cannot reproduce a prior boot's session ids; two
    /// restarts landing in the same millisecond is the only remaining
    /// collision window, which the join key does not need to rule out.
    /// Defaults to `SystemTime::now()` so tests that build a `ServerState`
    /// without setting it still get a real (non-zero) boot id.
    #[builder(default = boot_id_millis())]
    boot_id: u64,
    work_revision: Arc<AtomicU64>,
    #[builder(default)]
    work_tree_loads: work_tree_loads::WorkTreeLoads,
    /// In-memory projection of the database inputs a live-worker board
    /// snapshot needs. Invalidated by the shared write connection's row
    /// observer; see `live_worker_board_projection`.
    #[builder(default)]
    live_worker_board_projection: live_worker_board_projection::LiveWorkerBoardProjection,
    /// Pid of the process the engine trusts as the macOS app — must
    /// match a session's `peer_pid` for `RegisterAppSession` to
    /// succeed. `None` only in tests; production seeds this from
    /// `BOSS_APP_PID` at startup.
    ///
    /// Interior-mutable because the app can restart against a surviving
    /// engine (same-version relaunch — the engine correctly stays up).
    /// The relaunched app has a new pid, so the trust root must be
    /// re-pinned to it on re-registration; otherwise the stale pid
    /// rejects every `RegisterAppSession` and engine→app RPCs
    /// (`AttachWorkerPane`, reveal) die. See `register_app_session`'s
    /// caller and `current_app_pid`/`set_app_pid`.
    app_pid: StdMutex<Option<libc::pid_t>>,
    /// Pid of the engine-owned coordinator tmux pane. Used as the second
    /// trust root: a peer whose process tree
    /// includes this pid as an ancestor is treated as the Boss tier
    /// for RPC authorization.
    boss_pid: StdMutex<Option<libc::pid_t>>,
    /// Run ids whose terminal-execution contradiction is currently being
    /// resolved (see
    /// [`crate::app::worker_events::converge_terminal_execution_contradiction`]).
    ///
    /// Convergence runs off the hook fan-out, and a worker the engine has lost
    /// track of keeps hooking at its normal rate — several events a second
    /// during a busy turn. Without this latch each one would start its own
    /// resolution, so a single stranded worker would fire a burst of
    /// `ListHostedPanes` round-trips at the app and race a burst of writes
    /// against the same execution row. One resolution per run at a time is all
    /// that is ever useful: it either re-adopts (after which the run is no
    /// longer terminal and no further hook reaches this path) or reaps (after
    /// which the hooks stop).
    #[builder(default)]
    converging_terminal_runs: StdMutex<HashSet<String>>,
    /// Currently-registered app session, if any. Engine→app requests
    /// are routed only to this session.
    app_session: Arc<Mutex<Option<AppSessionHandle>>>,
    /// Last product-chooser selection the registered app reported, with
    /// the session that reported it. In-memory only and cleared whenever
    /// the app session changes: a selection is a fact about a *running*
    /// UI, so outliving that UI would turn `GetSelectedProduct` into the
    /// confidently-wrong answer it exists to prevent. A restarted engine
    /// relearns it from the app's reconnect report instead of persisting
    /// it. See [`selected_product`].
    #[builder(default)]
    selected_product: StdMutex<Option<selected_product::SelectedProductReport>>,
    /// The usage tree last built for paged Token Usage reads.
    #[builder(default)]
    usage_page_cache: boss_usage_report::UsagePageCache,
    #[builder(default = StdMutex::new(Arc::new(boss_engine_coordinator_chat::DefaultConversationRedactor::new())))]
    conversation_redactor: StdMutex<Arc<dyn boss_engine_coordinator_chat::ConversationRedactor>>,
    /// Liveness signal for the engine→app push channel. Tracks the
    /// consecutive-send-failure streak so a wedged/saturated outbound
    /// queue surfaces as a single engine-health issue instead of only
    /// per-call `Send(Timeout)` WARNs. See [`AppChannelHealth`].
    #[builder(default)]
    app_channel_health: Arc<AppChannelHealth>,
    /// Append-only JSONL log of every engine↔app IPC exchange. Each
    /// `send_to_app` call appends an `engine→app` record; each
    /// `deliver_app_response` call appends an `app→engine` record.
    /// Backed by a background task so log writes never block the hot
    /// path. Files rotate daily under `<state-root>/ipc/`.
    ipc_logger: IpcLogger,
    /// Weak self-reference produced by `Arc::new_cyclic`. Kept so
    /// late-bound consumers (the pane-spawn runner) can resolve back
    /// to the live `Arc<ServerState>` without an outer allocation.
    _self_weak: Weak<ServerState>,
    /// Toggleable feature flags for optional/risk-bearing engine
    /// behaviours (incident 001 AI #5). Loaded from
    /// `~/Library/Application Support/Boss/feature-flags.toml` at
    /// boot, mutated by `SetFeatureFlag` RPC, consulted by callers
    /// via `is_enabled(...)`. See `boss_feature_flags`.
    feature_flags: Arc<boss_feature_flags::FeatureFlagsStore>,
    /// Unix epoch seconds when `github_api_traffic` entered the paused (`false`)
    /// state; `0` while traffic is allowed.
    #[builder(default)]
    github_traffic_paused_since_epoch_s: std::sync::atomic::AtomicI64,
    /// Registry of capability IDs present in the current running
    /// build. Populated by `RegisterCapabilities` RPC when the macOS
    /// app connects, and by engine-side startup for engine-built
    /// features. Consulted by `snapshot_all` to populate
    /// `capability_present` on every `FeatureFlagSnapshot`.
    capability_registry: Arc<boss_feature_flags::CapabilityRegistry>,
    /// PR-state checker consulted by `handle_comments_revise_doc` to pick
    /// a same-PR revision vs. a chore. `GhPrStateChecker` in production;
    /// tests inject a fake through [`ServerStateOverrides`].
    pr_state_checker: Arc<dyn boss_work_db::PrStateChecker>,
    /// Per-installation settings (e.g. default_pr_draft_mode). Loaded
    /// from `~/Library/Application Support/Boss/settings.toml` at boot,
    /// mutated by `SetSetting` RPC, consulted by the spawn flow to
    /// inject worker directives. See `boss_engine_runtime::settings`.
    settings: Arc<boss_engine_runtime::settings::SettingsStore>,
    /// Engine-wide counter / gauge registry. Plumbed as an
    /// `Arc<Registry>` per the framework design's recommendation
    /// against globals (see
    /// `tools/boss/docs/designs/engine-counter-metrics-framework.md`
    /// §"Risks / open questions" item 7) — every call site that
    /// increments a counter takes a `&Registry`, which keeps
    /// counter state isolated per `ServerState` instance and
    /// makes unit tests cheap.
    metrics: Arc<boss_metrics::Registry>,
    /// Content-addressed store for screenshot evidence kept for a worker's
    /// own verification and for an operator inspecting a run locally,
    /// rooted at `<state_root>/attachments`. Under the state root rather
    /// than a workspace because a cube workspace is released and recycled
    /// while the evidence has to outlive the run that produced it.
    attachment_store: boss_engine_attachments::AttachmentStore,
    /// Worker-facing remote screenshot capture. Routes through the portable
    /// capture client when the endpoint manifest and trust bundle are
    /// installed; otherwise every new admission is `not_configured`.
    capture: Arc<capture::CaptureService>,
    /// Port the evidence HTTP surface actually bound, set by
    /// [`boss_engine_runtime::attachment_server`] once the listener is up.
    ///
    /// A `OnceLock` rather than a config value on purpose: a URL is minted
    /// only after a successful bind, so a second engine (a `--socket-path`
    /// test fixture, say) that loses the race for the port never hands a
    /// worker a link served by a *different* engine's gallery.
    #[builder(default)]
    evidence_port: Arc<std::sync::OnceLock<u16>>,
    /// Registry of external-tracker backends. Holds the `GitHubTracker`
    /// at startup; future backends (Jira, Linear) are registered the
    /// same way. Shared between the periodic spawn loop and the
    /// on-demand `SyncProductExternalTracker` handler.
    tracker_registry: Arc<boss_engine_runtime::external_tracker::TrackerRegistry>,
    /// Single per-host (github.com) GitHub OAuth device-flow controller.
    /// Owns the auth state machine, the poll loop, and keychain persistence.
    /// The `GitHubAuthStart/Cancel/Disconnect/Status` handlers drive it; a
    /// forwarder task spawned in `serve` watches its state and pushes
    /// [`FrontendEvent::GitHubAuthState`] on [`TOPIC_GITHUB_AUTH`] plus runs
    /// the org/SSO probe. See the OAuth device-flow design (§3, §4, §7).
    github_auth: Arc<GitHubAuthController>,
    /// Stores/reads the Trunk org API token (env override or OS keychain).
    /// Backs the `TrunkSetToken`/`TrunkStatus` RPC handlers
    /// (`boss engine trunk set-token` / `boss engine trunk status`). See
    /// the Trunk merge-queue integration design's "Auth" section.
    trunk_token_store: Arc<dyn trunk_auth::TrunkTokenSource>,
    /// Typed client for Trunk's merge-queue REST API, built from the same
    /// org API token as `trunk_token_store` (env override or OS keychain).
    /// `handle_merge_when_ready` uses it to `submitPullRequest` for a
    /// `trunk_queue`-mechanism product. Cheap to clone — see
    /// `boss_trunk_client::TrunkClient`'s doc comment. See the Trunk
    /// merge-queue integration design's "The merge verb" section.
    trunk_client: boss_trunk_client::TrunkClient,
    /// Resolves credentials for external-tracker sync. Uses
    /// `KeychainOAuthResolver` in production so a stored OAuth token
    /// takes precedence over ambient `gh` auth.
    tracker_credential_resolver: Arc<dyn boss_engine_runtime::external_tracker::credentials::TrackerCredentialResolver>,
    /// Shared kick signal for the merge-poller loop. The macOS app
    /// fires [`FrontendRequest::KickPrReconcilers`] on window
    /// activation; the handler calls `notify_one()` here so the
    /// poller's next wait arm resolves immediately (subject to the
    /// 15 s engine-side quiesce window). `None` only between
    /// `new_arc` return and the first `spawn_merge_poller` call in
    /// `serve` — that window is < 1 ms in production.
    pr_reconciler_kick: Arc<Notify>,
    /// The merge poller's host: conflict remediation (behind its bounded
    /// background queue and per-PR cooldown), design-doc pointer upkeep and
    /// project population. Built once here and handed to the poller loop in
    /// `serve`, so work the un-park reconciliation routes into conflict
    /// resolution shares the poller's queue instead of opening a second one.
    sweep_host: Arc<boss_engine_runtime::merge_poller_adapters::CoreSweepHost>,
    /// Runs the background steps of the un-park reconciliation (see
    /// `boss_engine_runtime::unpark_reconcile`). One per engine, so two
    /// un-parks never run their GitHub steps at the same time.
    unpark_reconciler: Arc<boss_engine_runtime::unpark_reconcile::UnparkReconciler>,
    /// The engine's `max_review_cycles`, which the un-park reconciliation's AI
    /// review step honours.
    max_review_cycles: usize,
    /// Secret token written to the control-token file at startup. A
    /// frontend `Shutdown { token }` RPC must match this value to
    /// trigger graceful exit. `None` only in tests / in-process
    /// `serve` calls that didn't ask for a control token — those
    /// callers can't shut the engine down over the wire (they always
    /// have direct ownership of the runtime handle and can drop it).
    control_token: Option<Arc<String>>,
    /// Notified by the `Shutdown` RPC handler after a successful token
    /// match. The accept loop in `serve` selects on this alongside the
    /// SIGTERM-style shutdown signal and exits the same graceful path
    /// when either fires.
    shutdown_trigger: Arc<Notify>,
    /// The shared timer-wheel feeding `event_bus`'s `Timer` topic. Unlike
    /// `EventBus::new`, `TimerWheel::spawn` spawns its background delivery
    /// task, which requires a live Tokio runtime — many unit tests
    /// construct `ServerState` outside one. So this starts empty and `serve`
    /// initializes it (via `get_or_init`) once the runtime is confirmed
    /// live, right before spawning the first consumer that needs it. Tests
    /// that never call `serve` never touch this and so never spawn the
    /// wheel's background task.
    #[builder(default)]
    timer_wheel: std::sync::OnceLock<Arc<TimerWheel>>,
    /// Last published quota-routing fingerprint, so health and traffic-split
    /// snapshots are pushed only when the displayed view changes.
    #[builder(default)]
    driver_availability: driver_availability::PublishedAvailability,
    #[builder(default)]
    condition_since_tracker: conditions::ConditionSinceTracker,
}

impl ServerState {
    /// The engine socket the coordinator session must export as
    /// `BOSS_SOCKET_PATH`: `Some` only for a non-production engine.
    fn coordinator_engine_socket(&self) -> Option<&Path> {
        self.coordinator.engine_socket()
    }

    fn resolve_tmux(&self) -> anyhow::Result<boss_tmux::Tmux> {
        self.tmux.resolve_tmux()
    }

    fn tmux_from_program(&self, program: PathBuf) -> anyhow::Result<boss_tmux::Tmux> {
        self.tmux
            .tmux_from_program(program, self.coordinator.tmux_override.clone())
    }

    /// The prepared coordinator session directory: the test override, else the
    /// fixture directory beside a non-production engine's state (created if
    /// missing so an engine-only fixture can still start a coordinator), else
    /// the production directory under Application Support.
    fn coordinator_session_directory(&self) -> anyhow::Result<PathBuf> {
        self.coordinator.session_directory()
    }

    /// The directory [`Self::coordinator_session_directory`] resolves to,
    /// without creating anything. Read paths (usage capture) use this so they
    /// can never disagree with the directory the coordinator was launched in.
    fn resolved_coordinator_session_directory(&self) -> anyhow::Result<PathBuf> {
        self.coordinator.resolved_session_directory()
    }

    /// Resolve the tmux handle for a run recorded with `server_label`:
    /// `socket_tmux` itself, unless the label is the pre-move
    /// [`boss_tmux::SERVER_LABEL`], in which case a `-L boss` handle from the
    /// same executable and runner. Shared by teardown, pane delivery, and
    /// [`boss_engine_runtime::stale_worker_sweep::TmuxWorkerTerminalInspector::tmux_for_run`].
    /// An empty/unset label resolves to `socket_tmux`.
    fn tmux_for_run(&self, socket_tmux: &boss_tmux::Tmux, server_label: &str) -> anyhow::Result<boss_tmux::Tmux> {
        if server_label == boss_tmux::SERVER_LABEL {
            boss_tmux::Tmux::for_legacy_label_server_with_runner(
                socket_tmux.program().to_path_buf(),
                socket_tmux.runner(),
            )
        } else {
            Ok(socket_tmux.clone())
        }
    }

    /// The origin evidence links are minted against, e.g.
    /// `http://127.0.0.1:8419`.
    ///
    /// `None` until the evidence surface has actually bound, and forever if
    /// it never does. Callers must propagate the `None` rather than
    /// substituting a default port: handing a worker a URL that nothing is
    /// listening on would mint a dead local gallery link, which is worse than
    /// telling it plainly that there is no gallery URL.
    fn evidence_base_url(&self) -> Option<String> {
        self.evidence_port
            .get()
            .copied()
            .map(boss_engine_attachments::http::base_url)
    }

    /// Shared hub stream manager handle; `None` when the hub listener is
    /// inert. No host adapter routes dispatch through it.
    pub(crate) fn hub_stream(&self) -> Option<boss_engine_runtime::hub::HubStream> {
        self.hub_stream.lock().expect("hub_stream lock").clone()
    }

    fn set_hub_stream(&self, stream: Option<boss_engine_runtime::hub::HubStream>) {
        *self.hub_stream.lock().expect("hub_stream lock") = stream;
    }

    /// Construct `ServerState` with optional collaborator overrides.
    /// Production (via [`server::serve_with_overrides`]) passes
    /// [`ServerStateOverrides::default`] and gets the real
    /// `CommandMergeProbe` (shell out to `gh`), `boss_trunk_auth::TrunkTokenStore`
    /// (OS keychain), a `TrunkClient` built from that same store,
    /// `CommandDirectMergeExecutor`, `CommandCubeClient`, `PaneSpawnRunner`,
    /// and a fresh [`WorkerRegistry`]. Tests inject fakes — see
    /// `MergeProbe`'s doc comment ("test doubles can stub it directly"),
    /// `trunk_auth::TrunkTokenSource`, `boss_trunk_client::TrunkClient::new`
    /// (point `CallConfig::base_url` at a `wiremock::MockServer`),
    /// [`boss_engine_runtime::test_support::AlwaysSucceedsCube`] /
    /// [`boss_engine_runtime::test_support::AlwaysSucceedsRunner`] to claim without a
    /// real cube/pane, or a cloned registry so a subprocess `boss propose`
    /// can be attributed as a live worker.
    fn new_arc_with_credentials(
        cfg: Arc<RuntimeConfig>,
        app_pid: Option<libc::pid_t>,
        control_token: Option<Arc<String>>,
        overrides: ServerStateOverrides,
        credentials: Credentials,
    ) -> Result<Arc<Self>> {
        let ServerStateOverrides {
            work_db: work_db_override,
            design_docs: design_docs_override,
            pr_diff: pr_diff_override,
            pr_file_contents: pr_file_contents_override,
            pr_file_source: pr_file_source_override,
            read_admission: read_admission_override,
            live_read_admission: live_read_admission_override,
            run_cost_capture: run_cost_capture_override,
            driver_quota: driver_quota_override,
            guidance_fetches: guidance_fetches_override,
            org_recheck: org_recheck_override,
            merge_probe: merge_probe_override,
            ci_log_reader: ci_log_reader_override,
            trunk_token_store: trunk_token_store_override,
            trunk_client: trunk_client_override,
            direct_merge_executor: direct_merge_executor_override,
            cube_client: cube_client_override,
            execution_runner: execution_runner_override,
            host_adapter_provider: host_adapter_provider_override,
            worker_registry: worker_registry_override,
            branch_verifier: branch_verifier_override,
            workspace_diff_verifier: workspace_diff_verifier_override,
            source_packet_collector: source_packet_collector_override,
            pr_detector: pr_detector_override,
            pr_state_checker: pr_state_checker_override,
            coordinator_handoff_timeout: coordinator_handoff_timeout_override,
            coordinator_handoff_delivery: coordinator_handoff_delivery_override,
            coordinator_chat_delivery_timeout: coordinator_chat_delivery_timeout_override,
            tmux: tmux_override,
            coordinator_tmux: coordinator_tmux_override,
            coordinator_working_directory: coordinator_working_directory_override,
            coordinator_usage_recorder: coordinator_usage_recorder_override,
            skip_hub_installation,
            boss_event_stable_bin_dir,
            utility_model: utility_model_override,
            propose_agent_program,
            feature_flag_registries: feature_flag_registries_override,
            capture_runtime: capture_runtime_override,
        } = overrides;
        // Constructed here (rather than left to `ServerState::builder`'s
        // default) so it can be injected into `work_db` via
        // `with_event_bus` below — without that, `WorkDb`'s state-transition
        // publishers (e.g. `Event::HostDisabled` from `WorkDb::set_host_enabled`
        // in `work/host_storage.rs`) and `ServerState`'s subscribers (e.g.
        // `host_reconcile`) would sit on two disjoint bus instances and no
        // event would ever reach a subscriber.
        let mut timeline = boss_engine_runtime::startup_timing::StartupTimeline::begin("server_state");
        let event_bus = Arc::new(EventBus::new());
        // Engine counter-metrics registry. Built up front so it can be cloned
        // into ServerState and handed to WorkDb (persona overflow counter); the
        // registry is plumbed explicitly rather than stashed in a global per
        // the framework design. `init_all` runs further down once the
        // Arc<ServerState> is in hand so a duplicate registration panics
        // during this boot path instead of inside the first increment.
        let metrics_registry = Arc::new(boss_metrics::Registry::new());
        let work_db = match work_db_override {
            Some(db) => db,
            None => WorkDb::open(cfg.work.db_path.clone())?,
        };
        let work_db = Arc::new(
            work_db
                .with_event_bus(event_bus.clone())
                .with_pr_state_checker(
                    pr_state_checker_override
                        .clone()
                        .unwrap_or_else(|| Arc::new(GhPrStateChecker)),
                )
                .with_review_pool_size(cfg.work.review_pool_size)
                .with_persona_metrics(metrics_registry.clone())
                .with_token_generator(std::sync::Arc::new(boss_engine_runtime::engine_control::generate_token))
                .with_engine_build_identity(boss_engine_runtime::build_info::build_identity()),
        );
        timeline.mark("work_db_open");
        // Attach before any other subsystem can write through this handle:
        // the projection must observe every write that changes a snapshot
        // input. Failure is fatal because a snapshot would otherwise serve
        // stale inputs with no way to notice.
        let live_worker_board_projection = live_worker_board_projection::LiveWorkerBoardProjection::default();
        live_worker_board_projection.attach(&work_db)?;
        let anthropic_api_key = cfg.anthropic_api_key();
        // A cube that cannot resolve is a distinct, loud failure: log it and
        // surface it in the health report rather than letting it masquerade
        // as an unrelated missing setting.
        let cube_resolution_error = cfg.agent().err().map(|error| format!("{error:#}"));
        if let Some(error) = &cube_resolution_error {
            tracing::error!(%error, "cube command could not be resolved; worker dispatch will fail");
        }
        timeline.mark("agent_config");
        // Engine build identity, logged once at startup so the user
        // can grep `live_status:` and confirm which binary is live.
        //
        // `build_info::init()` here is load-bearing: it pins the
        // binary fingerprint to the engine's on-disk bytes *as they
        // exist right now*, before any installer can replace the file
        // out from under us. Without it, the OnceLock would populate
        // on the first GetEngineVersion query, hashing whatever bytes
        // happen to be on disk at that moment — and if Boss.app was
        // updated while the engine was still running, those are the
        // *new* bytes. The macOS app would see "fingerprint matches
        // bundled engine" and silently attach to the stale engine
        // instead of triggering the version-mismatch restart.
        // See `build_info::binary_fingerprint` doc comment.
        boss_engine_runtime::build_info::init();
        timeline.mark("build_info_init");
        tracing::info!(
            engine_version = boss_engine_runtime::build_info::version(),
            engine_build_sha = boss_engine_runtime::build_info::git_sha(),
            engine_build_dirty = boss_engine_runtime::build_info::git_dirty(),
            engine_build_time = boss_engine_runtime::build_info::build_time(),
            engine_binary_fingerprint = boss_engine_runtime::build_info::binary_fingerprint(),
            "live_status: engine starting (build identity)",
        );
        launch_environment::log_launch_environment();
        // Phase 3 of distributed-agent-execution: sweep stale
        // OpenSSH ControlMaster sockets left behind by a previous
        // engine run that crashed before `SshTransport::close`. Per
        // the design's "Risks and Open Questions": this sweep is
        // non-negotiable — without it, a stale socket file can
        // prevent the next dispatch from binding a fresh master.
        if let Some(dir) = boss_ssh_transport::default_control_socket_dir() {
            match boss_ssh_transport::sweep_stale_control_sockets(&dir) {
                Ok(n) if n > 0 => {
                    tracing::info!(
                        swept = n,
                        dir = %dir.display(),
                        "engine startup: swept stale ssh control sockets",
                    );
                }
                Ok(_) => {}
                Err(err) => {
                    tracing::warn!(
                        ?err,
                        dir = %dir.display(),
                        "engine startup: ssh control-socket sweep failed (non-fatal)",
                    );
                }
            }
        }
        let worker_pool = WorkerPool::new(cfg.work.worker_pool_size);
        let automation_pool = WorkerPool::new_automation(cfg.work.automation_pool_size);
        let review_pool = WorkerPool::new_review(cfg.work.review_pool_size);
        let progression_pool = WorkerPool::new_progression(cfg.work.progression.effective_pool_size());
        // Capture clamped pool sizes before they move into the coordinator so
        // we can embed them into ServerState and push EnginePoolConfig to the
        // macOS app on every RegisterAppSession.
        let worker_pool_size = cfg.work.worker_pool_size as u8;
        let automation_pool_size = cfg.work.automation_pool_size as u8;
        let review_pool_size = cfg.work.review_pool_size as u8;
        let topic_broker = Arc::new(TopicBroker::default());
        let work_revision = Arc::new(AtomicU64::new(0));
        let publisher_impl = Arc::new(
            BrokerExecutionPublisher::builder()
                .work_db(work_db.clone())
                .event_bus(event_bus.clone())
                .topic_broker(topic_broker.clone())
                .work_revision(work_revision.clone())
                .metrics(metrics_registry.clone())
                .build(),
        );
        let publisher: Arc<dyn ExecutionPublisher> = publisher_impl.clone();
        let lifecycle: Arc<dyn LifecycleServices> =
            boss_engine_runtime::lifecycle_adapter::CoreLifecycleServices::new(work_db.clone());
        let pr_detector: Arc<dyn PrDetector> =
            pr_detector_override.unwrap_or_else(|| Arc::new(CommandPrDetector::new()));
        // The pane releaser and probe queuer both need a Weak<ServerState>
        // to call back into ServerState methods, so they're late-bound
        // after the Arc<ServerState> exists. Same pattern as
        // `PaneSpawnRunner` below.
        let pane_releaser = Arc::new(ServerStatePaneReleaser::default());
        let probe_queuer = Arc::new(ServerStateProbeQueuer::default());
        let background = BackgroundState::new();

        // Resolve the Boss state root early — both the feature-flags
        // store (loaded below, before the completion handler is
        // built) and the dispatch-event sink (set up further down)
        // land next to `state.db` under the same root. Empty parent
        // (test configs with `:memory:` for the DB path) falls back
        // to `cwd` so test artifacts stay co-located.
        let state_root: PathBuf = cfg
            .work
            .db_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| cfg.work.cwd.clone());

        // Load the feature-flags store from disk. A missing or unreadable file is
        // logged but does not block startup: flags fall back to registry defaults,
        // as on a fresh install. Persist failures in `set` are caught by the RPC handler.
        let flags_path = boss_feature_flags::FeatureFlagsStore::default_path(&state_root);
        let feature_flags = Arc::new(match feature_flag_registries_override {
            Some((flags, experiments)) => {
                boss_feature_flags::FeatureFlagsStore::with_registries(flags_path, flags, experiments)
            }
            None => boss_feature_flags::FeatureFlagsStore::new(flags_path),
        });
        if let Err(err) = feature_flags.load() {
            tracing::warn!(
                ?err,
                path = %feature_flags.path().display(),
                "feature-flags: load failed; falling back to registry defaults",
            );
        }
        // Resolve the engine's own inference provider once, here. Every call
        // it resolves is recorded in the utility-call usage ledger, which is
        // why this waits for the feature flags. Process-wide installation
        // (`boss_engine_utility_model::install`) happens in
        // `server::serve_with_overrides` rather than here so throwaway test
        // `ServerState` instances do not permanently pin their `Arc<WorkDb>`
        // inside the global `OnceLock`.
        let utility_model = cfg.install_utility_model(utility_model_override, |provider| {
            boss_engine_utility_usage::metered(provider, work_db.clone(), feature_flags.clone())
        });
        // One-time startup signal so the missing-credential case is
        // immediately visible in engine stderr — the chore calls out
        // that the summarizer used to drop this silently and the user
        // wants to confirm it's not the failure mode they're hitting.
        // Logged at `info` for the happy path so a `grep "live_status:"`
        // sweep still shows the engine made a decision. Asked of the
        // provider rather than of the raw env var, so an operator who has
        // pointed the summarizer somewhere else gets a truthful answer.
        match utility_model.resolve(boss_engine_utility_model::UtilityTask::LiveStatus) {
            Ok(call) => tracing::info!(
                provider = call.provider.as_str(),
                model = call.model.as_str(),
                "live_status: utility model resolved; summarizer enabled",
            ),
            Err(err) => tracing::error!(
                %err,
                "live_status: no utility-model credential — \
                 every summarizer call will return no_api_key and no \
                 worker will get a live_status sentence.",
            ),
        }
        work_db.set_driver_cli_admission_enabled(
            feature_flags.is_enabled(boss_feature_flags::DRIVER_CLI_ADMISSION_FLAG),
        )?;
        // Built after the flag store so every cube command it runs carries
        // the current fetch-coalescing kill switch.
        let cube_client: Arc<dyn CubeClient> = cube_client_override.unwrap_or_else(|| {
            Arc::new(
                CommandCubeClient::new(cfg.clone(), Arc::clone(&lifecycle))
                    .with_feature_flags(Arc::clone(&feature_flags)),
            )
        });
        // Homes can be provisioned before the first pane spawn refreshes this.
        boss_engine_driver::scoped_home::set_buildkite_cli_delegate_enabled(
            feature_flags.is_enabled(boss_feature_flags::SCOPED_HOME_BUILDKITE_CLI_FLAG),
        );
        boss_engine_driver::set_bedrock_opencode_acp_enabled(
            feature_flags
                .get(boss_feature_flags::BEDROCK_OPENCODE_ACP_FLAG)
                .unwrap_or(true),
        );
        boss_engine_driver::opencode::set_durable_progress_root_enabled(
            feature_flags.is_enabled(boss_feature_flags::OPENCODE_DURABLE_PROGRESS_ROOT_FLAG),
        );
        boss_engine_driver::set_restricted_posture_gate_enabled(
            feature_flags.is_enabled(boss_feature_flags::RESTRICTED_POSTURE_DRIVER_GATE_FLAG),
        );
        boss_engine_driver::codex::set_batched_command_results_enabled(
            feature_flags.is_enabled(boss_feature_flags::CODEX_BATCHED_COMMAND_RESULTS_FLAG),
        );
        boss_engine_driver::set_agy_helium_default_enabled(
            feature_flags
                .get(boss_feature_flags::AGY_HELIUM_DEFAULT_FLAG)
                .unwrap_or(true),
        );
        work_db.set_metadata(
            boss_feature_flags::COORDINATOR_THREAD_PER_REQUEST_FLAG,
            &feature_flags
                .is_enabled(boss_feature_flags::COORDINATOR_THREAD_PER_REQUEST_FLAG)
                .to_string(),
        )?;
        work_db.set_metadata(
            boss_feature_flags::BEDROCK_OPENCODE_ACP_FLAG,
            &feature_flags
                .is_enabled(boss_feature_flags::BEDROCK_OPENCODE_ACP_FLAG)
                .to_string(),
        )?;
        work_db.set_metadata(
            boss_feature_flags::BEDROCK_USAGE_CAPTURE_FLAG,
            &feature_flags
                .is_enabled(boss_feature_flags::BEDROCK_USAGE_CAPTURE_FLAG)
                .to_string(),
        )?;
        work_db.set_metadata(
            boss_feature_flags::RECONCILE_FINAL_COST_CAPTURE_FLAG,
            &feature_flags
                .is_enabled(boss_feature_flags::RECONCILE_FINAL_COST_CAPTURE_FLAG)
                .to_string(),
        )?;
        work_db.record_driver_cli_admission(boss_protocol::DRIVER_SLUG_BEDROCK, None)?;
        work_db
            .set_review_driver_recovery(feature_flags.is_enabled(boss_feature_flags::REVIEW_DRIVER_RECOVERY_FLAG))?;
        work_db.set_metadata(
            boss_feature_flags::REVIEW_CURRENT_PAIR_FALLBACK_FLAG,
            &feature_flags
                .is_enabled(boss_feature_flags::REVIEW_CURRENT_PAIR_FALLBACK_FLAG)
                .to_string(),
        )?;
        work_db.set_metadata(
            boss_feature_flags::REVIEW_BATCH_HEAD_FRESHNESS_FLAG,
            &feature_flags
                .is_enabled(boss_feature_flags::REVIEW_BATCH_HEAD_FRESHNESS_FLAG)
                .to_string(),
        )?;
        work_db.set_light_review_agy_fallback(
            feature_flags.is_enabled(boss_feature_flags::LIGHT_REVIEW_AGY_FALLBACK_FLAG),
        )?;
        work_db.set_agy_credit_aware(feature_flags.is_enabled(boss_feature_flags::AGY_CREDIT_AWARE_FLAG))?;
        work_db.set_metadata(
            boss_feature_flags::HUMAN_ANSWER_GUARDS_FLAG,
            &feature_flags
                .is_enabled(boss_feature_flags::HUMAN_ANSWER_GUARDS_FLAG)
                .to_string(),
        )?;
        work_db.set_metadata(
            boss_feature_flags::HUMAN_GATE_QUESTION_GUARD_FLAG,
            &feature_flags
                .is_enabled(boss_feature_flags::HUMAN_GATE_QUESTION_GUARD_FLAG)
                .to_string(),
        )?;
        work_db.set_review_waiting_on_person_in_ready(
            feature_flags.is_enabled(boss_feature_flags::REVIEW_WAITING_ON_PERSON_IN_READY_FLAG),
        )?;
        work_db.set_human_prerequisite_answers(
            feature_flags.is_enabled(boss_feature_flags::HUMAN_PREREQUISITE_ANSWERS_FLAG),
        )?;
        work_db.set_review_quota_hold(feature_flags.is_enabled(boss_feature_flags::REVIEW_QUOTA_HOLD_FLAG))?;
        work_db.set_deferred_scope_classified_routing(
            feature_flags.is_enabled(boss_feature_flags::DEFERRED_SCOPE_CLASSIFIED_ROUTING_FLAG),
        )?;
        boss_engine_merge_poller::set_merge_mutation_rate_limit_guard_enabled(
            feature_flags.is_enabled(boss_feature_flags::MERGE_MUTATION_RATE_LIMIT_GUARD_FLAG),
        );
        merge_when_ready::set_merge_transient_retry_enabled(
            feature_flags.is_enabled(boss_feature_flags::MERGE_TRANSIENT_RETRY_FLAG),
        );
        boss_engine_merge_poller::set_sweep_enabled(
            feature_flags.is_enabled(boss_feature_flags::MERGE_POLLER_SWEEP_FLAG),
        );
        // `is_enabled` treats an unregistered name as false. Stub test
        // registries omit `github_api_traffic`; pausing the process-wide
        // gate in that case holds every review dispatch in this process.
        // Apply the gate only when the flag is actually in the store.
        let initial_github_paused_since_epoch_s = match feature_flags.get(boss_feature_flags::GITHUB_API_TRAFFIC_FLAG) {
            Some(false) => {
                boss_github::set_github_traffic_enabled(false);
                boss_engine_utils::epoch_time::now_epoch_secs()
            }
            Some(true) => {
                if feature_flags.is_overridden(boss_feature_flags::GITHUB_API_TRAFFIC_FLAG) == Some(true) {
                    boss_github::set_github_traffic_enabled(true);
                }
                0
            }
            None => 0,
        };
        work_db.set_driver_credential_availability(
            feature_flags.is_enabled(boss_work_db::DRIVER_CREDENTIAL_AVAILABILITY_FLAG),
        )?;
        work_db.set_claude_credit_aware(feature_flags.is_enabled(boss_feature_flags::CLAUDE_CREDIT_AWARE_FLAG))?;
        work_db.set_codex_credit_aware(feature_flags.is_enabled(boss_feature_flags::CODEX_CREDIT_AWARE_FLAG))?;
        work_db.set_usage_credit_refusal_recovery(
            feature_flags.is_enabled(boss_feature_flags::USAGE_CREDIT_REFUSAL_RECOVERY_FLAG),
        )?;
        work_db.set_driver_short_window_pacing(
            feature_flags.is_enabled(boss_feature_flags::DRIVER_SHORT_WINDOW_PACING_FLAG),
        )?;
        work_db
            .set_bedrock_concurrency_cap(feature_flags.is_enabled(boss_feature_flags::BEDROCK_CONCURRENCY_CAP_FLAG))?;
        work_db.set_metadata(
            boss_feature_flags::BEDROCK_REQUEST_CONFIRMED_CREDITING_FLAG,
            &feature_flags
                .is_enabled(boss_feature_flags::BEDROCK_REQUEST_CONFIRMED_CREDITING_FLAG)
                .to_string(),
        )?;
        work_db.set_bedrock_adaptive_concurrency(
            feature_flags.is_enabled(boss_feature_flags::BEDROCK_ADAPTIVE_CONCURRENCY_FLAG),
        )?;
        work_db.set_metadata(
            boss_feature_flags::BEDROCK_THROTTLE_TELEMETRY_FLAG,
            &feature_flags
                .is_enabled(boss_feature_flags::BEDROCK_THROTTLE_TELEMETRY_FLAG)
                .to_string(),
        )?;
        work_db.set_metadata(
            boss_feature_flags::TERMINAL_RUN_CLOSURE_FLAG,
            &feature_flags
                .is_enabled(boss_feature_flags::TERMINAL_RUN_CLOSURE_FLAG)
                .to_string(),
        )?;
        work_db.repair_terminal_run_rows()?;
        work_db.set_metadata(
            boss_feature_flags::FOLLOWUP_KEEP_ORIGIN_PROJECT_FLAG,
            &feature_flags
                .is_enabled(boss_feature_flags::FOLLOWUP_KEEP_ORIGIN_PROJECT_FLAG)
                .to_string(),
        )?;
        work_db.set_metadata(
            boss_feature_flags::BEDROCK_TRAFFIC_ALLOCATION_FLAG,
            &feature_flags
                .is_enabled(boss_feature_flags::BEDROCK_TRAFFIC_ALLOCATION_FLAG)
                .to_string(),
        )?;
        work_db.set_metadata(
            boss_feature_flags::BEDROCK_OPENCODE_TRIAL_5PCT_FLAG,
            &feature_flags
                .is_enabled(boss_feature_flags::BEDROCK_OPENCODE_TRIAL_5PCT_FLAG)
                .to_string(),
        )?;
        work_db.set_metadata(
            boss_feature_flags::UNPIN_AUTOMATION_TRIAGE_FLAG,
            &feature_flags
                .is_enabled(boss_feature_flags::UNPIN_AUTOMATION_TRIAGE_FLAG)
                .to_string(),
        )?;
        work_db.set_metadata(
            boss_feature_flags::ZERO_SHARE_CAPABILITY_FALLBACK_FLAG,
            &feature_flags
                .is_enabled(boss_feature_flags::ZERO_SHARE_CAPABILITY_FALLBACK_FLAG)
                .to_string(),
        )?;
        work_db.set_metadata(
            boss_feature_flags::TRAFFIC_SPLIT_HOST_CAPABILITY_FLAG,
            &feature_flags
                .is_enabled(boss_feature_flags::TRAFFIC_SPLIT_HOST_CAPABILITY_FLAG)
                .to_string(),
        )?;
        work_db.set_metadata(
            boss_feature_flags::LOCAL_ONLY_DRIVER_HOST_PLACEMENT_FLAG,
            &feature_flags
                .is_enabled(boss_feature_flags::LOCAL_ONLY_DRIVER_HOST_PLACEMENT_FLAG)
                .to_string(),
        )?;
        work_db.set_metadata(
            boss_feature_flags::RESOLVE_COMMENTS_ON_REVIEW_RELEASE_FLAG,
            &feature_flags
                .is_enabled(boss_feature_flags::RESOLVE_COMMENTS_ON_REVIEW_RELEASE_FLAG)
                .to_string(),
        )?;
        work_db.set_metadata(
            boss_feature_flags::MERGE_INTENT_SCOPE_HOLD_VETO_FLAG,
            &feature_flags
                .is_enabled(boss_feature_flags::MERGE_INTENT_SCOPE_HOLD_VETO_FLAG)
                .to_string(),
        )?;
        work_db.set_metadata(
            boss_feature_flags::BG_COORDINATOR_CROSS_PRODUCT_EDGE_REMOVAL_FLAG,
            &feature_flags
                .is_enabled(boss_feature_flags::BG_COORDINATOR_CROSS_PRODUCT_EDGE_REMOVAL_FLAG)
                .to_string(),
        )?;
        work_db.set_metadata(
            boss_feature_flags::SPLIT_PREREQUISITE_RESUME_FLAG,
            &feature_flags
                .is_enabled(boss_feature_flags::SPLIT_PREREQUISITE_RESUME_FLAG)
                .to_string(),
        )?;
        work_db.set_metadata(
            boss_feature_flags::COORDINATOR_THREAD_TOPIC_GROUPING_FLAG,
            &feature_flags
                .is_enabled(boss_feature_flags::COORDINATOR_THREAD_TOPIC_GROUPING_FLAG)
                .to_string(),
        )?;
        work_db.set_cross_product_dependencies_enabled(
            feature_flags.is_enabled(boss_feature_flags::CROSS_PRODUCT_DEPENDENCIES_FLAG),
        )?;
        work_db.set_bg_cross_product_creation_enabled(
            feature_flags.is_enabled(boss_feature_flags::BG_CROSS_PRODUCT_CREATION_FLAG),
        )?;
        match work_db.backfill_released_revision_comments() {
            Ok(resolved) if resolved > 0 => {
                tracing::info!(resolved, "startup: resolved comments on already-released revisions");
            }
            Ok(_) => {}
            Err(err) => {
                tracing::warn!(
                    error = %format!("{err:#}"),
                    "startup: failed to resolve comments on already-released revisions",
                );
            }
        }
        work_db.set_review_guide_doc_only_files(feature_flags.is_enabled("review_guide_doc_only_files"))?;
        work_db.set_doc_link_doc_only_prs(feature_flags.is_enabled(boss_feature_flags::DOC_LINK_DOC_ONLY_PRS_FLAG))?;
        work_db.set_review_skip_settlement(feature_flags.is_enabled("review_skip_settlement"))?;
        work_db.set_merge_review_standing_request_readmission(
            feature_flags.is_enabled(boss_feature_flags::MERGE_REVIEW_STANDING_REQUEST_READMISSION_FLAG),
        )?;
        work_db.set_merge_request_current_head_review(
            feature_flags.is_enabled(boss_feature_flags::MERGE_REQUEST_CURRENT_HEAD_REVIEW_FLAG),
        )?;
        work_db.set_merge_request_end_withdraws_submission(
            feature_flags.is_enabled(boss_feature_flags::MERGE_REQUEST_END_WITHDRAWS_SUBMISSION_FLAG),
        )?;
        work_db.set_merge_intent_end_reconciliation(
            feature_flags.is_enabled(boss_feature_flags::MERGE_INTENT_END_RECONCILIATION_FLAG),
        )?;
        work_db.set_merge_intent_durable_repair_evidence(
            feature_flags.is_enabled(boss_feature_flags::MERGE_INTENT_DURABLE_REPAIR_EVIDENCE_FLAG),
        )?;
        work_db.set_merge_intent_review_fix_settlement(
            feature_flags.is_enabled(boss_feature_flags::MERGE_INTENT_REVIEW_FIX_SETTLEMENT_FLAG),
        )?;
        work_db.set_merge_conflict_engine_owned(
            feature_flags.is_enabled(boss_feature_flags::MERGE_CONFLICT_ENGINE_OWNED_FLAG),
        )?;
        work_db.set_bg_coordinator_resume_answers(
            feature_flags.is_enabled(boss_feature_flags::BG_COORDINATOR_RESUME_ANSWERS_FLAG),
        )?;
        work_db.set_owner_question_placement(
            feature_flags.is_enabled(boss_feature_flags::OWNER_QUESTION_PLACEMENT_FLAG),
        )?;
        work_db.set_forwarded_question_rewrites(
            feature_flags.is_enabled(boss_feature_flags::FORWARDED_QUESTION_REWRITES_FLAG),
        )?;
        work_db
            .set_forwarded_card_decision(feature_flags.is_enabled(boss_feature_flags::FORWARDED_CARD_DECISION_FLAG))?;
        work_db.set_gatekeeper_closed_item_card_guard(
            feature_flags.is_enabled(boss_feature_flags::GATEKEEPER_CLOSED_ITEM_CARD_GUARD_FLAG),
        )?;
        work_db.set_gatekeeper_card_effect_guard(
            feature_flags.is_enabled(boss_feature_flags::GATEKEEPER_CARD_EFFECT_GUARD_FLAG),
        )?;
        work_db.set_bg_coordinator_infra_ci_rerun(
            feature_flags.is_enabled(boss_feature_flags::BG_COORDINATOR_INFRA_CI_RERUN_FLAG),
        )?;
        work_db
            .set_owner_approved_ci_rerun(feature_flags.is_enabled(boss_feature_flags::OWNER_APPROVED_CI_RERUN_FLAG))?;
        work_db.set_gatekeeper_over_limit_split_guard(
            feature_flags.is_enabled(boss_feature_flags::GATEKEEPER_OVER_LIMIT_SPLIT_GUARD_FLAG),
        )?;
        work_db.set_churn_guard_ignores_accepted_splits(
            feature_flags.is_enabled(boss_feature_flags::CHURN_GUARD_IGNORES_ACCEPTED_SPLITS_FLAG),
        )?;
        work_db.set_merge_intent_board(feature_flags.is_enabled(boss_feature_flags::MERGE_INTENT_BOARD_FLAG))?;
        work_db.set_merge_running_repair_cards(
            feature_flags.is_enabled(boss_feature_flags::MERGE_RUNNING_REPAIR_CARDS_FLAG),
        )?;
        work_db.set_reconcile_parent_on_active_revision(
            feature_flags.is_enabled(boss_feature_flags::RECONCILE_PARENT_ON_ACTIVE_REVISION_FLAG),
        )?;
        work_db.set_metadata(
            boss_feature_flags::DESIGN_PLAN_ANSWER_RESTART_FLAG,
            &feature_flags
                .is_enabled(boss_feature_flags::DESIGN_PLAN_ANSWER_RESTART_FLAG)
                .to_string(),
        )?;
        work_db.set_metadata(
            boss_feature_flags::DECLARED_INCOMPLETE_DECISIONS_FLAG,
            if feature_flags.is_enabled(boss_feature_flags::DECLARED_INCOMPLETE_DECISIONS_FLAG) {
                "true"
            } else {
                "false"
            },
        )?;
        work_db.set_metadata(
            boss_feature_flags::BG_COORDINATOR_EVIDENCE_PARKING_POLICY_FLAG,
            if feature_flags.is_enabled(boss_feature_flags::BG_COORDINATOR_EVIDENCE_PARKING_POLICY_FLAG) {
                "true"
            } else {
                "false"
            },
        )?;
        work_db.set_bg_coordinator_workspace_retry(
            feature_flags.is_enabled(boss_feature_flags::BG_COORDINATOR_WORKSPACE_RETRY_FLAG),
        )?;
        work_db.set_project_plan_review_delivery(
            feature_flags.is_enabled(boss_feature_flags::PROJECT_PLAN_REVIEW_DELIVERY_FLAG),
        )?;
        work_db.set_project_plan_value_review(
            feature_flags.is_enabled(boss_feature_flags::PROJECT_PLAN_VALUE_REVIEW_FLAG),
        )?;
        work_db.set_project_plan_keep_approved_entries(
            feature_flags.is_enabled(boss_feature_flags::PROJECT_PLAN_KEEP_APPROVED_ENTRIES_FLAG),
        )?;
        work_db.set_project_plan_scope_review(
            feature_flags.is_enabled(boss_feature_flags::PROJECT_PLAN_SCOPE_REVIEW_FLAG),
        )?;
        work_db.set_project_plan_merge_approval(
            feature_flags.is_enabled(boss_feature_flags::PROJECT_PLAN_MERGE_APPROVAL_FLAG),
        )?;
        match work_db.reset_zero_share_post_start_streaks(
            feature_flags.is_enabled(boss_feature_flags::ZERO_SHARE_FAILURE_STREAK_RESET_FLAG),
        ) {
            Ok(cleared) if cleared > 0 => {
                tracing::info!(
                    cleared,
                    "startup: cleared post-start failure streaks for zero-share drivers",
                );
            }
            Ok(_) => {}
            Err(err) => {
                tracing::warn!(
                    error = %format!("{err:#}"),
                    "startup: failed to clear post-start failure streaks for zero-share drivers",
                );
            }
        }
        work_db.set_cost_review_attribution_enabled(
            feature_flags.is_enabled(boss_feature_flags::COST_REVIEW_ATTRIBUTION_FLAG),
        )?;
        work_db.set_work_item_provenance_enabled(
            feature_flags.is_enabled(boss_feature_flags::WORK_ITEM_PROVENANCE_FLAG),
        )?;
        work_db.set_post_start_streak_intentional_outcomes(
            feature_flags.is_enabled(boss_feature_flags::POST_START_STREAK_INTENTIONAL_OUTCOMES_FLAG),
        )?;
        publisher_impl.set_feature_flags(feature_flags.clone());
        let feature_flags_for_handler = feature_flags.clone();
        let feature_flags_for_state = feature_flags.clone();

        // Load per-installation settings. A missing or unreadable file
        // falls back to registry defaults; ordinary parse failures are
        // logged but don't block startup. A leftover removed hosting-mode
        // key (see `settings::is_removed_tmux_hosting_error`) is the
        // exception: accepting it as a no-op would start workers under a
        // different ownership model than the file claims.
        let settings = Arc::new(boss_engine_runtime::settings::SettingsStore::new(
            boss_engine_runtime::settings::SettingsStore::default_path(&state_root),
        ));
        if let Err(err) = settings.load() {
            if boss_engine_runtime::settings::is_removed_tmux_hosting_error(&err) {
                return Err(err).with_context(|| {
                    format!(
                        "settings: refuse to start with removed key in {}",
                        settings.path().display()
                    )
                });
            }
            tracing::warn!(
                ?err,
                path = %settings.path().display(),
                "settings: load failed; falling back to registry defaults",
            );
        }
        // Log active (non-default) settings at startup so the operator
        // can diagnose unexpected worker behaviour (e.g. draft PRs).
        for snap in settings.snapshot_all() {
            if snap.enabled != snap.default_enabled {
                tracing::info!(
                    key = %snap.key,
                    enabled = snap.enabled,
                    "settings: active non-default setting at startup",
                );
            }
        }
        let settings_for_state = settings.clone();

        // Dispatch-event JSONL stream lands next to state.db / events.sock
        // under the same state root. Build it before the completion handler
        // so merge-triggered cancellation and ordinary dispatch share one
        // timeline sink.
        let dispatch_event_root: PathBuf = state_root.clone();
        // Shared by `ServerState` and by the remote-host adapter provider, so
        // a remote worker's `BOSS.md` read hits the same sha-keyed body cache.
        let design_docs = design_docs_override.unwrap_or_else(|| {
            Arc::new(boss_engine_design_docs::DesignDocsService::new(
                state_root.join(boss_engine_design_docs::BODY_CACHE_DIR_NAME),
            ))
        });
        let pr_diff = pr_diff_override.unwrap_or_else(|| Arc::new(boss_engine_pr_diff::PrDiffService::new()));
        let pr_file_contents = pr_file_contents_override
            .unwrap_or_else(|| Arc::new(boss_engine_pr_diff::PrFileContentsService::new(pr_diff.clone())));
        let pr_files = Arc::new(boss_engine_pr_diff::PrFileReader::with_source(
            pr_diff.clone(),
            pr_file_source_override.unwrap_or_else(|| Arc::new(boss_engine_pr_diff::GhPrFileSource)),
        ));
        let dispatch_events: Arc<dyn boss_dispatch_events::DispatchEventSink> =
            Arc::new(boss_dispatch_events::JsonlFileSink::new(dispatch_event_root.clone()));
        let metrics_for_state = metrics_registry.clone();
        let metrics_for_dispatcher = metrics_registry.clone();
        let metrics_for_completion = metrics_registry.clone();
        let metrics_for_coordinator = metrics_registry.clone();
        let pr_reconciler_kick = Arc::new(Notify::new());
        let pr_reconciler_kick_for_state = pr_reconciler_kick.clone();
        let shutdown_trigger = Arc::new(Notify::new());
        let shutdown_trigger_for_state = shutdown_trigger.clone();
        let control_token_for_state = control_token.clone();

        let mut tracker_registry = boss_engine_runtime::external_tracker::TrackerRegistry::new();
        tracker_registry
            .register(Arc::new(
                boss_engine_runtime::external_tracker::github::GitHubTracker::new(),
            ))
            .expect("github tracker is the only registered kind; duplicate is impossible");
        let tracker_registry = Arc::new(tracker_registry);
        let tracker_registry_for_state = tracker_registry.clone();

        // GitHub OAuth device-flow controller (single per-host: github.com).
        // Backed by the OS keychain; the forwarder spawned in `serve` restores
        // any persisted token at boot and pushes state transitions to the app.
        let github_credential_store = credentials.github;
        let (github_auth_controller, _github_auth_rx) = GitHubAuthController::with_store(
            DeviceFlow::production(github_auth::github_oauth_http_client()),
            Arc::new(KeychainTokenStore::from_shared(github_credential_store.clone())),
        );
        let github_auth_for_state = Arc::new(github_auth_controller);

        // Set/status and API reads share the injected storage. Policy still
        // reads the environment override before each API request.
        let trunk_store = Arc::new(boss_trunk_auth::TrunkTokenStore::from_shared(credentials.trunk));
        let trunk_token_store_for_state: Arc<dyn trunk_auth::TrunkTokenSource> =
            trunk_token_store_override.unwrap_or_else(|| trunk_store.clone());
        let trunk_client_for_state = trunk_client_override.unwrap_or_else(|| {
            boss_trunk_client::TrunkClient::new(trunk_store, boss_trunk_client::CallConfig::default())
        });

        let tracker_credential_resolver: Arc<
            dyn boss_engine_runtime::external_tracker::credentials::TrackerCredentialResolver,
        > = Arc::new(
            boss_engine_runtime::external_tracker::credentials::KeychainOAuthResolver::from_credential_store(
                github_credential_store,
            ),
        );
        let ci_probe: Arc<dyn MergeProbe> = merge_probe_override
            .unwrap_or_else(|| Arc::new(CommandMergeProbe::new().with_feature_flags(feature_flags.clone())));
        let merge_probe_for_state = ci_probe.clone();
        // An injected executor is the whole submission boundary: it stands in
        // for GitHub, so the freshness gate's GitHub reads do not run around it.
        // Draft hold wraps every executor so Merge on an unpublished engine
        // draft waits for publication instead of failing.
        let inner_merge_executor = direct_merge_executor_override.unwrap_or_else(|| {
            boss_engine_runtime::merge_freshness_wiring::gate_merge_submissions(
                Arc::new(merge_when_ready::CommandDirectMergeExecutor),
                boss_engine_runtime::merge_freshness_wiring::MergeFreshnessWiring::builder()
                    .work_db(work_db.clone())
                    .publisher(publisher.clone())
                    .cube_client(cube_client.clone())
                    .probe(ci_probe.clone())
                    .feature_flags(feature_flags.clone())
                    .settings(settings.clone())
                    .build(),
            )
        });
        let adoption_gate_flags = feature_flags.clone();
        let direct_merge_executor_for_state: Arc<dyn merge_when_ready::DirectMergeExecutor> =
            Arc::new(boss_engine_runtime::draft_merge_hold::DraftHoldingMergeExecutor::new(
                inner_merge_executor,
                work_db.clone(),
                Arc::new(move || {
                    adoption_gate_flags.is_enabled(boss_feature_flags::DRAFT_PR_ADOPTION_BRANCH_GATE_FLAG)
                }),
            ));

        // Create the live per-slot worker registry and the operator-hold
        // registry before the completion handler is built, so the
        // completion handler (background-children probe, idle-park hold
        // check), the coordinator's occupancy guard, and `ServerState` all
        // share the SAME instances.
        let live_worker_states = Arc::new(LiveWorkerStateRegistry::with_work_db(work_db.clone()));
        let live_worker_states_for_coordinator = live_worker_states.clone();
        let live_worker_states_for_completion = live_worker_states.clone();
        let hold_registry = Arc::new(boss_engine_completion::hold_registry::HoldRegistry::new());
        let hold_registry_for_state = hold_registry.clone();
        let wait_registry = Arc::new(boss_engine_completion::wait_registry::WaitRegistry::with_work_db(
            work_db.clone(),
        ));
        let wait_registry_for_state = wait_registry.clone();
        // Parked workers' activity folds in their own declared wait, so the
        // live-state registry reads the same registry `boss propose wait`
        // writes to.
        live_worker_states.set_wait_source(wait_registry.clone());
        // ONE teardown registry shared by the completion handler (which
        // marks a teardown in flight before it terminalizes an execution)
        // and `terminal_work_sweep` (which must not reclaim a marked pane).
        // Two instances would silently protect nothing — see
        // `boss_engine_completion::teardown_registry`.
        let teardown_registry = Arc::new(boss_engine_completion::teardown_registry::TeardownRegistry::new());
        let teardown_registry_for_state = teardown_registry.clone();
        let mut completion_handler_builder = WorkerCompletionHandler::new(
            work_db.clone(),
            pr_detector,
            cube_client.clone(),
            publisher.clone(),
            pane_releaser.clone(),
            probe_queuer.clone(),
            boss_engine_runtime::completion_adapters::completion_collaborators(),
        )
        .with_dispatch_events(dispatch_events.clone())
        .with_staged_pr_urls(background.staged_pr_urls.clone())
        .with_live_worker_states(live_worker_states_for_completion.clone())
        .with_recovery_liveness(boss_engine_runtime::completion_adapters::recovery_liveness(
            work_db.clone(),
            live_worker_states_for_completion.clone(),
        ))
        .with_staged_revision_pushes(background.staged_revision_pushes.clone())
        .with_staged_proposal_channel_errors(background.staged_proposal_channel_errors.clone())
        .with_staged_unobserved_commands(background.staged_unobserved_commands.clone())
        .with_feature_flags(feature_flags_for_handler)
        .with_merge_probe(ci_probe)
        .with_merge_queue_timeline(Arc::new(MergePollerQueueTimeline))
        .with_pr_poll_state_writer(Arc::new(MergePollerPrPollStateWriter::new(publisher.clone())))
        .with_metrics(metrics_for_completion)
        .with_max_review_cycles(cfg.work.max_review_cycles)
        .with_min_review_changed_lines(cfg.work.min_review_changed_lines)
        .with_enable_revision_triggered_reviews(cfg.work.enable_revision_triggered_reviews)
        .with_background_activity_probe(Arc::new(
            boss_engine_runtime::background_children::RegistryBackgroundActivityProbe::new(
                live_worker_states_for_completion.clone(),
            ),
        ))
        .with_hold_registry(hold_registry)
        .with_wait_registry(wait_registry)
        .with_teardown_registry(teardown_registry)
        .with_review_pool_size(cfg.work.review_pool_size);
        if let Some(branch_verifier) = branch_verifier_override {
            completion_handler_builder = completion_handler_builder.with_branch_verifier(branch_verifier);
        }
        if let Some(checker) = pr_state_checker_override.clone() {
            completion_handler_builder = completion_handler_builder.with_pr_state_checker(checker);
        }
        if let Some(verifier) = workspace_diff_verifier_override {
            completion_handler_builder = completion_handler_builder.with_workspace_diff_verifier(verifier);
        }
        if let Some(collector) = source_packet_collector_override {
            completion_handler_builder = completion_handler_builder.with_source_packet_collector(collector);
        }
        let completion_handler = Arc::new(completion_handler_builder);

        // Build PaneSpawnRunner up front, hand its Weak<ServerState>
        // pointer back via set_server_state once the Arc exists. The
        // runner needs to call into ServerState (send_to_app +
        // worker_registry) while ServerState owns the runner —
        // Arc::new_cyclic breaks the cycle.
        // When a fake is injected (tests only), there is no concrete
        // `PaneSpawnRunner` to late-bind `set_server_state` onto below —
        // the fake owns its own collaborators, if any.
        let (runner_for_coordinator, pane_runner_for_late_bind): (
            Arc<dyn ExecutionRunner>,
            Option<Arc<boss_engine_runtime::runner::PaneSpawnRunner>>,
        ) = match execution_runner_override {
            Some(runner) => (runner, None),
            None => {
                let pane_runner = Arc::new(
                    boss_engine_runtime::runner::PaneSpawnRunner::new_with_boss_event_stable_bin_dir(
                        cfg.clone(),
                        work_db.clone(),
                        feature_flags.clone(),
                        boss_event_stable_bin_dir,
                    ),
                );
                (pane_runner.clone(), Some(pane_runner))
            }
        };
        let cube_client_for_state = cube_client.clone();
        let publisher_for_state = publisher.clone();
        let sweep_host_for_state = Arc::new(
            boss_engine_runtime::merge_poller_adapters::CoreSweepHost::new(
                work_db.clone(),
                publisher.clone(),
                cube_client.clone(),
            )
            .with_merge_executor(direct_merge_executor_for_state.clone())
            .with_review_pool_size(cfg.work.review_pool_size)
            .with_feature_flags(feature_flags.clone()),
        );

        // The evidence blob store lands under the same root, next to
        // `state.db`, so an install's data is one directory.
        let attachment_state_root: PathBuf = state_root.clone();
        let dispatch_events_for_state = dispatch_events.clone();
        let dispatch_event_root_for_state = dispatch_event_root.clone();
        let ipc_logger = IpcLogger::new(&dispatch_event_root);

        let completion_handler_for_coordinator = completion_handler.clone();
        // Distributed-execution PR3 inputs for the SSH-capable host-adapter
        // provider: the engine's local events socket (target of each remote
        // run's reverse `ssh -R` forward), the engine-owned control-socket
        // dir, and a config handle. Resolved out here so the move-closure
        // below can consume them.
        let cfg_for_provider = cfg.clone();
        let design_docs_for_provider = design_docs.clone();
        let design_docs_for_state = design_docs;
        let remote_non_opus_auto_mode = settings.is_enabled("workers.non_opus_permission_mode");
        // The socket this engine actually bound (stamped on the config by
        // `serve`), not a fresh read of `$BOSS_EVENTS_SOCKET` — an isolated
        // fixture that re-resolved here would point every remote worker's
        // reverse forward at the production engine.
        let provider_events_socket = boss_engine_runtime::runner::bound_events_socket_path(&cfg);
        let provider_control_dir = boss_ssh_transport::default_control_socket_dir();
        let remote_pane_releaser = pane_releaser.clone();
        let spoke_installation = if skip_hub_installation {
            None
        } else {
            spoke_installation::prepare(work_db.as_ref().clone(), &cfg.work.hub)?
        };
        let hub_stream = spoke_installation.as_ref().map(|prepared| prepared.stream());
        let capture_enabled = feature_flags.is_enabled(boss_feature_flags::REMOTE_SCREENSHOT_CAPTURE_FLAG);
        let capture_for_state = capture::CaptureService::open(&state_root, capture_runtime_override, capture_enabled)
            .unwrap_or_else(|error| {
                tracing::error!(
                    error = %format!("{error:#}"),
                    "capture service initialization failed; engine will start with capture unavailable"
                );
                capture::CaptureService::unavailable(capture_enabled)
            });
        let server_state = Arc::new_cyclic(move |weak_self: &Weak<ServerState>| {
            let mut execution_coordinator_inner = ExecutionCoordinator::with_host_adapter_and_publisher(
                work_db.clone(),
                worker_pool,
                Arc::new(
                    LocalHostAdapter::new(cube_client, runner_for_coordinator)
                        .with_feature_flags(feature_flags.clone()),
                ),
                publisher,
                lifecycle,
            );
            let run_lifetime_flags = feature_flags.clone();
            execution_coordinator_inner
                .set_worker_run_lifetime(Arc::new(move || run_lifetime_flags.is_enabled("worker_run_lifetime")));
            execution_coordinator_inner.set_dispatch_events(dispatch_events);
            execution_coordinator_inner.set_metrics(metrics_for_coordinator);
            execution_coordinator_inner.set_live_worker_states(live_worker_states_for_coordinator.clone());
            // Explicitly seed the coordinator's single `EventBus` (design
            // doc: "One engine process, one bus") rather than letting it
            // fall through to its private `EventBus::new()` default. A
            // future producer living outside the coordinator reaches this
            // same bus via `ExecutionCoordinator::event_bus()` (through
            // `server_state.execution_coordinator`) instead of standing up
            // a second, unreachable one — see the boot-time wiring check in
            // `serve_with_merge_probe`.
            execution_coordinator_inner.set_event_bus(Arc::new(boss_event_bus::EventBus::new()));
            // Bounded merge_order dispatch stagger (direction 2, default off).
            // Already clamped to MAX_MERGE_ORDER_STAGGER_SECS at config load.
            execution_coordinator_inner.set_merge_order_stagger_secs(cfg.work.merge_order_stagger_secs);
            // DispatchReady bus routing (default off) — see
            // `config::DEFAULT_ENABLE_DISPATCH_READY_BUS`. `server.rs` spawns
            // the matching subscriber once the coordinator is behind its `Arc`.
            execution_coordinator_inner.set_enable_dispatch_ready_bus(cfg.work.enable_dispatch_ready_bus);
            execution_coordinator_inner.set_automation_pool(automation_pool);
            execution_coordinator_inner.set_review_pool(review_pool);
            execution_coordinator_inner.set_progression_pool(progression_pool);
            // The engine can start a checkout-free progression agent, so lift
            // the dispatcher's hold on `progression` rows. The real guard is the
            // default-off `progression_agents` feature flag: the sweep mints no
            // `progression` row unless it is on.
            execution_coordinator_inner.set_progression_spawn_enabled(true);
            // Wire the SHA-delta gate's run-start snapshot: when an
            // execution transitions to `running`, the completion
            // handler captures the bound chore PR's head SHA into
            // `work_executions.pr_head_before`.
            execution_coordinator_inner.set_execution_started_hook(completion_handler_for_coordinator.clone());
            // Wire automation preemption: when mainline work is ready and
            // every interactive slot is occupied, the
            // dispatcher reclaims a slot from a spilled automation run
            // through the completion handler's `force_release` — the same
            // pane-reap + cube-lease-release teardown `bossctl agents
            // stop` performs. Without this the coordinator keeps its inert
            // default and preemption never fires.
            execution_coordinator_inner.set_automation_preemptor(completion_handler_for_coordinator.clone());
            // Install the SSH-capable provider so the dispatch loop can
            // build a per-host adapter (local vs SSH-remote) for whichever
            // host the scheduler selects. `local` returns the coordinator's
            // own local adapter verbatim, so the common local-only path is
            // unchanged; remote hosts get an `SshHostAdapter` over a cached
            // ControlMaster. Skipped (default local-only provider retained)
            // only when no engine-owned control-socket dir resolves.
            if let Some(control_dir) = provider_control_dir {
                let local_adapter = execution_coordinator_inner.host_adapter();
                execution_coordinator_inner.set_host_adapter_provider(Arc::new(
                    boss_engine_runtime::host_adapter::SshHostAdapterProvider::new(
                        local_adapter,
                        work_db.clone(),
                        cfg_for_provider,
                        remote_non_opus_auto_mode,
                        provider_events_socket,
                        control_dir,
                        Some(live_worker_states_for_coordinator.clone()),
                    )
                    .with_feature_flags(feature_flags.clone())
                    .with_repo_guidance(Arc::new(
                        boss_engine_runtime::repo_boss_guidance::RepoBossGuidanceLoader::new(
                            design_docs_for_provider.clone(),
                            work_db.clone(),
                        ),
                    )),
                ));
            }
            if let Some(installation) = spoke_installation {
                execution_coordinator_inner.set_host_adapter_provider(installation.install(
                    execution_coordinator_inner.host_adapter_provider(),
                    live_worker_states.clone(),
                    feature_flags.clone(),
                ));
            }
            if let Some(provider) = host_adapter_provider_override {
                execution_coordinator_inner.set_host_adapter_provider(provider);
            }
            execution_coordinator_inner.set_remote_pane_releaser(remote_pane_releaser);
            let execution_coordinator = Arc::new(execution_coordinator_inner);
            completion_handler.set_host_adapter_provider(execution_coordinator.host_adapter_provider());
            sweep_host_for_state.set_host_adapter_provider(execution_coordinator.host_adapter_provider());

            ServerState::builder()
                .work_db(work_db)
                .agent_jsonl_progress_manager(Arc::new(
                    AgentJsonlProgressManager::new().with_metrics(metrics_registry.clone()),
                ))
                .tmux(TmuxState::new(&cfg.work, tmux_override))
                .background(background)
                .coordinator(CoordinatorState::new(
                    &cfg.work,
                    coordinator_handoff_timeout_override,
                    coordinator_handoff_delivery_override,
                    coordinator_chat_delivery_timeout_override,
                    coordinator_tmux_override,
                    coordinator_working_directory_override,
                    coordinator_usage_recorder_override,
                ))
                .execution_coordinator(execution_coordinator)
                .completion_handler(completion_handler)
                .cube_client(cube_client_for_state)
                .publisher(publisher_for_state)
                .merge_probe(merge_probe_for_state)
                .ci_observations(boss_observation_contracts::ci_observations::CiObservations::default())
                .ci_log_reader(ci_log_reader_override.unwrap_or_else(ci_jobs::default_ci_log_reader_factory))
                .direct_merge_executor(direct_merge_executor_for_state)
                .dispatch_events(dispatch_events_for_state)
                .dispatch_event_root(dispatch_event_root_for_state)
                .topic_broker(topic_broker)
                .attachment_store(boss_engine_attachments::AttachmentStore::under_state_root(
                    &attachment_state_root,
                ))
                .capture(capture_for_state)
                .event_bus(event_bus)
                .worker_registry(worker_registry_override.unwrap_or_else(|| {
                    WorkerRegistry::with_sleep_assertion(Arc::new(
                        boss_engine_runtime::sleep_assertion::SleepAssertionController::new(),
                    ))
                }))
                .live_worker_states(live_worker_states)
                .hold_registry(hold_registry_for_state)
                .wait_registry(wait_registry_for_state)
                .teardown_registry(teardown_registry_for_state)
                .spawn_health(Arc::new(
                    boss_engine_runtime::spawn_health::SpawnHealthTracker::new()
                        .with_breaker_enabled(cfg.work.enable_spawn_capability_breaker),
                ))
                .live_status_manager(Arc::new(LiveStatusManager::new()))
                .dispatcher_stats(Arc::new(DispatcherStats::new(metrics_for_dispatcher)))
                .transcript_path_cache(Arc::new(TranscriptPathCache::new()))
                .run_cost_capture(
                    run_cost_capture_override.unwrap_or_else(transcript_persist::run_cost_capture_for_app),
                )
                .read_admission(read_admission_override.unwrap_or_default())
                .maybe_live_read_admission(live_read_admission_override)
                .maybe_guidance_fetches(guidance_fetches_override)
                .maybe_org_recheck(org_recheck_override)
                .design_docs(design_docs_for_state)
                .pr_diff(pr_diff)
                .pr_files(pr_files)
                .pr_file_contents(pr_file_contents)
                .editorial_deny_tracker(Arc::new(boss_engine_runtime::editorial_hook::DenyTracker::new()))
                .maybe_anthropic_api_key(anthropic_api_key)
                .cube_resolution_error(Arc::new(std::sync::RwLock::new(cube_resolution_error)))
                .utility_model(utility_model)
                .maybe_propose_agent_program(propose_agent_program)
                .worker_pool_size(worker_pool_size)
                .automation_pool_size(automation_pool_size)
                .review_pool_size(review_pool_size)
                .syspolicyd_health(Arc::new(
                    boss_engine_runtime::syspolicyd_monitor::SyspolicydHealth::new(),
                ))
                .work_revision(work_revision)
                .live_worker_board_projection(live_worker_board_projection)
                .app_pid(StdMutex::new(app_pid))
                .boss_pid(StdMutex::new(None))
                .app_session(Arc::new(Mutex::new(None)))
                .ipc_logger(ipc_logger)
                .self_weak(weak_self.clone())
                .driver_quota(driver_quota_override.unwrap_or_else(|| {
                    Arc::new(
                            boss_engine_driver_quota::QuotaCache::new(
                                boss_engine_runtime::grok_quota_refresh::production_probes(
                                    feature_flags_for_state.clone(),
                                ),
                            )
                            .with_credential_probes(
                                boss_engine_runtime::grok_quota_refresh::production_credential_probes(),
                            ),
                        )
                }))
                .feature_flags(feature_flags_for_state)
                .github_traffic_paused_since_epoch_s(std::sync::atomic::AtomicI64::new(
                    initial_github_paused_since_epoch_s,
                ))
                .capability_registry(Arc::new(boss_feature_flags::CapabilityRegistry::new()))
                .pr_state_checker(pr_state_checker_override.unwrap_or_else(|| Arc::new(GhPrStateChecker)))
                .settings(settings_for_state)
                .metrics(metrics_for_state)
                .pr_reconciler_kick(pr_reconciler_kick_for_state)
                .sweep_host(sweep_host_for_state)
                .unpark_reconciler(Arc::new(boss_engine_runtime::unpark_reconcile::UnparkReconciler::new(
                    boss_engine_runtime::unpark_reconcile::UnparkLimits::default(),
                )))
                .max_review_cycles(cfg.work.max_review_cycles)
                .tracker_registry(tracker_registry_for_state)
                .github_auth(github_auth_for_state)
                .trunk_token_store(trunk_token_store_for_state)
                .trunk_client(trunk_client_for_state)
                .tracker_credential_resolver(tracker_credential_resolver)
                .maybe_control_token(control_token_for_state)
                .shutdown_trigger(shutdown_trigger_for_state)
                .build()
        });

        // Register every binary-known counter / gauge handle before
        // any rehydrate or increment runs. `init_all` is empty in
        // phase 1; subsequent phases append one line per new
        // counter module so duplicate-name panics trip during this
        // boot path rather than at runtime (design §"Risks / open
        // questions" item 6).
        crate::metrics_init::init_all(&server_state.metrics);

        // Seed the in-memory registry from `state.db` so monotonic
        // counter totals span engine restarts. Failures are logged
        // and the registry is left at zero — better than refusing to
        // start because the metrics table is corrupted.
        if let Err(err) = boss_metrics::seed_from_db(&server_state.metrics, &server_state.work_db) {
            tracing::warn!(?err, "metrics: seed_from_db failed; starting from zeroed counters",);
        }
        // The GitHub API usage sink is installed later, on the async
        // server-startup path (see `crate::app::server`), not here: it
        // spawns a writer task, and this constructor also runs from
        // synchronous unit tests with no Tokio reactor.

        // Late-bind the runner to the Arc<ServerState>. Going through
        // the WorkerSpawner trait keeps the runner unaware of
        // ServerState's private fields.
        let weak_spawner: Weak<dyn boss_engine_runtime::spawn_flow::WorkerSpawner> =
            Arc::downgrade(&server_state) as Weak<dyn boss_engine_runtime::spawn_flow::WorkerSpawner>;
        if let Some(pane_runner) = pane_runner_for_late_bind {
            pane_runner.set_server_state(weak_spawner);
        }
        pane_releaser.set_server_state(Arc::downgrade(&server_state));
        probe_queuer.set_server_state(Arc::downgrade(&server_state));

        // Late-bind the scheduler kick into the publisher so the
        // conflict-detection path can wake the scheduler after inserting
        // a ready execution. The coordinator must exist before this is
        // called — hence the late bind.
        // Weak: the coordinator owns this publisher, so a strong handle is a cycle.
        let coord_for_kick = Arc::downgrade(&server_state.execution_coordinator);
        publisher_impl.set_kick(move || coord_for_kick.upgrade().iter().for_each(|c| c.kick()));
        let weak_for_queue = Arc::downgrade(&server_state);
        let queue_changed: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            if let Some(state) = weak_for_queue.upgrade() {
                state.schedule_queued_dispatch_republish();
            }
        });
        let _ = server_state
            .background
            .queued_dispatch_changed
            .set(queue_changed.clone());
        publisher_impl.set_queue_changed(move || queue_changed());
        publisher_impl.set_thread_state(Arc::downgrade(&server_state));
        // Restore the dispatch focus set before the first scheduler kick, so
        // a restart never lets out-of-scope rows through while focus is on.
        // It also precedes the queue-order seed below: the stored order is
        // classified under the focus set, and nothing republishes it when the
        // set is restored later.
        dispatch_focus::restore_persisted_dispatch_focus(&server_state);
        // Seed the stored order once; from here it changes only through
        // `refresh_queued_dispatch`.
        server_state.refresh_queued_dispatch();

        // Seed the live-status manager's disabled-slot set from the
        // engine metadata KV — survives restarts of the engine
        // process. Empty on first boot.
        let persisted = load_live_status_disabled_slots(&server_state.work_db);
        server_state.live_status_manager.set_initial_disabled_slots(persisted);

        // Seed the dispatch-pause flag from the engine metadata KV.
        // A persisted pause survives an engine restart — the flag is set
        // here before any scheduler kicks so no executions slip through
        // the gap between boot and pause restoration.
        restore_persisted_dispatch_pause(&server_state.work_db, &server_state.execution_coordinator);

        // Seed the automation-pause flag from the engine metadata KV —
        // independent of the dispatch-pause flag above. Same restart-safety
        // rationale: set before any scheduler kicks so no automation triage
        // pass or automation-pool spawn slips through the gap between boot
        // and pause restoration.
        let (automation_paused, automation_paused_since, automation_paused_reason) =
            load_automation_paused_state(&server_state.work_db);
        if automation_paused {
            // Same graceful-fallback rationale as the dispatch-pause restore
            // above: a garbage persisted reason must not abort engine
            // startup.
            let reason = automation_paused_reason
                .and_then(|r| boss_protocol::PauseReason::new(r).ok())
                .unwrap_or_else(|| {
                    boss_protocol::PauseReason::new(handler_helpers::LEGACY_PAUSE_REASON_FALLBACK)
                        .expect("LEGACY_PAUSE_REASON_FALLBACK is a non-empty literal")
                });
            server_state
                .execution_coordinator
                .pause_automation(automation_paused_since, reason);
            tracing::info!(
                paused_since_epoch_s = automation_paused_since,
                reason = server_state.execution_coordinator.automation_paused_reason().as_deref(),
                "automation: restoring persisted pause state — automation remains \
                 globally paused until `bossctl automation resume` is called",
            );
        }

        // Seed the interactive-pool concurrency cap from the engine metadata
        // KV — independent of the pause flags above. Set before any
        // scheduler kick so the cap is in place before the first drain pass.
        let dispatch_concurrency_limit = load_dispatch_concurrency_limit(&server_state.work_db);
        if dispatch_concurrency_limit != boss_engine_dispatch::coordinator::MAX_CONCURRENT_INTERACTIVE_WORKERS {
            // `load_dispatch_concurrency_limit` already filters out 0, so
            // this can only fail to apply verbatim by clamping — never by
            // rejecting outright.
            match server_state
                .execution_coordinator
                .set_max_concurrent_interactive_workers(dispatch_concurrency_limit)
            {
                Ok(outcome) => tracing::info!(
                    ?outcome,
                    "dispatch: restoring persisted interactive concurrency cap from state.db",
                ),
                Err(err) => tracing::warn!(
                    dispatch_concurrency_limit,
                    %err,
                    "dispatch: persisted interactive concurrency cap rejected — keeping compile-time default",
                ),
            }
        }
        timeline.mark("coordinator_and_subsystems");
        timeline.finish();

        if let Some(stream) = hub_stream {
            pane_viewers::bridge_hub_stream(&server_state, &stream);
            // Apply what the spokes' durable journals received. Receipt does not
            // wait for this, and a restart resumes from the application cursor.
            spoke_projection::start(&server_state, &stream);
            server_state.set_hub_stream(Some(stream));
        }
        Ok(server_state)
    }

    /// Whether `execution_id`'s row has reached a terminal status.
    ///
    /// Used by [`Self::release_worker_pane`] to decide who owns handing a
    /// worker-pool slot back when the app never confirmed the pane teardown.
    /// [`boss_engine_runtime::pool_claim_sweep`] only reconciles claims whose execution is
    /// terminal, so anything else — a live row, a missing row (test and
    /// legacy paths register a slot with no execution behind it), or a DB
    /// read that failed — must fall back to releasing inline rather than
    /// leaving a claim nothing will ever collect. Fail-open on purpose: a
    /// slot leaked forever is worse than one `SlotBusy` rejection.
    fn execution_is_terminal(&self, execution_id: &str) -> bool {
        match self.work_db.get_execution(execution_id) {
            Ok(execution) => execution.status.is_terminal(),
            Err(err) => {
                tracing::debug!(
                    execution_id,
                    ?err,
                    "release_worker_pane: no execution row to classify; releasing the pool claim inline",
                );
                false
            }
        }
    }

    /// Reap the tmux worker allocated for `run_id` and detach its viewer.
    /// Safe to call repeatedly: `take_slot_for_run` returns `None` after the
    /// first call so duplicate releases (completion-detection followed by a
    /// chore-done update or `bossctl agents stop`) don't error out.
    /// Errors talking to the app are logged and swallowed — the slot
    /// mapping has already been removed, so a future release can't
    /// retry without a fresh registration.
    ///
    /// Remote executions release their virtual slot once terminal and proven dead. For local workers,
    /// durable tmux identity and verified teardown are required before removing
    /// the registry entry or returning the workspace lease. Missing identity
    /// or unavailable tmux evidence preserves the worker for rollback/drain.
    /// A verified teardown also clears live-state and detaches its app viewer.
    pub async fn release_worker_pane(&self, run_id: &str) -> PaneReleaseOutcome {
        self.release_worker_pane_with_teardown_policy(run_id, false, false)
            .await
    }

    #[cfg(test)]
    pub(super) async fn release_proven_dead_remote_pane_for_test(&self, run_id: &str) -> PaneReleaseOutcome {
        self.release_worker_pane_with_teardown_policy(run_id, true, false).await
    }

    async fn release_worker_pane_with_teardown_policy(
        &self,
        run_id: &str,
        remote_proven_dead: bool,
        hold_unconfirmed_claim: bool,
    ) -> PaneReleaseOutcome {
        // ACP-backed workers get their graceful protocol close before the
        // process-group reap; this is a no-op for terminal/pane drivers.
        self.close_acp_worker_session(run_id).await;
        let boundary_control = self.boundary_control_for_run(run_id);
        if let Some(control) = &boundary_control
            && let Err(error) = control.stop_delivery()
        {
            tracing::error!(run_id, %error, "could not close native prompt admission before teardown");
        }
        // A spoke worker is stopped by its own host's supervisor; whether it is
        // gone is then decided by the same proof every remote worker needs.
        if !remote_proven_dead {
            self.stop_spoke_worker(run_id).await;
        }
        // Terminal status alone does not prove a remote worker has stopped.
        if self.execution_is_terminal(run_id)
            && self
                .work_db
                .latest_run_host_for_execution(run_id)
                .ok()
                .flatten()
                .is_some_and(|host| host != "local")
            && matches!(self.work_db.tmux_identity_for_execution(run_id), Ok(None))
        {
            if !remote_proven_dead
                && !self
                    .completion_handler
                    .stop_and_confirm_remote_worker_gone(run_id)
                    .await
            {
                return PaneReleaseOutcome::NoLiveWorker;
            }
            self.settle_probes_for_released_run(run_id).await;
            self.worker_registry.take_slot_for_run(run_id);
            if let Some(slot_id) = self.live_worker_states.release_slot_for_run(run_id) {
                self.live_status_manager.stop_slot_for_run(slot_id, run_id);
            }
            self.live_worker_states.release_persona_for_run(run_id);
            self.agent_jsonl_progress_manager.stop_run(run_id);
            self.forget_run_caches(run_id);
            self.forget_approval_watch(run_id);
            boss_engine_runtime::stale_worker_sweep::resolve_stale_worker_attention(&self.work_db, run_id);
            self.broadcast_live_worker_states().await;
            return PaneReleaseOutcome::Reaped;
        }
        if self.reap_tmux_worker(run_id).await != tmux_teardown::TmuxTeardownOutcome::Reaped {
            return PaneReleaseOutcome::NoLiveWorker;
        }
        // A slot leaving the live-state registry can never be visited by
        // the stale-worker sweep again, so resolve any open stale_worker
        // attention here — completion and explicit-stop teardown share this
        // path. Dead-pid reaps resolve it in their shared teardown instead.
        boss_engine_runtime::stale_worker_sweep::resolve_stale_worker_attention(&self.work_db, run_id);
        // A file ingress is prepared before pane spawn, so stop it even when
        // no slot was ever mapped. Cancellation closes the source stream and
        // lets the generic reader flush/drain without blocking teardown.
        if boundary_control.is_some() {
            self.agent_jsonl_progress_manager.drain_run(run_id);
        } else {
            self.agent_jsonl_progress_manager.stop_run(run_id);
        }
        // Settle any probe still waiting for a delivery boundary on this run.
        // The pane is going away, so the boundary the engine committed to when
        // it answered `ProbeQueued` is never going to arrive — leaving the
        // probe in the queue means `bossctl probe-status` reports `queued`
        // forever against a run that no longer exists. Runs *before* the
        // no-slot early return below: a run that never finished spawning can
        // have probes queued against it too (`dispatch_probe_if_idle` leaves
        // them there when no slot is mapped yet).
        self.settle_probes_for_released_run(run_id).await;
        let Some(pane) = self.worker_registry.take_worker_pane_for_run(run_id) else {
            // The tmux worker was reaped even if this engine never adopted its slot.
            return self.detach_untracked_worker_viewer(run_id).await;
        };
        let slot_id = pane.slot_id;
        // Between the drain above and `take_worker_pane_for_run` just now, the slot
        // mapping still read `Some`: a concurrent probe insert guarded on
        // `slot_for_run(...).is_none()` (`requeue_probe_front`,
        // `handle_probe_run`'s post-insert re-check) could have passed that
        // guard and landed a probe on this run's queue in that window. Now
        // that the slot mapping is actually gone, re-run the drain so that
        // probe does not strand reading `queued` forever. Idempotent: a no-op
        // when nothing landed in the window.
        let abandoned_late = self.abandon_pending_probes_for_terminated_run(run_id, "worker pane released");
        self.surface_undelivered_probes(
            run_id,
            &abandoned_late,
            ProbeDeliveryState::Abandoned,
            "the probe was queued in the window between the teardown drain and the slot mapping \
             being taken, against a run that was already going away",
        )
        .await;
        let request = EngineToAppRequest::DetachWorkerPane(boss_protocol::DetachWorkerPaneInput {
            run_id: run_id.to_owned(),
            slot_id,
        });
        // Whether the app has actually told us the slot no longer hosts a
        // pane. This is what gates the WorkerPool handback below — see
        // `PANE_RELEASE_ACK_TIMEOUT` and the release site for why an
        // unconfirmed teardown must not be reported to the pool as "free".
        let pane_confirmed_released = match self.send_to_app(request, PANE_RELEASE_ACK_TIMEOUT).await {
            Ok(EngineToAppResponse::DetachWorkerPane { result: Ok(_) }) => {
                tracing::info!(run_id, slot_id, "detached tmux-hosted worker pane");
                true
            }
            Ok(EngineToAppResponse::DetachWorkerPane {
                result: Err(EngineToAppError::UnknownSlot),
            }) => {
                tracing::debug!(
                    run_id,
                    slot_id,
                    "release_worker_pane: app reports tmux viewer already detached",
                );
                true
            }
            Ok(other) => {
                tracing::warn!(
                    run_id,
                    slot_id,
                    ?other,
                    "release_worker_pane: app returned unexpected response",
                );
                false
            }
            // A disconnected app may still display its viewer until it reconnects.
            Err(SendToAppError::NotRegistered) => {
                tracing::warn!(
                    run_id,
                    slot_id,
                    "release_worker_pane: no app session registered; cannot confirm the pane is \
                     actually gone, treating as unconfirmed",
                );
                false
            }
            Err(err) => {
                tracing::warn!(?err, run_id, slot_id, "release_worker_pane: failed");
                false
            }
        };
        // Preserve the existing viewer-slot acknowledgement contract: terminal
        // claims with an unconfirmed detach are handed back by pool_claim_sweep.
        // Transient recovery terminalizes after preservation, so it explicitly
        // retains unconfirmed claims until then. Other nonterminal callers
        // release here because the sweep only considers terminal rows.
        // The tmux process has already been reaped.
        if let Some(worker_id) = boss_execution_contracts::try_worker_id_for_slot(slot_id) {
            let sweep_owns_handback =
                !pane_confirmed_released && (hold_unconfirmed_claim || self.execution_is_terminal(run_id));
            if sweep_owns_handback {
                tracing::warn!(
                    run_id,
                    slot_id,
                    grace_secs = boss_engine_runtime::pool_claim_sweep::LEAK_GRACE_SECS,
                    "release_worker_pane: app never confirmed the pane teardown; holding the worker \
                     pool claim so a fresh dispatch cannot land on a slot the app may still host \
                     (pool_claim_sweep reconciles it)",
                );
            } else {
                self.execution_coordinator
                    .release_worker_and_kick(&worker_id, run_id, None)
                    .await;
            }
        }
        // Dispatch can reuse the slot during the viewer-detach await or
        // the pool release above. Only retire this run's live state.
        self.live_worker_states.release_slot_for_run(run_id);
        // Tear down the per-slot live-status task. The manager
        // doesn't await the task's exit so a wedged Anthropic call
        // can't block the release path.
        self.live_status_manager.stop_slot_for_run(slot_id, run_id);
        // Bounded per-run caches; work_runs remains the durable source.
        self.forget_run_caches(run_id);
        self.forget_approval_watch(run_id);
        self.broadcast_live_worker_states().await;
        // A slot was mapped, so a worker had finished spawning: its pane
        // was torn down and (above) its OS process tree signalled. Report
        // `Reaped` so the caller may free the workspace lease.
        PaneReleaseOutcome::Reaped
    }

    pub(super) fn forget_run_caches(&self, run_id: &str) {
        self.transcript_path_cache.forget(run_id);
        self.run_cost_capture.forget(run_id);
        self.agy_background_tasks.forget(run_id);
        self.wait_registry.forget(run_id);
        if self
            .work_db
            .get_execution(run_id)
            .is_ok_and(|execution| execution.status.is_terminal())
        {
            for prefix in ["kiro_credit_recovery", "kiro_pending_resume"] {
                if let Err(error) = self.work_db.delete_metadata(&format!("{prefix}.{run_id}")) {
                    tracing::warn!(run_id, %error, "could not clean settled Kiro recovery");
                }
            }
        }
    }

    pub(super) fn next_fanout_seq(&self) -> u64 {
        self.background.next_fanout_seq.fetch_add(1, Ordering::AcqRel) + 1
    }

    pub(super) fn current_fanout_seq(&self) -> u64 {
        self.background.next_fanout_seq.load(Ordering::Acquire)
    }

    fn current_work_revision(&self) -> u64 {
        self.work_revision.load(Ordering::SeqCst)
    }

    fn bump_work_revision(&self) -> u64 {
        self.work_revision.fetch_add(1, Ordering::SeqCst) + 1
    }
}

/// Enable the transient-recovery sweep to nudge a live idle worker via
/// the same tmux pane-input path that `bossctl agents send` uses.
/// `Arc<ServerState>` can then be coerced to `Arc<dyn WorkerNudger>`.
#[async_trait]
impl boss_engine_runtime::transient_recovery::WorkerNudger for ServerState {
    async fn nudge_worker(&self, run_id: &str, text: String) -> Result<(), String> {
        self.send_input_to_worker(run_id, text)
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    fn verified_kiro_resume_enabled(&self) -> bool {
        self.feature_flags.is_enabled("kiro_verified_resume")
    }

    async fn resume_failed_turn_worker(
        &self,
        run_id: &str,
        text: String,
        skip_interrupt: bool,
    ) -> Result<(), boss_engine_runtime::transient_recovery::ResumeTurnError> {
        use boss_engine_runtime::transient_recovery::ResumeTurnError;
        if self.verified_kiro_resume_enabled() {
            return self.resume_kiro_turn_verified(run_id, text, skip_interrupt).await;
        }
        let control = self
            .boundary_control_for_run(run_id)
            .ok_or_else(|| ResumeTurnError::WorkerLost("no native boundary control".into()))?;
        if !control
            .input_ready()
            .map_err(|error| ResumeTurnError::Resumable(error.to_string()))?
        {
            let mut pane = self.capture_worker(run_id).await.map_err(ResumeTurnError::Resumable)?;
            if !skip_interrupt && boss_engine_driver::kiro::turn_failure::from_pane(&pane).is_none() {
                self.interrupt_worker_pane(run_id)
                    .await
                    .map_err(|error| ResumeTurnError::Resumable(error.to_string()))?;
                if control
                    .input_ready()
                    .map_err(|error| ResumeTurnError::Resumable(error.to_string()))?
                {
                    return self
                        .nudge_worker(run_id, text)
                        .await
                        .map_err(ResumeTurnError::Resumable);
                }
                pane = self.capture_worker(run_id).await.map_err(ResumeTurnError::Resumable)?;
            }
            control
                .prepare_failed_turn_retry(&pane)
                .map_err(|error| ResumeTurnError::Resumable(error.to_string()))?;
        }
        self.nudge_worker(run_id, text)
            .await
            .map_err(ResumeTurnError::Resumable)
    }

    async fn settle_failed_turn_worker(&self, run_id: &str) -> Result<(), String> {
        self.settle_pending_kiro_resume(run_id)
            .await
            .map_err(|error| format!("{error:#}"))
    }

    async fn resume_throttled_turn_worker(
        &self,
        run_id: &str,
        text: String,
    ) -> Result<(), boss_engine_runtime::transient_recovery::ResumeTurnError> {
        use boss_engine_runtime::transient_recovery::ResumeTurnError;
        if !self
            .feature_flags
            .is_enabled(boss_feature_flags::KIRO_THROTTLE_TURN_RECOVERY_FLAG)
        {
            return Err(ResumeTurnError::Resumable(
                "kiro throttle-turn recovery is disabled".into(),
            ));
        }
        let control = self
            .boundary_control_for_run(run_id)
            .ok_or_else(|| ResumeTurnError::WorkerLost("no native boundary control".into()))?;
        // The throttled turn already ended; Escape cannot settle Kiro's
        // un-started placeholder prompt, so release it instead of interrupting.
        if !control
            .input_ready()
            .map_err(|error| ResumeTurnError::Resumable(error.to_string()))?
        {
            control
                .prepare_throttled_turn_retry()
                .map_err(|error| ResumeTurnError::Resumable(error.to_string()))?;
        }
        if self.verified_kiro_resume_enabled() {
            return self.resume_kiro_turn_verified(run_id, text, true).await;
        }
        self.nudge_worker(run_id, text)
            .await
            .map_err(ResumeTurnError::Resumable)
    }

    fn feature_enabled(&self, flag: &str) -> bool {
        self.feature_flags.is_enabled(flag)
    }

    async fn interrupt_credit_worker(&self, run_id: &str) -> Result<(), String> {
        self.interrupt_worker_pane(run_id)
            .await
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    async fn capture_worker(&self, run_id: &str) -> Result<String, String> {
        let session = self
            .worker_registry
            .pane_for_run(run_id)
            .and_then(|pane| pane.tmux_session_name)
            .ok_or_else(|| "no local worker pane".to_owned())?;
        self.tmux_for_pane_delivery(run_id)
            .map_err(|error| error.to_string())?
            .capture_pane(&session)
            .await
            .map_err(|error| error.to_string())
    }

    async fn broadcast_live_states(&self) {
        ServerState::broadcast_live_worker_states(self).await;
    }
}

#[async_trait::async_trait]
impl boss_engine_runtime::external_tracker::reconcile::WorkInvalidationPublisher for ServerState {
    async fn publish_work_item_invalidated(&self, product_id: &str, work_item_id: &str, reason: &str) {
        self.publisher
            .publish_work_item_changed(product_id, work_item_id, reason)
            .await;
    }
}

pub use broker_publisher::BrokerExecutionPublisher;
use decision_notifications::DecisionNotifications;
#[cfg(test)]
use frontend_connection::handle_frontend_connection;
use session_queue::*;
