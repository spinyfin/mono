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
    TIMEOUT_FAILURE_MARKERS as TIMEOUT_MARKERS, is_environment_unreachable,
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

    /// This endpoint as a remote-execution service. A bare `host:port` in a
    /// Bazel failure is how the JVM prints the address it failed to reach, so
    /// it is probed the way Bazel talks to it: with the scheme the configured
    /// executor uses when it is the same service, otherwise gRPC over TLS on
    /// 443 and plaintext gRPC elsewhere. An endpoint that already has a
    /// scheme is left alone.
    pub fn as_remote_execution(self, configured: Option<&Endpoint>) -> Endpoint {
        if self.scheme != Scheme::Tcp {
            return self;
        }
        let scheme = match configured {
            Some(executor)
                if matches!(executor.scheme, Scheme::Grpc | Scheme::Grpcs)
                    && (executor.host == self.host || executor.port == self.port) =>
            {
                executor.scheme
            }
            _ if self.port == 443 => Scheme::Grpcs,
            _ => Scheme::Grpc,
        };
        Endpoint { scheme, ..self }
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
    /// A connection was refused, reset or failed its TLS handshake, or there was no route.
    ConnectionReset,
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
        }
    }
}

/// A network or infrastructure failure recognised in failure text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkFailure {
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
    let timeout = first_marker(&lower, TIMEOUT_MARKERS);
    let reset = first_marker(&lower, RESET_MARKERS);
    // The gRPC status is an all-caps token; "service unavailable" in prose is
    // an overloaded service, not a network failure.
    let grpc_unavailable = text.find("UNAVAILABLE");
    let transport = dns
        .map(|at| (FailureClass::Dns, at))
        .or(timeout.map(|at| (FailureClass::ConnectionTimeout, at)))
        .or(reset.map(|at| (FailureClass::ConnectionReset, at)))
        .or(unreachable.then_some((FailureClass::ConnectionReset, 0)));

    let remote_execution = first_marker(&lower, REMOTE_EXECUTION_DIRECT).or_else(|| {
        first_marker(&lower, REMOTE_EXECUTION_CONTEXT)
            .filter(|_| transport.is_some() || grpc_unavailable.is_some())
            .map(|context| transport.map_or(context, |(_, at)| at))
    });
    let github = lower.find("github.com").filter(|_| transport.is_some());
    let model_api = first_marker(&lower, UNREACHABLE_IS_MODEL_API).filter(|_| unreachable);

    let (class, at) = remote_execution
        .map(|at| (FailureClass::RemoteExecution, at))
        .or_else(|| github.map(|at| (FailureClass::GitHub, transport.map_or(at, |(_, at)| at))))
        .or_else(|| model_api.map(|at| (FailureClass::ModelApi, at)))
        .or(transport)
        .or_else(|| grpc_unavailable.map(|at| (FailureClass::ServiceUnavailable, at)))?;

    let endpoint = find_endpoint(text)
        .map(|endpoint| with_known_service_port(class, endpoint))
        .or_else(|| default_endpoint(class));
    Some(NetworkFailure {
        class,
        endpoint,
        excerpt: excerpt_at(text, at),
    })
}

/// The endpoint a class implies when the text named none: GitHub's and the
/// model API's, which are fixed. Anything else needs the configuration of the
/// failing work, which the caller resolves.
fn default_endpoint(class: FailureClass) -> Option<Endpoint> {
    match class {
        FailureClass::GitHub => Endpoint::new(Scheme::Https, "github.com", 443),
        // Every model request goes to this API, so a failure to reach "the API"
        // is about this host.
        FailureClass::ModelApi => Endpoint::new(Scheme::Https, "api.anthropic.com", 443),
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
    let at = at.min(text.len());
    let start = text[..at].rfind('\n').map_or(0, |i| i + 1);
    let end = text[at..].find('\n').map_or(text.len(), |i| at + i);
    let line = text.get(start..end).unwrap_or(text).trim();
    match line.char_indices().nth(EXCERPT_CHARS) {
        Some((cut, _)) => format!("{}…", &line[..cut]),
        None => line.to_owned(),
    }
}

fn find_endpoint(text: &str) -> Option<Endpoint> {
    url_endpoint(text)
        .or_else(|| resolved_address_endpoint(text))
        .or_else(|| introduced_host_endpoint(text))
        .or_else(|| socket_endpoint(text))
}

/// `scheme://host[:port]` anywhere in the text.
fn url_endpoint(text: &str) -> Option<Endpoint> {
    text.match_indices("://").find_map(|(at, _)| {
        let scheme_start = text[..at]
            .rfind(|c: char| !c.is_ascii_alphanumeric())
            .map_or(0, |i| i + 1);
        let scheme = Scheme::from_url_scheme(&text[scheme_start..at])?;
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

/// The remote services the Bazel configuration of a build names.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BazelRemoteEndpoints {
    pub executor: Option<Endpoint>,
    pub cache: Option<Endpoint>,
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

/// The remote endpoints a build run with the given Bazel rc files uses. A
/// Bazel failure often names no endpoint ("Failed to query remote execution
/// capabilities: connection timed out"), and these are the configuration the
/// failing build ran under.
///
/// `rcs` are the rc files' contents in the order Bazel reads them (workspace,
/// then home), later lines overriding earlier ones. Only the `build` and
/// `common` commands are read. A `build:<name>` line applies only when the
/// config `<name>` is selected: by a `--config=<name>` flag on an applying
/// line (followed transitively), or as `platform` (the config
/// `--enable_platform_specific_config` selects). An explicit empty value
/// (`--remote_executor=`) clears the endpoint, as in Bazel. `import` lines are
/// not followed.
pub fn bazel_remote_endpoints(rcs: &[&str], platform: &str) -> BazelRemoteEndpoints {
    let mut parsed: Vec<(Option<&str>, Vec<&str>)> = Vec::new();
    for line in rcs.iter().flat_map(|rc| rc.lines()) {
        let line = line.split('#').next().unwrap_or("");
        let mut words = line.split_whitespace();
        let Some(head) = words.next() else { continue };
        let (command, config) = match head.split_once(':') {
            Some((command, config)) => (command, Some(config)),
            None => (head, None),
        };
        if matches!(command, "build" | "common") {
            parsed.push((config, words.collect()));
        }
    }

    let mut active: Vec<&str> = vec![platform];
    loop {
        let before = active.len();
        for (config, flags) in &parsed {
            if config.is_some_and(|config| !active.contains(&config)) {
                continue;
            }
            for flag in flags {
                if let Some(selected) = flag.strip_prefix("--config=")
                    && !active.contains(&selected)
                {
                    active.push(selected);
                }
            }
        }
        if active.len() == before {
            break;
        }
    }

    let mut endpoints = BazelRemoteEndpoints::default();
    for (config, flags) in &parsed {
        if config.is_some_and(|config| !active.contains(&config)) {
            continue;
        }
        for flag in flags {
            let value = |name: &str| {
                flag.strip_prefix(name)
                    .and_then(|rest| rest.strip_prefix('='))
                    .map(|value| value.trim_matches(['\'', '"']))
            };
            if let Some(value) = value("--remote_executor") {
                endpoints.executor = Endpoint::parse(value);
            }
            if let Some(value) = value("--remote_cache") {
                endpoints.cache = Endpoint::parse(value);
            }
        }
    }
    endpoints
}

#[cfg(test)]
mod tests {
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
            ("net/http: TLS handshake timeout", FailureClass::ConnectionTimeout),
            ("remote error: tls handshake failure", FailureClass::ConnectionReset),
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
    fn a_bare_remote_execution_address_takes_the_executors_scheme() {
        let configured = Endpoint::parse("grpcs://hub.example.net:8443");
        let named = Endpoint::parse("203.0.113.7:8443").unwrap();
        assert_eq!(
            named.clone().as_remote_execution(configured.as_ref()).key(),
            "grpcs://203.0.113.7:8443"
        );
        assert_eq!(
            Endpoint::parse("203.0.113.7:8980")
                .unwrap()
                .as_remote_execution(None)
                .key(),
            "grpc://203.0.113.7:8980"
        );
        assert_eq!(
            Endpoint::parse("203.0.113.7:443")
                .unwrap()
                .as_remote_execution(None)
                .key(),
            "grpcs://203.0.113.7:443"
        );
        let schemed = Endpoint::parse("https://api.github.com").unwrap();
        assert_eq!(schemed.clone().as_remote_execution(None), schemed);
    }

    #[test]
    fn a_failure_that_names_no_endpoint_has_none_except_github() {
        let bazel = found("ERROR: Failed to query remote execution capabilities: connection timed out after 30000 ms");
        assert_eq!(bazel.class, FailureClass::RemoteExecution);
        assert_eq!(bazel.endpoint, None);
        // A source location is not a host, even beside a network error.
        assert_eq!(found("src/net.rs:42: connection reset by peer").endpoint, None);
        // GitHub and the model API are the classes whose endpoint is known
        // without being named.
        assert_eq!(
            endpoint("API Error: Can't reach the API server — check your internet or DNS (ENOTFOUND)"),
            "https://api.anthropic.com:443"
        );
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

    const WORKSPACE_RC: &str = "build:macos --config=dev-remote-endpoint\n\
                                build:dev-remote-endpoint --remote_executor=\n\
                                build:dev-remote-endpoint --remote_cache=\n\
                                build:ci --remote_executor=grpc://ci.example.net:1\n";

    fn endpoints(rcs: &[&str], platform: &str) -> (Option<String>, Option<String>) {
        let found = bazel_remote_endpoints(rcs, platform);
        (found.executor.map(|e| e.key()), found.cache.map(|e| e.key()))
    }

    #[test]
    fn the_endpoints_are_the_ones_the_selected_configs_set() {
        let home = "# build --remote_executor=grpc://commented.example.net:1\n\
                    build:dev-remote-endpoint --remote_executor=grpc://hub.example.net:8980 \
                    --remote_cache=grpc://cache.example.net:9090\n";
        // The workspace rc selects the config on macOS, so its endpoints apply,
        // and the executor and the cache are separate endpoints.
        assert_eq!(
            endpoints(&[WORKSPACE_RC, home], "macos"),
            (
                Some("grpc://hub.example.net:8980".to_owned()),
                Some("grpc://cache.example.net:9090".to_owned())
            )
        );
        // On another platform nothing selects it: a config that is defined
        // but not selected is not the build's.
        assert_eq!(endpoints(&[WORKSPACE_RC, home], "linux"), (None, None));
        // A config the failed build did not select is never consulted,
        // whichever endpoint it names.
        let unrelated = "build:other --remote_executor=grpc://other.example.net:1\n";
        assert_eq!(
            endpoints(&[WORKSPACE_RC, home, unrelated], "macos").0.as_deref(),
            Some("grpc://hub.example.net:8980")
        );
    }

    #[test]
    fn an_explicit_empty_value_clears_the_endpoint() {
        let home = "build:dev-remote-endpoint --remote_executor=grpc://hub.example.net:8980\n\
                    build:dev-remote-endpoint --remote_executor=\n";
        assert_eq!(endpoints(&[WORKSPACE_RC, home], "macos"), (None, None));
        // Plain `build` lines always apply.
        let plain = "build --remote_executor=grpc://plain.example.net:1\n";
        assert_eq!(
            endpoints(&[plain], "linux").0.as_deref(),
            Some("grpc://plain.example.net:1")
        );
        assert_eq!(endpoints(&["build --jobs=8\n"], "linux"), (None, None));
    }

    #[test]
    fn configs_are_selected_transitively() {
        let rc = "build --config=remote\n\
                  build:remote --config=hub\n\
                  build:hub --remote_executor=grpc://hub.example.net:8980\n";
        assert_eq!(
            endpoints(&[rc], "linux").0.as_deref(),
            Some("grpc://hub.example.net:8980")
        );
    }
}
