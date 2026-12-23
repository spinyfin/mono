//! Client session gRPC router, independent of the legacy frontend socket.

pub mod auth_interceptor;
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
use boss_feature_flags::{CLIENT_NETWORK_API_FLAG, FeatureFlagsStore};
use boss_protocol_client::v1::session_service_server::SessionServiceServer;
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
        let service = Sessions {
            auth: ClientAuthInterceptor { store: auth, flags },
            status,
            status_watchers: status_watchers_tx,
            shutdown: shutdown_rx.clone(),
            endpoint: endpoint_rx,
        };
        let cleanup = path.clone();
        let task = tokio::spawn(async move {
            let result = Server::builder()
                .add_service(SessionServiceServer::new(service))
                .serve_with_incoming_shutdown(stream::select(local_incoming, remote_incoming), async move {
                    if !*shutdown_rx.borrow() {
                        let _ = shutdown_rx.changed().await;
                    }
                })
                .await;
            if let Err(error) = result {
                tracing::error!(%error, "client gRPC router stopped");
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
