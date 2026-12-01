//! Host-environment failures: the machine cannot reach the model API.
//!
//! Distinct from a transient *service* error (overloaded, rate-limited, 5xx)
//! and from a failure of the item the agent was looking at. A laptop that
//! sleeps or drops DNS produces these strings; they say nothing about the
//! work item, so progression retries them on the launch backoff instead of
//! counting them toward the infrastructure-failure cap.
//!
//! Drivers that expose a structured class still render a text body onto the
//! execution (`last_error` / `work_runs.error_text`). This module is the one
//! classifier for that body: Node errnos (`ENOTFOUND`, `ECONNREFUSED`, …) and
//! the equivalent prose every driver has been observed to print. `Transient`
//! from a driver is broader (it includes 5xx and rate limits) and is not
//! used here.

/// Substrings matched against a lowercased error body. Keep these specific
/// to "cannot reach the network / DNS / API host". Do not add `api_error`,
/// `timeout`, `overloaded`, `rate_limit`, or HTTP 5xx — those remain item
/// infrastructure failures.
const MARKERS: &[&str] = &[
    "enotfound",
    "getaddrinfo",
    "econnrefused",
    "connection refused",
    "connectionrefused",
    "enetunreach",
    "network is unreachable",
    "ehostunreach",
    "no route to host",
    "temporary failure in name resolution",
    "can't reach the api",
    "cannot reach the api",
    "cant reach the api",
    "unable to connect to api",
];

/// Substrings that mean a host name did not resolve, matched against a
/// lowercased error body.
pub const DNS_FAILURE_MARKERS: &[&str] = &[
    "could not resolve host",
    "couldn't resolve host",
    "name or service not known",
    "no such host",
    "nodename nor servname",
    "dns error",
    "dns lookup",
    "dns resolution",
];

/// Substrings that mean a connection attempt timed out.
pub const TIMEOUT_FAILURE_MARKERS: &[&str] = &[
    "connection timed out",
    "connect timed out",
    "connect timeout",
    "connecttimeoutexception",
    "timed out while connecting",
    "etimedout",
    "operation timed out",
    "i/o timeout",
    "handshake timeout",
];

/// Substrings that mean a connection was reset, dropped or failed its TLS
/// handshake.
pub const RESET_FAILURE_MARKERS: &[&str] = &[
    "connection reset",
    "econnreset",
    "tls handshake",
    "ssl handshake",
    "handshake failure",
    "ssl_error_syscall",
    "socket hang up",
    "connection closed before",
];

/// True when `text` shows a transport-level failure: the host is unreachable
/// ([`is_environment_unreachable`]), a name did not resolve, a connection
/// timed out or it was reset. The one vocabulary every consumer shares;
/// service-specific phrasing stays with the consumer.
pub fn is_transport_failure(text: &str) -> bool {
    let haystack = text.to_ascii_lowercase();
    is_environment_unreachable(text)
        || [DNS_FAILURE_MARKERS, TIMEOUT_FAILURE_MARKERS, RESET_FAILURE_MARKERS]
            .iter()
            .any(|markers| markers.iter().any(|marker| haystack.contains(marker)))
}

/// True when `text` is a host-unreachable / DNS failure rather than a
/// failure of the work item.
pub fn is_environment_unreachable(text: &str) -> bool {
    let haystack = text.to_ascii_lowercase();
    MARKERS.iter().any(|marker| haystack.contains(marker))
}

/// SQL boolean over a text expression (already a column or `COALESCE(...)`)
/// that is true when that expression matches [`is_environment_unreachable`].
/// Generated from the same marker list the Rust classifier uses.
///
/// Materializes `LOWER({expr})` once in a single-row CTE so a correlated
/// subquery inside `{expr}` is not re-evaluated once per marker.
pub fn environment_unreachable_sql(expr: &str) -> String {
    let conditions = MARKERS
        .iter()
        .map(|marker| {
            let escaped = marker.replace('\'', "''");
            format!("_env_err LIKE '%{escaped}%'")
        })
        .collect::<Vec<_>>()
        .join(" OR ");
    format!(
        "EXISTS (WITH _env(_env_err) AS MATERIALIZED (SELECT LOWER({expr})) \
         SELECT 1 FROM _env WHERE {conditions})"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn real_driver_unreachable_strings_match() {
        for text in [
            "api_error (auto-resume attempt 1/3): API Error: Can't reach the API server — check your internet or DNS (ENOTFOUND)",
            "API Error: Can't reach the API server — check your internet or DNS (ENOTFOUND)",
            "getaddrinfo ENOTFOUND api.anthropic.com",
            "getaddrinfo ENOTFOUND api.x.ai",
            "connect ECONNREFUSED 127.0.0.1:443",
            "Error: connect ECONNREFUSED",
            "API Error: Unable to connect to API (ConnectionRefused)",
            "Unable to connect to API (ConnectionRefused)",
            "Error: network is unreachable",
            "connect ENETUNREACH",
            "No route to host",
            "Temporary failure in name resolution",
        ] {
            assert!(
                is_environment_unreachable(text),
                "expected environment-unreachable for: {text}"
            );
        }
    }

    #[test]
    fn transport_failures_are_the_unreachable_dns_timeout_and_reset_vocabulary() {
        for text in [
            "getaddrinfo ENOTFOUND api.example.org",
            "curl: (6) Could not resolve host: example.org",
            "dial tcp 203.0.113.9:443: i/o timeout",
            "read tcp 10.0.0.2:55012->203.0.113.9:443: connection reset by peer",
            "remote error: tls handshake failure",
        ] {
            assert!(is_transport_failure(text), "expected a transport failure for: {text}");
        }
        for text in [
            "Error code: 503 - service unavailable",
            "rate_limit_error: rate limit exceeded",
            "//tools/widget:widget_test TIMEOUT in 300.1s",
            "the pane died",
        ] {
            assert!(
                !is_transport_failure(text),
                "did not expect a transport failure for: {text}"
            );
        }
    }

    #[test]
    fn genuine_item_failures_do_not_match() {
        for text in [
            "the pane died",
            "worker lost",
            "progression-run-timeout: elapsed 1800s (limit 1800s)",
            "api_error (auto-resume attempt 3/3): API Error: overloaded_error",
            "Error code: 503 - service unavailable",
            "rate_limit_error: rate limit exceeded",
            "authentication_error: invalid x-api-key",
            "no disposition",
            "driver error",
            "refusing to complete codex spawn: no driver hook or session event arrived within 120s",
            "Unable to connect to MCP server",
            "Unable to connect to local postgres on port 5432",
            "name resolution failed for symbol Foo",
            "module name resolution error in tsconfig.json",
        ] {
            assert!(
                !is_environment_unreachable(text),
                "did not expect environment-unreachable for: {text}"
            );
        }
    }

    #[test]
    fn sql_fragment_uses_the_same_markers_and_evaluates_expr_once() {
        let expr = "COALESCE(last_error, (SELECT error_text FROM work_runs LIMIT 1))";
        let sql = environment_unreachable_sql(expr);
        assert!(sql.contains("enotfound"));
        assert!(sql.contains("can''t reach the api"), "{sql}");
        assert!(sql.contains("unable to connect to api"), "{sql}");
        assert!(sql.contains("temporary failure in name resolution"), "{sql}");
        assert!(!sql.contains("overloaded"));
        assert!(!sql.contains("timeout"));
        assert_eq!(
            sql.matches(expr).count(),
            1,
            "expression should be embedded once, not once per marker: {sql}"
        );
    }
}
