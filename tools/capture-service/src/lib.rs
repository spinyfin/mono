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

const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(100);

fn is_connection_error(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::ConnectionRefused
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::Interrupted
    )
}

trait AcceptSocket {
    fn accept_socket(&self) -> impl Future<Output = std::io::Result<tokio::net::TcpStream>> + Send;
}

impl AcceptSocket for TcpListener {
    async fn accept_socket(&self) -> std::io::Result<tokio::net::TcpStream> {
        let (socket, _) = self.accept().await?;
        Ok(socket)
    }
}

/// Accept TLS with the current trust snapshot. Invalid handshakes and transient
/// accept errors do not stop the listener; concurrent handshakes and their
/// lifetime are bounded.
pub async fn serve(
    listener: TcpListener,
    security: Security,
    shutdown: impl Future<Output = ()>,
) -> anyhow::Result<()> {
    serve_with_listener(listener, security, shutdown, ACCEPT_ERROR_BACKOFF).await
}

async fn serve_with_listener<L: AcceptSocket + Send + 'static>(
    listener: L,
    security: Security,
    shutdown: impl Future<Output = ()>,
    error_backoff: Duration,
) -> anyhow::Result<()> {
    let (tx, rx) = mpsc::channel::<std::io::Result<Connection>>(64);
    let accept_security = security.clone();
    let accept = tokio::spawn(async move {
        let mut handshakes = JoinSet::new();
        loop {
            tokio::select! {
                result = listener.accept_socket(), if handshakes.len() < 64 => {
                    let socket = match result {
                        Ok(socket) => socket,
                        Err(error) => {
                            if !is_connection_error(&error) {
                                eprintln!("capture listener accept error (retrying): {error}");
                                tokio::select! {
                                    _ = tokio::time::sleep(error_backoff) => {}
                                    _ = tx.closed() => break,
                                }
                            }
                            continue;
                        }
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

#[cfg(test)]
mod tests {
    use std::collections::{BTreeSet, VecDeque};
    use std::io::{self, ErrorKind};
    use std::sync::Mutex;

    use capture_protocol::v1::capture_service_client::CaptureServiceClient;
    use rcgen::{
        BasicConstraints, CertificateParams, CertifiedIssuer, ExtendedKeyUsagePurpose, IsCa, KeyPair, KeyUsagePurpose,
        SanType,
    };
    use tokio::sync::oneshot;
    use tonic::transport::{Certificate, ClientTlsConfig, Endpoint, Identity};

    use super::*;
    use crate::tls::Trust;

    struct FaultyListener {
        errors: Mutex<VecDeque<io::Error>>,
        inner: TcpListener,
    }

    impl AcceptSocket for FaultyListener {
        async fn accept_socket(&self) -> io::Result<tokio::net::TcpStream> {
            if let Some(error) = self.errors.lock().unwrap().pop_front() {
                return Err(error);
            }
            let (socket, _) = self.inner.accept().await?;
            Ok(socket)
        }
    }

    #[test]
    fn classifies_per_connection_and_resource_accept_errors() {
        for kind in [
            ErrorKind::ConnectionRefused,
            ErrorKind::ConnectionAborted,
            ErrorKind::ConnectionReset,
            ErrorKind::Interrupted,
        ] {
            assert!(is_connection_error(&io::Error::from(kind)));
        }
        assert!(!is_connection_error(&io::Error::other("too many open files")));
    }

    #[tokio::test]
    async fn accept_loop_survives_transient_and_resource_errors() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let mut ca_params = CertificateParams::default();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign];
        let ca = CertifiedIssuer::self_signed(ca_params, KeyPair::generate().unwrap()).unwrap();

        let sign = |san: SanType, eku: ExtendedKeyUsagePurpose| {
            let mut params = CertificateParams::default();
            params.subject_alt_names = vec![san];
            params.extended_key_usages = vec![eku];
            params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
            let key = KeyPair::generate().unwrap();
            (params.signed_by(&key, &ca).unwrap().pem(), key.serialize_pem())
        };

        let host = "capture.test";
        let allowed = "urn:capture:client:engine-a";
        let (server_cert, server_key) = sign(
            SanType::DnsName(host.try_into().unwrap()),
            ExtendedKeyUsagePurpose::ServerAuth,
        );
        let (client_cert, client_key) = sign(
            SanType::URI(allowed.try_into().unwrap()),
            ExtendedKeyUsagePurpose::ClientAuth,
        );
        let trust = Trust::from_pem(
            server_cert.as_bytes(),
            server_key.as_bytes(),
            ca.pem().as_bytes(),
            host,
            BTreeSet::from([allowed.into()]),
        )
        .unwrap();

        let inner = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = inner.local_addr().unwrap();
        let listener = FaultyListener {
            errors: Mutex::new(VecDeque::from([
                io::Error::from(ErrorKind::ConnectionRefused),
                io::Error::from(ErrorKind::ConnectionAborted),
                io::Error::from(ErrorKind::ConnectionReset),
                io::Error::from(ErrorKind::Interrupted),
                io::Error::other("too many open files"),
            ])),
            inner,
        };

        let (stop, stopped) = oneshot::channel();
        let server = tokio::spawn(serve_with_listener(
            listener,
            Security::new(trust),
            async {
                let _ = stopped.await;
            },
            Duration::from_millis(5),
        ));

        let tls = ClientTlsConfig::new()
            .ca_certificate(Certificate::from_pem(ca.pem()))
            .domain_name(host)
            .identity(Identity::from_pem(client_cert, client_key));
        let channel = Endpoint::from_shared(format!("https://{addr}"))
            .unwrap()
            .tls_config(tls)
            .unwrap()
            .timeout(Duration::from_secs(3))
            .connect_timeout(Duration::from_secs(3))
            .connect()
            .await
            .unwrap();
        let mut client = CaptureServiceClient::new(channel);
        let health = client.health(HealthRequest::default()).await.unwrap().into_inner();
        assert!(health.compatible);
        assert!(!health.ready);

        drop(client);
        stop.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}
