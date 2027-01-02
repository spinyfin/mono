//! Client session gRPC router, independent of the legacy frontend socket.

pub mod auth_interceptor;
pub mod board_service;
mod coordinator_mapping;
pub mod coordinator_service;
pub mod document;
pub mod limits;
pub mod merge_status;
pub mod method_policy;
pub mod owner_questions;
pub mod pagination;
mod pairing_invite;
pub mod review_guide;
pub mod runbook_service;
pub mod session_service;
mod stream_gate;
pub mod tailscale;
mod transport;

use anyhow::{Context, Result, bail};
use auth_interceptor::{ClientAuthInterceptor, LocalPeerClass};
use board_service::Boards;
use boss_client_auth::{
    ClientApiConfig, ClientAuthStore, ClientListenerPlan, ClientTlsSource, TlsIdentitySpec,
    load_or_create_tls_identity, load_override_tls_identity,
};
use boss_feature_flags::{CLIENT_API_LIMITS_FLAG, CLIENT_NETWORK_API_FLAG, FeatureFlagsStore};
use boss_protocol_client::v1::board_service_server::BoardServiceServer;
use boss_protocol_client::v1::coordinator_service_server::CoordinatorServiceServer;
use boss_protocol_client::v1::runbook_service_server::RunbookServiceServer;
use boss_protocol_client::v1::session_service_server::SessionServiceServer;
use coordinator_service::Coordinators;
use futures::{StreamExt, stream};
use pairing_invite::RemoteEndpoint;
use runbook_service::Runbooks;
use session_service::Sessions;
use std::net::SocketAddr;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;
use tokio::{
    net::{TcpListener, UnixListener},
    sync::watch,
};
use tonic::transport::Server;

pub use board_service::{
    BoardChange, BoardRuntime, BoardWriteCaller, NavigatorHub, NavigatorProductSnapshot, ScreenshotContent,
    ScreenshotMetadata, WorkItemScreenshotsList,
};
pub use boss_client_auth::ClientApiConfig as ApiConfig;
pub use boss_protocol_client::v1::{
    AnswerOwnerQuestionRequest as ClientAnswerOwnerQuestionRequest,
    AnswerOwnerQuestionResponse as ClientAnswerOwnerQuestionResponse, EngineHealth, EngineStatus,
    GetReviewGuideResponse as ClientReviewGuide, ListAttachmentsResponse as ClientAttachments,
    MarkUnverifiableStepDoneRequest as ClientMarkUnverifiableStepDoneRequest,
    MarkUnverifiableStepDoneResponse as ClientMarkUnverifiableStepDoneResponse, MergeOutcome as ClientMergeOutcome,
    MergeRefusalReason as ClientMergeRefusalReason, MergeWhenReadyRequest as ClientMergeWhenReadyRequest,
    MergeWhenReadyResponse as ClientMergeWhenReadyResponse, OwnerQuestion as ClientOwnerQuestion,
    OwnerQuestionAnswer as ClientOwnerQuestionAnswer, OwnerQuestionAnswerOutcome as ClientOwnerQuestionAnswerOutcome,
    OwnerQuestionPerItemAnswer as ClientOwnerQuestionPerItemAnswer, ProductSummary,
    RecordLocalSigningCheckResponse as ClientRecordLocalSigningCheckResponse, ResetReason as ClientResetReason,
    RunCheckRequest as ClientRunCheckRequest, RunCheckResponse as ClientRunCheckResponse,
    RunCheckStepResult as ClientRunCheckStepResult, RunbookCheckReason as ClientRunbookCheckReason,
    RunbookSnapshot as ClientRunbookSnapshot, RunbookStep as ClientRunbookStep,
    RunbookStepState as ClientRunbookStepState,
    SetDescriptionChecklistItemRequest as ClientSetDescriptionChecklistItemRequest, WorkItem as ClientWorkItem,
    owner_question_answer as client_owner_question_answer, runbook_frame as client_runbook_frame,
};
pub use coordinator_service::{CoordinatorRuntime, InstanceSnapshot};
pub use method_policy::{
    AuthMode, DISABLED_FLAG_TRAILER, ExtraServices, LocalAccess, LocalOperationAdmission, MethodPolicy,
    MethodPolicyTable, core_policies, disabled_by_flag_status,
};
pub use pagination::paginate_by_bytes;
pub use runbook_service::{
    RunbookCaller, RunbookChange, RunbookHub, RunbookRuntime, RunbookSnapshotState, StepActionExecutor,
    UnconfiguredStepActionExecutor, build_runbook_snapshot, build_runbook_snapshot_from_markdown,
    is_start_step_agent_state_legal, proto_step_state, summarize_steps, summary_from_projection,
};
pub use tonic::Status;

/// Keeps startup arguments independent of the app crate's private state.
pub struct ClientServer;

/// Dropping the handle shuts down the router and its status streams.
pub struct RunningServer {
    pub local_path: PathBuf,
    pub remote_address: Option<SocketAddr>,
    status_watchers: watch::Receiver<usize>,
    shutdown: watch::Sender<bool>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for RunningServer {
    fn drop(&mut self) {
        self.shutdown.send_replace(true);
    }
}

impl RunningServer {
    pub fn subscribe_shutdown(&self) -> watch::Receiver<bool> {
        self.shutdown.subscribe()
    }

    pub fn subscribe_status_watchers(&self) -> watch::Receiver<usize> {
        self.status_watchers.clone()
    }

    pub async fn shutdown(mut self) {
        self.shutdown.send_replace(true);
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
pub struct ClientServerStart {
    path: PathBuf,
    config: ClientApiConfig,
    fixture: bool,
    auth: ClientAuthStore,
    flags: Arc<FeatureFlagsStore>,
    classify: Arc<dyn Fn(i32) -> LocalPeerClass + Send + Sync>,
    status: watch::Receiver<EngineStatus>,
    coordinator: Option<Arc<dyn CoordinatorRuntime>>,
    board: Option<Arc<dyn BoardRuntime>>,
    runbook: Option<Arc<dyn RunbookRuntime>>,
    step_action_executor: Option<Arc<dyn StepActionExecutor>>,
    navigator_ring_capacity: Option<usize>,
    local_admission: Option<Arc<dyn LocalOperationAdmission>>,
    #[builder(default)]
    extra_services: Vec<Arc<dyn ExtraServices>>,
}

impl ClientServer {
    pub async fn start(
        path: PathBuf,
        config: ClientApiConfig,
        fixture: bool,
        auth: ClientAuthStore,
        flags: Arc<FeatureFlagsStore>,
        classify: Arc<dyn Fn(i32) -> LocalPeerClass + Send + Sync>,
        status: watch::Receiver<EngineStatus>,
    ) -> Result<RunningServer> {
        Self::serve(
            ClientServerStart::builder()
                .path(path)
                .config(config)
                .fixture(fixture)
                .auth(auth)
                .flags(flags)
                .classify(classify)
                .status(status)
                .build(),
        )
        .await
    }

    pub async fn start_with_coordinator(start: ClientServerStart) -> Result<RunningServer> {
        Self::serve(start).await
    }

    async fn serve(start: ClientServerStart) -> Result<RunningServer> {
        let ClientServerStart {
            path,
            config,
            fixture,
            auth,
            flags,
            classify,
            status,
            coordinator,
            board,
            runbook,
            step_action_executor,
            navigator_ring_capacity,
            local_admission,
            extra_services,
        } = start;
        if !fixture {
            let parent = path.parent().context("client socket has no parent directory")?;
            ensure_private_parent(parent)?;
        }
        let plan = config.listener_plan(fixture)?;
        let (endpoint_tx, endpoint_rx) = watch::channel(None);
        let (remote_address, remote_incoming) = match plan {
            Some(plan) if flags.is_enabled(CLIENT_NETWORK_API_FLAG) => {
                match bind_remote(&plan, fixture, &endpoint_tx).await {
                    Ok((listener, tls)) => match listener.local_addr() {
                        Ok(address) => (Some(address), transport::remote(listener, tls, flags.clone(), fixture)),
                        Err(error) => {
                            tracing::warn!(%error, "client API remote listener address unavailable; serving local socket only");
                            (
                                None,
                                transport::deferred_remote(plan, flags.clone(), fixture, endpoint_tx.clone()),
                            )
                        }
                    },
                    Err(error) => {
                        tracing::warn!(%error, "client API remote TLS listener unavailable; serving local socket only");
                        (
                            None,
                            transport::deferred_remote(plan, flags.clone(), fixture, endpoint_tx.clone()),
                        )
                    }
                }
            }
            Some(plan) => {
                tracing::info!("client_network_api disabled; deferring remote listener setup");
                (
                    None,
                    transport::deferred_remote(plan, flags.clone(), fixture, endpoint_tx.clone()),
                )
            }
            None => (None, stream::pending().boxed()),
        };
        let local = bind_local(&path).await?;
        let local_incoming = transport::local(local, classify);
        let (shutdown, mut shutdown_rx) = watch::channel(false);
        let (status_watchers_tx, status_watchers_rx) = watch::channel(0usize);
        let board_hub = board.map(|runtime| match navigator_ring_capacity {
            Some(capacity) => NavigatorHub::with_capacity(runtime, capacity),
            None => NavigatorHub::new(runtime),
        });
        let board_listener = board_hub
            .as_ref()
            .map(|hub| hub.spawn_change_listener(shutdown_rx.clone()));
        let runbook_hub = runbook.map(RunbookHub::new);
        let runbook_listener = runbook_hub
            .as_ref()
            .map(|hub| hub.spawn_change_listener(shutdown_rx.clone()));
        let step_actions: Arc<dyn StepActionExecutor> =
            step_action_executor.unwrap_or_else(|| Arc::new(UnconfiguredStepActionExecutor));
        if let Some(runtime) = coordinator.clone() {
            let mut revocations = auth.subscribe_revocations();
            let auth = auth.clone();
            tokio::spawn(async move {
                loop {
                    match revocations.recv().await {
                        Ok(device_id) => {
                            coordinator_service::stop_revoked_device(&runtime, &device_id).await;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                            tracing::warn!(
                                skipped,
                                "paired-device revocation notifications lagged; reconciling coordinator instances"
                            );
                            coordinator_service::reconcile_revoked_device_instances(&runtime, &auth).await;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            });
        }
        let mut all_policies = method_policy::core_policies();
        for group in &extra_services {
            all_policies.extend(group.policies());
        }
        let policy_table = MethodPolicyTable::from_policies(all_policies);
        let auth_interceptor = ClientAuthInterceptor {
            store: auth,
            flags: flags.clone(),
            local_admission,
        };
        let generation_config = GenerationConfig::builder()
            .auth_interceptor(auth_interceptor)
            .policy_table(policy_table)
            .extra_services(Arc::new(extra_services))
            .status(status)
            .status_watchers_tx(status_watchers_tx)
            .endpoint_rx(endpoint_rx)
            .maybe_coordinator(coordinator)
            .maybe_board_hub(board_hub)
            .maybe_runbook_hub(runbook_hub)
            .step_actions(step_actions)
            .build();
        let mut limits_changes = flags.subscribe(CLIENT_API_LIMITS_FLAG);
        // One accept task owns the listener for the process lifetime. Each
        // tonic generation receives already-accepted connections over a channel
        // so a reload never contends on `incoming.next()` and can take new
        // connections while the previous generation drains.
        let mut listener_incoming = Some(stream::select(local_incoming, remote_incoming).boxed());
        let accept_target: Arc<std::sync::Mutex<Option<AcceptTarget>>> = Arc::new(std::sync::Mutex::new(None));
        let cleanup = path.clone();
        let task = tokio::spawn(async move {
            let mut accept_task: Option<tokio::task::JoinHandle<()>> = None;
            let mut active: Option<ActiveGeneration> = None;
            let mut retiring: Option<ActiveGeneration> = None;
            loop {
                if *shutdown_rx.borrow() {
                    break;
                }
                if let Some(rx) = &mut limits_changes {
                    let _ = rx.borrow_and_update();
                }
                let active_limits = limits::ClientApiLimits::for_flags(&flags);
                let generation = spawn_server_generation(active_limits, generation_config.clone());
                {
                    let mut target = accept_target.lock().expect("client gRPC accept target lock");
                    *target = Some(AcceptTarget {
                        tx: generation.inbox,
                        force_close: generation.force_close.subscribe(),
                    });
                }
                if let Some(incoming) = listener_incoming.take() {
                    accept_task = Some(spawn_accept_loop(incoming, accept_target.clone(), shutdown_rx.clone()));
                }
                if let Some(previous) = retiring.take() {
                    tokio::spawn(drain_generation(previous));
                }
                let mut gen_task = generation.task;
                active = Some(ActiveGeneration {
                    shutdown: generation.shutdown,
                    force_close: generation.force_close,
                    task: None,
                });
                let mut reload = false;
                loop {
                    tokio::select! {
                        biased;
                        result = &mut gen_task => {
                            if let Err(error) = result {
                                tracing::error!(%error, "client gRPC router task panicked");
                            }
                            active = None;
                            break;
                        }
                        _ = async {
                            if !*shutdown_rx.borrow() {
                                let _ = shutdown_rx.changed().await;
                            }
                        } => {
                            if let Some(current) = active.as_mut() {
                                current.task = Some(gen_task);
                            }
                            break;
                        }
                        changed = async {
                            match &mut limits_changes {
                                Some(rx) => rx.changed().await,
                                None => std::future::pending().await,
                            }
                        } => {
                            match changed {
                                Err(_) => limits_changes = None,
                                Ok(()) => {
                                    let next_limits = limits::ClientApiLimits::for_flags(&flags);
                                    if next_limits != active_limits {
                                        tracing::info!(
                                            enabled = next_limits.is_some(),
                                            "client_api_limits changed; reloading client gRPC server"
                                        );
                                        reload = true;
                                        if let Some(mut current) = active.take() {
                                            current.task = Some(gen_task);
                                            retiring = Some(current);
                                        }
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
                if !reload || *shutdown_rx.borrow() {
                    break;
                }
            }
            {
                let mut target = accept_target.lock().expect("client gRPC accept target lock");
                *target = None;
            }
            if let Some(previous) = retiring.take() {
                drain_generation(previous).await;
            }
            if let Some(current) = active.take() {
                drain_generation(current).await;
            }
            if let Some(accept) = accept_task.take() {
                accept.abort();
            }
            if let Some(listener) = board_listener {
                let _ = listener.await;
            }
            if let Some(listener) = runbook_listener {
                let _ = listener.await;
            }
            if let Err(error) = tokio::fs::remove_file(cleanup).await {
                tracing::warn!(%error, "remove client gRPC socket");
            }
        });
        Ok(RunningServer {
            local_path: path,
            remote_address,
            status_watchers: status_watchers_rx,
            shutdown,
            task: Some(task),
        })
    }
}

const RELOAD_DRAIN_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

struct ActiveGeneration {
    shutdown: watch::Sender<bool>,
    force_close: watch::Sender<bool>,
    task: Option<tokio::task::JoinHandle<()>>,
}

struct SpawnedGeneration {
    shutdown: watch::Sender<bool>,
    force_close: watch::Sender<bool>,
    inbox: tokio::sync::mpsc::UnboundedSender<std::io::Result<CancelableConnection>>,
    task: tokio::task::JoinHandle<()>,
}

#[derive(Clone)]
struct AcceptTarget {
    tx: tokio::sync::mpsc::UnboundedSender<std::io::Result<CancelableConnection>>,
    force_close: watch::Receiver<bool>,
}

#[derive(Clone, bon::Builder)]
struct GenerationConfig {
    auth_interceptor: ClientAuthInterceptor,
    policy_table: MethodPolicyTable,
    extra_services: Arc<Vec<Arc<dyn ExtraServices>>>,
    status: watch::Receiver<EngineStatus>,
    status_watchers_tx: watch::Sender<usize>,
    endpoint_rx: watch::Receiver<Option<RemoteEndpoint>>,
    coordinator: Option<Arc<dyn CoordinatorRuntime>>,
    board_hub: Option<Arc<NavigatorHub>>,
    runbook_hub: Option<Arc<RunbookHub>>,
    step_actions: Arc<dyn StepActionExecutor>,
}

fn spawn_server_generation(
    active_limits: Option<limits::ClientApiLimits>,
    config: GenerationConfig,
) -> SpawnedGeneration {
    let GenerationConfig {
        auth_interceptor,
        policy_table,
        extra_services,
        status,
        status_watchers_tx,
        endpoint_rx,
        coordinator,
        board_hub,
        runbook_hub,
        step_actions,
    } = config;
    let (gen_shutdown_tx, gen_shutdown_rx) = watch::channel(false);
    let (force_close_tx, _) = watch::channel(false);
    let (inbox_tx, mut inbox_rx) = tokio::sync::mpsc::unbounded_channel();
    let policy_layer = method_policy::MethodPolicyLayer {
        auth: auth_interceptor.clone(),
        table: policy_table,
    };
    let sessions = Sessions::builder()
        .auth(auth_interceptor.clone())
        .status(status)
        .status_watchers(status_watchers_tx)
        .shutdown(gen_shutdown_rx.clone())
        .endpoint(endpoint_rx)
        .maybe_coordinator(coordinator.clone())
        .step_actions(step_actions.clone())
        .build();
    let coordinators = Coordinators {
        auth: auth_interceptor.clone(),
        runtime: coordinator,
        shutdown: gen_shutdown_rx.clone(),
    };
    let boards = Boards {
        auth: auth_interceptor.clone(),
        hub: board_hub,
        shutdown: gen_shutdown_rx.clone(),
    };
    let runbooks = Runbooks {
        auth: auth_interceptor,
        hub: runbook_hub,
        step_actions,
        shutdown: gen_shutdown_rx,
    };
    let mut session_service = SessionServiceServer::new(sessions);
    let mut coordinator_service = CoordinatorServiceServer::new(coordinators);
    let mut board_service = BoardServiceServer::new(boards);
    let mut runbook_service = RunbookServiceServer::new(runbooks);
    let max_frame_bytes = active_limits.map(|limits| limits.max_frame_bytes);
    let mut server = Server::builder();
    if let Some(limits) = active_limits {
        session_service = session_service
            .max_decoding_message_size(limits.max_frame_bytes)
            .max_encoding_message_size(limits.max_frame_bytes);
        coordinator_service = coordinator_service
            .max_decoding_message_size(limits.max_frame_bytes)
            .max_encoding_message_size(limits.max_frame_bytes);
        board_service = board_service
            .max_decoding_message_size(limits.max_frame_bytes)
            .max_encoding_message_size(limits.max_frame_bytes);
        runbook_service = runbook_service
            .max_decoding_message_size(limits.max_frame_bytes)
            .max_encoding_message_size(limits.max_frame_bytes);
        server = server
            .http2_keepalive_interval(Some(limits.http2_keepalive_interval))
            .http2_keepalive_timeout(Some(limits.http2_keepalive_timeout));
    } else {
        tracing::info!("client_api_limits disabled; using tonic transport defaults");
    }
    let mut routes = tonic::service::Routes::builder();
    routes
        .add_service(session_service)
        .add_service(coordinator_service)
        .add_service(board_service)
        .add_service(runbook_service);
    for group in extra_services.iter() {
        group.register(&mut routes, max_frame_bytes);
    }
    let routes = routes.routes();
    // tonic 0.12.3's `serve_with_incoming_shutdown` uses an unbiased `select!`
    // over the shutdown future and `incoming.next()`. A never-ready signal
    // keeps the generation alive until its inbox sender is dropped, which
    // ends `gen_incoming` and is how a reload hands accepts to the replacement
    // without waiting for old connections.
    let gen_incoming = async_stream::stream! {
        while let Some(item) = inbox_rx.recv().await {
            yield item;
        }
    };
    let task = tokio::spawn(async move {
        if let Err(error) = server
            .layer(policy_layer)
            .add_routes(routes)
            .serve_with_incoming_shutdown(gen_incoming, std::future::pending::<()>())
            .await
        {
            tracing::error!(%error, "client gRPC router stopped");
        }
    });
    SpawnedGeneration {
        shutdown: gen_shutdown_tx,
        force_close: force_close_tx,
        inbox: inbox_tx,
        task,
    }
}

async fn drain_generation(mut generation: ActiveGeneration) {
    generation.shutdown.send_replace(true);
    let Some(mut task) = generation.task.take() else {
        return;
    };
    tokio::select! {
        _ = &mut task => {}
        _ = tokio::time::sleep(RELOAD_DRAIN_GRACE) => {
            tracing::warn!(
                grace_secs = RELOAD_DRAIN_GRACE.as_secs(),
                "client gRPC generation did not drain before deadline; force-closing remaining connections"
            );
            generation.force_close.send_replace(true);
            let _ = tokio::time::timeout(std::time::Duration::from_secs(1), &mut task).await;
            task.abort();
        }
    }
}

struct CancelableConnection {
    inner: transport::Connection,
    force_close: watch::Receiver<bool>,
    force_fut: std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send>>,
}

impl CancelableConnection {
    fn new(inner: transport::Connection, force_close: watch::Receiver<bool>) -> Self {
        let mut wait_rx = force_close.clone();
        let force_fut = Box::pin(async move {
            loop {
                if *wait_rx.borrow() {
                    return true;
                }
                if wait_rx.changed().await.is_err() {
                    return false;
                }
            }
        });
        Self {
            inner,
            force_close,
            force_fut,
        }
    }

    fn is_force_closed(&mut self, cx: &mut std::task::Context<'_>) -> bool {
        if *self.force_close.borrow() {
            return true;
        }
        matches!(self.force_fut.as_mut().poll(cx), std::task::Poll::Ready(true))
    }

    fn closed_error() -> std::io::Error {
        std::io::Error::new(
            std::io::ErrorKind::ConnectionAborted,
            "client gRPC server generation force-closed",
        )
    }
}

impl tonic::transport::server::Connected for CancelableConnection {
    type ConnectInfo = <transport::Connection as tonic::transport::server::Connected>::ConnectInfo;
    fn connect_info(&self) -> Self::ConnectInfo {
        self.inner.connect_info()
    }
}

impl tokio::io::AsyncRead for CancelableConnection {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        if self.is_force_closed(cx) {
            return std::task::Poll::Ready(Err(Self::closed_error()));
        }
        std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl tokio::io::AsyncWrite for CancelableConnection {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        if self.is_force_closed(cx) {
            return std::task::Poll::Ready(Err(Self::closed_error()));
        }
        std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        if self.is_force_closed(cx) {
            return std::task::Poll::Ready(Err(Self::closed_error()));
        }
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        if self.is_force_closed(cx) {
            return std::task::Poll::Ready(Err(Self::closed_error()));
        }
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

fn spawn_accept_loop(
    mut incoming: futures::stream::BoxStream<'static, std::io::Result<transport::Connection>>,
    target: Arc<std::sync::Mutex<Option<AcceptTarget>>>,
    mut shutdown: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            if *shutdown.borrow() {
                break;
            }
            tokio::select! {
                biased;
                _ = shutdown.changed() => break,
                item = incoming.next() => {
                    let Some(item) = item else {
                        break;
                    };
                    let Some(current) = target
                        .lock()
                        .expect("client gRPC accept target lock")
                        .clone()
                    else {
                        continue;
                    };
                    let wrapped = item.map(|conn| CancelableConnection::new(conn, current.force_close.clone()));
                    let _ = current.tx.send(wrapped);
                }
            }
        }
    })
}

pub(crate) async fn bind_remote(
    plan: &ClientListenerPlan,
    fixture: bool,
    endpoint: &watch::Sender<Option<RemoteEndpoint>>,
) -> Result<(TcpListener, tokio_rustls::TlsAcceptor)> {
    let address = tailscale::resolve(plan.listen, fixture).await?;
    let spec = TlsIdentitySpec::builder().ip_sans(vec![address.ip()]).build();
    let tls_source = plan.tls.clone();
    let identity = tokio::task::spawn_blocking(move || match tls_source {
        ClientTlsSource::ManagedDir(dir) => load_or_create_tls_identity(&dir, &spec, SystemTime::now()),
        ClientTlsSource::OverrideFiles { cert, key } => load_override_tls_identity(&cert, &key),
    })
    .await??;
    let tls = tokio_rustls::TlsAcceptor::from(Arc::new(identity.server_config()?));
    let listener = TcpListener::bind(address)
        .await
        .context("bind client API TLS listener")?;
    // The bound address, not the planned one: a fixture may ask for port 0.
    let bound = listener.local_addr().context("read client API listener address")?;
    endpoint.send_replace(Some(RemoteEndpoint::new(bound, &identity)));
    Ok((listener, tls))
}

fn ensure_private_parent(parent: &Path) -> Result<()> {
    let Some(problem) = boss_engine_utils::host::private_directory_problem(parent)? else {
        return Ok(());
    };
    let metadata = std::fs::symlink_metadata(parent)?;
    if metadata.is_dir() && metadata.uid() == boss_engine_utils::host::effective_uid() && metadata.mode() & 0o077 != 0 {
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))
            .with_context(|| format!("tighten client socket parent directory {}", parent.display()))?;
        if let Some(still_problem) = boss_engine_utils::host::private_directory_problem(parent)? {
            bail!("client socket requires a private state directory: {still_problem} (initial: {problem})");
        }
        tracing::info!(
            directory = %parent.display(),
            "tightened client socket parent directory permissions to 0700"
        );
        return Ok(());
    }
    bail!("client socket requires a private state directory: {problem}");
}

async fn bind_local(path: &Path) -> Result<UnixListener> {
    if let Ok(metadata) = tokio::fs::symlink_metadata(path).await {
        if !metadata.file_type().is_socket() {
            bail!("client gRPC path is not a socket: {}", path.display());
        }
        match std::os::unix::net::UnixStream::connect(path) {
            Ok(_) => bail!("client gRPC socket already has a live listener"),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                ) => {}
            Err(error) => return Err(error.into()),
        }
        tokio::fs::remove_file(path).await?;
    }
    let listener = UnixListener::bind(path)?;
    tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).await?;
    Ok(listener)
}
