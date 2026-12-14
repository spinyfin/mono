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
//!    remote-execution capabilities query for `grpc://` and, over a verified
//!    TLS channel, `grpcs://` (the request Bazel itself opens a build with),
//!    and an HTTP GET for `http(s)://`.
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

use crate::detect::{Endpoint, FailureClass, Scheme, is_github_host};

/// `resolve.detail` recorded when a GitHub host is not probed because
/// engine-originated GitHub API traffic is paused. [`EndpointProbe::is_skipped`]
/// matches this exact string so a skip is neither network-up nor network-down.
pub const GITHUB_PAUSE_SKIP_DETAIL: &str = "skipped while GitHub API traffic is paused";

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
    /// - A failed *TLS handshake* passes only when a request completed over
    ///   TLS: a bare TCP connect never reaches the handshake.
    pub fn confirms_recovery_from(&self, class: FailureClass) -> bool {
        if !self.reachable() {
            return false;
        }
        match &self.operation {
            Some(operation) => !operation.inconclusive,
            None => match class {
                FailureClass::Dns => true,
                FailureClass::ConnectionTimeout | FailureClass::ConnectionReset => self.connect_attempts > 0,
                FailureClass::TlsHandshake
                | FailureClass::RemoteExecution
                | FailureClass::ServiceUnavailable
                | FailureClass::GitHub
                | FailureClass::ModelApi => false,
            },
        }
    }

    /// This probe did not run because GitHub API traffic is paused.
    pub fn is_skipped(&self) -> bool {
        self.resolve.detail == GITHUB_PAUSE_SKIP_DETAIL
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

    /// Probe a remote-execution service the way a build configured for it
    /// asks (its instance name and request headers). A prober with no use for
    /// them probes as [`Prober::probe`] does.
    fn probe_with(&self, endpoint: &Endpoint, _options: &ProbeOptions) -> impl Future<Output = EndpointProbe> + Send {
        self.probe(endpoint)
    }
}

/// What a build's configuration adds to its requests to a remote-execution
/// service, so the capabilities probe asks what the build asks.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct ProbeOptions {
    /// `--remote_instance_name`.
    pub instance_name: String,
    /// Request headers, sent as gRPC metadata. Credentials: never printed.
    pub headers: Vec<(String, String)>,
}

impl std::fmt::Debug for ProbeOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProbeOptions")
            .field("instance_name", &self.instance_name)
            .field(
                "headers",
                &self.headers.iter().map(|(name, _)| name).collect::<Vec<_>>(),
            )
            .finish()
    }
}

/// The production prober: real name resolution, TCP connects and requests,
/// each under [`ProbeLimits`].
#[derive(Debug, Clone, Default)]
pub struct SystemProber {
    pub limits: ProbeLimits,
    /// PEM certificate trusted for `grpcs://` endpoints in place of the
    /// platform's roots. Production leaves this unset; tests supply the
    /// certificate of a local TLS server.
    pub tls_trust_anchor_pem: Option<String>,
}

/// Return synthetic evidence for a GitHub endpoint while traffic is paused.
/// Callers can exclude this skipped operation from their network probe budget.
pub fn github_pause_probe(endpoint: &Endpoint) -> Option<EndpointProbe> {
    (is_github_host(&endpoint.host) && boss_github::is_github_traffic_paused()).then(|| EndpointProbe {
        endpoint: endpoint.key(),
        resolve: Stage::failed(0, GITHUB_PAUSE_SKIP_DETAIL),
        connect_attempts: 0,
        connect_successes: 0,
        connect_millis: None,
        connect_error: None,
        operation: None,
    })
}

impl Prober for SystemProber {
    async fn probe(&self, endpoint: &Endpoint) -> EndpointProbe {
        self.probe_with(endpoint, &ProbeOptions::default()).await
    }

    async fn probe_with(&self, endpoint: &Endpoint, options: &ProbeOptions) -> EndpointProbe {
        if let Some(skipped) = github_pause_probe(endpoint) {
            return skipped;
        }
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
            Scheme::Grpc | Scheme::Grpcs => Some(
                bounded(
                    limits.operation,
                    capabilities_query(
                        endpoint,
                        limits.operation,
                        self.tls_trust_anchor_pem.as_deref(),
                        options,
                    ),
                )
                .await,
            ),
            Scheme::Http | Scheme::Https => Some(
                bounded(
                    limits.operation,
                    http_get(endpoint, endpoint.scheme.as_str(), limits.operation),
                )
                .await,
            ),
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
/// `grpcs://` endpoints are asked over a verified TLS channel (HTTP/2 with
/// ALPN, as Bazel does), trusting `trust_anchor_pem` when given and the
/// platform's roots otherwise.
///
/// Only an `OK` answer shows the build's own request would succeed. The
/// statuses a client reports when no answer arrived (`UNAVAILABLE`,
/// `DEADLINE_EXCEEDED`, `CANCELLED` for its own timeout, and `UNKNOWN` /
/// `INTERNAL` for a broken transport) mean the service is not usable. Every
/// other status (`UNAUTHENTICATED` and `PERMISSION_DENIED` because the probe
/// carries no credentials, `UNIMPLEMENTED` because something else is serving)
/// is an answer that proves nothing about a build's own requests: the endpoint
/// is reachable, but never confirmed.
async fn capabilities_query(
    endpoint: &Endpoint,
    limit: Duration,
    trust_anchor_pem: Option<&str>,
    options: &ProbeOptions,
) -> Result<Answer, String> {
    let request = match capabilities_request(options) {
        Ok(request) => request,
        Err(_) => {
            return Ok(Answer::Inconclusive(
                "the build's request headers cannot be represented as gRPC metadata".to_owned(),
            ));
        }
    };
    let channel = match endpoint.scheme {
        Scheme::Grpcs => {
            // The shared HTTP client is where the process-wide TLS crypto
            // provider is installed; building it first guarantees one is set.
            let _ = boss_http_retry::http_client();
            let tls = tonic::transport::ClientTlsConfig::new();
            let tls = match trust_anchor_pem {
                Some(pem) => tls.ca_certificate(tonic::transport::Certificate::from_pem(pem)),
                None => tls.with_native_roots(),
            };
            tonic::transport::Endpoint::from_shared(format!("https://{}", authority(endpoint)))
                .map_err(|error| error.to_string())
                .and_then(|channel| channel.tls_config(tls).map_err(|error| error.to_string()))
        }
        _ => tonic::transport::Endpoint::from_shared(format!("http://{}", authority(endpoint)))
            .map_err(|error| error.to_string()),
    }?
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
            request,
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

/// The capabilities request a build configured with `options` would make.
fn capabilities_request(options: &ProbeOptions) -> Result<tonic::Request<GetCapabilitiesRequest>, String> {
    let mut request = tonic::Request::new(GetCapabilitiesRequest {
        instance_name: options.instance_name.clone(),
    });
    for (name, value) in &options.headers {
        let key = tonic::metadata::MetadataKey::from_bytes(name.to_ascii_lowercase().as_bytes())
            .map_err(|_| format!("the build's request header `{name}` is not a valid gRPC metadata name"))?;
        let value = tonic::metadata::MetadataValue::try_from(value.as_str())
            .map_err(|_| format!("the value of the build's request header `{name}` is not valid gRPC metadata"))?;
        request.metadata_mut().append(key, value);
    }
    Ok(request)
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
            "remote-execution capabilities query was rejected with gRPC status {code:?}; this does not \
             establish that the build's authentication and permissions work"
        ))),
        code => Ok(Answer::Inconclusive(format!(
            "remote-execution capabilities query answered with gRPC status {code:?}, which does not show it \
             would succeed for a build"
        ))),
    }
}

/// One unauthenticated GET over `scheme`. A response shows the service is
/// answering (and, over TLS, that its certificate is accepted), but not every
/// status shows it would serve a real request: `401` and `403` reject the
/// probe for want of credentials, so they prove nothing, and a `5xx` is the
/// service reporting it is not working. A connection that never produces a
/// response fails the probe.
async fn http_get(endpoint: &Endpoint, scheme: &str, limit: Duration) -> Result<Answer, String> {
    let url = format!("{scheme}://{}/", authority(endpoint));
    let response = boss_http_retry::http_client()
        .get(url)
        .header(reqwest::header::USER_AGENT, "network-reachability-probe")
        .timeout(limit)
        .send()
        .await
        .map_err(|error| format!("HTTP request failed: {}", error.without_url()))?;
    let status = response.status().as_u16();
    match status {
        401 | 403 => Ok(Answer::Inconclusive(format!(
            "HTTP {status} (the probe sends no credentials, so this does not show a real request succeeds)"
        ))),
        500..=599 => Err(format!("HTTP {status}: the service reports it is not working")),
        _ => Ok(Answer::Served(format!("HTTP {status}"))),
    }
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
            tls_trust_anchor_pem: None,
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
        // The stand-in implements no service, so it answers UNIMPLEMENTED:
        // something is serving, but not the capabilities service, which shows
        // nothing about whether a build's own requests would succeed.
        assert!(operation.ok && operation.inconclusive, "{operation:?}");
        assert!(operation.detail.contains("Unimplemented"), "{operation:?}");
        assert!(probe.reachable());
        assert!(!probe.confirms_recovery_from(FailureClass::RemoteExecution));
    }

    #[test]
    fn the_capabilities_request_carries_the_builds_instance_name_and_headers() {
        let request = capabilities_request(&ProbeOptions {
            instance_name: "projects/acme/instances/ci".to_owned(),
            headers: vec![
                ("X-Api-Key".to_owned(), "s3cret".to_owned()),
                ("x-extra".to_owned(), "a".to_owned()),
                ("x-extra".to_owned(), "b".to_owned()),
            ],
        })
        .unwrap();
        assert_eq!(request.get_ref().instance_name, "projects/acme/instances/ci");
        assert_eq!(request.metadata().get("x-api-key").unwrap(), "s3cret");
        assert_eq!(request.metadata().get_all("x-extra").iter().count(), 2);

        let plain = capabilities_request(&ProbeOptions::default()).unwrap();
        assert_eq!(plain.get_ref().instance_name, "");
        assert!(plain.metadata().is_empty());

        let invalid = ProbeOptions {
            headers: vec![("bad name".to_owned(), "x".to_owned())],
            ..ProbeOptions::default()
        };
        assert!(capabilities_request(&invalid).is_err());
    }

    #[test]
    fn probe_options_never_print_header_values() {
        let options = ProbeOptions {
            instance_name: "ci".to_owned(),
            headers: vec![("authorization".to_owned(), "Bearer s3cret".to_owned())],
        };
        let printed = format!("{options:?}");
        assert!(
            printed.contains("authorization") && !printed.contains("s3cret"),
            "{printed}"
        );
    }

    #[tokio::test]
    async fn invalid_request_metadata_is_inconclusive_without_sending_a_request() {
        for headers in [
            vec![("bad name".into(), "private-token".into())],
            vec![("authorization".into(), "private-token\n".into())],
        ] {
            let options = ProbeOptions {
                headers,
                ..ProbeOptions::default()
            };
            let answer = capabilities_query(&local(Scheme::Grpc, 1), Duration::from_secs(1), None, &options).await;
            assert!(matches!(answer, Ok(Answer::Inconclusive(_))));
        }
        let (_listener, port) = listener().await;
        let probe = prober()
            .probe_with(
                &local(Scheme::Grpc, port),
                &ProbeOptions {
                    headers: vec![("bad name".into(), "private-token".into())],
                    ..ProbeOptions::default()
                },
            )
            .await;
        assert!(probe.operation.as_ref().unwrap().inconclusive);
        assert!(probe.reachable());
        assert!(!probe.confirms_recovery_from(FailureClass::RemoteExecution));
        assert!(!probe.summary().contains("private-token"));
    }

    #[test]
    fn command_line_headers_reach_the_capabilities_request() {
        let invocation = crate::BazelInvocation::from_failure_text(
            "Ran `bazel test --remote_header=x-key=secret --remote_exec_header='authorization=Bearer private token' //...` and failed",
        );
        let remote =
            crate::bazel_remote_endpoints(&[], None, &|_| crate::RcFile::Missing, &invocation, "linux").unwrap();
        let options = ProbeOptions {
            instance_name: remote.instance_name,
            headers: remote
                .executor_headers
                .iter()
                .map(|(name, value)| (name.into(), value.into()))
                .collect(),
        };
        let request = capabilities_request(&options).unwrap();
        assert_eq!(request.metadata().get("x-key").unwrap(), "secret");
        assert_eq!(request.metadata().get("authorization").unwrap(), "Bearer private token");
        assert!(!format!("{invocation:?} {options:?}").contains("private token"));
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

    async fn http_status_probe(status: u16) -> EndpointProbe {
        let (listener, port) = listener().await;
        let serve = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    continue;
                };
                tokio::spawn(async move {
                    let mut request = [0u8; 1024];
                    if matches!(stream.read(&mut request).await, Ok(n) if n > 0) {
                        let response = format!("HTTP/1.1 {status} X\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
                        let _ = stream.write_all(response.as_bytes()).await;
                    }
                });
            }
        });
        let probe = prober().probe(&local(Scheme::Http, port)).await;
        serve.abort();
        probe
    }

    #[tokio::test]
    async fn an_http_status_only_confirms_a_service_when_it_shows_a_real_request_would_work() {
        let served = http_status_probe(404).await;
        let operation = served.operation.clone().expect("an http endpoint is sent a request");
        assert!(operation.ok && !operation.inconclusive, "{operation:?}");
        assert_eq!(operation.detail, "HTTP 404");
        assert!(served.confirms_recovery_from(FailureClass::GitHub));

        // The probe carries no credentials, so a rejection proves nothing.
        for status in [401, 403] {
            let rejected = http_status_probe(status).await;
            assert!(rejected.reachable(), "{status}: something is serving");
            assert!(!rejected.confirms_recovery_from(FailureClass::GitHub), "{status}");
        }
        // A service error is the service reporting it is not working.
        let failing = http_status_probe(503).await;
        assert!(!failing.reachable(), "{:?}", failing.operation);
        assert!(!failing.confirms_recovery_from(FailureClass::ModelApi));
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
        for code in [
            tonic::Code::Unimplemented,
            tonic::Code::NotFound,
            tonic::Code::InvalidArgument,
        ] {
            assert!(
                matches!(answer_from_status(code, ""), Ok(Answer::Inconclusive(_))),
                "{code:?}"
            );
        }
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
        // A TCP connect never reaches a TLS handshake.
        assert!(!connect_only.confirms_recovery_from(FailureClass::TlsHandshake));
        assert!(answered.confirms_recovery_from(FailureClass::TlsHandshake));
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

    /// How the stand-in capabilities service answers.
    #[derive(Clone, Copy)]
    enum Reply {
        Ok,
        Status(tonic::Code),
        /// A bare HTTP response with no gRPC status, as a front end sends.
        Http(u16),
    }

    #[derive(Clone)]
    struct Capabilities(Reply);

    impl tonic::server::NamedService for Capabilities {
        const NAME: &'static str = "build.bazel.remote.execution.v2.Capabilities";
    }

    struct CapabilitiesHandler(Option<tonic::Code>);

    impl tonic::server::UnaryService<GetCapabilitiesRequest> for CapabilitiesHandler {
        type Response = ServerCapabilities;
        type Future = tonic::codegen::BoxFuture<tonic::Response<ServerCapabilities>, tonic::Status>;

        fn call(&mut self, _request: tonic::Request<GetCapabilitiesRequest>) -> Self::Future {
            let code = self.0;
            Box::pin(async move {
                match code {
                    None => Ok(tonic::Response::new(ServerCapabilities {})),
                    Some(code) => Err(tonic::Status::new(code, "stand-in")),
                }
            })
        }
    }

    impl tonic::codegen::Service<tonic::codegen::http::Request<tonic::body::BoxBody>> for Capabilities {
        type Response = tonic::codegen::http::Response<tonic::body::BoxBody>;
        type Error = std::convert::Infallible;
        type Future = tonic::codegen::BoxFuture<Self::Response, Self::Error>;

        fn poll_ready(&mut self, _cx: &mut std::task::Context<'_>) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn call(&mut self, request: tonic::codegen::http::Request<tonic::body::BoxBody>) -> Self::Future {
            let reply = self.0;
            Box::pin(async move {
                Ok(match reply {
                    Reply::Http(status) => tonic::codegen::http::Response::builder()
                        .status(status)
                        .body(tonic::body::empty_body())
                        .unwrap(),
                    Reply::Ok | Reply::Status(_) => {
                        let code = match reply {
                            Reply::Status(code) => Some(code),
                            _ => None,
                        };
                        let mut grpc = tonic::server::Grpc::new(tonic::codec::ProstCodec::default());
                        grpc.unary(CapabilitiesHandler(code), request).await
                    }
                })
            })
        }
    }

    /// A self-signed certificate for 127.0.0.1: the server's identity and the
    /// trust anchor a client is given for it.
    fn tls_fixture() -> (tonic::transport::Identity, String) {
        let key = rcgen::KeyPair::generate().expect("key");
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).expect("params");
        params
            .subject_alt_names
            .push(rcgen::SanType::IpAddress("127.0.0.1".parse().expect("ip")));
        let cert = params.self_signed(&key).expect("certificate");
        (
            tonic::transport::Identity::from_pem(cert.pem(), key.serialize_pem()),
            cert.pem(),
        )
    }

    /// Probe a `grpcs://` listener that speaks only HTTP/2 over TLS (ALPN h2)
    /// and answers the capabilities service with `reply`.
    async fn probe_tls_service(reply: Reply) -> EndpointProbe {
        let _ = boss_http_retry::http_client();
        let (identity, trust) = tls_fixture();
        let (listener, port) = listener().await;
        let incoming = tonic::transport::server::TcpIncoming::from_listener(listener, true, None).unwrap();
        let server = tokio::spawn(
            tonic::transport::Server::builder()
                .tls_config(tonic::transport::ServerTlsConfig::new().identity(identity))
                .unwrap()
                .add_routes(tonic::service::Routes::new(Capabilities(reply)))
                .serve_with_incoming(incoming),
        );
        let prober = SystemProber {
            tls_trust_anchor_pem: Some(trust),
            ..prober()
        };
        let probe = prober.probe(&local(Scheme::Grpcs, port)).await;
        server.abort();
        probe
    }

    #[tokio::test]
    async fn an_h2_only_tls_service_that_answers_the_capabilities_query_confirms_recovery() {
        let probe = probe_tls_service(Reply::Ok).await;

        let operation = probe
            .operation
            .clone()
            .expect("a grpcs endpoint is asked for its capabilities");
        assert!(operation.ok && !operation.inconclusive, "{operation:?}");
        assert!(probe.reachable());
        assert!(probe.confirms_recovery_from(FailureClass::RemoteExecution));
        assert!(probe.confirms_recovery_from(FailureClass::TlsHandshake));
    }

    #[tokio::test]
    async fn a_tls_service_that_rejects_or_does_not_implement_the_query_never_confirms_recovery() {
        for code in [
            tonic::Code::Unauthenticated,
            tonic::Code::PermissionDenied,
            tonic::Code::Unimplemented,
        ] {
            let probe = probe_tls_service(Reply::Status(code)).await;
            assert!(probe.reachable(), "{code:?}: something is serving");
            for class in [FailureClass::RemoteExecution, FailureClass::TlsHandshake] {
                assert!(!probe.confirms_recovery_from(class), "{code:?} {class:?}");
            }
        }
    }

    #[tokio::test]
    async fn an_https_front_end_status_is_never_taken_for_the_service_recovering() {
        for status in [401, 403, 503] {
            let probe = probe_tls_service(Reply::Http(status)).await;
            assert!(
                !probe.confirms_recovery_from(FailureClass::RemoteExecution),
                "{status}: {:?}",
                probe.operation
            );
        }
        // 503 is the service reporting it is unavailable; 401 and 403 are
        // answers that prove nothing.
        assert!(!probe_tls_service(Reply::Http(503)).await.reachable());
        assert!(probe_tls_service(Reply::Http(401)).await.reachable());
    }

    #[tokio::test]
    async fn a_tls_service_whose_certificate_is_not_trusted_is_not_reachable() {
        let _ = boss_http_retry::http_client();
        let (identity, _trust) = tls_fixture();
        let (_, other_trust) = tls_fixture();
        let (listener, port) = listener().await;
        let incoming = tonic::transport::server::TcpIncoming::from_listener(listener, true, None).unwrap();
        let server = tokio::spawn(
            tonic::transport::Server::builder()
                .tls_config(tonic::transport::ServerTlsConfig::new().identity(identity))
                .unwrap()
                .add_routes(tonic::service::Routes::new(Capabilities(Reply::Ok)))
                .serve_with_incoming(incoming),
        );
        let prober = SystemProber {
            tls_trust_anchor_pem: Some(other_trust),
            ..prober()
        };

        let probe = prober.probe(&local(Scheme::Grpcs, port)).await;
        server.abort();

        assert_eq!(probe.connect_successes, 2, "the TCP connection is fine");
        assert!(!probe.reachable(), "the TLS handshake is not: {:?}", probe.operation);
        assert!(!probe.confirms_recovery_from(FailureClass::TlsHandshake));
    }

    #[test]
    fn the_worst_case_is_the_sum_of_every_stage_bound() {
        assert_eq!(ProbeLimits::default().worst_case(), Duration::from_secs(3 + 5 * 3 + 10));
    }

    #[tokio::test]
    async fn github_hosts_are_skipped_while_paused_and_other_hosts_are_still_probed() {
        let github = Endpoint::new(Scheme::Https, "api.github.com", 443).unwrap();
        let (listener, port) = listener().await;
        drop(listener);
        let other = local(Scheme::Tcp, port);

        boss_github::with_github_traffic_enabled_for_test(false, async {
            let skipped = prober().probe(&github).await;
            assert!(skipped.is_skipped(), "{skipped:?}");
            assert!(!skipped.reachable());
            assert_eq!(skipped.connect_attempts, 0);

            let probed = prober().probe(&other).await;
            assert!(!probed.is_skipped(), "{probed:?}");
            assert!(probed.resolve.ok, "{probed:?}");
            assert_eq!(probed.connect_attempts, 2);
            assert!(!probed.reachable());
        })
        .await;
    }
}
