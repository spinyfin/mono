use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, Weak};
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
use boss_execution_contracts::{CubeClient, ExecutionPublisher, ExecutionRunner, LifecycleServices, WorkerPool};
use boss_protocol::{
    DispatchAdmissionEntryPoint, EngineToAppError, EngineToAppRequest, EngineToAppResponse, FocusWorkerPaneInput,
    FrontendEvent, FrontendEventEnvelope, FrontendRequest, GitHubAuthStateDto, HostedPaneState, HostedPaneStatus,
    InvalidationClass, ListHostedPanesInput, OpenDocumentInput, OrgAuthState, RequestExecutionInput,
    RevealWorkItemInput, TOPIC_DRIVER_TRAFFIC_SPLIT, TOPIC_ENGINE_HEALTH, TOPIC_GITHUB_AUTH, TOPIC_WORK_PRODUCTS,
    TOPIC_WORKER_LIVE_STATES, TopicEventPayload, comment_topic, editorial_actions_topic, probe_topic,
    work_product_topic,
};
use boss_rpc_reporting::{activity, attention_report, cost, history};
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
mod operator_runtime;
mod pane_delivery;
mod pane_ops;
mod pane_provider_limit;
mod pane_release;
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
mod research_workspace;
mod review;
mod review_ci_rebase;
mod review_conflict_merge;
mod review_guide;
mod review_start;
mod rpc_handlers;
mod run_writes;
mod runtime_callbacks;
mod selected_product;
mod server;
mod server_post_bind;
mod server_state_construction;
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
mod worker_spawner;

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

pub use broker_publisher::BrokerExecutionPublisher;
use decision_notifications::DecisionNotifications;
#[cfg(test)]
use frontend_connection::handle_frontend_connection;
use session_queue::*;
