//! Verifying a network or infrastructure failure against live conditions.
//!
//! When work fails with a connection timeout, a DNS error, a reset, a
//! remote-execution `UNAVAILABLE` or an unreachable GitHub or model API, the
//! error text alone cannot say whether the cause was a flaky uplink that has
//! since recovered, the host's own network, or a service that is really down.
//! Each of those needs a different response, and guessing wrong is costly both
//! ways: repair work filed against a healthy service ties up a worker on a
//! non-problem, and an outage waved through as "transient" is retried forever
//! with nothing surfaced.
//!
//! This crate is the part of that decision that needs no engine state:
//!
//! - [`detect`] recognises such a failure in recorded text and names the
//!   endpoint it points at. It is a trigger for probing, never a verdict.
//! - [`Prober`] / [`SystemProber`] probe an endpoint now, from this host, in
//!   bounded stages: resolve, connect (with loss and latency), and one small
//!   real request.
//! - [`decide`] turns the probe of the failing endpoint, what failed, and the
//!   probes of independent reference endpoints into a [`Verdict`].
//! - [`RetryPolicy`] and [`ProbeCadence`] are the bounds: how often a
//!   transient failure is retried before it is escalated, and how often one
//!   endpoint is probed however many pieces of work are waiting on it.
//!
//! It holds no state and knows nothing about work items. The engine's
//! progression sweep owns what is done with a verdict.

use std::time::Duration;

use serde::{Deserialize, Serialize};

mod detect;
mod probe;

pub use detect::{
    BazelInvocation, BazelRemoteEndpoints, Endpoint, FailureClass, NetworkFailure, RcFile, RemoteHeaders, Scheme,
    bazel_remote_endpoints, detect, host_platform_config,
};
pub use probe::{
    EndpointProbe, GITHUB_PAUSE_SKIP_DETAIL, ProbeLimits, ProbeOptions, Prober, Stage, SystemProber, github_pause_probe,
};

/// What live conditions say about a network or infrastructure failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// The failing endpoint is usable now: whatever broke it has passed.
    Transient,
    /// The failing endpoint is not usable, and neither is anything else from
    /// this host: the host's own network is the problem.
    HostNetworkDegraded,
    /// The failing endpoint is not usable while the host reaches everything
    /// else: the endpoint (or the configuration naming it) is the problem.
    EndpointOutage,
    /// Live conditions could not show either that the failure has passed or
    /// that anything is down: the endpoint answers, but not in a way that
    /// proves the failed operation would now succeed (a connect with no
    /// request, an answer that rejected the probe's credentials), or no
    /// endpoint could be determined to check. Never retried blind and never
    /// called an outage.
    Unverified,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Verdict::Transient => "transient",
            Verdict::HostNetworkDegraded => "host_network_degraded",
            Verdict::EndpointOutage => "endpoint_outage",
            Verdict::Unverified => "unverified",
        }
    }
}

/// A reference endpoint that loses this share of its connect attempts (or
/// more) does not count as evidence that the host's network is healthy.
pub const DEGRADED_CONNECT_LOSS_PERCENT: u32 = 50;

/// Probes of endpoints that have nothing to do with the failure, taken to
/// tell "that endpoint is down" from "this host cannot reach anything".
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GeneralReachability {
    pub references: Vec<EndpointProbe>,
}

impl GeneralReachability {
    /// The host's network is healthy: at least one reference endpoint that
    /// actually ran is reachable without heavy connect loss. With no
    /// reference to consult there is no evidence against the host, so this
    /// holds. A set containing only paused-skip probes has no observation at
    /// all, and is not positive network evidence.
    pub fn reachable(&self) -> bool {
        if self.references.is_empty() {
            return true;
        }
        self.references
            .iter()
            .filter(|reference| !reference.is_skipped())
            .any(|reference| {
                reference.reachable()
                    && reference
                        .connect_loss_percent()
                        .is_none_or(|loss| loss < DEGRADED_CONNECT_LOSS_PERCENT)
            })
    }

    /// Whether at least one reference probe actually ran. A paused skip is
    /// absent evidence, distinct from a reference that ran and failed.
    pub fn has_observations(&self) -> bool {
        self.references.iter().any(|reference| !reference.is_skipped())
    }

    /// One line per reference, for the recorded evidence.
    pub fn summary(&self) -> String {
        if self.references.is_empty() {
            return "no reference endpoint was available to probe".to_owned();
        }
        self.references
            .iter()
            .map(EndpointProbe::summary)
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Decide from probe results. `endpoint` is the probe of the endpoint the
/// failure named, or `None` when none could be determined; `class` is what
/// failed, which decides what counts as the failure having passed
/// ([`EndpointProbe::confirms_recovery_from`]).
///
/// | failing endpoint | general reachability | verdict |
/// | --- | --- | --- |
/// | answers, confirming recovery | any | [`Verdict::Transient`] |
/// | answers, not confirming recovery | any | [`Verdict::Unverified`] |
/// | not reachable | degraded | [`Verdict::HostNetworkDegraded`] |
/// | not reachable | healthy | [`Verdict::EndpointOutage`] |
/// | none to probe | degraded | [`Verdict::HostNetworkDegraded`] |
/// | none to probe | healthy | [`Verdict::Unverified`] |
///
/// A failure is only called passed when the thing that failed was shown to
/// work: a connect does not show a TLS or credential failure has passed, and a
/// healthy host network shows nothing about a service nobody checked. Those
/// rows are unverified, and the engine asks the owner rather than retrying.
pub fn decide(endpoint: Option<&EndpointProbe>, class: FailureClass, general: &GeneralReachability) -> Verdict {
    let endpoint = endpoint.filter(|probe| !probe.is_skipped());
    match endpoint {
        Some(probe) if probe.reachable() => {
            if probe.confirms_recovery_from(class) {
                Verdict::Transient
            } else {
                Verdict::Unverified
            }
        }
        Some(_) | None if !general.references.is_empty() && !general.has_observations() => Verdict::Unverified,
        Some(_) if general.reachable() => Verdict::EndpointOutage,
        None if general.reachable() => Verdict::Unverified,
        Some(_) | None => Verdict::HostNetworkDegraded,
    }
}

/// The endpoints probed for general reachability: GitHub, which every piece
/// of work needs, and one independent well-known host, so that GitHub being
/// down is not mistaken for the host's network being down.
pub fn default_references() -> Vec<Endpoint> {
    [(Scheme::Https, "api.github.com"), (Scheme::Https, "one.one.one.one")]
        .into_iter()
        .filter_map(|(scheme, host)| Endpoint::new(scheme, host, 443))
        .collect()
}

/// How a verified-transient failure is retried: a fixed number of times, with
/// a growing wait between them, and then no more.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Retries allowed before the failure is escalated instead.
    pub budget: u32,
    /// Wait before the second retry; doubles for each one after it.
    pub base_backoff: Duration,
    pub max_backoff: Duration,
}

impl RetryPolicy {
    /// The wait before the next retry once `retries_used` have been spent.
    /// The first retry follows the verification immediately.
    pub fn delay_after(&self, retries_used: u32) -> Duration {
        if retries_used == 0 {
            return Duration::ZERO;
        }
        boss_http_retry::backoff_delay(&self.backoff_policy(), retries_used)
    }

    fn backoff_policy(&self) -> boss_http_retry::RetryPolicy {
        boss_http_retry::RetryPolicy::new(u32::MAX, self.base_backoff, self.max_backoff)
    }
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            budget: 3,
            base_backoff: Duration::from_secs(5 * 60),
            max_backoff: Duration::from_secs(60 * 60),
        }
    }
}

/// How often one endpoint is probed from one host. A stored result younger
/// than the interval is reused, so every piece of work waiting on an endpoint
/// shares one probe, and an endpoint that keeps failing is probed less often.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProbeCadence {
    /// Shortest gap between two probes of one endpoint.
    pub min_interval: Duration,
    /// Longest gap, reached after repeated failures.
    pub max_interval: Duration,
}

impl ProbeCadence {
    /// The gap before the endpoint is probed again, given how many probes in
    /// a row have found it unreachable.
    pub fn interval(&self, consecutive_failures: u32) -> Duration {
        boss_http_retry::backoff_delay(
            &boss_http_retry::RetryPolicy::new(u32::MAX, self.min_interval, self.max_interval),
            consecutive_failures.saturating_add(1),
        )
    }
}

impl Default for ProbeCadence {
    fn default() -> Self {
        Self {
            min_interval: Duration::from_secs(2 * 60),
            max_interval: Duration::from_secs(30 * 60),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLASS: FailureClass = FailureClass::ConnectionTimeout;

    fn probe(reachable: bool) -> EndpointProbe {
        EndpointProbe {
            endpoint: "grpc://hub.example.net:8980".to_owned(),
            resolve: Stage::ok(3, "1 address"),
            connect_attempts: 3,
            connect_successes: if reachable { 3 } else { 0 },
            connect_millis: reachable.then_some(40),
            connect_error: (!reachable).then(|| "timed out after 5000 ms".to_owned()),
            operation: None,
        }
    }

    fn general(reachable: &[bool]) -> GeneralReachability {
        GeneralReachability {
            references: reachable.iter().map(|ok| probe(*ok)).collect(),
        }
    }

    #[test]
    fn the_three_outcomes_follow_the_probes() {
        // The endpoint answers now: transient, whatever else is going on.
        assert_eq!(
            decide(Some(&probe(true)), CLASS, &general(&[true, true])),
            Verdict::Transient
        );
        assert_eq!(
            decide(Some(&probe(true)), CLASS, &general(&[false, false])),
            Verdict::Transient
        );
        // The endpoint is down and so is everything else: this host's network.
        assert_eq!(
            decide(Some(&probe(false)), CLASS, &general(&[false, false])),
            Verdict::HostNetworkDegraded
        );
        // The endpoint is down while the host reaches the rest: a real outage.
        assert_eq!(
            decide(Some(&probe(false)), CLASS, &general(&[true, true])),
            Verdict::EndpointOutage
        );
        // One healthy reference is enough: the other one being down is its problem.
        assert_eq!(
            decide(Some(&probe(false)), CLASS, &general(&[false, true])),
            Verdict::EndpointOutage
        );
    }

    #[test]
    fn a_failure_that_named_no_endpoint_is_never_called_an_outage_or_passed() {
        assert_eq!(decide(None, CLASS, &general(&[true])), Verdict::Unverified);
        assert_eq!(decide(None, CLASS, &general(&[false])), Verdict::HostNetworkDegraded);
    }

    #[test]
    fn an_endpoint_that_answers_without_confirming_recovery_is_unverified() {
        // A connect says nothing about a remote-execution failure.
        assert_eq!(
            decide(Some(&probe(true)), FailureClass::RemoteExecution, &general(&[true])),
            Verdict::Unverified
        );
        // A rejected request is an answer, but not that the build's own would succeed.
        let rejected = EndpointProbe {
            operation: Some(Stage::inconclusive(80, "rejected with gRPC status Unauthenticated")),
            ..probe(true)
        };
        assert_eq!(
            decide(Some(&rejected), FailureClass::RemoteExecution, &general(&[true])),
            Verdict::Unverified
        );
        let answered = EndpointProbe {
            operation: Some(Stage::ok(80, "answered OK")),
            ..probe(true)
        };
        assert_eq!(
            decide(Some(&answered), FailureClass::RemoteExecution, &general(&[true])),
            Verdict::Transient
        );
    }

    #[test]
    fn a_reference_with_heavy_connect_loss_is_not_evidence_of_a_healthy_host() {
        let lossy = EndpointProbe {
            connect_successes: 1,
            ..probe(true)
        };
        assert!(lossy.reachable());
        assert_eq!(lossy.connect_loss_percent(), Some(66));
        let degraded = GeneralReachability {
            references: vec![lossy],
        };
        assert!(!degraded.reachable());
        assert_eq!(
            decide(Some(&probe(false)), CLASS, &degraded),
            Verdict::HostNetworkDegraded
        );
        // No reference at all is no evidence against the host.
        assert!(GeneralReachability::default().reachable());
    }

    #[test]
    fn the_first_retry_is_immediate_and_later_ones_back_off_to_a_cap() {
        let policy = RetryPolicy {
            budget: 3,
            base_backoff: Duration::from_secs(300),
            max_backoff: Duration::from_secs(900),
        };
        let delays: Vec<u64> = (0..5).map(|used| policy.delay_after(used).as_secs()).collect();
        assert_eq!(delays, vec![0, 300, 600, 900, 900]);
    }

    #[test]
    fn a_failing_endpoint_is_probed_less_often_up_to_a_cap() {
        let cadence = ProbeCadence {
            min_interval: Duration::from_secs(120),
            max_interval: Duration::from_secs(600),
        };
        let intervals: Vec<u64> = (0..5).map(|failures| cadence.interval(failures).as_secs()).collect();
        assert_eq!(intervals, vec![120, 240, 480, 600, 600]);
    }

    #[test]
    fn the_default_references_are_two_independent_https_hosts() {
        let keys: Vec<String> = default_references().iter().map(Endpoint::key).collect();
        assert_eq!(keys, vec!["https://api.github.com:443", "https://one.one.one.one:443"]);
    }

    fn skipped_github() -> EndpointProbe {
        EndpointProbe {
            endpoint: "https://api.github.com:443".to_owned(),
            resolve: Stage::failed(0, GITHUB_PAUSE_SKIP_DETAIL),
            connect_attempts: 0,
            connect_successes: 0,
            connect_millis: None,
            connect_error: None,
            operation: None,
        }
    }

    #[test]
    fn a_skipped_github_probe_is_neither_network_up_nor_network_down() {
        let skipped = skipped_github();
        assert!(skipped.is_skipped());
        assert!(!skipped.reachable());

        let only_skip = GeneralReachability {
            references: vec![skipped.clone()],
        };
        assert!(
            !only_skip.reachable(),
            "a skip-only set is not positive evidence of a healthy host"
        );
        assert!(!only_skip.has_observations());
        assert_eq!(
            decide(Some(&skipped), CLASS, &only_skip),
            Verdict::Unverified,
            "a skipped GitHub endpoint is not an outage"
        );
        assert_eq!(
            decide(Some(&probe(false)), CLASS, &only_skip),
            Verdict::Unverified,
            "a skipped reference is no evidence for an endpoint outage"
        );

        let skip_and_up = GeneralReachability {
            references: vec![skipped.clone(), probe(true)],
        };
        assert!(skip_and_up.reachable());
        assert_eq!(decide(Some(&skipped), CLASS, &skip_and_up), Verdict::Unverified);

        let skip_and_down = GeneralReachability {
            references: vec![skipped.clone(), probe(false)],
        };
        assert!(!skip_and_down.reachable());
        assert_eq!(
            decide(Some(&skipped), CLASS, &skip_and_down),
            Verdict::HostNetworkDegraded
        );
        assert_eq!(
            decide(Some(&probe(false)), CLASS, &skip_and_down),
            Verdict::HostNetworkDegraded
        );
    }
}
