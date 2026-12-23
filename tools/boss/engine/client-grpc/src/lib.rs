//! Client session gRPC router, independent of the legacy frontend socket.

pub mod auth_interceptor;
pub mod session_service;
pub mod tailscale;
mod transport;

use anyhow::{Context, Result, bail};
use auth_interceptor::{ClientAuthInterceptor, LocalPeerClass};
use boss_client_auth::{
    ClientApiConfig, ClientAuthStore, ClientTlsSource, TlsIdentitySpec, load_or_create_tls_identity,
    load_override_tls_identity,
};
use boss_feature_flags::FeatureFlagsStore;
use boss_protocol_client::v1::session_service_server::SessionServiceServer;
use futures::{StreamExt, stream};
use session_service::Sessions;
use std::net::SocketAddr;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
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
            if let Some(problem) = boss_engine_utils::host::private_directory_problem(parent)? {
                bail!("client socket requires a private state directory: {problem}");
            }
        }
        let remote = if let Some(plan) = config.listener_plan(fixture)? {
            let address = tailscale::resolve(plan.listen, fixture).await?;
            let spec = TlsIdentitySpec::builder().ip_sans(vec![address.ip()]).build();
            let identity = tokio::task::spawn_blocking(move || match plan.tls {
                ClientTlsSource::ManagedDir(dir) => load_or_create_tls_identity(&dir, &spec, SystemTime::now()),
                ClientTlsSource::OverrideFiles { cert, key } => load_override_tls_identity(&cert, &key),
            })
            .await??;
            let tls = tokio_rustls::TlsAcceptor::from(Arc::new(identity.server_config()?));
            let listener = TcpListener::bind(address)
                .await
                .context("bind client API TLS listener")?;
            Some((listener, tls))
        } else {
            None
        };
        let remote_address = remote.as_ref().map(|(listener, _)| listener.local_addr()).transpose()?;
        let local = bind_local(&path).await?;
        let local_incoming = transport::local(local, classify);
        let remote_incoming = match remote {
            Some((listener, tls)) => transport::remote(listener, tls, flags.clone(), fixture),
            None => stream::pending().boxed(),
        };
        let (shutdown, mut shutdown_rx) = watch::channel(false);
        let service = Sessions {
            auth: ClientAuthInterceptor { store: auth, flags },
            status,
            shutdown: shutdown_rx.clone(),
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
            shutdown,
            task: Some(task),
        })
    }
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
