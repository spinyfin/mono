//! Recognise a network or infrastructure failure in recorded failure text, and
//! name the endpoint it points at.
//!
//! Recognition is a **trigger, never a verdict**. A match says only "this
//! failure is of a kind that live conditions can confirm or refute", so the
//! caller goes and probes. Whether the failure was transient, the host's own
//! network, or a real outage is decided from the probe results
//! ([`crate::decide`]), not from anything in this module.
//!
//! The markers are deliberately specific to transport-level failures. A test
//! that timed out, an HTTP 503 from an overloaded service and a rate limit are
//! not network failures and must not match: probing would tell the caller
//! nothing about them.

use std::fmt;
use std::net::Ipv4Addr;

use boss_engine_storage_values::environment_failure::{
    DNS_FAILURE_MARKERS as DNS_MARKERS, RESET_FAILURE_MARKERS as RESET_MARKERS,
    TIMEOUT_FAILURE_MARKERS as TIMEOUT_MARKERS, is_environment_unreachable, is_transport_failure,
};
use serde::{Deserialize, Serialize};

/// How an endpoint is spoken to, which decides what the probe can ask of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scheme {
    /// Plaintext gRPC (`grpc://`): the probe asks for remote-execution capabilities.
    Grpc,
    /// gRPC over TLS (`grpcs://`).
    Grpcs,
    Http,
    Https,
    /// A bare `host:port` socket address.
    Tcp,
    /// A host name with no port: only name resolution can be checked.
    Host,
}

impl Scheme {
    pub fn as_str(self) -> &'static str {
        match self {
            Scheme::Grpc => "grpc",
            Scheme::Grpcs => "grpcs",
            Scheme::Http => "http",
            Scheme::Https => "https",
            Scheme::Tcp => "tcp",
            Scheme::Host => "host",
        }
    }

    fn from_url_scheme(scheme: &str) -> Option<Self> {
        match scheme.to_ascii_lowercase().as_str() {
            "grpc" => Some(Scheme::Grpc),
            "grpcs" => Some(Scheme::Grpcs),
            "http" => Some(Scheme::Http),
            "https" => Some(Scheme::Https),
            _ => None,
        }
    }

    fn default_port(self) -> Option<u16> {
        match self {
            Scheme::Grpc | Scheme::Http => Some(80),
            Scheme::Grpcs | Scheme::Https => Some(443),
            Scheme::Tcp | Scheme::Host => None,
        }
    }
}

/// One network endpoint a failure named. Its [`Endpoint::key`] is the identity
/// probe results and outage signals are shared by.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Endpoint {
    pub scheme: Scheme,
    /// Lower-cased DNS name or IP literal.
    pub host: String,
    /// `0` for [`Scheme::Host`], which has no port to connect to.
    pub port: u16,
}

impl Endpoint {
    pub fn new(scheme: Scheme, host: &str, port: u16) -> Option<Self> {
        let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
        if !is_host(&host) || (port == 0 && scheme != Scheme::Host) {
            return None;
        }
        Some(Self { scheme, host, port })
    }

    /// Parse `scheme://host[:port][/path]` or `host:port`.
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        match text.split_once("://") {
            Some((scheme, rest)) => authority_endpoint(Scheme::from_url_scheme(scheme)?, rest),
            None => {
                let (host, port) = split_host_port(text)?;
                Self::new(Scheme::Tcp, host, port?)
            }
        }
    }

    /// Canonical `scheme://host:port` (or `host://name`).
    pub fn key(&self) -> String {
        self.to_string()
    }

    /// Decode the canonical identity emitted by `key`, including TCP,
    /// DNS-only hosts and unbracketed IPv6 literals. Failure-text parsing has
    /// different syntax and must not stand in for this wire representation.
    pub fn from_key(key: &str) -> Option<Self> {
        let (scheme, authority) = key.split_once("://")?;
        let scheme = match scheme {
            "tcp" => Scheme::Tcp,
            "host" => return Self::new(Scheme::Host, authority, 0),
            other => Scheme::from_url_scheme(other)?,
        };
        let (host, port) = authority.rsplit_once(':')?;
        Self::new(scheme, host, port.parse().ok()?)
    }

    /// The endpoint is on this machine or its own link (loopback, link-local):
    /// a service the failed work started itself, which says nothing about the
    /// network and cannot be verified by probing from the engine.
    pub fn is_local(&self) -> bool {
        if self.host == "localhost" || self.host.ends_with(".localhost") {
            return true;
        }
        match self.host.parse::<std::net::IpAddr>() {
            Ok(std::net::IpAddr::V4(ip)) => ip.is_loopback() || ip.is_link_local() || ip.is_unspecified(),
            Ok(std::net::IpAddr::V6(ip)) => {
                ip.is_loopback() || ip.is_unspecified() || (ip.segments()[0] & 0xffc0) == 0xfe80
            }
            Err(_) => false,
        }
    }

    /// The endpoint is on this machine's loopback (`localhost`, `127.0.0.0/8`,
    /// `::1`), where different spellings are one address. Narrower than
    /// [`Endpoint::is_local`]: link-local and unspecified addresses can be other
    /// machines, so they never alias each other.
    pub fn is_loopback(&self) -> bool {
        if self.host == "localhost" || self.host.ends_with(".localhost") {
            return true;
        }
        self.host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
    }

    /// Parse a `--remote_executor` / `--remote_cache` value. Bazel treats a
    /// value with no scheme as `grpcs`, on port 443 when it names none.
    pub fn parse_remote_service(text: &str) -> Option<Self> {
        let text = text.trim();
        if text.contains("://") {
            return Self::parse(text);
        }
        let (host, port) = split_host_port(text)?;
        Self::new(Scheme::Grpcs, host, port.unwrap_or(443))
    }

    /// The configured remote service this endpoint is the same service as:
    /// same port, and the same host, or both on this machine's loopback (where
    /// `localhost` and `127.0.0.1` are one address). A port alone does not
    /// identify a service, and one host can serve different protocols on
    /// different ports; a matching host alone says nothing about the port.
    pub fn configured_service<'a>(&self, configured: &[&'a Endpoint]) -> Option<&'a Endpoint> {
        configured.iter().copied().find(|service| {
            service.port == self.port && (service.host == self.host || (service.is_loopback() && self.is_loopback()))
        })
    }

    /// This endpoint as a remote-execution service, and whether its protocol
    /// was inferred rather than known. A bare `host:port` in a Bazel failure
    /// is how the JVM prints the address it failed to reach, so it is probed
    /// the way Bazel talks to it: with the scheme of the configured executor
    /// or cache it is the same service as (see [`Endpoint::configured_service`]),
    /// otherwise gRPC over TLS, which is Bazel's default for a scheme-less
    /// service. That second case is a guess about the protocol, reported as
    /// inferred. An endpoint that already has a scheme is left alone.
    pub fn as_remote_execution(self, configured: &[&Endpoint]) -> (Endpoint, bool) {
        if self.scheme != Scheme::Tcp {
            return (self, false);
        }
        match self.configured_service(configured) {
            Some(service) if matches!(service.scheme, Scheme::Grpc | Scheme::Grpcs) => (
                Endpoint {
                    scheme: service.scheme,
                    ..self
                },
                false,
            ),
            _ => (
                Endpoint {
                    scheme: Scheme::Grpcs,
                    ..self
                },
                true,
            ),
        }
    }
}

impl fmt::Display for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.scheme {
            Scheme::Host => write!(f, "host://{}", self.host),
            scheme => write!(f, "{}://{}:{}", scheme.as_str(), self.host, self.port),
        }
    }
}

/// The kind of failure the text shows. Informative: it is rendered with the
/// evidence and picks a default endpoint, and never decides an outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureClass {
    /// Bazel could not reach or query its remote-execution or remote-cache service.
    RemoteExecution,
    /// A gRPC service answered (or failed to answer) `UNAVAILABLE`.
    ServiceUnavailable,
    /// GitHub could not be reached.
    GitHub,
    /// The model API could not be reached.
    ModelApi,
    /// A host name did not resolve.
    Dns,
    /// A connection attempt timed out.
    ConnectionTimeout,
    /// A connection was refused or reset, or there was no route.
    ConnectionReset,
    /// A TLS handshake failed or timed out. Only a request completed over TLS
    /// shows it has passed: a TCP connect never reaches the handshake.
    TlsHandshake,
}

impl FailureClass {
    pub fn as_str(self) -> &'static str {
        match self {
            FailureClass::RemoteExecution => "remote_execution",
            FailureClass::ServiceUnavailable => "service_unavailable",
            FailureClass::GitHub => "github",
            FailureClass::ModelApi => "model_api",
            FailureClass::Dns => "dns",
            FailureClass::ConnectionTimeout => "connection_timeout",
            FailureClass::ConnectionReset => "connection_reset",
            FailureClass::TlsHandshake => "tls_handshake",
        }
    }
}

/// A network or infrastructure failure recognised in failure text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkFailure {
    /// Several service authorities occur on the failing line; none may be
    /// substituted with a configured default to claim recovery.
    pub ambiguous_endpoint: bool,
    pub class: FailureClass,
    /// The endpoint the text named, when it named one.
    pub endpoint: Option<Endpoint>,
    /// The line that matched, for the evidence shown to a reader.
    pub excerpt: String,
}

const EXCERPT_CHARS: usize = 300;

/// Which of the shared host-unreachable markers
/// ([`is_environment_unreachable`]) mean name resolution rather than a
/// refused or unroutable connection. Sub-classification only: the shared
/// classifier decides whether the text matches at all.
const UNREACHABLE_IS_DNS: &[&str] = &["enotfound", "getaddrinfo", "name resolution"];
const UNREACHABLE_IS_MODEL_API: &[&str] = &["reach the api", "connect to api"];
/// Which of the shared reset and timeout markers mean a TLS handshake failed.
const TLS_HANDSHAKE_MARKERS: &[&str] = &[
    "tls handshake",
    "ssl handshake",
    "handshake failure",
    "handshake timeout",
    "ssl_error_syscall",
];

const REMOTE_EXECUTION_DIRECT: &[&str] = &["failed to query remote execution capabilities"];
const REMOTE_EXECUTION_CONTEXT: &[&str] = &[
    "remote execution",
    "remote cache",
    "remote_executor",
    "remote_cache",
    "grpc",
];

/// Phrases that introduce a host name the failure is about.
const HOST_INTRODUCERS: &[&str] = &[
    "enotfound ",
    "resolve host: ",
    "resolve host ",
    "resolve hostname ",
    "lookup ",
    "error connecting to ",
    "failed to connect to ",
    "connecting to ",
    "talking to ",
];

fn first_marker(haystack: &str, markers: &[&str]) -> Option<usize> {
    markers.iter().filter_map(|marker| haystack.find(marker)).min()
}

/// Recognise a network or infrastructure failure in `text`, or `None` when the
/// text shows no such failure.
pub fn detect(text: &str) -> Option<NetworkFailure> {
    // ASCII lower-casing keeps byte offsets aligned with `text`.
    let lower = text.to_ascii_lowercase();
    let unreachable = is_environment_unreachable(text);
    let dns = first_marker(&lower, DNS_MARKERS)
        .or_else(|| unreachable.then(|| first_marker(&lower, UNREACHABLE_IS_DNS)).flatten());
    let tls = first_marker(&lower, TLS_HANDSHAKE_MARKERS);
    let timeout = first_marker(&lower, TIMEOUT_MARKERS);
    let reset = first_marker(&lower, RESET_MARKERS);
    // The vocabulary every consumer of transport failures shares.
    let transport_failure = is_transport_failure(text);
    // The gRPC status is an all-caps token; "service unavailable" in prose is
    // an overloaded service, not a network failure.
    let grpc_unavailable = text.find("UNAVAILABLE");
    let transport = dns
        .map(|at| (FailureClass::Dns, at))
        .or(tls.map(|at| (FailureClass::TlsHandshake, at)))
        .or(timeout.map(|at| (FailureClass::ConnectionTimeout, at)))
        .or(reset.map(|at| (FailureClass::ConnectionReset, at)))
        .or(unreachable.then(|| (FailureClass::ConnectionReset, unreachable_line(text))));

    let remote_execution = first_marker(&lower, REMOTE_EXECUTION_DIRECT).or_else(|| {
        first_marker(&lower, REMOTE_EXECUTION_CONTEXT)
            .filter(|_| transport_failure || grpc_unavailable.is_some())
            .map(|context| transport.map_or(context, |(_, at)| at))
    });
    // GitHub is the failing service only when a line that is itself a
    // transport failure names it and no other host: a pull-request link in a
    // worker's summary beside an unrelated timeout is not a GitHub failure.
    let github = github_failure_line(text);
    let model_api = first_marker(&lower, UNREACHABLE_IS_MODEL_API).filter(|_| unreachable);

    let (class, at) = remote_execution
        .map(|at| (FailureClass::RemoteExecution, at))
        .or_else(|| model_api.map(|at| (FailureClass::ModelApi, at)))
        .or_else(|| github.map(|at| (FailureClass::GitHub, at)))
        .or(transport)
        .or_else(|| grpc_unavailable.map(|at| (FailureClass::ServiceUnavailable, at)))?;

    let endpoint = failing_endpoint(text, class, at)
        .map(|endpoint| with_known_service_port(class, endpoint))
        .or_else(|| default_endpoint(class));
    Some(NetworkFailure {
        ambiguous_endpoint: {
            let (start, end) = line_bounds(text, at);
            let endpoints = service_endpoints(&text[start..end], service_urls(class));
            endpoints.first().is_some_and(|first| {
                endpoints
                    .iter()
                    .any(|endpoint| endpoint.configured_service(&[first]).is_none())
            })
        },
        class,
        endpoint,
        excerpt: excerpt_at(text, at),
    })
}

fn service_urls(class: FailureClass) -> Urls {
    match class {
        // A remote-execution service is reached over gRPC; an http(s) URL in
        // its failure is a link, not the executor.
        FailureClass::RemoteExecution | FailureClass::ServiceUnavailable => Urls::Grpc,
        _ => Urls::Any,
    }
}

/// The endpoint the failing line names. The text is the whole recorded
/// evidence (the error, the item's block detail and everything the worker
/// declared), so a URL elsewhere in it, such as a pull-request link, is not
/// the service that failed: only the failing line and the lines either side
/// of it are read, and the service classes take only the kinds of address
/// their service is reached at.
fn failing_endpoint(text: &str, class: FailureClass, at: usize) -> Option<Endpoint> {
    let (start, end) = line_bounds(text, at);
    let urls = service_urls(class);
    let line = &text[start..end];
    // A model API must be named as the API server, rather than merely
    // linked in the surrounding failure prose.
    if class == FailureClass::ModelApi {
        return introduced_host_endpoint(line).or_else(|| {
            let lower = line.to_ascii_lowercase();
            ["api server at ", "api server: ", "api endpoint: "]
                .iter()
                .find_map(|marker| {
                    lower
                        .find(marker)
                        .and_then(|at| service_endpoint(&line[at + marker.len()..], Urls::Any))
                })
        });
    }
    let on_line = service_endpoint(line, urls);
    if class == FailureClass::GitHub {
        return on_line.filter(|endpoint| is_github_host(&endpoint.host));
    }
    on_line.or_else(|| {
        let before = text[..start].trim_end_matches('\n');
        let before = &before[before.rfind('\n').map_or(0, |i| i + 1)..];
        let after = text[end..].trim_start_matches('\n');
        let after = &after[..after.find('\n').unwrap_or(after.len())];
        service_endpoint(&format!("{before}\n{after}"), Urls::Grpc)
    })
}

/// The byte offset of the first line the environment-unreachable vocabulary
/// matches, or the start of the text when only the whole of it does.
fn unreachable_line(text: &str) -> usize {
    let mut start = 0;
    for line in text.split('\n') {
        if is_environment_unreachable(line) {
            return start;
        }
        start += line.len() + 1;
    }
    0
}

/// The byte offset of the first line that is a transport failure naming
/// GitHub and no other host.
fn github_failure_line(text: &str) -> Option<usize> {
    let mut start = 0;
    for line in text.split('\n') {
        let at = start;
        start += line.len() + 1;
        if !line.to_ascii_lowercase().contains("github.com") || !is_transport_failure(line) {
            continue;
        }
        if service_endpoint(line, Urls::Any).is_some_and(|endpoint| is_github_host(&endpoint.host)) {
            return Some(at);
        }
    }
    None
}

/// Select only an unambiguous service authority. GitHub resource links are
/// context, except for git remotes and the API authority.
fn service_endpoint(text: &str, urls: Urls) -> Option<Endpoint> {
    let endpoints = service_endpoints(text, urls);
    let first = endpoints.first()?;
    endpoints
        .iter()
        .all(|endpoint| endpoint.configured_service(&[first]).is_some())
        .then(|| first.clone())
}

fn service_endpoints(text: &str, urls: Urls) -> Vec<Endpoint> {
    let mut endpoints = Vec::new();
    for (at, _) in text.match_indices("://") {
        let start = text[..at]
            .rfind(|c: char| !c.is_ascii_alphanumeric())
            .map_or(0, |i| i + 1);
        let Some(scheme) = Scheme::from_url_scheme(&text[start..at]).filter(|s| urls.allows(*s)) else {
            continue;
        };
        let Some(endpoint) = authority_endpoint(scheme, &text[at + 3..]) else {
            continue;
        };
        let url = text[start..].split_whitespace().next().unwrap_or_default();
        if is_github_host(&endpoint.host) && endpoint.host != "api.github.com" {
            let lower = text.to_ascii_lowercase();
            let git_operation = [
                "unable to access",
                "git fetch",
                "git clone",
                "git ls-remote",
                "git push",
                "git pull",
            ]
            .iter()
            .any(|marker| lower.contains(marker));
            if url.contains("/pull/") || url.contains("/issues/") || !git_operation {
                continue;
            }
        }
        endpoints.push(endpoint);
    }
    if let Some(address) = find_endpoint(text, Urls::None, false) {
        // Bazel can print the failed numeric socket and its executor URL
        // together; that socket is not a second URL authority.
        let executor_socket = text.contains("remote_executor")
            && address.host.parse::<std::net::IpAddr>().is_ok()
            && endpoints.iter().any(|endpoint| {
                matches!(endpoint.scheme, Scheme::Grpc | Scheme::Grpcs) && endpoint.port == address.port
            });
        if !executor_socket
            && !endpoints.iter().any(|endpoint| {
                (endpoint.host == address.host || (endpoint.is_loopback() && address.is_loopback()))
                    && (address.port == 0 || endpoint.port == address.port)
            })
        {
            endpoints.push(address);
        }
    }
    endpoints
}

pub(crate) fn is_github_host(host: &str) -> bool {
    host == "github.com" || host.ends_with(".github.com")
}

/// The byte range of the line containing `at`, without its newline.
fn line_bounds(text: &str, at: usize) -> (usize, usize) {
    let at = at.min(text.len());
    let start = text[..at].rfind('\n').map_or(0, |i| i + 1);
    let end = text[at..].find('\n').map_or(text.len(), |i| at + i);
    (start, end)
}

/// The endpoint a class implies when the text named none: GitHub's, which is
/// fixed. Anything else needs the configuration of the failing work, which
/// the caller resolves. A model-API failure that names no host has none here:
/// which API a worker talks to depends on the driver that ran it and any
/// base-URL override, which the caller knows and this module cannot see.
fn default_endpoint(class: FailureClass) -> Option<Endpoint> {
    match class {
        FailureClass::GitHub => Endpoint::new(Scheme::Https, "github.com", 443),
        _ => None,
    }
}

/// GitHub and the model APIs are HTTPS services, so a bare host name for one
/// of them is probed as such rather than resolved only.
fn with_known_service_port(class: FailureClass, endpoint: Endpoint) -> Endpoint {
    match (class, endpoint.scheme) {
        (FailureClass::GitHub | FailureClass::ModelApi, Scheme::Host) => Endpoint {
            scheme: Scheme::Https,
            port: 443,
            ..endpoint
        },
        _ => endpoint,
    }
}

/// The line around byte offset `at`, trimmed for display.
fn excerpt_at(text: &str, at: usize) -> String {
    let (start, end) = line_bounds(text, at);
    let line = text.get(start..end).unwrap_or(text).trim();
    if ["--remote_header", "--remote_exec_header", "--remote_cache_header"]
        .iter()
        .any(|flag| line.contains(flag))
    {
        let service = if line.to_ascii_lowercase().contains("cache") {
            "cache "
        } else {
            ""
        };
        return format!("Bazel remote {service}service failure (command line with request headers redacted)");
    }
    match line.char_indices().nth(EXCERPT_CHARS) {
        Some((cut, _)) => format!("{}…", &line[..cut]),
        None => line.to_owned(),
    }
}

/// Which `scheme://` URLs may name the endpoint.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Urls {
    Any,
    /// `grpc://` and `grpcs://` only.
    Grpc,
    None,
}

impl Urls {
    fn allows(self, scheme: Scheme) -> bool {
        match self {
            Urls::Any => true,
            Urls::Grpc => matches!(scheme, Scheme::Grpc | Scheme::Grpcs),
            Urls::None => false,
        }
    }
}

fn find_endpoint(text: &str, urls: Urls, urls_first: bool) -> Option<Endpoint> {
    let by_url = || url_endpoint(text, urls);
    let by_address = || {
        resolved_address_endpoint(text)
            .or_else(|| introduced_host_endpoint(text))
            .or_else(|| socket_endpoint(text))
    };
    if urls_first {
        by_url().or_else(by_address)
    } else {
        by_address().or_else(by_url)
    }
}

/// `scheme://host[:port]` in the text, of a scheme `urls` allows.
fn url_endpoint(text: &str, urls: Urls) -> Option<Endpoint> {
    text.match_indices("://").find_map(|(at, _)| {
        let scheme_start = text[..at]
            .rfind(|c: char| !c.is_ascii_alphanumeric())
            .map_or(0, |i| i + 1);
        let scheme = Scheme::from_url_scheme(&text[scheme_start..at]).filter(|scheme| urls.allows(*scheme))?;
        authority_endpoint(scheme, &text[at + 3..])
    })
}

/// The `host[:port]` at the start of `rest`, ending at the path or at prose.
fn authority_endpoint(scheme: Scheme, rest: &str) -> Option<Endpoint> {
    let end = rest
        .find(|c: char| c.is_whitespace() || matches!(c, '/' | '?' | '#' | '\'' | '"' | ')' | '>' | ',' | ';'))
        .unwrap_or(rest.len());
    let authority = rest[..end].rsplit('@').next()?;
    let (host, port) = split_host_port(authority)?;
    Endpoint::new(scheme, host, port.or(scheme.default_port())?)
}

/// Split `host`, `host:port` or `[v6]:port`. `None` when a port is present
/// and is not a port number.
fn split_host_port(authority: &str) -> Option<(&str, Option<u16>)> {
    let authority = authority.trim_end_matches(['.', ':']);
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, after) = rest.split_once(']')?;
        return match after.strip_prefix(':') {
            Some(port) => Some((host, Some(port.parse().ok().filter(|port| *port != 0)?))),
            None if after.is_empty() => Some((host, None)),
            None => None,
        };
    }
    match authority.rsplit_once(':') {
        Some((host, port)) => Some((host, Some(port.parse().ok().filter(|port| *port != 0)?))),
        None => Some((authority, None)),
    }
}

fn tokens(text: &str) -> impl Iterator<Item = &str> {
    text.split_whitespace().map(|token| {
        token
            .trim_matches(|c: char| matches!(c, '\'' | '"' | '(' | ')' | '<' | '>' | ',' | ';' | '`'))
            .trim_end_matches(['.', ':'])
    })
}

/// The address form a failed connect prints: `name/203.0.113.7:443` (JVM
/// netty, which is what Bazel uses) or `/203.0.113.7:443`.
fn resolved_address_endpoint(text: &str) -> Option<Endpoint> {
    tokens(text).find_map(|token| {
        let (name, address) = token.split_once('/')?;
        let (ip, port) = split_host_port(address)?;
        ip.parse::<Ipv4Addr>().ok()?;
        let host = if name.is_empty() {
            ip
        } else if is_dns_name(name) {
            name
        } else {
            return None;
        };
        Endpoint::new(Scheme::Tcp, host, port?)
    })
}

/// A host name the text introduces ("Could not resolve host: example.com").
fn introduced_host_endpoint(text: &str) -> Option<Endpoint> {
    let lower = text.to_ascii_lowercase();
    HOST_INTRODUCERS.iter().find_map(|introducer| {
        lower.match_indices(introducer).find_map(|(at, _)| {
            let token = tokens(&text[at + introducer.len()..]).next()?;
            let (host, port) = split_host_port(token)?;
            if !is_dns_name(host) {
                return None;
            }
            match port {
                Some(port) => Endpoint::new(Scheme::Tcp, host, port),
                None => Endpoint::new(Scheme::Host, host, 0),
            }
        })
    })
}

/// A literal socket address: `203.0.113.7:8980`, `localhost:8980`, `[::1]:8980`.
fn socket_endpoint(text: &str) -> Option<Endpoint> {
    tokens(text).find_map(|token| {
        // Python gRPC renders socket targets with an address-family prefix.
        let token = token
            .strip_prefix("ipv4:")
            .or_else(|| token.strip_prefix("ipv6:"))
            .unwrap_or(token);
        let (host, port) = split_host_port(token)?;
        let literal = host.parse::<Ipv4Addr>().is_ok() || host == "localhost" || token.starts_with('[');
        if !literal {
            return None;
        }
        Endpoint::new(Scheme::Tcp, host, port?)
    })
}

fn is_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | ':'))
        && !host.starts_with(['-', '.'])
}

/// A dotted DNS name with an alphabetic top-level label, so `main.rs:42` in a
/// compiler message is never mistaken for a host. Callers accept one only
/// where the text says it is a host.
fn is_dns_name(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let host = host.trim_end_matches('.');
    is_host(host)
        && !host.contains(':')
        && host
            .rsplit_once('.')
            .is_some_and(|(_, tld)| tld.len() >= 2 && tld.chars().all(|c| c.is_ascii_alphabetic()))
}

/// Header name and value pairs a build sends to a remote service. The values
/// are credentials, so they are never printed.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct RemoteHeaders(Vec<(String, String)>);

impl RemoteHeaders {
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0.iter().map(|(name, value)| (name.as_str(), value.as_str()))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn from_pairs(pairs: impl IntoIterator<Item = (String, String)>) -> Self {
        Self(pairs.into_iter().collect())
    }

    fn concat(first: &Self, second: &Self) -> Self {
        Self(first.0.iter().chain(&second.0).cloned().collect())
    }
}

impl fmt::Debug for RemoteHeaders {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.0.iter().map(|(name, _)| name)).finish()
    }
}

/// The remote services the Bazel configuration of a build names.
#[derive(Debug, Clone, Default, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct BazelRemoteEndpoints {
    pub executor: Option<Endpoint>,
    pub cache: Option<Endpoint>,
    /// The build set TLS options (`--tls_certificate`, `--tls_client_certificate`,
    /// `--tls_client_key`) that a probe does not reproduce, so a TLS failure
    /// against a `grpcs` service says nothing about whether the service is up.
    #[builder(default)]
    pub custom_tls: bool,
    /// The build authenticated with something a probe does not reproduce
    /// (`--google_credentials`, `--google_default_credentials`,
    /// `--credential_helper`), so a rejected request says nothing about the
    /// service. Credentials sent as plain headers are reproduced, not this.
    #[builder(default)]
    pub custom_auth: bool,
    /// `--remote_instance_name`: the instance a request names, empty by default.
    #[builder(default)]
    pub instance_name: String,
    /// `--remote_header` and `--remote_exec_header`, sent to the executor.
    #[builder(default)]
    pub executor_headers: RemoteHeaders,
    /// `--remote_header` and `--remote_cache_header`, sent to the cache.
    #[builder(default)]
    pub cache_headers: RemoteHeaders,
}

/// The config `--enable_platform_specific_config` selects on this machine.
pub fn host_platform_config() -> &'static str {
    if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(windows) {
        "windows"
    } else {
        "linux"
    }
}

/// How a failed Bazel command was invoked, as far as its recorded text shows:
/// the command and the flags on its command line that decide which remote
/// services it used.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct BazelInvocation {
    /// `build`, `test`, ... when the text shows a command line.
    pub command: Option<String>,
    /// `--config=`, `--remote_executor=`, `--remote_cache=` and
    /// `--[no]enable_platform_specific_config` flags from that command line,
    /// in order, each with its value joined by `=`.
    pub flags: Vec<String>,
    /// The command line carries something that changes which configuration
    /// applies and that this reader does not model (an rc-selecting startup
    /// option, or a remote flag with no value), so the configuration the
    /// command used cannot be established.
    pub unmodelled: bool,
}

impl fmt::Debug for BazelInvocation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BazelInvocation")
            .field("command", &self.command)
            .field("unmodelled", &self.unmodelled)
            .finish_non_exhaustive()
    }
}

const BAZEL_COMMANDS: &[&str] = &[
    "build",
    "test",
    "run",
    "coverage",
    "cquery",
    "aquery",
    "query",
    "fetch",
    "sync",
    "mobile-install",
];
const REMOTE_FLAGS: &[&str] = &[
    "config",
    "remote_executor",
    "remote_cache",
    "remote_instance_name",
    "google_credentials",
    "credential_helper",
];
/// Flags that take no value on a command line.
const BOOLEAN_REMOTE_FLAGS: &[&str] = &[
    "enable_platform_specific_config",
    "noenable_platform_specific_config",
    "google_default_credentials",
    "nogoogle_default_credentials",
];
/// Startup options that change which rc files Bazel reads.
const RC_STARTUP_OPTIONS: &[&str] = &[
    "bazelrc",
    "system_rc",
    "nosystem_rc",
    "workspace_rc",
    "noworkspace_rc",
    "home_rc",
    "nohome_rc",
    "ignore_all_rc_files",
    "noignore_all_rc_files",
];

impl BazelInvocation {
    /// The last Bazel command line shown in `text` (`bazel test --config=ci
    /// //...`), or an invocation with no command when none is. Options are read
    /// wherever they appear on the line, including after the targets, up to a
    /// bare `--`.
    pub fn from_failure_text(text: &str) -> Self {
        let mut found = Self::default();
        for line in text.lines() {
            // A command quoted in prose or markdown (`` `bazel test //...` ``,
            // `'bazel build //...'`, `$ bazel test //...`) is the same command.
            let Some(at) = line.find("bazel") else { continue };
            let wrapper = line[..at].chars().next_back().filter(|c| matches!(c, '`' | '\'' | '"'));
            let command_line = &line[at..];
            let complete_wrapper = wrapper.is_none_or(|wrapper| command_line.contains(wrapper));
            let command_line = match wrapper {
                Some(wrapper) => command_line
                    .rfind(wrapper)
                    .map_or(command_line, |end| &command_line[..end]),
                None => command_line,
            };
            let Ok(parsed) = bazel_support::shell_split(command_line) else {
                if command_line.starts_with("bazel") {
                    found.unmodelled = true;
                }
                continue;
            };
            let mut words = parsed.iter().map(String::as_str).peekable();
            if !words.any(|word| matches!(word.rsplit('/').next(), Some("bazel" | "bazelisk"))) {
                continue;
            }
            // Startup options sit between `bazel` and the command.
            let mut unmodelled = !complete_wrapper || command_line.trim_end().ends_with('\\');
            let mut after_flag = false;
            let mut command = None;
            for word in words.by_ref() {
                if let Some(flag) = word.strip_prefix("--") {
                    let name = flag.split_once('=').map_or(flag, |(name, _)| name);
                    unmodelled |= RC_STARTUP_OPTIONS.contains(&name);
                    after_flag = !flag.contains('=');
                } else if BAZEL_COMMANDS.contains(&word) {
                    command = Some(word);
                    break;
                } else if !after_flag {
                    break;
                } else {
                    // The value of a space-separated startup option.
                    after_flag = false;
                }
            }
            let Some(command) = command else { continue };
            let mut invocation = Self {
                command: Some(command.to_owned()),
                flags: Vec::new(),
                unmodelled,
            };
            while let Some(word) = words.next() {
                if word == "--" {
                    break;
                }
                let Some(flag) = word.strip_prefix("--") else {
                    // A target, or the value of a flag this reader does not track.
                    continue;
                };
                let (name, value) = match flag.split_once('=') {
                    Some((name, value)) => (name, Some(value.to_owned())),
                    None => (flag, None),
                };
                if BOOLEAN_REMOTE_FLAGS.contains(&name) {
                    invocation.flags.push(format!("--{flag}"));
                } else if REMOTE_FLAGS.contains(&name) || is_header_flag(name) {
                    match value.or_else(|| words.next().map(str::to_owned)) {
                        Some(value)
                            if !value.starts_with("--") && !value.contains(['…', '\n']) && !value.ends_with("...") =>
                        {
                            if is_header_flag(name)
                                && (value.contains(['$', '`'])
                                    || words.peek().is_some_and(|word| {
                                        !["--", "//", "@", ":"].iter().any(|prefix| word.starts_with(prefix))
                                    }))
                            {
                                invocation.unmodelled = true;
                            }
                            invocation.flags.push(format!("--{name}={value}"));
                        }
                        Some(_) => invocation.unmodelled = true,
                        None => invocation.unmodelled = true,
                    }
                }
            }
            found = invocation;
        }
        found
    }
}

fn is_header_flag(name: &str) -> bool {
    matches!(name, "remote_header" | "remote_exec_header" | "remote_cache_header")
}

/// One line of a Bazel rc file: `command[:config] args...`.
#[derive(Debug, Clone)]
struct RcLine {
    command: String,
    config: Option<String>,
    args: Vec<String>,
}

const MAX_RC_DEPTH: usize = 16;

/// One rc file as the caller read it. The caller owns lexing (continuations,
/// quoting and comments) so it can share the repo's one Bazel rc lexer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RcFile {
    /// There is no such file.
    Missing,
    /// The file exists but its syntax is not valid.
    Malformed,
    /// The file's logical lines, each split into tokens, comments removed.
    Lines(Vec<Vec<String>>),
}

/// Read an rc file and everything it imports, in the order Bazel applies the
/// lines. `None` when the syntax is malformed or a required import is missing:
/// the configuration cannot then be established faithfully.
fn read_rc(
    path: &str,
    workspace: Option<&str>,
    read: &dyn Fn(&str) -> RcFile,
    depth: usize,
    lines: &mut Vec<RcLine>,
) -> Option<()> {
    if depth > MAX_RC_DEPTH {
        return None;
    }
    let file_lines = match read(path) {
        RcFile::Missing => return Some(()),
        RcFile::Malformed => return None,
        RcFile::Lines(file_lines) => file_lines,
    };
    for tokens in file_lines {
        let Some((head, args)) = tokens.split_first() else {
            continue;
        };
        if matches!(head.as_str(), "import" | "try-import") {
            let [target] = args else { return None };
            let target = match (target.contains("%workspace%"), workspace) {
                (true, Some(workspace)) => target.replace("%workspace%", workspace),
                (true, None) => return None,
                (false, _) => target.clone(),
            };
            if head == "import" && read(&target) == RcFile::Missing {
                return None;
            }
            read_rc(&target, workspace, read, depth + 1, lines)?;
            continue;
        }
        let (command, config) = match head.split_once(':') {
            Some((command, config)) => (command, Some(config.to_owned())),
            None => (head.as_str(), None),
        };
        lines.push(RcLine {
            command: command.to_owned(),
            config,
            args: args.to_vec(),
        });
    }
    Some(())
}

/// The commands whose rc lines apply to `command`, in the order Bazel applies
/// them: the commands a command inherits from come first, so a `test` line
/// overrides a `build` line whatever order they are written in.
fn command_chain(command: &str) -> Vec<&str> {
    let mut chain = vec!["always", "common"];
    match command {
        "build" => chain.push("build"),
        "coverage" => chain.extend(["build", "test", "coverage"]),
        "test" | "run" | "cquery" | "aquery" | "mobile-install" => chain.extend(["build", command]),
        other => chain.push(other),
    }
    chain
}

const TLS_OPTIONS: &[&str] = &["tls_certificate", "tls_client_certificate", "tls_client_key"];

/// What the build's client side is set up with that a probe does not reproduce.
#[derive(Default)]
struct RcClient {
    custom_tls: bool,
    google_credentials: bool,
    credential_helper: bool,
    google_default_credentials: bool,
}

#[derive(Default)]
struct RcHeaders {
    shared: RemoteHeaders,
    executor: RemoteHeaders,
    cache: RemoteHeaders,
}

impl RcHeaders {
    fn of_flag(&mut self, name: &str) -> &mut RemoteHeaders {
        match name {
            "remote_exec_header" => &mut self.executor,
            "remote_cache_header" => &mut self.cache,
            _ => &mut self.shared,
        }
    }
}

#[derive(Default)]
struct RcState {
    executor: Option<Endpoint>,
    cache: Option<Endpoint>,
    client: RcClient,
    instance_name: String,
    headers: RcHeaders,
}

struct RcEvaluation<'a> {
    lines: &'a [RcLine],
    /// The invoked command and what it inherits from, least specific first.
    chain: Vec<&'a str>,
    platform: &'a str,
    state: RcState,
}

impl RcEvaluation<'_> {
    /// The rc lines of `config` (`None` for the plain ones), grouped by
    /// command in inheritance order and in file order within one command.
    fn lines_of<'s>(&'s self, config: Option<&'s str>) -> impl Iterator<Item = &'s RcLine> + 's {
        self.chain.iter().flat_map(move |command| {
            self.lines
                .iter()
                .filter(move |line| line.command == *command && line.config.as_deref() == config)
        })
    }

    /// Apply `args` in order. A `--config` expands in place, at its position
    /// among the other options, to the lines of that config, and so does the
    /// platform config where `--enable_platform_specific_config` stands.
    /// `None` for a config no rc file defines (Bazel rejects it), a config
    /// cycle, or a remote service value that is not an endpoint.
    fn apply(&mut self, args: &[String], depth: usize) -> Option<()> {
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let Some(flag) = arg.strip_prefix("--") else {
                continue;
            };
            let (name, inline) = match flag.split_once('=') {
                Some((name, value)) => (name, Some(value.to_owned())),
                None => (flag, None),
            };
            match name {
                "config" => {
                    let config = inline.or_else(|| args.next().cloned())?;
                    self.expand(&config, true, depth)?;
                }
                "remote_executor" | "remote_cache" => {
                    let value = inline.or_else(|| args.next().cloned())?;
                    let endpoint = match value.trim() {
                        "" => None,
                        value => Some(Endpoint::parse_remote_service(value)?),
                    };
                    if name == "remote_executor" {
                        self.state.executor = endpoint;
                    } else {
                        self.state.cache = endpoint;
                    }
                }
                "enable_platform_specific_config" => {
                    if inline.is_none_or(|value| value != "false" && value != "0") {
                        let platform = self.platform;
                        self.expand(platform, false, depth)?;
                    }
                }
                "remote_instance_name" => {
                    self.state.instance_name = inline.or_else(|| args.next().cloned())?.trim().to_owned();
                }
                name if is_header_flag(name) => {
                    let value = inline.or_else(|| args.next().cloned())?;
                    let headers = self.state.headers.of_flag(name);
                    match value.split_once('=') {
                        Some((header, value)) if !header.trim().is_empty() => {
                            headers.0.push((header.trim().to_owned(), value.to_owned()));
                        }
                        // An empty value clears what came before it.
                        None if value.trim().is_empty() => headers.0.clear(),
                        _ => return None,
                    }
                }
                "google_credentials" => {
                    let value = inline.or_else(|| args.next().cloned())?;
                    self.state.client.google_credentials = !value.trim().is_empty();
                }
                "credential_helper" => {
                    let value = inline.or_else(|| args.next().cloned())?;
                    self.state.client.credential_helper = !value.trim().is_empty();
                }
                "google_default_credentials" => {
                    self.state.client.google_default_credentials =
                        inline.is_none_or(|value| value != "false" && value != "0");
                }
                "nogoogle_default_credentials" => self.state.client.google_default_credentials = false,
                name if TLS_OPTIONS.contains(&name) => {
                    let value = inline.or_else(|| args.next().cloned())?;
                    self.state.client.custom_tls = !value.trim().is_empty();
                }
                _ => {}
            }
        }
        Some(())
    }

    fn expand(&mut self, config: &str, required: bool, depth: usize) -> Option<()> {
        if depth >= MAX_RC_DEPTH {
            return None;
        }
        let selected: Vec<Vec<String>> = self.lines_of(Some(config)).map(|line| line.args.clone()).collect();
        if selected.is_empty() && required {
            return None;
        }
        for args in selected {
            self.apply(&args, depth + 1)?;
        }
        Some(())
    }
}

/// The remote endpoints the failed Bazel invocation used, from the rc files it
/// read. A Bazel failure often names no endpoint ("Failed to query remote
/// execution capabilities: connection timed out"), and these are the
/// configuration the failing build ran under.
///
/// `root_rcs` are the rc files Bazel reads, in order (system, workspace,
/// home); a file that cannot be read is skipped, as Bazel does for an absent
/// default rc. Bazel applies rc options grouped by command in inheritance
/// order (`always`, `common`, then `build`, then `test`, ...), in file order
/// within one command, so a `test` line overrides a `build` line whatever
/// order they are written in. A `--config` expands where it appears, and the
/// platform config where `--enable_platform_specific_config` stands. The
/// invocation's own flags apply last. An explicit empty value
/// (`--remote_executor=`) clears the endpoint. `import` and `try-import` lines
/// are followed.
///
/// `None` when the endpoint cannot be established faithfully: malformed rc
/// syntax, an `import` of a file that is missing, a config no rc file defines,
/// an invocation whose command line is not known (the flags it carried could
/// select any config), or one carrying a startup option or flag that is not
/// modelled. The caller then has no endpoint to verify against and the
/// failure ends unverified rather than checked against an approximation.
pub fn bazel_remote_endpoints(
    root_rcs: &[String],
    workspace: Option<&str>,
    read: &dyn Fn(&str) -> RcFile,
    invocation: &BazelInvocation,
    platform: &str,
) -> Option<BazelRemoteEndpoints> {
    let command = invocation.command.as_deref().filter(|_| !invocation.unmodelled)?;
    let mut lines = Vec::new();
    for path in root_rcs {
        read_rc(path, workspace, read, 0, &mut lines)?;
    }
    let mut evaluation = RcEvaluation {
        lines: &lines,
        chain: command_chain(command),
        platform,
        state: RcState::default(),
    };
    let plain: Vec<Vec<String>> = evaluation.lines_of(None).map(|line| line.args.clone()).collect();
    for args in plain {
        evaluation.apply(&args, 0)?;
    }
    evaluation.apply(&invocation.flags, 0)?;
    let state = evaluation.state;
    Some(BazelRemoteEndpoints {
        executor: state.executor,
        cache: state.cache,
        custom_tls: state.client.custom_tls,
        custom_auth: state.client.google_credentials
            || state.client.credential_helper
            || state.client.google_default_credentials,
        instance_name: state.instance_name,
        executor_headers: RemoteHeaders::concat(&state.headers.shared, &state.headers.executor),
        cache_headers: RemoteHeaders::concat(&state.headers.shared, &state.headers.cache),
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn endpoint_keys_round_trip_every_probe_scheme_and_address_family() {
        for scheme in [
            super::Scheme::Grpc,
            super::Scheme::Grpcs,
            super::Scheme::Http,
            super::Scheme::Https,
            super::Scheme::Tcp,
            super::Scheme::Host,
        ] {
            for host in ["example.net", "127.0.0.1", "::1", "2001:db8::1"] {
                let port = if scheme == super::Scheme::Host { 0 } else { 443 };
                let endpoint = super::Endpoint::new(scheme, host, port).unwrap();
                assert_eq!(super::Endpoint::from_key(&endpoint.key()), Some(endpoint));
            }
        }
        for invalid in [
            "tcp://example.net",
            "tcp://example.net:0",
            "bad://example.net:443",
            "https://user@example.net:443",
        ] {
            assert!(super::Endpoint::from_key(invalid).is_none(), "{invalid}");
        }
    }

    use super::*;

    fn found(text: &str) -> NetworkFailure {
        detect(text).unwrap_or_else(|| panic!("expected a network failure in: {text}"))
    }

    fn endpoint(text: &str) -> String {
        found(text)
            .endpoint
            .unwrap_or_else(|| panic!("expected an endpoint in: {text}"))
            .key()
    }

    #[test]
    fn grpc_address_family_prefixes_identify_local_sockets() {
        for (address, expected) in [("ipv4:127.0.0.1:50051", "127.0.0.1"), ("ipv6:[::1]:50051", "::1")] {
            let endpoint = found(&format!("grpc UNAVAILABLE {address}: Connection refused"))
                .endpoint
                .unwrap();
            assert_eq!(endpoint.host, expected);
            assert_eq!(endpoint.port, 50051);
            assert!(endpoint.is_local());
        }
    }

    #[test]
    fn executor_links_and_loopback_aliases_do_not_make_endpoints_ambiguous() {
        for text in [
            "grpc grpcs://remote.example.com:443 connection timed out; see https://app.buildbuddy.io/invocation/abc",
            "grpc grpcs://remote.example.com:443 connection timed out; see https://docs.example.com/help",
        ] {
            let failure = found(text);
            assert!(!failure.ambiguous_endpoint);
            assert_eq!(failure.endpoint.unwrap().key(), "grpcs://remote.example.com:443");
        }
        let failure = found("connect ECONNREFUSED http://localhost:3000 and 127.0.0.1:3000");
        assert!(!failure.ambiguous_endpoint);
        assert!(failure.endpoint.unwrap().is_local());
        assert!(found("connect ECONNREFUSED http://localhost:3000 and 127.0.0.1:3001").ambiguous_endpoint);
    }

    #[test]
    fn the_failure_classes_are_recognised() {
        for (text, class) in [
            (
                "ERROR: Failed to query remote execution capabilities: connection timed out after 30000 ms: rbe.example.com/203.0.113.7:8980",
                FailureClass::RemoteExecution,
            ),
            (
                "WARNING: Remote Cache: UNAVAILABLE: io exception",
                FailureClass::RemoteExecution,
            ),
            (
                "io.grpc.StatusRuntimeException: UNAVAILABLE: Network closed for unknown reason",
                FailureClass::RemoteExecution,
            ),
            (
                "rpc error: code = Unavailable desc = UNAVAILABLE",
                FailureClass::ServiceUnavailable,
            ),
            (
                "fatal: unable to access 'https://github.com/acme/widget.git/': Could not resolve host: github.com",
                FailureClass::GitHub,
            ),
            (
                "error connecting to api.github.com: dial tcp: i/o timeout",
                FailureClass::GitHub,
            ),
            (
                "API Error: Can't reach the API server — check your internet or DNS (ENOTFOUND)",
                FailureClass::ModelApi,
            ),
            ("getaddrinfo ENOTFOUND registry.example.org", FailureClass::Dns),
            ("curl: (6) Could not resolve host: files.example.org", FailureClass::Dns),
            ("dial tcp 203.0.113.9:443: i/o timeout", FailureClass::ConnectionTimeout),
            (
                "read tcp 10.0.0.2:55012->203.0.113.9:443: read: connection reset by peer",
                FailureClass::ConnectionReset,
            ),
            ("net/http: TLS handshake timeout", FailureClass::TlsHandshake),
            ("remote error: tls handshake failure", FailureClass::TlsHandshake),
            ("connect ECONNREFUSED 127.0.0.1:8980", FailureClass::ConnectionReset),
        ] {
            assert_eq!(found(text).class, class, "{text}");
        }
    }

    #[test]
    fn failures_that_probing_cannot_inform_do_not_match() {
        for text in [
            "//tools/widget:widget_test TIMEOUT in 300.1s",
            "test timed out after 60 seconds",
            "error[E0308]: mismatched types\n  --> src/main.rs:42:9",
            "Error code: 503 - service unavailable",
            "rate_limit_error: rate limit exceeded",
            "authentication_error: invalid x-api-key",
            "the grpc feature is unavailable in this build",
            "merge conflict in tools/boss/engine/core/src/lib.rs",
            "assertion `left == right` failed",
            "the pane died",
        ] {
            assert!(detect(text).is_none(), "did not expect a network failure in: {text}");
        }
    }

    #[test]
    fn the_named_endpoint_is_extracted() {
        for (text, key) in [
            (
                "Failed to query remote execution capabilities: connection timed out after 30000 ms: rbe.example.com/203.0.113.7:8980",
                "tcp://rbe.example.com:8980",
            ),
            (
                "connection timed out: /203.0.113.7:8980 (remote_executor grpc://Hub.Example.net:8980)",
                "grpc://hub.example.net:8980",
            ),
            (
                "fatal: unable to access 'https://github.com/acme/widget.git/': Could not resolve host: github.com",
                "https://github.com:443",
            ),
            ("getaddrinfo ENOTFOUND api.anthropic.com", "host://api.anthropic.com"),
            (
                "dial tcp: lookup rbe.internal.example on 10.0.0.2:53: no such host",
                "host://rbe.internal.example",
            ),
            ("connect ECONNREFUSED 127.0.0.1:8980", "tcp://127.0.0.1:8980"),
            ("connection reset by peer: [::1]:8980", "tcp://::1:8980"),
            (
                "curl: (28) Failed to connect to cache.example.org port 443: Connection timed out",
                "host://cache.example.org",
            ),
            (
                "error connecting to api.github.com: dial tcp: i/o timeout",
                "https://api.github.com:443",
            ),
        ] {
            assert_eq!(endpoint(text), key, "{text}");
        }
    }

    #[test]
    fn loopback_and_link_local_endpoints_are_local() {
        for key in [
            "tcp://127.0.0.1:41234",
            "tcp://localhost:8980",
            "tcp://::1:8980",
            "tcp://169.254.10.2:80",
            "tcp://fe80::1:80",
        ] {
            let text = key.trim_start_matches("tcp://");
            let (host, port) = text.rsplit_once(':').unwrap();
            let endpoint = Endpoint::new(Scheme::Tcp, host, port.parse().unwrap()).unwrap();
            assert!(endpoint.is_local(), "{key}");
        }
        assert!(!Endpoint::parse("203.0.113.7:8980").unwrap().is_local());
        assert!(!Endpoint::parse("grpc://hub.example.net:8980").unwrap().is_local());
        assert!(
            found("connect ECONNREFUSED 127.0.0.1:41234")
                .endpoint
                .unwrap()
                .is_local()
        );
    }

    #[test]
    fn a_bare_remote_execution_address_takes_the_scheme_of_the_service_it_is_and_otherwise_bazels_default() {
        let executor = Endpoint::parse("grpc://hub.example.net:8443").unwrap();
        let cache = Endpoint::parse("grpcs://cache.example.net:9443").unwrap();
        let configured = [&executor, &cache];
        for (bare, key, inferred) in [
            // The same host and port, for the executor and for the cache.
            ("hub.example.net:8443", "grpc://hub.example.net:8443", false),
            ("cache.example.net:9443", "grpcs://cache.example.net:9443", false),
            // The same host on another port is another service.
            ("hub.example.net:443", "grpcs://hub.example.net:443", true),
            // Another host on the same port is another service, and so is an
            // address that may be an alias of the executor's host.
            ("other.example.net:8443", "grpcs://other.example.net:8443", true),
            ("203.0.113.7:8443", "grpcs://203.0.113.7:8443", true),
        ] {
            let (endpoint, was_inferred) = Endpoint::parse(bare).unwrap().as_remote_execution(&configured);
            assert_eq!((endpoint.key().as_str(), was_inferred), (key, inferred), "{bare}");
        }
        // With nothing configured the scheme is Bazel's default for a
        // scheme-less service (gRPC over TLS) on any port.
        for port in [443, 8980, 1985] {
            let (endpoint, inferred) = Endpoint::parse(&format!("203.0.113.7:{port}"))
                .unwrap()
                .as_remote_execution(&[]);
            assert_eq!(endpoint.key(), format!("grpcs://203.0.113.7:{port}"));
            assert!(inferred);
        }
        let schemed = Endpoint::parse("https://api.github.com").unwrap();
        assert_eq!(schemed.clone().as_remote_execution(&[]), (schemed, false));
    }

    #[test]
    fn loopback_addresses_are_one_service_when_the_port_matches() {
        let executor = Endpoint::parse("grpc://localhost:8980").unwrap();
        let configured = [&executor];
        for named in ["127.0.0.1:8980", "localhost:8980", "[::1]:8980"] {
            let named = Endpoint::parse(named).unwrap();
            assert_eq!(named.configured_service(&configured), Some(&executor), "{named}");
            let (endpoint, inferred) = named.clone().as_remote_execution(&configured);
            assert_eq!((endpoint.scheme, inferred), (Scheme::Grpc, false), "{named}");
        }
        for named in [
            "127.0.0.1:41234",
            "203.0.113.7:8980",
            "169.254.1.2:8980",
            "0.0.0.0:8980",
        ] {
            assert_eq!(
                Endpoint::parse(named).unwrap().configured_service(&configured),
                None,
                "{named}"
            );
        }
    }

    #[test]
    fn link_local_hosts_are_not_aliases_of_each_other_or_of_loopback() {
        let link = Endpoint::parse("grpc://169.254.1.2:8980").unwrap();
        let other = Endpoint::parse("169.254.9.9:8980").unwrap();
        assert_eq!(other.configured_service(&[&link]), None);
        assert_eq!(link.configured_service(&[&link]), Some(&link));
        assert!(link.is_local() && !link.is_loopback());
    }

    #[test]
    fn a_failure_that_names_no_endpoint_has_none_except_github() {
        let bazel = found("ERROR: Failed to query remote execution capabilities: connection timed out after 30000 ms");
        assert_eq!(bazel.class, FailureClass::RemoteExecution);
        assert_eq!(bazel.endpoint, None);
        // A source location is not a host, even beside a network error.
        assert_eq!(found("src/net.rs:42: connection reset by peer").endpoint, None);
        // Which model API a worker talks to depends on its provider and any
        // base-URL override, so a failure that names none has no endpoint.
        let model = found("API Error: Can't reach the API server — check your internet or DNS (ENOTFOUND)");
        assert_eq!((model.class, model.endpoint), (FailureClass::ModelApi, None));
        // A gateway the failure names is the endpoint, not the public API.
        assert_eq!(
            endpoint("API Error: Can't reach the API server (ENOTFOUND llm-gateway.corp.example)"),
            "https://llm-gateway.corp.example:443"
        );
        // GitHub's endpoint is known without being named.
        assert_eq!(
            endpoint("gh: connection reset while talking to github.com"),
            "https://github.com:443"
        );
    }

    #[test]
    fn the_excerpt_is_the_line_that_matched() {
        let failure = found(
            "bazel test //... exited 34\nERROR: Failed to query remote execution capabilities: connection timed out after 30000 ms\nsee the log",
        );
        assert_eq!(
            failure.excerpt,
            "ERROR: Failed to query remote execution capabilities: connection timed out after 30000 ms"
        );
        let long = format!("connection reset {}", "x".repeat(600));
        assert!(found(&long).excerpt.chars().count() <= EXCERPT_CHARS + 1);
    }

    #[test]
    fn endpoints_parse_and_print_canonically() {
        for (text, key) in [
            ("grpc://hub.example.net:8980", "grpc://hub.example.net:8980"),
            ("grpcs://hub.example.net", "grpcs://hub.example.net:443"),
            ("https://API.GitHub.com/zen", "https://api.github.com:443"),
            ("203.0.113.7:8980", "tcp://203.0.113.7:8980"),
        ] {
            assert_eq!(Endpoint::parse(text).unwrap().key(), key, "{text}");
        }
        for text in [
            "",
            "ftp://example.org",
            "example.org",
            "example.org:notaport",
            "grpc://:80",
        ] {
            assert_eq!(Endpoint::parse(text), None, "{text}");
        }
    }

    fn endpoints_of(
        files: &[(&str, &str)],
        invocation: &BazelInvocation,
        platform: &str,
    ) -> Option<(Option<String>, Option<String>)> {
        let read = |path: &str| match files.iter().find(|(name, _)| *name == path) {
            Some((_, contents)) => tokenize(contents),
            None => RcFile::Missing,
        };
        let roots: Vec<String> = [WORKSPACE_RC, HOME_RC]
            .into_iter()
            .filter(|root| files.iter().any(|(name, _)| name == root))
            .map(str::to_owned)
            .collect();
        bazel_remote_endpoints(&roots, Some("/ws"), &read, invocation, platform)
            .map(|found| (found.executor.map(|e| e.key()), found.cache.map(|e| e.key())))
    }

    /// A minimal rc lexer for these tests: the real one is the caller's (see
    /// the gate's tests, which read real files through it). Handles comments
    /// and quotes around a whole token only.
    fn tokenize(contents: &str) -> RcFile {
        let lines = contents
            .lines()
            .map(|line| {
                line.split_whitespace()
                    .take_while(|word| !word.starts_with('#'))
                    .map(|word| word.trim_matches(['\'', '"']).to_owned())
                    .collect::<Vec<_>>()
            })
            .collect();
        RcFile::Lines(lines)
    }

    fn command(command: &str) -> BazelInvocation {
        BazelInvocation {
            command: Some(command.to_owned()),
            ..BazelInvocation::default()
        }
    }

    fn executor(files: &[(&str, &str)], invocation: &BazelInvocation, platform: &str) -> Option<String> {
        endpoints_of(files, invocation, platform).and_then(|(executor, _)| executor)
    }

    const WORKSPACE_RC: &str = "/ws/.bazelrc";
    const HOME_RC: &str = "/home/.bazelrc";

    #[test]
    fn the_endpoints_are_the_ones_the_selected_configs_set() {
        let workspace = "build --enable_platform_specific_config\n\
                         build:macos --config=dev-remote-endpoint\n\
                         build:dev-remote-endpoint --remote_executor=\n\
                         build:dev-remote-endpoint --remote_cache=\n\
                         build:ci --remote_executor=grpc://ci.example.net:1\n";
        let home = "# build --remote_executor=grpc://commented.example.net:1\n\
                    build:dev-remote-endpoint --remote_executor=grpc://hub.example.net:8980 \
                    --remote_cache=grpc://cache.example.net:9090\n";
        let files = [(WORKSPACE_RC, workspace), (HOME_RC, home)];
        // The workspace rc selects the config on macOS, so its endpoints apply,
        // and the executor and the cache are separate endpoints.
        assert_eq!(
            endpoints_of(&files, &command("build"), "macos"),
            Some((
                Some("grpc://hub.example.net:8980".to_owned()),
                Some("grpc://cache.example.net:9090".to_owned())
            ))
        );
        // On another platform nothing selects it, and a config the build did
        // not select is never consulted, whichever endpoint it names.
        assert_eq!(endpoints_of(&files, &command("build"), "linux"), Some((None, None)));
    }

    #[test]
    fn an_explicit_empty_value_clears_the_endpoint() {
        let rc = "build --remote_executor=grpc://hub.example.net:8980\n\
                  build --remote_executor=\n";
        assert_eq!(
            endpoints_of(&[(WORKSPACE_RC, rc)], &command("build"), "linux"),
            Some((None, None))
        );
        assert_eq!(
            executor(
                &[(WORKSPACE_RC, "build --remote_executor=grpc://plain.example.net:1\n")],
                &command("build"),
                "linux"
            )
            .as_deref(),
            Some("grpc://plain.example.net:1")
        );
        assert_eq!(
            endpoints_of(&[(WORKSPACE_RC, "build --jobs=8\n")], &command("build"), "linux"),
            Some((None, None))
        );
    }

    #[test]
    fn configs_are_selected_transitively() {
        let rc = "build --config=remote\n\
                  build:remote --config=hub\n\
                  build:hub --remote_executor=grpc://hub.example.net:8980\n";
        assert_eq!(
            executor(&[(WORKSPACE_RC, rc)], &command("build"), "linux").as_deref(),
            Some("grpc://hub.example.net:8980")
        );
    }

    #[test]
    fn a_config_expands_where_the_option_that_selects_it_appears() {
        // The config is selected after `a`, so its `b` wins.
        let later = "build:remote --remote_executor=grpc://b.example.net:8980\n\
                     build --remote_executor=grpc://a.example.net:8980 --config=remote\n";
        assert_eq!(
            executor(&[(WORKSPACE_RC, later)], &command("build"), "linux").as_deref(),
            Some("grpc://b.example.net:8980")
        );
        // Selected before `a`, so `a` overrides it.
        let earlier = "build:remote --remote_executor=grpc://b.example.net:8980\n\
                       build --config=remote --remote_executor=grpc://a.example.net:8980\n";
        assert_eq!(
            executor(&[(WORKSPACE_RC, earlier)], &command("build"), "linux").as_deref(),
            Some("grpc://a.example.net:8980")
        );
    }

    #[test]
    fn the_platform_config_applies_only_when_it_is_enabled() {
        let rc = "build:linux --remote_executor=grpc://linux.example.net:1\n";
        assert_eq!(executor(&[(WORKSPACE_RC, rc)], &command("build"), "linux"), None);
        let enabled = format!("build --enable_platform_specific_config\n{rc}");
        assert_eq!(
            executor(&[(WORKSPACE_RC, &enabled)], &command("build"), "linux").as_deref(),
            Some("grpc://linux.example.net:1")
        );
        let command_line = BazelInvocation {
            command: Some("build".to_owned()),
            flags: vec!["--enable_platform_specific_config".to_owned()],
            ..BazelInvocation::default()
        };
        assert_eq!(
            executor(&[(WORKSPACE_RC, rc)], &command_line, "linux").as_deref(),
            Some("grpc://linux.example.net:1")
        );
    }

    #[test]
    fn a_test_command_reads_its_own_lines_and_an_unknown_invocation_gives_no_answer() {
        let rc = "build --remote_executor=grpc://build.example.net:1\n\
                  test --remote_executor=grpc://test.example.net:1\n";
        let files = [(WORKSPACE_RC, rc)];
        assert_eq!(
            executor(&files, &command("test"), "linux").as_deref(),
            Some("grpc://test.example.net:1")
        );
        assert_eq!(
            executor(&files, &command("build"), "linux").as_deref(),
            Some("grpc://build.example.net:1")
        );
        // Without the command line the flags it carried could select any
        // config, even when `build` and `test` agree under the defaults.
        assert_eq!(endpoints_of(&files, &BazelInvocation::default(), "linux"), None);
        let same = "build --remote_executor=grpc://hub.example.net:1\n\
                    build:ci --remote_executor=grpc://ci.example.net:1\n";
        assert_eq!(
            endpoints_of(&[(WORKSPACE_RC, same)], &BazelInvocation::default(), "linux"),
            None
        );
        assert_eq!(
            executor(
                &[(WORKSPACE_RC, same)],
                &BazelInvocation::from_failure_text("no command line here"),
                "linux"
            ),
            None
        );
    }

    #[test]
    fn rc_options_apply_by_command_specificity_not_file_order() {
        let ex = |rc: &str, command_name: &str| executor(&[(WORKSPACE_RC, rc)], &command(command_name), "linux");
        // A `test` line overrides a `build` line even when it is written first.
        let test_first = "test --remote_executor=grpc://t.example.net:1\n\
                          build --remote_executor=grpc://b.example.net:1\n";
        assert_eq!(ex(test_first, "test").as_deref(), Some("grpc://t.example.net:1"));
        assert_eq!(ex(test_first, "build").as_deref(), Some("grpc://b.example.net:1"));
        // A `common` line is less specific than `build`, wherever it is.
        let common_last = "build --remote_executor=grpc://b.example.net:1\n\
                           common --remote_executor=grpc://c.example.net:1\n";
        assert_eq!(ex(common_last, "build").as_deref(), Some("grpc://b.example.net:1"));
        // A config's lines are grouped the same way.
        let configs = "test:ci --remote_executor=grpc://t.example.net:1\n\
                       build:ci --remote_executor=grpc://b.example.net:1\n\
                       build --config=ci\n";
        assert_eq!(ex(configs, "test").as_deref(), Some("grpc://t.example.net:1"));
        assert_eq!(ex(configs, "build").as_deref(), Some("grpc://b.example.net:1"));
    }

    #[test]
    fn the_platform_config_expands_where_the_option_that_enables_it_stands() {
        // The plain `build` line comes after the `common` line that enables
        // the platform config, so it overrides what that config set.
        let rc = "common --enable_platform_specific_config\n\
                  build:linux --remote_executor=grpc://a.example.net:1\n\
                  build --remote_executor=grpc://b.example.net:1\n";
        assert_eq!(
            executor(&[(WORKSPACE_RC, rc)], &command("build"), "linux").as_deref(),
            Some("grpc://b.example.net:1")
        );
        // Enabled by a `build` line written after the plain override, it wins.
        let later = "build --remote_executor=grpc://b.example.net:1\n\
                     build --enable_platform_specific_config\n\
                     build:linux --remote_executor=grpc://a.example.net:1\n";
        assert_eq!(
            executor(&[(WORKSPACE_RC, later)], &command("build"), "linux").as_deref(),
            Some("grpc://a.example.net:1")
        );
    }

    #[test]
    fn tls_options_are_reported_because_a_probe_does_not_reproduce_them() {
        let custom = |rc: &str| {
            bazel_remote_endpoints(
                &[WORKSPACE_RC.to_owned()],
                Some("/ws"),
                &|path| {
                    if path == WORKSPACE_RC {
                        tokenize(rc)
                    } else {
                        RcFile::Missing
                    }
                },
                &command("build"),
                "linux",
            )
            .unwrap()
            .custom_tls
        };
        assert!(!custom("build --remote_executor=grpcs://a.example.net:1\n"));
        for option in [
            "--tls_certificate=/ca.pem",
            "--tls_client_certificate=/c.pem",
            "--tls_client_key=/k.pem",
        ] {
            assert!(
                custom(&format!("build --remote_executor=grpcs://a.example.net:1 {option}\n")),
                "{option}"
            );
        }
        assert!(custom("build:tls --tls_certificate /ca.pem\nbuild --config=tls\n"));
    }

    #[test]
    fn an_invocation_that_is_not_fully_modelled_gives_no_answer() {
        let rc = "build --remote_executor=grpc://hub.example.net:1\n\
                  build:ci --remote_executor=grpc://ci.example.net:1\n";
        let ex = |text: &str| {
            executor(
                &[(WORKSPACE_RC, rc)],
                &BazelInvocation::from_failure_text(text),
                "linux",
            )
        };
        // The healthy default, and a flag the options after a target select.
        assert_eq!(
            ex("bazel test //... exited 1").as_deref(),
            Some("grpc://hub.example.net:1")
        );
        assert_eq!(
            ex("bazel test //... --config=ci").as_deref(),
            Some("grpc://ci.example.net:1")
        );
        assert_eq!(
            ex("bazel test //foo:bar --jobs 8 --config ci").as_deref(),
            Some("grpc://ci.example.net:1")
        );
        assert_eq!(
            ex("bazel test --config=ci -- //... --config=nope").as_deref(),
            Some("grpc://ci.example.net:1"),
            "options after a bare -- are targets"
        );
        // A startup option that changes which rc files are read.
        for text in [
            "bazel --bazelrc=x.rc test //...",
            "bazel --nohome_rc build //...",
            "bazel --ignore_all_rc_files build //...",
            "bazel --noworkspace_rc --output_base=/tmp/x build //...",
        ] {
            assert_eq!(ex(text), None, "{text}");
        }
        // One that does not is read through.
        assert_eq!(
            ex("bazel --output_base /tmp/x build --config=ci //...").as_deref(),
            Some("grpc://ci.example.net:1")
        );
        // A remote flag with no value cannot be modelled.
        assert_eq!(ex("bazel build //... --remote_executor"), None);
    }

    #[test]
    fn the_failed_commands_own_flags_apply_last() {
        let rc = "build:ci --remote_executor=grpc://ci.example.net:1\n\
                  build --remote_executor=grpc://plain.example.net:1\n";
        let invocation = BazelInvocation::from_failure_text(
            "bazel test --config=ci //tools/... exited 34\nERROR: Failed to query remote execution capabilities",
        );
        assert_eq!(invocation.command.as_deref(), Some("test"));
        assert_eq!(invocation.flags, vec!["--config=ci".to_owned()]);
        assert_eq!(
            executor(&[(WORKSPACE_RC, rc)], &invocation, "linux").as_deref(),
            Some("grpc://ci.example.net:1")
        );
        let spaced = BazelInvocation::from_failure_text("/usr/bin/bazel build --remote_executor hub:8980 //...");
        assert_eq!(spaced.flags, vec!["--remote_executor=hub:8980".to_owned()]);
    }

    #[test]
    fn imports_are_followed_and_a_missing_one_leaves_no_answer() {
        let root = "build --remote_executor=grpc://root.example.net:1\n\
                    import %workspace%/tools/remote.bazelrc\n";
        let remote = "build --remote_executor=grpc://imported.example.net:1\n";
        let files = [(WORKSPACE_RC, root), ("/ws/tools/remote.bazelrc", remote)];
        assert_eq!(
            executor(&files, &command("build"), "linux").as_deref(),
            Some("grpc://imported.example.net:1")
        );
        assert_eq!(
            executor(&files[..1], &command("build"), "linux"),
            None,
            "a missing import"
        );
        assert_eq!(
            executor(
                &[(
                    WORKSPACE_RC,
                    "try-import %workspace%/user.bazelrc\nbuild --remote_executor=grpc://a.example.net:1\n"
                )],
                &command("build"),
                "linux"
            )
            .as_deref(),
            Some("grpc://a.example.net:1"),
            "try-import skips a missing file"
        );
    }

    #[test]
    fn a_scheme_less_value_is_grpcs_and_the_space_separated_form_is_read() {
        for rc in [
            "build --remote_executor=hub.example.net:8980\n",
            "build --remote_executor hub.example.net:8980\n",
        ] {
            assert_eq!(
                executor(&[(WORKSPACE_RC, rc)], &command("build"), "linux").as_deref(),
                Some("grpcs://hub.example.net:8980"),
                "{rc}"
            );
        }
        assert_eq!(
            Endpoint::parse_remote_service("hub.example.net").unwrap().key(),
            "grpcs://hub.example.net:443"
        );
    }

    #[test]
    fn a_configuration_that_cannot_be_read_faithfully_gives_no_answer() {
        for rc in [
            "build --remote_executor=grpc://a.example.net:1 --config=undefined\n",
            "build --remote_executor=unix:/tmp/sock\n",
            "build:a --config=b\nbuild:b --config=a\nbuild --config=a\n",
        ] {
            assert_eq!(
                endpoints_of(&[(WORKSPACE_RC, rc)], &command("build"), "linux"),
                None,
                "{rc}"
            );
        }
    }
    #[test]
    fn a_link_elsewhere_in_the_evidence_is_not_the_failing_service() {
        let pr = "Revision for https://github.com/acme/repo/pull/12";
        // The remote executor failed; the pull request is only context.
        for text in [
            format!(
                "{pr}: bazel test //... exited 34: Failed to query remote execution capabilities: connection timed out after 30000 ms"
            ),
            format!(
                "{pr}\nbazel test //... exited 34\nERROR: Failed to query remote execution capabilities: connection timed out after 30000 ms\nsee https://app.buildbuddy.io/invocation/abc"
            ),
        ] {
            let failure = found(&text);
            assert_eq!(failure.class, FailureClass::RemoteExecution, "{text}");
            assert_eq!(failure.endpoint, None, "{text}");
        }
        // A real executor address on the failing line is still found.
        assert_eq!(
            endpoint(&format!(
                "{pr}\nERROR: Failed to query remote execution capabilities: connection timed out: rbe.example.com/203.0.113.7:8980"
            )),
            "tcp://rbe.example.com:8980"
        );
        // A database timeout beside a pull-request link is not GitHub's.
        let database = found(&format!("{pr}: dial tcp 10.0.0.5:5432: i/o timeout"));
        assert_eq!(database.class, FailureClass::ConnectionTimeout);
        assert_eq!(database.endpoint.unwrap().key(), "tcp://10.0.0.5:5432");
        let separate = found(&format!("{pr}\n\nconnect ECONNREFUSED 10.0.0.5:5432"));
        assert_eq!(separate.class, FailureClass::ConnectionReset);
        assert_eq!(separate.endpoint.unwrap().key(), "tcp://10.0.0.5:5432");
        // GitHub's own failure on a line naming it is still GitHub's.
        let github = found(&format!(
            "{pr}\nfatal: unable to access 'https://github.com/acme/repo.git/': Could not resolve host: github.com"
        ));
        assert_eq!(github.class, FailureClass::GitHub);
        assert_eq!(github.endpoint.unwrap().key(), "https://github.com:443");
    }

    #[test]
    fn a_quoted_bazel_command_line_is_recognised() {
        for text in [
            "Running `bazel test //...` exits 34: Failed to query remote execution capabilities: connection timed out after 30000 ms",
            "'bazel test --config=ci //...' failed",
            "$ bazel test //... --config=ci",
            "(bazel test //...)",
            "$ `bazel test //...`",
        ] {
            let invocation = BazelInvocation::from_failure_text(text);
            assert_eq!(invocation.command.as_deref(), Some("test"), "{text}");
            assert!(!invocation.unmodelled, "{text}");
        }
        let invocation = BazelInvocation::from_failure_text(
            "'bazel build --config=ci --remote_executor=grpc://a.example.net:1' failed",
        );
        assert_eq!(
            invocation.flags,
            ["--config=ci", "--remote_executor=grpc://a.example.net:1"]
        );
        let invocation = BazelInvocation::from_failure_text("`bazel test --config=ci //...`");
        assert_eq!(invocation.flags, ["--config=ci"]);
    }

    #[test]
    fn instance_name_and_headers_are_read_from_the_builds_configuration() {
        let rc = "build --remote_executor=grpc://hub.example.net:8980 --remote_instance_name=projects/p/instances/ci\n\
                  build --remote_header=x-api-key=k1\n\
                  build --remote_exec_header x-exec=e1\n\
                  build --remote_cache_header=x-cache=c1\n";
        let read = |path: &str| match path {
            WORKSPACE_RC => tokenize(rc),
            _ => RcFile::Missing,
        };
        let found = bazel_remote_endpoints(
            &[WORKSPACE_RC.to_owned()],
            Some("/ws"),
            &read,
            &command("build"),
            "linux",
        )
        .unwrap();
        assert_eq!(found.instance_name, "projects/p/instances/ci");
        assert_eq!(
            found.executor_headers.iter().collect::<Vec<_>>(),
            [("x-api-key", "k1"), ("x-exec", "e1")]
        );
        assert_eq!(
            found.cache_headers.iter().collect::<Vec<_>>(),
            [("x-api-key", "k1"), ("x-cache", "c1")]
        );
        assert!(!found.custom_auth);
        // Header values are credentials and are never printed.
        assert!(!format!("{found:?}").contains("k1"), "{found:?}");
    }

    #[test]
    fn authentication_a_probe_cannot_reproduce_is_reported() {
        for rc in [
            "build --google_default_credentials\n",
            "build --google_credentials=/keys/ci.json\n",
            "build --credential_helper=*.example.net=/bin/helper\n",
        ] {
            let read = |path: &str| match path {
                WORKSPACE_RC => tokenize(rc),
                _ => RcFile::Missing,
            };
            let found = bazel_remote_endpoints(
                &[WORKSPACE_RC.to_owned()],
                Some("/ws"),
                &read,
                &command("build"),
                "linux",
            )
            .unwrap();
            assert!(found.custom_auth, "{rc}");
        }
        let off = "build --google_default_credentials\nbuild --nogoogle_default_credentials\n";
        let read = |path: &str| match path {
            WORKSPACE_RC => tokenize(off),
            _ => RcFile::Missing,
        };
        let found = bazel_remote_endpoints(
            &[WORKSPACE_RC.to_owned()],
            Some("/ws"),
            &read,
            &command("build"),
            "linux",
        )
        .unwrap();
        assert!(!found.custom_auth);
        // Headers typed on a command line cannot be read back whole.
        let invocation =
            BazelInvocation::from_failure_text("bazel build --remote_header=Authorization=Bearer abc //...");
        assert!(invocation.unmodelled);
        let invocation = BazelInvocation::from_failure_text("bazel build --google_default_credentials //...");
        assert_eq!(invocation.flags, ["--google_default_credentials"]);
        assert!(!invocation.unmodelled);
    }

    #[test]
    fn a_github_resource_link_is_context_even_on_the_failing_line() {
        for path in ["pull/12", "issues/12", "blob/main/code.rs"] {
            let prefix = format!("Revision for https://github.com/acme/repo/{path}:");
            for error in [
                "connection timed out",
                "DNS resolution failed",
                "TLS handshake failed",
                "API Error: Can't reach the API server (ENOTFOUND)",
            ] {
                let failure = found(&format!("{prefix} {error}"));
                assert_ne!(failure.class, FailureClass::GitHub);
                assert_eq!(failure.endpoint, None);
            }
            assert_eq!(
                endpoint(&format!(
                    "{prefix} curl https://service.example.net/status failed: connection timed out"
                )),
                "https://service.example.net:443"
            );
            assert_eq!(
                endpoint(&format!("{prefix} Could not resolve host: service.example.net")),
                "host://service.example.net"
            );
        }
        let ambiguous =
            found("https://api.github.com/repos/acme/repo and https://service.example.net: connection timed out");
        assert_ne!(ambiguous.class, FailureClass::GitHub);
        assert_eq!(ambiguous.endpoint, None);
    }

    #[test]
    fn complete_command_headers_are_lexed_and_redacted() {
        let cache = found("bazel test --remote_header=x-key=private //...: remote cache connection timed out");
        assert!(cache.excerpt.contains("cache"), "cache selection survives redaction");
        assert!(!cache.excerpt.contains("private"));
        for text in [
            "bazel test --remote_header=x-key=secret --remote_exec_header='authorization=Bearer private token' //...",
            "Ran `bazel test --remote_header=x-key=secret --remote_exec_header='authorization=Bearer private token' //...` and failed",
            "\"bazel test --remote_header=x-key=secret --remote_exec_header='authorization=Bearer private token' //...\" failed",
        ] {
            let invocation = BazelInvocation::from_failure_text(text);
            assert!(!invocation.unmodelled);
            assert!(!format!("{invocation:?}").contains("secret"));
            assert!(!format!("{invocation:?}").contains("private token"));
            let remote = bazel_remote_endpoints(&[], None, &|_| RcFile::Missing, &invocation, "linux").unwrap();
            assert_eq!(
                remote.executor_headers.iter().collect::<Vec<_>>(),
                [("x-key", "secret"), ("authorization", "Bearer private token")]
            );
        }
        for text in [
            "bazel test --remote_header='authorization=Bearer unfinished",
            "bazel test --remote_header=authorization=Bearer... //...",
            "bazel test --remote_header --config=ci //...",
            "Ran `bazel test --remote_header=x-key=incomplete",
            "bazel test --remote_header=x-key=secret \\",
            "bazel test --remote_header='authorization=Bearer $TOKEN' //...",
        ] {
            assert!(BazelInvocation::from_failure_text(text).unmodelled);
        }
    }
}
