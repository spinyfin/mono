//! Bounded probes of one endpoint from the host this process runs on.
//!
//! A probe answers "can this endpoint be used right now?" in up to three
//! stages, each under its own timeout so the whole probe has a fixed worst
//! case ([`ProbeLimits::worst_case`]):
//!
//! 1. **Resolve** the host name.
//! 2. **Connect** over TCP, several times, recording how many attempts
//!    succeeded (loss) and how long the fastest took (latency).
//! 3. **One small real operation**, where the scheme has one: a
//!    remote-execution capabilities query for `grpc://` (the request Bazel
//!    itself opens a build with), an HTTP GET for `http(s)://`, and the same
//!    GET over TLS for `grpcs://`, which completes a verified TLS handshake.
//!
//! What a probe established is not the same as "reachable". A connect proves
//! the transport; only the operation proves a service answers. Whether a
//! result is enough to call a failure passed depends on what failed
//! ([`EndpointProbe::confirms_recovery_from`]).
//!
//! A probe never changes how the failing work was configured. It asks the
//! endpoint the failure named a question that costs the endpoint nothing; it
//! does not run a build, and it touches no cache.

use std::future::Future;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tonic::codegen::http::uri::PathAndQuery;

use crate::detect::{Endpoint, FailureClass, Scheme};

/// Upper bounds for one probe. Every stage is cut off at its bound and
/// reported as failed, so a probe cannot outlive [`ProbeLimits::worst_case`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProbeLimits {
    pub resolve: Duration,
    /// Bound on each TCP connect attempt.
    pub connect: Duration,
    pub connect_attempts: u32,
    pub operation: Duration,
}

impl ProbeLimits {
    /// The longest one probe can take.
    pub fn worst_case(&self) -> Duration {
        self.resolve + self.connect * self.connect_attempts + self.operation
    }
}

impl Default for ProbeLimits {
    fn default() -> Self {
        Self {
            resolve: Duration::from_secs(3),
            connect: Duration::from_secs(5),
            connect_attempts: 3,
            operation: Duration::from_secs(10),
        }
    }
}

/// How one probe stage went.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stage {
    pub ok: bool,
    /// The service answered, but not with anything that shows a build's own
    /// requests would succeed (it rejected the probe's missing credentials).
    /// Counts as reachable, never as confirmation that a failure has passed.
    #[serde(default)]
    pub inconclusive: bool,
    pub millis: u64,
    /// What was observed, in words: an address count, an HTTP status, an error.
    pub detail: String,
}

impl Stage {
    pub fn ok(millis: u64, detail: impl Into<String>) -> Self {
        Self {
            ok: true,
            inconclusive: false,
            millis,
            detail: detail.into(),
        }
    }

    /// The service answered, but in a way that proves nothing about whether
    /// the failed work's own requests would succeed.
    pub fn inconclusive(millis: u64, detail: impl Into<String>) -> Self {
        Self {
            inconclusive: true,
            ..Self::ok(millis, detail)
        }
    }

    pub fn failed(millis: u64, detail: impl Into<String>) -> Self {
        Self {
            ok: false,
            inconclusive: false,
            millis,
            detail: detail.into(),
        }
    }
}

/// What one probe of one endpoint observed. This is the evidence recorded
/// beside every decision made from it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct EndpointProbe {
    /// [`Endpoint::key`] of what was probed.
    pub endpoint: String,
    pub resolve: Stage,
    /// TCP connects tried; `0` when the endpoint has no port to connect to
    /// or its name did not resolve.
    #[builder(default)]
    pub connect_attempts: u32,
    #[builder(default)]
    pub connect_successes: u32,
    /// The fastest successful connect.
    pub connect_millis: Option<u64>,
    pub connect_error: Option<String>,
    /// The real operation, when the scheme has one and a connect succeeded.
    pub operation: Option<Stage>,
}

impl EndpointProbe {
    /// The endpoint can be used now: its name resolved, at least one connect
    /// succeeded (when it has a port), and its operation answered (when it
    /// has one).
    pub fn reachable(&self) -> bool {
        self.resolve.ok
            && (self.connect_attempts == 0 || self.connect_successes > 0)
            && self.operation.as_ref().is_none_or(|operation| operation.ok)
    }

    /// The probe established enough to call a failure of `class` passed.
    ///
    /// - A failure of a *service* (remote execution, GitHub, the model API, a
    ///   gRPC `UNAVAILABLE`) passes only when the service answered a request:
    ///   a connect or a name lookup says nothing about it, and an answer that
    ///   rejected the probe's missing credentials is not an answer to the
    ///   build's own.
    /// - A failure to *resolve a name* passes when the name resolves.
    /// - A failed or reset *connection* passes when a connection is made, or
    ///   the service answered.
    pub fn confirms_recovery_from(&self, class: FailureClass) -> bool {
        if !self.reachable() {
            return false;
        }
        match &self.operation {
            Some(operation) => !operation.inconclusive,
            None => match class {
                FailureClass::Dns => true,
                FailureClass::ConnectionTimeout | FailureClass::ConnectionReset => self.connect_attempts > 0,
                FailureClass::RemoteExecution
                | FailureClass::ServiceUnavailable
                | FailureClass::GitHub
                | FailureClass::ModelApi => false,
            },
        }
    }

    /// Share of connect attempts that failed, when any were made.
    pub fn connect_loss_percent(&self) -> Option<u32> {
        (self.connect_attempts > 0).then(|| {
            (self.connect_attempts - self.connect_successes.min(self.connect_attempts)) * 100 / self.connect_attempts
        })
    }

    /// One line a reader can check the decision against.
    pub fn summary(&self) -> String {
        let mut parts = vec![if self.resolve.ok {
            format!("name resolved in {} ms ({})", self.resolve.millis, self.resolve.detail)
        } else {
            format!(
                "name resolution failed after {} ms ({})",
                self.resolve.millis, self.resolve.detail
            )
        }];
        if self.connect_attempts > 0 {
            let mut connect = format!(
                "TCP connect {}/{} succeeded",
                self.connect_successes, self.connect_attempts
            );
            if let Some(loss) = self.connect_loss_percent() {
                connect.push_str(&format!(" ({loss}% loss)"));
            }
            if let Some(millis) = self.connect_millis {
                connect.push_str(&format!(", fastest {millis} ms"));
            }
            if let Some(error) = &self.connect_error {
                connect.push_str(&format!(", last error: {error}"));
            }
            parts.push(connect);
        }
        if let Some(operation) = &self.operation {
            parts.push(format!(
                "request {} after {} ms ({})",
                if operation.ok { "answered" } else { "failed" },
                operation.millis,
                operation.detail
            ));
        }
        format!(
            "{} is {}: {}",
            self.endpoint,
            if self.reachable() { "reachable" } else { "NOT reachable" },
            parts.join("; ")
        )
    }
}

/// Probes an endpoint from the host this process runs on. The boundary that
/// keeps every decision made from a probe testable without a network.
pub trait Prober: Send + Sync {
    fn probe(&self, endpoint: &Endpoint) -> impl Future<Output = EndpointProbe> + Send;
}

/// The production prober: real name resolution, TCP connects and requests,
/// each under [`ProbeLimits`].
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemProber {
    pub limits: ProbeLimits,
}

impl Prober for SystemProber {
    async fn probe(&self, endpoint: &Endpoint) -> EndpointProbe {
        let limits = self.limits;
        let mut probe = EndpointProbe {
            endpoint: endpoint.key(),
            resolve: Stage::failed(0, "not attempted"),
            connect_attempts: 0,
            connect_successes: 0,
            connect_millis: None,
            connect_error: None,
            operation: None,
        };

        let started = Instant::now();
        let lookup = tokio::net::lookup_host((endpoint.host.as_str(), endpoint.port));
        let addresses: Vec<SocketAddr> = match tokio::time::timeout(limits.resolve, lookup).await {
            Ok(Ok(found)) => found.collect(),
            Ok(Err(error)) => {
                probe.resolve = Stage::failed(millis_since(started), error.to_string());
                return probe;
            }
            Err(_) => {
                probe.resolve = Stage::failed(
                    millis_since(started),
                    format!("timed out after {} ms", limits.resolve.as_millis()),
                );
                return probe;
            }
        };
        if addresses.is_empty() {
            probe.resolve = Stage::failed(millis_since(started), "no addresses");
            return probe;
        }
        probe.resolve = Stage::ok(
            millis_since(started),
            match addresses.len() {
                1 => "1 address".to_owned(),
                n => format!("{n} addresses"),
            },
        );
        if endpoint.scheme == Scheme::Host {
            return probe;
        }

        for attempt in 0..limits.connect_attempts {
            let address = addresses[attempt as usize % addresses.len()];
            let started = Instant::now();
            probe.connect_attempts += 1;
            match tokio::time::timeout(limits.connect, tokio::net::TcpStream::connect(address)).await {
                Ok(Ok(_stream)) => {
                    probe.connect_successes += 1;
                    let took = millis_since(started);
                    probe.connect_millis = Some(probe.connect_millis.map_or(took, |best| best.min(took)));
                }
                Ok(Err(error)) => probe.connect_error = Some(error.to_string()),
                Err(_) => {
                    probe.connect_error = Some(format!("timed out after {} ms", limits.connect.as_millis()));
                }
            }
        }
        if probe.connect_successes == 0 {
            return probe;
        }

        let started = Instant::now();
        let operation = match endpoint.scheme {
            Scheme::Grpc => Some(bounded(limits.operation, capabilities_query(endpoint, limits.operation)).await),
            Scheme::Http | Scheme::Https => Some(
                bounded(
                    limits.operation,
                    http_get(endpoint, endpoint.scheme.as_str(), limits.operation),
                )
                .await,
            ),
            // A TLS server answers a verified HTTPS handshake and request
            // whatever protocol runs over it, so this shows the certificate
            // chain is accepted and something is serving.
            Scheme::Grpcs => Some(bounded(limits.operation, http_get(endpoint, "https", limits.operation)).await),
            // A bare socket has no request to make: the connect result
            // stands for it.
            Scheme::Tcp | Scheme::Host => None,
        };
        probe.operation = operation.map(|outcome| match outcome {
            Ok(Answer::Served(detail)) => Stage::ok(millis_since(started), detail),
            Ok(Answer::Inconclusive(detail)) => Stage::inconclusive(millis_since(started), detail),
            Err(detail) => Stage::failed(millis_since(started), detail),
        });
        probe
    }
}

fn millis_since(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// What a probe's request came back with, when it came back at all.
enum Answer {
    Served(String),
    /// A service answered, but rejected the probe for want of credentials.
    Inconclusive(String),
}

async fn bounded(limit: Duration, operation: impl Future<Output = Result<Answer, String>>) -> Result<Answer, String> {
    match tokio::time::timeout(limit, operation).await {
        Ok(outcome) => outcome,
        Err(_) => Err(format!("timed out after {} ms", limit.as_millis())),
    }
}

fn authority(endpoint: &Endpoint) -> String {
    if endpoint.host.contains(':') {
        format!("[{}]:{}", endpoint.host, endpoint.port)
    } else {
        format!("{}:{}", endpoint.host, endpoint.port)
    }
}

/// `build.bazel.remote.execution.v2.GetCapabilitiesRequest`. Only the
/// instance name exists on the wire, and the default instance is the empty one.
#[derive(Clone, PartialEq, prost::Message)]
struct GetCapabilitiesRequest {
    #[prost(string, tag = "1")]
    instance_name: String,
}

/// `build.bazel.remote.execution.v2.ServerCapabilities`, with every field
/// left undecoded: the probe needs the answer to arrive, not its contents.
#[derive(Clone, PartialEq, prost::Message)]
struct ServerCapabilities {}

/// Ask a remote-execution service for its capabilities: the first request a
/// Bazel build makes of it, and the one that fails when the service is away.
///
/// A status only a serving application sends (`OK`, `UNIMPLEMENTED`, ...)
/// means a service is answering on the connection. The statuses a client
/// reports when no answer arrived (`UNAVAILABLE`, `DEADLINE_EXCEEDED`,
/// `CANCELLED` for its own timeout, and `UNKNOWN` / `INTERNAL` for a broken
/// transport) mean it is not. `UNAUTHENTICATED` and `PERMISSION_DENIED` mean
/// something is serving but the probe, which carries no credentials, cannot
/// tell whether a build's own are accepted: that is an inconclusive answer,
/// reachable but never proof that a failure has passed (an expired
/// credential is one of the faults this exists to surface).
async fn capabilities_query(endpoint: &Endpoint, limit: Duration) -> Result<Answer, String> {
    let channel = tonic::transport::Endpoint::from_shared(format!("http://{}", authority(endpoint)))
        .map_err(|error| error.to_string())?
        .connect_timeout(limit)
        .timeout(limit)
        .connect()
        .await
        .map_err(|error| format!("gRPC connection failed: {error}"))?;
    let mut client = tonic::client::Grpc::new(channel);
    client
        .ready()
        .await
        .map_err(|error| format!("gRPC channel not ready: {error}"))?;
    let answer = client
        .unary::<GetCapabilitiesRequest, ServerCapabilities, _>(
            tonic::Request::new(GetCapabilitiesRequest::default()),
            PathAndQuery::from_static("/build.bazel.remote.execution.v2.Capabilities/GetCapabilities"),
            tonic::codec::ProstCodec::default(),
        )
        .await;
    match answer {
        Ok(_) => Ok(Answer::Served(
            "remote-execution capabilities query answered OK".to_owned(),
        )),
        Err(status) => answer_from_status(status.code(), status.message()),
    }
}

/// What a gRPC status to the capabilities query shows about the service.
fn answer_from_status(code: tonic::Code, message: &str) -> Result<Answer, String> {
    match code {
        tonic::Code::Unavailable
        | tonic::Code::DeadlineExceeded
        | tonic::Code::Cancelled
        | tonic::Code::Unknown
        | tonic::Code::Internal => Err(format!(
            "remote-execution capabilities query failed: {code:?}: {message}"
        )),
        tonic::Code::Unauthenticated | tonic::Code::PermissionDenied => Ok(Answer::Inconclusive(format!(
            "remote-execution capabilities query was rejected with gRPC status {code:?} (the probe sends no \
             credentials, so this does not show a build's own requests succeed)"
        ))),
        code => Ok(Answer::Served(format!(
            "remote-execution capabilities query answered with gRPC status {code:?}"
        ))),
    }
}

/// One unauthenticated GET over `scheme`. Any HTTP response, whatever its
/// status, shows the service is answering (and, over TLS, that its certificate
/// is accepted); a connection that never produces one does not.
async fn http_get(endpoint: &Endpoint, scheme: &str, limit: Duration) -> Result<Answer, String> {
    let url = format!("{scheme}://{}/", authority(endpoint));
    let response = boss_http_retry::http_client()
        .get(url)
        .header(reqwest::header::USER_AGENT, "network-reachability-probe")
        .timeout(limit)
        .send()
        .await
        .map_err(|error| format!("HTTP request failed: {}", error.without_url()))?;
    Ok(Answer::Served(format!("HTTP {}", response.status().as_u16())))
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    fn prober() -> SystemProber {
        SystemProber {
            limits: ProbeLimits {
                resolve: Duration::from_secs(2),
                connect: Duration::from_secs(2),
                connect_attempts: 2,
                operation: Duration::from_millis(1500),
            },
        }
    }

    async fn listener() -> (TcpListener, u16) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        (listener, port)
    }

    fn local(scheme: Scheme, port: u16) -> Endpoint {
        Endpoint::new(scheme, "127.0.0.1", port).unwrap()
    }

    #[tokio::test]
    async fn a_closed_port_is_not_reachable_and_every_attempt_is_counted() {
        let (listener, port) = listener().await;
        drop(listener);

        let probe = prober().probe(&local(Scheme::Tcp, port)).await;

        assert!(probe.resolve.ok, "{probe:?}");
        assert_eq!((probe.connect_attempts, probe.connect_successes), (2, 0));
        assert_eq!(probe.connect_loss_percent(), Some(100));
        assert!(probe.connect_error.is_some());
        assert!(probe.operation.is_none(), "no request is made without a connection");
        assert!(!probe.reachable());
        assert!(probe.summary().contains("NOT reachable"), "{}", probe.summary());
    }

    #[tokio::test]
    async fn an_accepting_socket_is_reachable_with_latency_and_no_loss() {
        let (listener, port) = listener().await;
        let accept = tokio::spawn(async move {
            loop {
                let _ = listener.accept().await;
            }
        });

        let probe = prober().probe(&local(Scheme::Tcp, port)).await;
        accept.abort();

        assert_eq!((probe.connect_attempts, probe.connect_successes), (2, 2));
        assert_eq!(probe.connect_loss_percent(), Some(0));
        assert!(probe.connect_millis.is_some());
        assert!(probe.reachable());
        assert!(
            probe.summary().contains("TCP connect 2/2 succeeded"),
            "{}",
            probe.summary()
        );
    }

    #[tokio::test]
    async fn a_grpc_service_that_answers_the_capabilities_query_is_reachable() {
        let (listener, port) = listener().await;
        let incoming = tonic::transport::server::TcpIncoming::from_listener(listener, true, None).unwrap();
        let server = tokio::spawn(
            tonic::transport::Server::builder()
                .add_routes(tonic::service::Routes::default())
                .serve_with_incoming(incoming),
        );

        let probe = prober().probe(&local(Scheme::Grpc, port)).await;
        server.abort();

        let operation = probe
            .operation
            .clone()
            .expect("a grpc endpoint is asked for its capabilities");
        // The stand-in implements no service, so it answers UNIMPLEMENTED: a
        // gRPC answer, which is what "a service is answering" means.
        assert!(operation.ok, "{operation:?}");
        assert!(operation.detail.contains("Unimplemented"), "{operation:?}");
        assert!(probe.reachable());
    }

    #[tokio::test]
    async fn a_socket_that_accepts_and_never_answers_fails_the_request_within_its_bound() {
        let (listener, port) = listener().await;
        let accept = tokio::spawn(async move {
            let mut held = Vec::new();
            loop {
                if let Ok((stream, _)) = listener.accept().await {
                    held.push(stream);
                }
            }
        });
        let prober = prober();
        let started = Instant::now();

        let probe = prober.probe(&local(Scheme::Grpc, port)).await;
        accept.abort();

        assert_eq!(probe.connect_successes, 2, "the socket accepts connections");
        let operation = probe.operation.clone().expect("the request was attempted");
        assert!(!operation.ok, "{operation:?}");
        assert!(
            !probe.reachable(),
            "a service that accepts and never answers is not usable"
        );
        assert!(
            started.elapsed() <= prober.limits.worst_case() + Duration::from_secs(1),
            "the probe is bounded: took {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn an_http_service_is_asked_one_request_and_any_status_counts_as_an_answer() {
        let (listener, port) = listener().await;
        let serve = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    continue;
                };
                tokio::spawn(async move {
                    let mut request = [0u8; 1024];
                    if matches!(stream.read(&mut request).await, Ok(n) if n > 0) {
                        let _ = stream
                            .write_all(b"HTTP/1.1 403 Forbidden\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
                            .await;
                    }
                });
            }
        });

        let probe = prober().probe(&local(Scheme::Http, port)).await;
        serve.abort();

        let operation = probe.operation.clone().expect("an http endpoint is sent a request");
        assert!(operation.ok, "{operation:?}");
        assert_eq!(operation.detail, "HTTP 403");
        assert!(probe.reachable());
    }

    #[tokio::test]
    async fn a_host_endpoint_is_resolved_and_never_connected_to() {
        let probe = prober()
            .probe(&Endpoint::new(Scheme::Host, "localhost", 0).unwrap())
            .await;

        assert!(probe.resolve.ok, "{probe:?}");
        assert_eq!(probe.connect_attempts, 0);
        assert_eq!(probe.connect_loss_percent(), None);
        assert!(probe.reachable());
    }

    #[test]
    fn reachability_needs_every_stage_that_ran_to_pass() {
        let base = EndpointProbe {
            endpoint: "grpc://hub.example.net:8980".to_owned(),
            resolve: Stage::ok(4, "1 address"),
            connect_attempts: 3,
            connect_successes: 2,
            connect_millis: Some(41),
            connect_error: Some("timed out after 5000 ms".to_owned()),
            operation: Some(Stage::ok(80, "remote-execution capabilities query answered OK")),
        };
        assert!(base.reachable());
        assert_eq!(base.connect_loss_percent(), Some(33));
        let summary = base.summary();
        for expected in [
            "is reachable",
            "2/3 succeeded",
            "33% loss",
            "fastest 41 ms",
            "answered after 80 ms",
        ] {
            assert!(summary.contains(expected), "{expected}: {summary}");
        }

        let unresolved = EndpointProbe {
            resolve: Stage::failed(3000, "timed out after 3000 ms"),
            connect_attempts: 0,
            connect_successes: 0,
            ..base.clone()
        };
        assert!(!unresolved.reachable());
        let no_connect = EndpointProbe {
            connect_successes: 0,
            ..base.clone()
        };
        assert!(!no_connect.reachable());
        let no_answer = EndpointProbe {
            operation: Some(Stage::failed(10_000, "timed out after 10000 ms")),
            ..base
        };
        assert!(!no_answer.reachable());
    }

    #[test]
    fn a_rejected_capabilities_query_is_reachable_but_never_confirms_recovery() {
        for code in [tonic::Code::Unauthenticated, tonic::Code::PermissionDenied] {
            let answer = answer_from_status(code, "token expired").unwrap();
            let Answer::Inconclusive(detail) = answer else {
                panic!("{code:?} must be inconclusive");
            };
            let probe = EndpointProbe {
                endpoint: "grpc://hub.example.net:8980".to_owned(),
                resolve: Stage::ok(3, "1 address"),
                connect_attempts: 3,
                connect_successes: 3,
                connect_millis: Some(40),
                connect_error: None,
                operation: Some(Stage::inconclusive(80, detail)),
            };
            assert!(probe.reachable(), "something is serving");
            for class in [FailureClass::RemoteExecution, FailureClass::ConnectionTimeout] {
                assert!(!probe.confirms_recovery_from(class), "{code:?} {class:?}");
            }
        }
        assert!(matches!(
            answer_from_status(tonic::Code::Unimplemented, ""),
            Ok(Answer::Served(_))
        ));
        assert!(answer_from_status(tonic::Code::Unavailable, "down").is_err());
    }

    #[test]
    fn what_confirms_recovery_depends_on_what_failed() {
        let probe = |connects: u32, operation: Option<Stage>| EndpointProbe {
            endpoint: "x".to_owned(),
            resolve: Stage::ok(1, "1 address"),
            connect_attempts: connects,
            connect_successes: connects,
            connect_millis: (connects > 0).then_some(5),
            connect_error: None,
            operation,
        };
        let name_only = probe(0, None);
        let connect_only = probe(3, None);
        let answered = probe(3, Some(Stage::ok(9, "HTTP 200")));
        assert!(name_only.confirms_recovery_from(FailureClass::Dns));
        assert!(!name_only.confirms_recovery_from(FailureClass::ConnectionTimeout));
        assert!(!name_only.confirms_recovery_from(FailureClass::ModelApi));
        assert!(connect_only.confirms_recovery_from(FailureClass::ConnectionReset));
        for class in [
            FailureClass::RemoteExecution,
            FailureClass::GitHub,
            FailureClass::ModelApi,
            FailureClass::ServiceUnavailable,
        ] {
            assert!(!connect_only.confirms_recovery_from(class), "{class:?}");
            assert!(answered.confirms_recovery_from(class), "{class:?}");
        }
    }

    #[tokio::test]
    async fn a_tls_endpoint_that_accepts_and_never_handshakes_is_not_reachable() {
        let (listener, port) = listener().await;
        let accept = tokio::spawn(async move {
            let mut held = Vec::new();
            loop {
                if let Ok((stream, _)) = listener.accept().await {
                    held.push(stream);
                }
            }
        });

        let probe = prober().probe(&local(Scheme::Grpcs, port)).await;
        accept.abort();

        assert_eq!(probe.connect_successes, 2);
        let operation = probe.operation.clone().expect("a grpcs endpoint is sent a TLS request");
        assert!(!operation.ok, "{operation:?}");
        assert!(!probe.reachable());
    }

    #[test]
    fn the_worst_case_is_the_sum_of_every_stage_bound() {
        assert_eq!(ProbeLimits::default().worst_case(), Duration::from_secs(3 + 5 * 3 + 10));
    }
}
