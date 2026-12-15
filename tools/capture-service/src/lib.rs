//! Authenticated capture transport. No job can be accepted until a durable
//! runner is connected; health distinguishes reachability from readiness.
pub mod tls;

use std::future::Future;
use std::time::Duration;

use capture_protocol::v1::capture_service_server::{CaptureService, CaptureServiceServer};
use capture_protocol::{MAX_MESSAGE_BYTES, MAX_PLAN_BYTES, PLAN_VERSION, v1::*};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status, Streaming};

use tls::{Connection, Security};

pub const RUNNER_UNAVAILABLE: &str = "durable capture runner is not connected";
pub const CAPABILITIES: &[&str] = &["capture-api/1", "plan-validation/1"];

struct Service(Security);

#[tonic::async_trait]
impl CaptureService for Service {
    async fn health(&self, request: Request<HealthRequest>) -> Result<Response<HealthResponse>, Status> {
        self.0.authorize(&request)?;
        let request = request.into_inner();
        let compatible = (request.plan_versions.is_empty() || request.plan_versions.contains(&PLAN_VERSION))
            && request
                .required_capabilities
                .iter()
                .all(|cap| CAPABILITIES.contains(&cap.as_str()));
        Ok(Response::new(HealthResponse {
            service_version: env!("CARGO_PKG_VERSION").into(),
            ready: false,
            compatible,
            plan_versions: vec![PLAN_VERSION],
            capabilities: CAPABILITIES.iter().map(|s| (*s).into()).collect(),
            slot: SlotState::Unavailable.into(),
            unavailable_reason: RUNNER_UNAVAILABLE.into(),
            // No GUI has been probed and no runner resources are available.
            render_profile: None,
            limits: Some(Limits {
                chunk_bytes: MAX_MESSAGE_BYTES as u32,
                plan_bytes: MAX_PLAN_BYTES as u32,
                ..Default::default()
            }),
        }))
    }

    async fn upload_source(&self, request: Request<Streaming<SourceChunk>>) -> Result<Response<SourceHandle>, Status> {
        self.0.authorize(&request)?;
        Err(Status::unavailable(RUNNER_UNAVAILABLE))
    }
    async fn submit_job(&self, request: Request<SubmitJobRequest>) -> Result<Response<Job>, Status> {
        self.0.authorize(&request)?;
        Err(Status::unavailable(RUNNER_UNAVAILABLE))
    }
    async fn get_job(&self, request: Request<JobReference>) -> Result<Response<Job>, Status> {
        self.0.authorize(&request)?;
        Err(Status::unavailable(RUNNER_UNAVAILABLE))
    }
    type WatchJobStream = ReceiverStream<Result<JobEvent, Status>>;
    async fn watch_job(&self, request: Request<WatchJobRequest>) -> Result<Response<Self::WatchJobStream>, Status> {
        self.0.authorize(&request)?;
        Err(Status::unavailable(RUNNER_UNAVAILABLE))
    }
    type ReadArtifactStream = ReceiverStream<Result<ArtifactChunk, Status>>;
    async fn read_artifact(
        &self,
        request: Request<ReadArtifactRequest>,
    ) -> Result<Response<Self::ReadArtifactStream>, Status> {
        self.0.authorize(&request)?;
        Err(Status::unavailable(RUNNER_UNAVAILABLE))
    }
    async fn cancel_job(&self, request: Request<JobReference>) -> Result<Response<Job>, Status> {
        self.0.authorize(&request)?;
        Err(Status::unavailable(RUNNER_UNAVAILABLE))
    }
}

/// Accept TLS with the current trust snapshot. Invalid handshakes do not stop
/// the listener; concurrent handshakes and their lifetime are bounded.
pub async fn serve(
    listener: TcpListener,
    security: Security,
    shutdown: impl Future<Output = ()>,
) -> anyhow::Result<()> {
    let (tx, rx) = mpsc::channel(64);
    let accept_security = security.clone();
    let accept = tokio::spawn(async move {
        let mut handshakes = JoinSet::new();
        loop {
            tokio::select! {
                result = listener.accept(), if handshakes.len() < 64 => {
                    let (socket, _) = match result {
                        Ok(connection) => connection,
                        Err(error) => { let _ = tx.send(Err(error)).await; break; }
                    };
                    let acceptor = tokio_rustls::TlsAcceptor::from(accept_security.snapshot().server.clone());
                    let tx = tx.clone();
                    handshakes.spawn(async move {
                        if let Ok(Ok(tls)) = tokio::time::timeout(Duration::from_secs(10), acceptor.accept(socket)).await {
                            let _ = tx.send(Ok(Connection(tls))).await;
                        }
                    });
                }
                _ = handshakes.join_next(), if !handshakes.is_empty() => {}
                _ = tx.closed() => break,
            }
        }
    });
    let result = tonic::transport::Server::builder()
        .timeout(Duration::from_secs(30))
        .add_service(
            CaptureServiceServer::new(Service(security))
                .max_decoding_message_size(MAX_MESSAGE_BYTES)
                .max_encoding_message_size(MAX_MESSAGE_BYTES),
        )
        .serve_with_incoming_shutdown(ReceiverStream::new(rx), shutdown)
        .await;
    accept.abort();
    let _ = accept.await;
    result?;
    Ok(())
}
