//! Client session gRPC router, independent of the legacy frontend socket.

pub mod auth_interceptor;
mod coordinator_mapping;
pub mod coordinator_service;
pub mod limits;
mod pairing_invite;
pub mod session_service;
pub mod tailscale;
mod transport;

use anyhow::{Context, Result, bail};
use auth_interceptor::{ClientAuthInterceptor, LocalPeerClass};
use boss_client_auth::{
    ClientApiConfig, ClientAuthStore, ClientListenerPlan, ClientTlsSource, TlsIdentitySpec,
    load_or_create_tls_identity, load_override_tls_identity,
};
use boss_feature_flags::{CLIENT_API_LIMITS_FLAG, CLIENT_NETWORK_API_FLAG, FeatureFlagsStore};
use boss_protocol_client::v1::coordinator_service_server::CoordinatorServiceServer;
use boss_protocol_client::v1::session_service_server::SessionServiceServer;
use coordinator_service::Coordinators;
use futures::{StreamExt, stream};
use pairing_invite::RemoteEndpoint;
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

pub use boss_client_auth::ClientApiConfig as ApiConfig;
pub use boss_protocol_client::v1::{EngineHealth, EngineStatus, ProductSummary};
pub use coordinator_service::{CoordinatorRuntime, InstanceSnapshot};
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
        let auth_interceptor = ClientAuthInterceptor {
            store: auth,
            flags: flags.clone(),
        };
        let mut limits_changes = flags.subscribe(CLIENT_API_LIMITS_FLAG);
        let incoming = Arc::new(tokio::sync::Mutex::new(
            stream::select(local_incoming, remote_incoming).boxed(),
        ));
        let cleanup = path.clone();
        let task = tokio::spawn(async move {
            loop {
                if *shutdown_rx.borrow() {
                    break;
                }
                if let Some(rx) = &mut limits_changes {
                    let _ = rx.borrow_and_update();
                }
                let active_limits = limits::ClientApiLimits::for_flags(&flags);
                let (gen_shutdown_tx, gen_shutdown_rx) = watch::channel(false);
                let sessions = Sessions::builder()
                    .auth(auth_interceptor.clone())
                    .status(status.clone())
                    .status_watchers(status_watchers_tx.clone())
                    .shutdown(gen_shutdown_rx.clone())
                    .endpoint(endpoint_rx.clone())
                    .maybe_coordinator(coordinator.clone())
                    .build();
                let coordinators = Coordinators {
                    auth: auth_interceptor.clone(),
                    runtime: coordinator.clone(),
                    shutdown: gen_shutdown_rx.clone(),
                };
                let mut session_service = SessionServiceServer::new(sessions);
                let mut coordinator_service = CoordinatorServiceServer::new(coordinators);
                let mut server = Server::builder();
                if let Some(limits) = active_limits {
                    session_service = session_service
                        .max_decoding_message_size(limits.max_frame_bytes)
                        .max_encoding_message_size(limits.max_frame_bytes);
                    coordinator_service = coordinator_service
                        .max_decoding_message_size(limits.max_frame_bytes)
                        .max_encoding_message_size(limits.max_frame_bytes);
                    server = server
                        .http2_keepalive_interval(Some(limits.http2_keepalive_interval))
                        .http2_keepalive_timeout(Some(limits.http2_keepalive_timeout));
                } else {
                    tracing::info!("client_api_limits disabled; using tonic transport defaults");
                }
                let gen_incoming = shared_incoming(incoming.clone(), gen_shutdown_rx.clone());
                let mut stop_signal = gen_shutdown_rx.clone();
                let mut server_fut = std::pin::pin!(
                    server
                        .add_service(session_service)
                        .add_service(coordinator_service)
                        .serve_with_incoming_shutdown(gen_incoming, async move {
                            if !*stop_signal.borrow() {
                                let _ = stop_signal.changed().await;
                            }
                        })
                );
                let mut reload = false;
                loop {
                    tokio::select! {
                        biased;
                        result = &mut server_fut => {
                            if let Err(error) = result {
                                tracing::error!(%error, "client gRPC router stopped");
                            }
                            break;
                        }
                        _ = async {
                            if !*shutdown_rx.borrow() {
                                let _ = shutdown_rx.changed().await;
                            }
                        }, if !*gen_shutdown_tx.borrow() => {
                            gen_shutdown_tx.send_replace(true);
                        }
                        changed = async {
                            match &mut limits_changes {
                                Some(rx) => rx.changed().await,
                                None => std::future::pending().await,
                            }
                        }, if !*gen_shutdown_tx.borrow() => {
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
                                        gen_shutdown_tx.send_replace(true);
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

fn shared_incoming(
    incoming: Arc<tokio::sync::Mutex<futures::stream::BoxStream<'static, std::io::Result<transport::Connection>>>>,
    mut stop: watch::Receiver<bool>,
) -> futures::stream::BoxStream<'static, std::io::Result<transport::Connection>> {
    Box::pin(async_stream::stream! {
        loop {
            if *stop.borrow() {
                break;
            }
            let next = {
                let mut guard = incoming.lock().await;
                tokio::select! {
                    biased;
                    _ = stop.changed() => None,
                    item = guard.next() => item,
                }
            };
            match next {
                Some(item) => yield item,
                None => break,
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
