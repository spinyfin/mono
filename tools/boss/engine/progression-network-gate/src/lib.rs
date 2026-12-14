//! The progression sweep's network gate: verify a network or infrastructure
//! failure against live conditions before anything is done about it.
//!
//! Design: `tools/boss/docs/designs/task-persistence-parking-and-autonomous-progression.md`
//! section 2.10.
//!
//! A stuck item whose work failed with a connection timeout, a DNS error, a
//! reset, a remote-execution `UNAVAILABLE` or an unreachable GitHub or model
//! API cannot be diagnosed from its error text: the same text comes from a
//! flaky uplink that has since recovered, from this host's own network, and
//! from a service that is really down. Progression agents have no network
//! tools, so the gate verifies the failure before any agent is spent on the
//! item.
//!
//! The gate runs before every mint and takes those items off the agent's
//! plate. For each one it:
//!
//! 1. **Recognises** the failure in the recorded text (`detect`). This only
//!    decides whether to probe. It never decides the outcome.
//! 2. **Probes** the endpoint the failure named, now, from this host: resolve,
//!    connect several times (loss, latency), and one small real request. When
//!    the endpoint is not usable (or none was named) it also probes reference
//!    endpoints, to tell "that endpoint is down" from "this host reaches
//!    nothing".
//! 3. **Decides** from the results (`decide`) and acts:
//!    - *reachable now, and shown to work*: the failure was transient. The item is restarted,
//!      within a per-item retry budget and a backoff, with the evidence in the
//!      next worker's brief. No repair work is filed. When the budget is
//!      spent the owner is asked one question, with the evidence.
//!    - *reachable but not shown to work* (a connect with no request, a
//!      request rejected for want of credentials, or a service-class failure
//!      with no endpoint to check): the
//!      failure is unverified. It is neither retried nor called an outage; an
//!      agent takes it with the repair and restart verbs refused, and asks the
//!      owner.
//!    - *unambiguous local test service, or generic failure with no endpoint*: the
//!      item is cleared without a network record; every repair and restart verb
//!      stays available. Configured loopback executors are still probed.
//!    - *not reachable, host degraded*: the item is held. One host-level
//!      signal is raised, however many items are held behind it.
//!    - *not reachable, host healthy*: the item is held. One signal is raised
//!      per endpoint, however many items are waiting on it.
//!
//! A held item is re-examined on every pass, so it is restarted by the first
//! pass whose probe succeeds. Nothing is retried while the probe fails.
//!
//! ## Bounds
//!
//! - **Probes.** Each stage of a probe has a timeout (`ProbeLimits`). The
//!   latest result per host and endpoint is stored, and a stored result
//!   younger than the cadence's interval is reused, so every item waiting on
//!   an endpoint shares one probe and an endpoint that keeps failing is probed
//!   less often (2 minutes, doubling to 30). A pass makes at most
//!   [`NetworkGateConfig::max_probes_per_pass`] fresh probes; items whose
//!   endpoint was not reached in a pass wait for the next one. A stored
//!   result older than its interval is never decided from: a verdict always
//!   rests on a probe taken within the cadence.
//! - **Verdicts.** "This host's network is degraded" and "that endpoint is
//!   down" both rest on reference probes. Until a healthy reference, or every
//!   reference, has been probed, an item with an unusable endpoint is held
//!   with nothing decided and nothing raised.
//! - **Retries.** `RetryPolicy::budget` restarts per item since its work last
//!   completed, spaced by a doubling backoff. After that, the question.
//!
//! ## Why this is engine code and not a prompt
//!
//! The progression agent is a restricted session with no network tools, and
//! the decision table has no judgment in it. Engine probes are deterministic,
//! bounded and shared across items; an agent probing per item would repeat
//! the same checks once per stuck item, at the cost of an agent run each, and
//! its conclusion would still be prose. The agent's rules and brief tell it
//! what the engine recorded, and the verb layer refuses the repair verbs for
//! an item in this state (`progression_verbs`).
//!
//! ## What is not verified
//!
//! Work that ran on another host is probed on that host through the authenticated
//! command stream when the spoke advertises the probe contract. An unavailable or
//! older spoke releases the item as unverified so an agent can investigate. The
//! hub's Bazel configuration never stands in for a remote workspace's
//! configuration. Otherwise a probe from this machine would say nothing about
//! that host.
//! Local endpoints (loopback, link-local) that are not the build's configured
//! service are instead cleared: a service the work started itself says nothing
//! about the network. A configured loopback executor is probed for local work.
//! Generic transport failures with no endpoint are also cleared. Service-class
//! failures without an endpoint, ambiguous endpoints, and probes that cannot
//! verify recovery stay unverified, with repair and restart verbs refused. A
//! failed required check ran on a CI machine and is not this gate's business
//! either.
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use bazel_support::{logical_bazelrc_lines, shell_split};
use boss_engine_network_verification::{
    BazelInvocation, BazelRemoteEndpoints, Endpoint, EndpointProbe, FailureClass, GeneralReachability, NetworkFailure,
    ProbeCadence, ProbeOptions, Prober, RcFile, RetryPolicy, Scheme, SystemProber, Verdict, bazel_remote_endpoints,
    decide, default_references, detect, host_platform_config,
};
use boss_protocol::EngineHealthIssue;

use boss_work_db::{
    GhPrStateChecker, NetworkCandidate, NetworkFailureEvidence, NetworkObservation, NetworkRetryOutcome, NetworkSignal,
    NetworkSignalKind, NetworkVerdict, PrStateChecker, WorkDb,
};

/// `EngineHealthIssue::kind` of the one notice raised for a host whose
/// network is degraded.
pub const NETWORK_DEGRADED_ISSUE_KIND: &str = "network_degraded";
/// `EngineHealthIssue::kind` of the one notice raised per unreachable endpoint.
pub const INFRASTRUCTURE_OUTAGE_ISSUE_KIND: &str = "infrastructure_outage";

/// The limits a gate runs under.
#[derive(Debug, Clone)]
pub struct NetworkGateConfig {
    pub retry: RetryPolicy,
    pub cadence: ProbeCadence,
    /// Endpoints probed for general reachability. One that shares the failing
    /// endpoint's host says nothing independent and is left out for that item.
    pub references: Vec<Endpoint>,
    /// Fresh probes one pass may make. Stored results are not counted.
    pub max_probes_per_pass: usize,
    /// Effective model service URLs supplied by the registered drivers.
    pub model_api_urls: HashMap<String, String>,
}

impl Default for NetworkGateConfig {
    fn default() -> Self {
        Self {
            retry: RetryPolicy::default(),
            cadence: ProbeCadence::default(),
            references: default_references(),
            max_probes_per_pass: 8,
            model_api_urls: boss_engine_driver::DriverRegistry::shared()
                .slugs()
                .filter_map(|slug| {
                    let driver = boss_engine_driver::DriverRegistry::shared().get(slug)?;
                    let url = driver.model_api_base_url(&|name| {
                        std::env::var(name).ok().filter(|value| !value.trim().is_empty())
                    })?;
                    Some((slug.to_owned(), url))
                })
                .collect(),
        }
    }
}

/// Supplies the remote endpoints the failed build was configured with, given
/// the workspace it ran in and the recorded failure text, for a Bazel failure
/// that named none. `None` when they cannot be established faithfully.
pub type RemoteEndpointSource = Arc<dyn Fn(Option<&str>, &str) -> Option<BazelRemoteEndpoints> + Send + Sync>;

#[derive(Debug, Clone)]
pub enum HostProbeFailure {
    Invalid(String),
    Unavailable,
}

impl HostProbeFailure {
    fn evidence(&self) -> String {
        match self {
            Self::Invalid(reason) => format!("Host probe unsupported or invalid: {reason}."),
            Self::Unavailable => {
                "Host probe unavailable after one bounded attempt; releasing for agent investigation.".into()
            }
        }
    }
}

/// Probe a bounded batch on a remote host, distinguishing invalid and unavailable results.
pub type HostProbe = Arc<
    dyn Fn(String, Vec<Endpoint>) -> Pin<Box<dyn Future<Output = Result<Vec<EndpointProbe>, HostProbeFailure>> + Send>>
        + Send
        + Sync,
>;

fn default_host_probe() -> HostProbe {
    Arc::new(|_, _| Box::pin(async { Err(HostProbeFailure::Unavailable) }))
}

/// The gate, with injectable local and remote probers for deterministic tests.
#[derive(bon::Builder)]
pub struct NetworkGate<P> {
    #[builder(default = default_host_probe())]
    host_probe: HostProbe,
    #[builder(default)]
    unavailable: std::sync::Mutex<HashMap<(String, String), (i64, HostProbeFailure)>>,
    prober: Arc<P>,
    pr_checker: Arc<dyn PrStateChecker>,
    config: NetworkGateConfig,
    remote_endpoints: RemoteEndpointSource,
}

/// What one gate pass did.
#[derive(Debug, Default, Clone, PartialEq, Eq, bon::Builder)]
pub struct NetworkGateOutcome {
    #[builder(default)]
    /// Attentions from committed writes, for post-commit frontend publication.
    pub attentions: Vec<(boss_protocol::Attention, boss_protocol::AttentionGroup)>,
    /// Candidates an agent may be spent on this pass: everything the gate
    /// examined and is not handling itself.
    #[builder(default)]
    pub cleared: HashSet<String>,
    /// Items restarted after their failure was verified as transient.
    #[builder(default)]
    pub retried: usize,
    /// Items held: behind a degraded host, an unreachable endpoint, a retry
    /// backoff, or a probe this pass had no room for.
    #[builder(default)]
    pub held: usize,
    /// Items whose retries are spent and whose owner was asked.
    #[builder(default)]
    pub asked: usize,
    /// Items the gate could not act on this pass (a database error); they are
    /// held and tried again on the next one.
    #[builder(default)]
    pub failed: usize,
    /// The signals raised after this pass.
    #[builder(default)]
    pub signals: Vec<NetworkSignal>,
}

/// One item the gate is verifying.
#[derive(bon::Builder)]
#[builder(on(String, into))]
struct Suspect {
    work_item_id: String,
    evidence: NetworkFailureEvidence,
    failure: NetworkFailure,
    /// The endpoint to probe: the one the failure named, or the host's
    /// configured remote executor for a Bazel failure that named none.
    endpoint: Option<Endpoint>,
    /// The failure itself names an endpoint on the failed work's own machine
    /// (a service the work started), so nothing probed from here can confirm
    /// or refute the failure.
    local_endpoint: bool,
    /// The endpoint's protocol was inferred from a bare address, not known.
    scheme_inferred: bool,
    /// The failed build used TLS settings (a private CA, a client
    /// certificate) on a `grpcs` service that a probe does not reproduce, so
    /// a failed TLS exchange from here says nothing about the service.
    custom_tls: bool,
    /// The failed build authenticated with a credential helper or Google
    /// credentials, which a probe does not reproduce: a request rejected from
    /// here says nothing about the service.
    custom_auth: bool,
    /// What the failed build adds to its requests to the endpoint (instance
    /// name, headers), so the probe asks what the build asked.
    #[builder(default)]
    probe_options: ProbeOptions,
}

impl Suspect {
    /// Names an endpoint a probe on the original worker host can check.
    fn probeable_endpoint(&self) -> Option<&Endpoint> {
        (!self.local_endpoint && !self.custom_tls && !self.custom_auth)
            .then_some(self.endpoint.as_ref())
            .flatten()
    }
}

/// The probes one pass has in hand, by host and request fingerprint. `None` marks a request
/// this pass could not probe (no stored result and no room for a fresh one).
type ProbeBook = HashMap<(String, String), Option<EndpointProbe>>;

// Transport and outage identity remains endpoint-wide. Application evidence
// is reusable only for the same effective request, without storing secrets.
fn probe_key(endpoint: &Endpoint, options: &ProbeOptions) -> String {
    let bytes = serde_json::to_vec(&(&options.instance_name, &options.headers)).expect("string serialization");
    format!("{}#request={:x}", endpoint.key(), Sha256::digest(bytes))
}

impl NetworkGate<SystemProber> {
    /// The production gate: real probes from this machine, the live GitHub PR
    /// checker for restarts, and the Bazel rc files the failed build read as
    /// the source of its configured remote executor.
    pub fn system() -> Self {
        Self::new(
            SystemProber::default(),
            Arc::new(GhPrStateChecker),
            NetworkGateConfig::default(),
            Arc::new(|workspace, failure_text| {
                // Without the workspace the workspace rc is unknown, and the
                // configuration the build used cannot be read faithfully.
                let workspace = workspace?;
                let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
                // Bazel reads the system rc, the workspace rc, then the home rc.
                let roots: Vec<String> = [
                    Some(std::path::PathBuf::from("/etc/bazel.bazelrc")),
                    Some(std::path::Path::new(workspace).join(".bazelrc")),
                    home.map(|home| home.join(".bazelrc")),
                ]
                .into_iter()
                .flatten()
                .map(|path| path.to_string_lossy().into_owned())
                .collect();
                configured_remote_endpoints(&roots, workspace, failure_text)
            }),
        )
    }
}

/// Read one Bazel rc file with the repo's shared rc lexer (line continuations,
/// quoting, comments), so an rc line means here what it means to checkleft.
fn read_rc_file(path: &str) -> RcFile {
    let Ok(contents) = std::fs::read_to_string(path) else {
        return RcFile::Missing;
    };
    let Ok(logical) = logical_bazelrc_lines(&contents) else {
        return RcFile::Malformed;
    };
    let lines: Result<Vec<Vec<String>>, _> = logical.iter().map(|(_, line)| shell_split(line)).collect();
    match lines {
        Ok(lines) => RcFile::Lines(lines),
        Err(_) => RcFile::Malformed,
    }
}

/// The remote endpoints the failed build used, from the rc files `roots` (in
/// the order Bazel reads them) in `workspace` and the invocation the failure
/// text shows. `None` when they cannot be established faithfully.
fn configured_remote_endpoints(roots: &[String], workspace: &str, failure_text: &str) -> Option<BazelRemoteEndpoints> {
    bazel_remote_endpoints(
        roots,
        Some(workspace),
        &read_rc_file,
        &BazelInvocation::from_failure_text(failure_text),
        host_platform_config(),
    )
}

impl<P: Prober + 'static> NetworkGate<P> {
    pub fn new(
        prober: P,
        pr_checker: Arc<dyn PrStateChecker>,
        config: NetworkGateConfig,
        remote_endpoints: RemoteEndpointSource,
    ) -> Self {
        Self {
            host_probe: default_host_probe(),
            unavailable: std::sync::Mutex::new(HashMap::new()),
            prober: Arc::new(prober),
            pr_checker,
            config,
            remote_endpoints,
        }
    }

    /// Route non-local probes to the authenticated worker host.
    pub fn with_host_probe(mut self, probe: HostProbe) -> Self {
        self.host_probe = probe;
        self
    }

    /// Run the gate for one sweep pass at `now` (epoch seconds). An error
    /// means the candidates could not be read; the caller must not mint.
    pub async fn run(&self, work_db: &Arc<WorkDb>, now: i64) -> anyhow::Result<NetworkGateOutcome> {
        let db = work_db.clone();
        let candidates = tokio::task::spawn_blocking(move || db.progression_network_candidates()).await??;
        let (cleared, suspects) = self.classify(candidates);

        let mut book = ProbeBook::new();
        let mut fresh_probes = 0usize;
        let named: Vec<(&str, &Endpoint, &ProbeOptions)> = suspects
            .iter()
            .filter_map(|suspect| {
                suspect
                    .probeable_endpoint()
                    .map(|endpoint| (suspect.evidence.host_id.as_str(), endpoint, &suspect.probe_options))
            })
            .collect();
        self.shared_probes(work_db, named, now, &mut book, &mut fresh_probes)
            .await;
        let default_options = ProbeOptions::default();
        let mut reference_hosts = std::collections::BTreeSet::new();
        for suspect in &suspects {
            if suspect.local_endpoint || suspect.custom_tls || suspect.custom_auth {
                continue;
            }
            let needs_general = match &suspect.endpoint {
                Some(endpoint) => matches!(
                    book.get(&(
                        suspect.evidence.host_id.clone(),
                        probe_key(endpoint, &suspect.probe_options)
                    )),
                    Some(Some(probe)) if !probe.reachable()
                ),
                None => true,
            };
            if needs_general {
                reference_hosts.insert(suspect.evidence.host_id.as_str());
            }
        }
        let references = reference_hosts
            .into_iter()
            .flat_map(|host| self.config.references.iter().map(move |endpoint| (host, endpoint)))
            .map(|(host, endpoint)| (host, endpoint, &default_options))
            .collect();
        self.shared_probes(work_db, references, now, &mut book, &mut fresh_probes)
            .await;

        let apply = Apply::builder()
            .work_db(work_db.clone())
            .pr_checker(self.pr_checker.clone())
            .retry(self.config.retry)
            .references(self.config.references.clone())
            .book(book)
            .unavailable(
                self.unavailable
                    .lock()
                    .expect("network probe attempts")
                    .iter()
                    .map(|(key, (_, reason))| (key.clone(), reason.evidence()))
                    .collect(),
            )
            .now(now)
            .build();
        Ok(tokio::task::spawn_blocking(move || apply.run(cleared, suspects)).await?)
    }

    /// Stop holding anything: called while progression is switched off, so a
    /// signal raised before the switch does not outlive it.
    pub async fn stand_down(&self, work_db: &Arc<WorkDb>) {
        let db = work_db.clone();
        match tokio::task::spawn_blocking(move || db.settle_network_items(&HashSet::new())).await {
            Ok(Ok(())) => {}
            error => tracing::warn!(?error, "network gate: could not release held items"),
        }
    }

    /// Split the candidates into those an agent may take and those whose
    /// recorded failure is a network or infrastructure failure.
    fn classify(&self, candidates: Vec<NetworkCandidate>) -> (HashSet<String>, Vec<Suspect>) {
        let mut cleared = HashSet::new();
        let mut suspects = Vec::new();
        for candidate in candidates {
            let recognised = candidate
                .evidence
                .and_then(|evidence| detect(&evidence.text).map(|failure| (evidence, failure)));
            match recognised {
                Some((evidence, failure)) => {
                    let driver = evidence.driver.clone();
                    let remote_execution = failure.class == FailureClass::RemoteExecution;
                    // Bazel rc on this machine describes this host, not a spoke.
                    let remote = (remote_execution && evidence.host_id == boss_protocol::LOCAL_HOST_ID)
                        .then(|| (self.remote_endpoints)(evidence.workspace_path.as_deref(), &evidence.text))
                        .flatten();
                    // A failure about the cache is about the cache's
                    // endpoint when the build has one.
                    let about_cache = failure.excerpt.to_ascii_lowercase().contains("cache");
                    let configured = remote.as_ref().and_then(|remote| match about_cache {
                        true => remote.cache.clone().or_else(|| remote.executor.clone()),
                        false => remote.executor.clone().or_else(|| remote.cache.clone()),
                    });
                    let services: Vec<&Endpoint> = remote
                        .iter()
                        .flat_map(|remote| remote.executor.iter().chain(remote.cache.iter()))
                        .collect();
                    // A named address in a Bazel failure is probed as the
                    // configured service when it is the same one (same port,
                    // and the same host or both on loopback): with that
                    // service's scheme. Otherwise a bare address is probed the
                    // way Bazel talks to a scheme-less service, as a guess.
                    let (endpoint, scheme_inferred) = match failure.endpoint.clone() {
                        _ if failure.ambiguous_endpoint => (None, false),
                        Some(named) if remote_execution => {
                            let (endpoint, inferred) = named.as_remote_execution(&services);
                            (Some(endpoint), inferred)
                        }
                        Some(named) => (Some(named), false),
                        None if failure.class == FailureClass::ModelApi => {
                            (self.model_api_endpoint(driver.as_deref()), false)
                        }
                        None => (configured, false),
                    };
                    // An address on the work's own machine is a service the
                    // work started itself, unless it is the build's own
                    // configured service (a loopback executor), which is
                    // probed like any other.
                    // A model gateway the driver is configured to use is a
                    // configured service too.
                    let model_service = (failure.class == FailureClass::ModelApi)
                        .then(|| self.model_api_endpoint(driver.as_deref()))
                        .flatten();
                    let local_endpoint = failure.endpoint.as_ref().is_some_and(|named| {
                        named.is_local()
                            && !(remote_execution && named.configured_service(&services).is_some())
                            && !model_service
                                .as_ref()
                                .is_some_and(|service| named.configured_service(&[service]).is_some())
                    });
                    // A test server a worker started on loopback, or a reset or
                    // timeout that names nothing, is a code or test failure
                    // that merely reads like a transport one. It is not held:
                    // an agent takes it with every verb available.
                    let generic = !matches!(
                        failure.class,
                        FailureClass::RemoteExecution
                            | FailureClass::ServiceUnavailable
                            | FailureClass::GitHub
                            | FailureClass::ModelApi
                    );
                    if !failure.ambiguous_endpoint && (local_endpoint || (generic && endpoint.is_none())) {
                        cleared.insert(candidate.work_item_id);
                        continue;
                    }
                    let custom_auth = remote.as_ref().is_some_and(|remote| remote.custom_auth);
                    let probe_options = remote
                        .as_ref()
                        .filter(|_| {
                            endpoint
                                .as_ref()
                                .is_some_and(|endpoint| endpoint.configured_service(&services).is_some())
                        })
                        .map(|remote| {
                            let matches = |service: &Option<Endpoint>| {
                                endpoint
                                    .as_ref()
                                    .zip(service.as_ref())
                                    .is_some_and(|(endpoint, service)| {
                                        endpoint.configured_service(&[service]).is_some()
                                    })
                            };
                            let for_cache = matches(&remote.cache) && (about_cache || !matches(&remote.executor));
                            ProbeOptions {
                                instance_name: remote.instance_name.clone(),
                                headers: if for_cache {
                                    &remote.cache_headers
                                } else {
                                    &remote.executor_headers
                                }
                                .iter()
                                .map(|(name, value)| (name.to_owned(), value.to_owned()))
                                .collect(),
                            }
                        })
                        .unwrap_or_default();
                    let custom_tls = remote.as_ref().is_some_and(|remote| remote.custom_tls)
                        && endpoint
                            .as_ref()
                            .is_some_and(|endpoint| endpoint.scheme == Scheme::Grpcs);
                    suspects.push(
                        Suspect::builder()
                            .work_item_id(candidate.work_item_id)
                            .evidence(evidence)
                            .failure(failure)
                            .maybe_endpoint(endpoint)
                            .local_endpoint(local_endpoint)
                            .scheme_inferred(scheme_inferred)
                            .custom_tls(custom_tls)
                            .custom_auth(custom_auth)
                            .probe_options(probe_options)
                            .build(),
                    );
                }
                None => {
                    cleared.insert(candidate.work_item_id);
                }
            }
        }
        (cleared, suspects)
    }

    /// Where a model-API failure that names no host was talking: the API of
    /// the driver that ran the failed work. `None` for a driver whose API is
    /// not known, which leaves the failure unverified.
    fn model_api_endpoint(&self, driver: Option<&str>) -> Option<Endpoint> {
        Endpoint::parse(self.config.model_api_urls.get(driver?)?)
    }

    /// Put the probe of every endpoint in the book: the stored one while it is
    /// fresh, a new one when this pass still has room, and otherwise nothing.
    /// A stale stored result is not evidence of current conditions, so it is
    /// never put in the book. The fresh probes run concurrently, so a degraded
    /// network costs one probe's worst case rather than their sum.
    async fn shared_probes(
        &self,
        work_db: &Arc<WorkDb>,
        endpoints: Vec<(&str, &Endpoint, &ProbeOptions)>,
        now: i64,
        book: &mut ProbeBook,
        fresh_probes: &mut usize,
    ) {
        // A failed transport is not an endpoint observation, but still needs
        // a shared cadence so many items cannot flood an unavailable spoke.
        let unavailable = {
            let mut unavailable = self.unavailable.lock().expect("network probe attempts");
            unavailable
                .retain(|_, (at, _)| now.saturating_sub(*at) < self.config.cadence.min_interval.as_secs() as i64);
            unavailable.clone()
        };
        let mut to_probe: Vec<(String, Endpoint, ProbeOptions)> = Vec::new();
        for (host, endpoint, options) in endpoints {
            let key = (host.to_owned(), probe_key(endpoint, options));
            if book.contains_key(&key) {
                continue;
            }
            if host == boss_protocol::LOCAL_HOST_ID
                && let Some(skipped) = boss_engine_network_verification::github_pause_probe(endpoint)
            {
                book.insert(key, Some(skipped));
                continue;
            }
            let db = work_db.clone();
            let lookup_key = key.clone();
            let stored = match tokio::task::spawn_blocking(move || {
                db.network_probe_result(&lookup_key.0, &lookup_key.1)
            })
            .await
            {
                Ok(Ok(stored)) => stored,
                error => {
                    tracing::warn!(?error, endpoint = ?key, "network gate: could not read the stored probe");
                    None
                }
            };
            let fresh = stored.and_then(|stored| {
                let probe = serde_json::from_str::<EndpointProbe>(&stored.evidence_json).ok()?;
                // A paused skip records no network observation. Defensively
                // ignore stored skips when checking the cadence.
                if probe.is_skipped() {
                    return None;
                }
                // The first failure waits the minimum interval; each one after it doubles.
                let interval = self
                    .config
                    .cadence
                    .interval(stored.consecutive_failures.saturating_sub(1));
                let age = now.saturating_sub(stored.probed_at);
                (age < i64::try_from(interval.as_secs()).unwrap_or(i64::MAX)).then_some(probe)
            });
            if let Some(probe) = fresh {
                book.insert(key, Some(probe));
            } else if unavailable.contains_key(&key) || *fresh_probes >= self.config.max_probes_per_pass {
                book.insert(key, None);
            } else {
                *fresh_probes += 1;
                // Reserve the key so a duplicate in this call is not probed twice.
                book.insert(key, None);
                to_probe.push((host.to_owned(), endpoint.clone(), options.clone()));
            }
        }

        let mut probes = tokio::task::JoinSet::new();
        let mut remote: HashMap<String, Vec<(Endpoint, ProbeOptions)>> = HashMap::new();
        for (host, endpoint, options) in to_probe {
            if host != boss_protocol::LOCAL_HOST_ID {
                remote.entry(host).or_default().push((endpoint, options));
                continue;
            }
            let prober = self.prober.clone();
            probes.spawn(async move {
                let probe = prober.probe_with(&endpoint, &options).await;
                vec![((host, probe_key(&endpoint, &options)), Ok(probe))]
            });
        }
        for (host, batch) in remote {
            // The wire contract caps each command at eight endpoints.
            for chunk in batch.chunks(8) {
                let chunk = chunk.to_vec();
                let host = host.clone();
                let host_probe = self.host_probe.clone();
                probes.spawn(async move {
                    let endpoints: Vec<Endpoint> = chunk.iter().map(|(endpoint, _)| endpoint.clone()).collect();
                    let received = tokio::time::timeout(
                        std::time::Duration::from_secs(35),
                        host_probe(host.clone(), endpoints.clone()),
                    )
                    .await
                    .unwrap_or(Err(HostProbeFailure::Unavailable));
                    chunk
                        .into_iter()
                        .map(|(endpoint, options)| {
                            let fingerprint = probe_key(&endpoint, &options);
                            let key = endpoint.key();
                            let probe = received.as_ref().map_err(Clone::clone).and_then(|received| {
                                received
                                    .iter()
                                    .find(|probe| probe.endpoint == key)
                                    .cloned()
                                    .ok_or_else(|| HostProbeFailure::Invalid("missing endpoint evidence".into()))
                            });
                            ((host.clone(), fingerprint), probe)
                        })
                        .collect()
                });
            }
        }
        while let Some(joined) = probes.join_next().await {
            let Ok(results) = joined else {
                tracing::warn!("network gate: a probe task did not finish");
                continue;
            };
            for (key, probe) in results {
                let probe = match probe {
                    Ok(probe) => probe,
                    Err(reason) => {
                        self.unavailable
                            .lock()
                            .expect("network probe attempts")
                            .insert(key, (now, reason));
                        continue;
                    }
                };
                tracing::info!(endpoint = ?key, reachable = probe.reachable(), summary = %probe.summary(), "network gate: probed");
                if probe.is_skipped() {
                    // A pause skipped the probe: it is neither network-up
                    // nor network-down evidence, so leave no stored probe
                    // for a later pass to mistake for a failed endpoint.
                    book.insert(key, Some(probe));
                    continue;
                }
                let db = work_db.clone();
                let record_key = key.clone();
                let reachable = probe.reachable();
                let evidence_json = serde_json::to_string(&probe).unwrap_or_default();
                match tokio::task::spawn_blocking(move || {
                    db.record_network_probe(&record_key.0, &record_key.1, reachable, &evidence_json, now)
                })
                .await
                {
                    Ok(Ok(_)) => {}
                    error => tracing::warn!(?error, endpoint = ?key, "network gate: could not store the probe"),
                }
                book.insert(key, Some(probe));
            }
        }
    }
}

/// The database half of a pass: decide and act for every suspect.
#[derive(bon::Builder)]
struct Apply {
    work_db: Arc<WorkDb>,
    pr_checker: Arc<dyn PrStateChecker>,
    retry: RetryPolicy,
    references: Vec<Endpoint>,
    book: ProbeBook,
    #[builder(default)]
    unavailable: HashMap<(String, String), String>,
    now: i64,
}

impl Apply {
    fn run(self, cleared: HashSet<String>, suspects: Vec<Suspect>) -> NetworkGateOutcome {
        let mut outcome = NetworkGateOutcome {
            cleared,
            ..Default::default()
        };
        let active: HashSet<String> = suspects.iter().map(|s| s.work_item_id.clone()).collect();
        for suspect in &suspects {
            if let Err(error) = self.act(suspect, &mut outcome) {
                outcome.failed += 1;
                tracing::warn!(
                    work_item_id = %suspect.work_item_id,
                    ?error,
                    "network gate: could not act on an item; it is held and retried on the next pass",
                );
            }
        }
        if let Err(error) = self.work_db.settle_network_items(&active) {
            tracing::warn!(?error, "network gate: could not settle the items that left this pass");
        }
        outcome.signals = self.work_db.progression_network_signals().unwrap_or_else(|error| {
            tracing::warn!(?error, "network gate: could not read the raised signals");
            Vec::new()
        });
        outcome
    }

    fn observation(&self, suspect: &Suspect, evidence: String) -> NetworkObservation {
        NetworkObservation::builder()
            .work_item_id(&suspect.work_item_id)
            .execution_id(&suspect.evidence.execution_id)
            .host_id(&suspect.evidence.host_id)
            .endpoint(suspect.endpoint.as_ref().map(Endpoint::key).unwrap_or_default())
            .failure_class(suspect.failure.class.as_str())
            .failure_excerpt(&suspect.failure.excerpt)
            .evidence(evidence)
            .now(self.now)
            .build()
    }

    fn act(&self, suspect: &Suspect, outcome: &mut NetworkGateOutcome) -> anyhow::Result<()> {
        let item = suspect.work_item_id.as_str();
        if let Some(endpoint) = suspect.endpoint.as_ref().filter(|_| suspect.local_endpoint) {
            let evidence = format!(
                "Not probed: the failure names `{endpoint}`, an address on the machine the work ran on. A service \
                 the work started itself says nothing about the network, and nothing probed from the engine can \
                 confirm or rule out an outage.",
            );
            self.work_db
                .hold_for_network(&self.observation(suspect, evidence), NetworkVerdict::Unverified)?;
            outcome.cleared.insert(item.to_owned());
            return Ok(());
        }

        if let Some(endpoint) = suspect.endpoint.as_ref().filter(|_| suspect.custom_tls) {
            let evidence = format!(
                "Not probed: the build reached `{endpoint}` with TLS settings of its own (a private CA or a client \
                 certificate), which a probe from the engine does not reproduce. A failed TLS exchange from here \
                 would not show the service is down, so nothing confirms or rules out an outage.",
            );
            self.work_db
                .hold_for_network(&self.observation(suspect, evidence), NetworkVerdict::Unverified)?;
            outcome.cleared.insert(item.to_owned());
            return Ok(());
        }

        if let Some(endpoint) = suspect.endpoint.as_ref().filter(|_| suspect.custom_auth) {
            let evidence = format!(
                "Not probed: the build reached `{endpoint}` with credentials of its own (a credential helper or \
                 Google credentials), which a probe from the engine does not reproduce. A request rejected from \
                 here would not show the service is down, so nothing confirms or rules out an outage.",
            );
            self.work_db
                .hold_for_network(&self.observation(suspect, evidence), NetworkVerdict::Unverified)?;
            outcome.cleared.insert(item.to_owned());
            return Ok(());
        }

        // One bounded transport attempt is sufficient: absence of host evidence
        // must not prevent an agent from investigating an unreachable/old spoke.
        if let Some(reason) = self
            .unavailable
            .iter()
            .find_map(|((host, _), reason)| (host == &suspect.evidence.host_id).then_some(reason))
        {
            self.work_db
                .hold_for_network(&self.observation(suspect, reason.clone()), NetworkVerdict::Unverified)?;
            outcome.cleared.insert(item.to_owned());
            return Ok(());
        }

        let endpoint_probe = match &suspect.endpoint {
            Some(endpoint) => match self
                .book
                .get(&(
                    suspect.evidence.host_id.clone(),
                    probe_key(endpoint, &suspect.probe_options),
                ))
                .cloned()
                .flatten()
            {
                Some(probe) if probe.is_skipped() => {
                    // The pause skipped this endpoint's probe. It is not a
                    // failed observation, so hold without deciding.
                    outcome.held += 1;
                    return Ok(());
                }
                Some(probe) => Some(probe),
                // No room to probe this endpoint in this pass: hold the item
                // as it is and look again on the next one.
                None => {
                    outcome.held += 1;
                    return Ok(());
                }
            },
            None => None,
        };
        let endpoint_host = suspect.endpoint.as_ref().map(|endpoint| endpoint.host.as_str());
        let applicable: Vec<&Endpoint> = self
            .references
            .iter()
            .filter(|reference| Some(reference.host.as_str()) != endpoint_host)
            .collect();
        let general = GeneralReachability {
            references: applicable
                .iter()
                .filter_map(|reference| {
                    self.book
                        .get(&(
                            suspect.evidence.host_id.clone(),
                            probe_key(reference, &ProbeOptions::default()),
                        ))
                        .cloned()
                        .flatten()
                })
                .filter(|probe| !probe.is_skipped())
                .collect(),
        };
        // An endpoint that answers is transient whatever else is going on.
        // Anything else is decided by general reachability, so that has to
        // have been probed first.
        if !endpoint_probe.as_ref().is_some_and(EndpointProbe::reachable) {
            if applicable.is_empty() {
                // No independent reference is configured: an outage cannot be
                // told from this host's network, and nothing shows the failure
                // has passed. Claim neither.
                let evidence = format!(
                    "{}\nNo independent reference endpoint is configured, so general reachability could not be \
                     checked. Nothing confirms an outage, a degraded network, or that the failure has passed.",
                    endpoint_probe.as_ref().map_or_else(
                        || "The failure named no endpoint and none is configured for it, so no endpoint was checked."
                            .to_owned(),
                        EndpointProbe::summary
                    ),
                );
                self.work_db
                    .hold_for_network(&self.observation(suspect, evidence), NetworkVerdict::Unverified)?;
                outcome.cleared.insert(item.to_owned());
                return Ok(());
            }
            // One healthy reference shows the host's network works. Calling
            // it degraded needs every reference to have been probed and found
            // wanting. Short of either, this pass had no room for the probes:
            // hold the item as it is and look again on the next one.
            let healthy = !general.references.is_empty() && general.reachable();
            if !healthy && general.references.len() < applicable.len() {
                outcome.held += 1;
                return Ok(());
            }
        }
        let decided = decide(endpoint_probe.as_ref(), suspect.failure.class, &general);
        // A successful TCP connection cannot establish a service outage when
        // the protocol was guessed or the original host's TLS settings are
        // unknown: the request may fail because the probe is configured differently.
        let uncertain_configuration = decided == Verdict::EndpointOutage
            && (suspect.scheme_inferred
                || (suspect.evidence.host_id != boss_protocol::LOCAL_HOST_ID
                    && suspect
                        .endpoint
                        .as_ref()
                        .is_some_and(|e| e.scheme == boss_engine_network_verification::Scheme::Grpcs)))
            && endpoint_probe.as_ref().is_some_and(|probe| probe.connect_successes > 0);
        let verdict = if uncertain_configuration {
            Verdict::Unverified
        } else {
            decided
        };
        let mut evidence = self.evidence(&suspect.evidence.host_id, verdict, endpoint_probe.as_ref(), &general);
        if uncertain_configuration {
            evidence.push_str(
                "\nA connection succeeded, but the request failed with an inferred protocol or without the original \
                 remote host TLS configuration. Protocol or TLS configuration equivalence is unknown, so this is not called an outage.",
            );
        }
        let observation = self.observation(suspect, evidence);

        match verdict {
            Verdict::Transient => {
                let retry = self.retry;
                let delay_after = move |used: u32| i64::try_from(retry.delay_after(used).as_secs()).unwrap_or(i64::MAX);
                match self.work_db.retry_transient_network_failure(
                    &observation,
                    retry.budget,
                    &delay_after,
                    self.pr_checker.as_ref(),
                )? {
                    NetworkRetryOutcome::Retried {
                        execution_id,
                        attempt,
                        budget,
                    } => {
                        outcome.retried += 1;
                        tracing::info!(
                            work_item_id = %item,
                            %execution_id,
                            attempt,
                            budget,
                            endpoint = %observation.endpoint,
                            "network gate: the failure has passed; restarted the item",
                        );
                    }
                    NetworkRetryOutcome::Waiting { until_epoch_s } => {
                        outcome.held += 1;
                        tracing::debug!(work_item_id = %item, until_epoch_s, "network gate: inside the retry backoff");
                    }
                    NetworkRetryOutcome::BudgetExhausted { retries_used } => {
                        let question = self.work_db.escalate_network_failure(&observation, retries_used)?;
                        outcome.attentions.extend(question.attentions);
                        outcome.asked += 1;
                        tracing::info!(
                            work_item_id = %item,
                            question_id = %question.question_id,
                            retries_used,
                            "network gate: the retry budget is spent; asked the owner instead of retrying again",
                        );
                    }
                    NetworkRetryOutcome::NotRestartable { reason } => {
                        outcome.cleared.insert(item.to_owned());
                        tracing::info!(
                            work_item_id = %item,
                            %reason,
                            "network gate: the failure has passed but the engine may not restart the item; \
                             leaving it to a progression agent",
                        );
                    }
                }
            }
            Verdict::Unverified => {
                // Nothing shows the failure has passed or that anything is
                // down. An agent takes it with the repair and restart verbs
                // refused, and asks the owner.
                self.work_db
                    .hold_for_network(&observation, NetworkVerdict::Unverified)?;
                outcome.cleared.insert(item.to_owned());
            }
            Verdict::HostNetworkDegraded => {
                self.work_db
                    .hold_for_network(&observation, NetworkVerdict::HostNetworkDegraded)?;
                outcome.held += 1;
            }
            Verdict::EndpointOutage => {
                self.work_db
                    .hold_for_network(&observation, NetworkVerdict::EndpointOutage)?;
                outcome.held += 1;
            }
        }
        Ok(())
    }

    /// The probe results in words, recorded beside the decision.
    fn evidence(
        &self,
        host: &str,
        verdict: Verdict,
        endpoint: Option<&EndpointProbe>,
        general: &GeneralReachability,
    ) -> String {
        let checked = boss_engine_utils::iso8601::format_epoch_iso8601(self.now);
        let endpoint = match endpoint {
            Some(probe) if verdict == Verdict::Unverified && probe.reachable() => format!(
                "{}\nThat shows the endpoint answers, but not that what failed would now succeed.",
                probe.summary()
            ),
            Some(probe) => probe.summary(),
            None => "The failure named no endpoint and none could be determined for it, so no endpoint was checked; \
                     only general reachability was. That shows nothing about the service that failed."
                .to_owned(),
        };
        let general = if general.references.is_empty() {
            "General reachability was not checked: the endpoint itself answered.".to_owned()
        } else {
            format!(
                "General reachability is {}:\n{}",
                if general.reachable() { "healthy" } else { "degraded" },
                general.summary()
            )
        };
        format!(
            "Checked {checked} from host `{host}`; verdict `{verdict}`.\n{endpoint}\n{general}",
            verdict = verdict.as_str(),
        )
    }
}

fn items_phrase(count: usize) -> String {
    match count {
        1 => "1 stuck item is".to_owned(),
        n => format!("{n} stuck items are"),
    }
}

/// Render a raised signal as the engine-health issue the app banner and
/// `bossctl` show. One issue per signal: a degraded host, or an unreachable
/// endpoint, with the number of items held behind it.
pub fn network_signal_health_issue(signal: &NetworkSignal, now_epoch_secs: i64) -> EngineHealthIssue {
    let items = items_phrase(signal.waiting_items);
    let since = boss_engine_utils::iso8601::format_paused_since_phrase(signal.since_epoch_s, now_epoch_secs);
    let since = if since.is_empty() { "just now".to_owned() } else { since };
    let host = if signal.host_id == boss_protocol::LOCAL_HOST_ID {
        "this machine".to_owned()
    } else {
        format!("host `{}`", signal.host_id)
    };
    match signal.kind {
        NetworkSignalKind::HostNetworkDegraded => EngineHealthIssue {
            kind: NETWORK_DEGRADED_ISSUE_KIND.to_owned(),
            severity: "warning".to_owned(),
            title: format!("The network on {host} is degraded: {items} held until it recovers"),
            body: format!(
                "Work failed with a network error, and when Boss checked from {host} it could not reach the \
                 failing service or anything else (first seen {since}). That points at the network {host} is on, \
                 not at the service or the work.\n\n\
                 Latest check:\n{evidence}\n\n\
                 Nothing is retried and no repair work is filed while this lasts. Boss re-checks on a backoff \
                 and restarts the held items when a check passes. This notice clears itself.",
                evidence = signal.evidence,
            ),
        },
        NetworkSignalKind::EndpointOutage => EngineHealthIssue {
            kind: INFRASTRUCTURE_OUTAGE_ISSUE_KIND.to_owned(),
            severity: "error".to_owned(),
            title: format!("{} is unreachable: {items} held until it answers", signal.endpoint),
            body: format!(
                "Work failed with a network error naming {endpoint}, and when Boss checked from {host} that \
                 endpoint did not answer while the rest of the network did (first seen {since}). The service is \
                 down, or the address configured for it is wrong.\n\n\
                 Latest check:\n{evidence}\n\n\
                 This is raised once for the endpoint, whatever number of items is waiting on it; no repair work \
                 is filed per item and nothing is retried. Boss re-checks on a backoff and restarts the held \
                 items when the endpoint answers. This notice clears itself.",
                endpoint = signal.endpoint,
                evidence = signal.evidence,
            ),
        },
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use boss_engine_network_verification::Stage;
    use boss_protocol::{CreateExecutionInput, ExecutionKind, ExecutionStatus, WorkItem};

    use super::*;
    use boss_work_db::test_support::{create_test_chore_manual, create_test_product, open_db};
    use boss_work_db::{FakePrStateChecker, PrOpenState};

    const HUB: &str = "grpc://hub.example.net:8980";
    const ERROR: &str = "bazel test //... exited 34\nERROR: Failed to query remote execution capabilities: \
                         connection timed out after 30000 ms";
    const NOW: i64 = 2_000_000;

    /// Answers each probe from a table of which endpoints are up, and counts
    /// every probe it is asked for. Clones share one table and one count, so
    /// a test keeps a handle on the prober it gave the gate.
    #[derive(Default, Clone)]
    struct FakeProber {
        batches: Arc<Mutex<Vec<usize>>>,
        down: Arc<Mutex<HashSet<String>>>,
        probes: Arc<Mutex<Vec<String>>>,
        calls: Arc<AtomicUsize>,
        in_flight: Arc<AtomicUsize>,
        max_in_flight: Arc<AtomicUsize>,
        /// Endpoints that accept connections but answer no request.
        connect_only: Arc<Mutex<HashSet<String>>>,
        /// Endpoints whose service rejects the probe for want of credentials.
        rejecting: Arc<Mutex<HashSet<String>>>,
        /// Endpoints that accept connections but fail the request.
        request_failing: Arc<Mutex<HashSet<String>>>,
        /// The options each endpoint was probed with, in order.
        options: Arc<Mutex<Vec<(String, ProbeOptions)>>>,
        request_options_failing: Arc<Mutex<HashSet<String>>>,
        /// Endpoints whose probe is skipped because GitHub traffic is paused.
        skipped: Arc<Mutex<HashSet<String>>>,
    }

    impl FakeProber {
        fn options_for(&self, endpoint: &str) -> Vec<ProbeOptions> {
            let options = self.options.lock().unwrap();
            options
                .iter()
                .filter(|(key, _)| key == endpoint)
                .map(|(_, options)| options.clone())
                .collect()
        }

        fn set_down(&self, endpoints: &[&str]) {
            *self.down.lock().unwrap() = endpoints.iter().map(|e| (*e).to_owned()).collect();
        }

        fn set_connect_only(&self, endpoints: &[&str]) {
            *self.connect_only.lock().unwrap() = endpoints.iter().map(|e| (*e).to_owned()).collect();
        }

        fn set_request_failing(&self, endpoints: &[&str]) {
            *self.request_failing.lock().unwrap() = endpoints.iter().map(|e| (*e).to_owned()).collect();
        }

        fn set_rejecting(&self, endpoints: &[&str]) {
            *self.rejecting.lock().unwrap() = endpoints.iter().map(|e| (*e).to_owned()).collect();
        }

        fn set_skipped(&self, endpoints: &[&str]) {
            *self.skipped.lock().unwrap() = endpoints.iter().map(|e| (*e).to_owned()).collect();
        }

        fn max_in_flight(&self) -> usize {
            self.max_in_flight.load(Ordering::SeqCst)
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }

        fn probed(&self, endpoint: &str) -> usize {
            self.probes.lock().unwrap().iter().filter(|e| *e == endpoint).count()
        }
    }

    impl Prober for FakeProber {
        async fn probe_with(&self, endpoint: &Endpoint, options: &ProbeOptions) -> EndpointProbe {
            self.options.lock().unwrap().push((endpoint.key(), options.clone()));
            let mut probe = self.probe(endpoint).await;
            if self
                .request_options_failing
                .lock()
                .unwrap()
                .contains(&probe_key(endpoint, options))
            {
                probe.operation = Some(Stage::failed(1, "instance unavailable"));
            }
            probe
        }

        async fn probe(&self, endpoint: &Endpoint) -> EndpointProbe {
            let key = endpoint.key();
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.probes.lock().unwrap().push(key.clone());
            let up = !self.down.lock().unwrap().contains(&key);
            let connect_only = self.connect_only.lock().unwrap().contains(&key);
            let rejecting = self.rejecting.lock().unwrap().contains(&key);
            let request_failing = self.request_failing.lock().unwrap().contains(&key);
            let now_in_flight = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_in_flight.fetch_max(now_in_flight, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(30)).await;
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            if self.skipped.lock().unwrap().contains(&key) {
                return EndpointProbe {
                    endpoint: key,
                    resolve: Stage::failed(0, boss_engine_network_verification::GITHUB_PAUSE_SKIP_DETAIL),
                    connect_attempts: 0,
                    connect_successes: 0,
                    connect_millis: None,
                    connect_error: None,
                    operation: None,
                };
            }
            let has_request = !matches!(endpoint.scheme, Scheme::Tcp | Scheme::Host) && !connect_only;
            EndpointProbe {
                endpoint: key,
                resolve: Stage::ok(2, "1 address"),
                connect_attempts: 3,
                connect_successes: if up { 3 } else { 0 },
                connect_millis: up.then_some(785),
                connect_error: (!up).then(|| "timed out after 5000 ms".to_owned()),
                operation: (up && has_request).then(|| {
                    if request_failing {
                        Stage::failed(40, "gRPC connection failed: handshake did not complete")
                    } else if rejecting {
                        Stage::inconclusive(40, "rejected with gRPC status Unauthenticated")
                    } else {
                        Stage::ok(40, "answered")
                    }
                }),
            }
        }
    }

    struct Fx {
        _dir: tempfile::TempDir,
        db: Arc<WorkDb>,
        product: String,
        prober: FakeProber,
        gate: NetworkGate<FakeProber>,
    }

    fn references() -> Vec<Endpoint> {
        vec![
            Endpoint::new(Scheme::Https, "api.github.com", 443).unwrap(),
            Endpoint::new(Scheme::Https, "one.one.one.one", 443).unwrap(),
        ]
    }

    const REFERENCES: [&str; 2] = ["https://api.github.com:443", "https://one.one.one.one:443"];

    fn fx() -> Fx {
        fx_with(NetworkGateConfig {
            retry: RetryPolicy {
                budget: 2,
                base_backoff: Duration::from_secs(600),
                max_backoff: Duration::from_secs(3600),
            },
            cadence: ProbeCadence {
                min_interval: Duration::from_secs(120),
                max_interval: Duration::from_secs(1800),
            },
            references: references(),
            max_probes_per_pass: 8,
            model_api_urls: boss_engine_driver::DriverRegistry::shared()
                .slugs()
                .filter_map(|slug| {
                    let driver = boss_engine_driver::DriverRegistry::shared().get(slug)?;
                    let url = driver.model_api_base_url(&|_| None)?;
                    Some((slug.to_owned(), url))
                })
                .collect(),
        })
    }

    fn fx_with(config: NetworkGateConfig) -> Fx {
        fx_with_source(
            config,
            Arc::new(|_, _| {
                Some(BazelRemoteEndpoints {
                    executor: Endpoint::parse(HUB),
                    ..BazelRemoteEndpoints::default()
                })
            }),
        )
    }

    fn fx_with_source(config: NetworkGateConfig, remote_endpoints: RemoteEndpointSource) -> Fx {
        let (dir, db) = open_db();
        let product = create_test_product(&db).id;
        let prober = FakeProber::default();
        let gate = NetworkGate::new(
            prober.clone(),
            Arc::new(FakePrStateChecker::always(PrOpenState::Open)),
            config,
            remote_endpoints,
        );
        Fx {
            _dir: dir,
            db: Arc::new(db),
            product,
            prober,
            gate,
        }
    }

    impl Fx {
        fn sql(&self, sql: &str, params: impl rusqlite::Params) {
            self.db.connect().unwrap().execute(sql, params).unwrap();
        }

        /// A chore whose latest work run failed with `error` and that has sat
        /// `blocked: worker_failed` for three hours.
        fn failed(&self, name: &str, error: &str) -> String {
            let id = create_test_chore_manual(&self.db, &self.product, name).id;
            self.fail_again(&id, error);
            self.sql(
                "UPDATE task_status_audit SET changed_at = CAST(changed_at AS INTEGER) - 10800 WHERE work_item_id = ?1",
                [&id],
            );
            id
        }

        /// Fail the item's live work (or record a failed run) with `error`
        /// and put the item back in `blocked: worker_failed`, stuck long enough.
        fn fail_again(&self, id: &str, error: &str) {
            let live: Option<String> = self
                .db
                .connect()
                .unwrap()
                .query_row(
                    "SELECT id FROM work_executions WHERE work_item_id = ?1 AND kind <> 'progression'
                       AND status NOT IN ('completed', 'failed', 'abandoned', 'cancelled', 'orphaned')",
                    [id],
                    |row| row.get(0),
                )
                .ok();
            let execution = live.unwrap_or_else(|| {
                self.db
                    .create_execution(
                        CreateExecutionInput::builder()
                            .work_item_id(id)
                            .kind(ExecutionKind::ChoreImplementation)
                            .status(ExecutionStatus::Failed)
                            .build(),
                    )
                    .unwrap()
                    .id
            });
            self.sql(
                "UPDATE work_executions SET status = 'failed', last_error = ?2, finished_at = created_at WHERE id = ?1",
                rusqlite::params![execution, error],
            );
            self.sql(
                "UPDATE tasks SET status = 'blocked', blocked_reason = 'worker_failed',
                        progression_grace_waived_at = strftime('%s','now') WHERE id = ?1",
                [id],
            );
        }

        /// Start the progression agent the mint produced for `item`, the way
        /// the runner does, and return its execution id.
        fn start_progression(&self, mint: &boss_work_db::ProgressionMint, item: &str) -> String {
            assert_eq!(mint.minted.len(), 1, "an agent is minted for {item}");
            let run = mint.minted[0].1.id.clone();
            self.sql("UPDATE work_executions SET status = 'running' WHERE id = ?1", [&run]);
            self.db.capture_progression_neighbourhood(&run).unwrap();
            self.db
                .record_progression_episode(&run, "fp-1", "S7_worker_failed")
                .unwrap();
            run
        }

        /// Every repair verb and the blind restart are refused to `run`, for
        /// a network failure the engine has not verified as passed.
        fn assert_repair_and_blind_restart_refused(&self, run: &str, item: &str) {
            for (kind, payload) in [
                (
                    boss_protocol::ProposalKind::Precursor,
                    r#"{"name":"Restore remote execution connectivity","brief":"diagnose the endpoint"}"#,
                ),
                (
                    boss_protocol::ProposalKind::Revise,
                    r#"{"brief":"work around the outage"}"#,
                ),
                (boss_protocol::ProposalKind::Redispatch, "{}"),
            ] {
                let refusal = self
                    .db
                    .submit_progression_verb(
                        boss_work_db::SubmitWorkerProposalInput {
                            execution_id: run,
                            work_item_id: item,
                            kind,
                            payload_json: payload,
                            idempotency_key: kind.as_str(),
                        },
                        &FakePrStateChecker::always(PrOpenState::Open),
                    )
                    .unwrap()
                    .expect_err("the verb is refused");
                assert!(
                    refusal.message.contains("network or infrastructure error"),
                    "{kind}: {}",
                    refusal.message
                );
                assert!(
                    refusal.message.contains("could not verify"),
                    "{kind}: {}",
                    refusal.message
                );
            }
        }

        /// `revise` and `redispatch` are not refused for a network failure.
        fn assert_verbs_not_refused_as_network(&self, run: &str, item: &str) {
            for (kind, payload) in [
                (
                    boss_protocol::ProposalKind::Revise,
                    r#"{"brief":"fix the failing test"}"#,
                ),
                (boss_protocol::ProposalKind::Redispatch, "{}"),
            ] {
                let result = self
                    .db
                    .submit_progression_verb(
                        boss_work_db::SubmitWorkerProposalInput {
                            execution_id: run,
                            work_item_id: item,
                            kind,
                            payload_json: payload,
                            idempotency_key: kind.as_str(),
                        },
                        &FakePrStateChecker::always(PrOpenState::Open),
                    )
                    .unwrap();
                if let Err(refusal) = result {
                    assert!(
                        !refusal.message.contains("network or infrastructure error"),
                        "{kind}: {}",
                        refusal.message
                    );
                }
            }
        }

        /// A revision of an open PR whose CI is green, with its worker failed
        /// by `error`: stuck kind `S13_revision_chain`.
        fn failed_revision(&self, name: &str, error: &str) -> String {
            let parent = create_test_chore_manual(&self.db, &self.product, "Parent").id;
            self.sql(
                "UPDATE tasks SET status = 'in_review', ci_required_state = 'success' WHERE id = ?1",
                [&parent],
            );
            let revision = self.failed(name, error);
            self.sql(
                "UPDATE tasks SET kind = 'revision', parent_task_id = ?2 WHERE id = ?1",
                rusqlite::params![revision, parent],
            );
            revision
        }

        fn task(&self, id: &str) -> boss_protocol::Task {
            match self.db.get_work_item(id).unwrap() {
                WorkItem::Task(task) | WorkItem::Chore(task) => task,
                other => panic!("{id} is not a task: {other:?}"),
            }
        }

        fn live_work(&self, id: &str) -> usize {
            self.db
                .list_executions(Some(id))
                .unwrap()
                .into_iter()
                .filter(|e| e.kind != ExecutionKind::Progression && !e.status.is_terminal())
                .count()
        }

        fn progression_runs(&self, id: &str) -> usize {
            self.db
                .list_executions(Some(id))
                .unwrap()
                .into_iter()
                .filter(|e| e.kind == ExecutionKind::Progression)
                .count()
        }

        async fn gate(&self, now: i64) -> NetworkGateOutcome {
            self.gate.run(&self.db, now).await.unwrap()
        }

        /// A whole sweep pass: the gate, then the mint it clears.
        async fn pass(&self, now: i64) -> (NetworkGateOutcome, boss_work_db::ProgressionMint) {
            let gated = self.gate(now).await;
            let mint = self
                .db
                .mint_cleared_progression_executions(Some(&gated.cleared))
                .unwrap();
            (gated, mint)
        }
    }

    #[tokio::test]
    async fn loopback_aliases_preserve_executor_and_cache_probe_options() {
        for (kind, port, header) in [("executor", 8980, "x-exec"), ("cache", 8981, "x-cache")] {
            let fx = fx_with_source(
                NetworkGateConfig::default(),
                Arc::new(|_, _| {
                    Some(BazelRemoteEndpoints {
                        executor: Endpoint::parse("grpc://localhost:8980"),
                        cache: Endpoint::parse("grpc://localhost:8981"),
                        instance_name: "local-instance".into(),
                        executor_headers: boss_engine_network_verification::RemoteHeaders::from_pairs([(
                            "x-exec".into(),
                            "key".into(),
                        )]),
                        cache_headers: boss_engine_network_verification::RemoteHeaders::from_pairs([(
                            "x-cache".into(),
                            "key".into(),
                        )]),
                        ..BazelRemoteEndpoints::default()
                    })
                }),
            );
            fx.failed("Configured loopback service", &format!(
                "bazel test //... remote {kind} grpc://127.0.0.1:{port}: connection timed out; see https://app.buildbuddy.io/invocation/abc"
            ));
            fx.pass(NOW).await;
            let options = fx.prober.options_for(&format!("grpc://127.0.0.1:{port}"));
            assert_eq!(options.len(), 1);
            assert_eq!(options[0].instance_name, "local-instance");
            assert_eq!(options[0].headers, [(header.to_owned(), "key".to_owned())]);
        }
    }

    #[tokio::test]
    async fn outcome_one_a_failure_that_has_passed_is_retried_and_no_repair_work_or_agent_is_spent() {
        let fx = fx();
        let item = fx.failed("Flaky uplink", ERROR);

        let (gated, mint) = fx.pass(NOW).await;

        assert_eq!((gated.retried, gated.held, gated.asked), (1, 0, 0), "{gated:?}");
        assert!(gated.signals.is_empty(), "a transient failure raises nothing");
        assert_eq!(fx.live_work(&item), 1, "the item's own work was restarted");
        assert!(mint.minted.is_empty(), "no progression agent is spent on it");
        assert_eq!(fx.progression_runs(&item), 0);
        // The endpoint came from the host's Bazel configuration (the error
        // named none), it alone was probed, and the evidence is on the item.
        assert_eq!(fx.prober.probed(HUB), 1);
        assert_eq!(fx.prober.calls(), 1, "a reachable endpoint needs no reference probes");
        let record = fx.db.progression_network_record(&item).unwrap().unwrap();
        assert_eq!((record.verdict, record.retries_used), (NetworkVerdict::Transient, 1));
        assert_eq!(record.endpoint, HUB);
        for expected in ["verdict `transient`", "is reachable", "fastest 785 ms", "0% loss"] {
            assert!(record.evidence.contains(expected), "{expected}: {}", record.evidence);
        }
        assert!(fx.task(&item).description.contains("the failure has passed"));
        // Nothing was created for it: no chore, no revision.
        let created: i64 = fx
            .db
            .connect()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM tasks WHERE id <> ?1 AND created_via LIKE 'progression%'",
                [&item],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(created, 0);
    }

    #[tokio::test]
    async fn outcome_two_a_degraded_host_holds_every_item_behind_one_host_level_signal() {
        let fx = fx();
        fx.prober
            .set_down(&[HUB, "https://github.com:443", REFERENCES[0], REFERENCES[1]]);
        let hub_item = fx.failed("Needs the hub", ERROR);
        let github_item = fx.failed(
            "Needs GitHub",
            "fatal: unable to access 'https://github.com/acme/widget.git/': Could not resolve host: github.com",
        );

        let (gated, mint) = fx.pass(NOW).await;

        assert_eq!((gated.retried, gated.held), (0, 2), "{gated:?}");
        assert!(mint.minted.is_empty(), "held items reach no agent");
        for item in [&hub_item, &github_item] {
            assert_eq!(fx.live_work(item), 0, "nothing is retried while the host is degraded");
            assert_eq!(
                fx.db.progression_network_record(item).unwrap().unwrap().verdict,
                NetworkVerdict::HostNetworkDegraded
            );
        }
        // One signal for the host, not one per item or per endpoint.
        assert_eq!(gated.signals.len(), 1, "{:?}", gated.signals);
        let signal = &gated.signals[0];
        assert_eq!(
            (signal.kind, signal.waiting_items, signal.host_id.as_str()),
            (NetworkSignalKind::HostNetworkDegraded, 2, "local")
        );
        let issue = network_signal_health_issue(signal, NOW);
        assert_eq!(
            (issue.kind.as_str(), issue.severity.as_str()),
            (NETWORK_DEGRADED_ISSUE_KIND, "warning")
        );
        assert_eq!(
            issue.title,
            "The network on this machine is degraded: 2 stuck items are held until it recovers"
        );
        assert!(
            issue.body.contains("General reachability is degraded"),
            "{}",
            issue.body
        );
        assert!(issue.body.contains("no repair work is filed"), "{}", issue.body);

        // The network comes back: the next probe passes and both are restarted.
        fx.prober.set_down(&[]);
        let (recovered, _) = fx.pass(NOW + 3_600).await;
        assert_eq!((recovered.retried, recovered.held), (2, 0), "{recovered:?}");
        assert!(recovered.signals.is_empty(), "the signal clears itself");
    }

    #[tokio::test]
    async fn outcome_three_an_outage_is_raised_once_per_endpoint_across_many_items_and_shares_one_probe() {
        let fx = fx();
        fx.prober.set_down(&[HUB]);
        let items: Vec<String> = (0..5)
            .map(|n| fx.failed(&format!("Waiting on the hub {n}"), ERROR))
            .collect();
        let unrelated = fx.failed("Conflicted, not a network failure", "merge conflict in src/lib.rs");

        let (gated, mint) = fx.pass(NOW).await;

        assert_eq!((gated.retried, gated.held, gated.asked), (0, 5, 0), "{gated:?}");
        // Five items, one probe of the endpoint (plus the two references).
        assert_eq!(fx.prober.probed(HUB), 1, "the items share one probe");
        assert_eq!(fx.prober.calls(), 3);
        // Five items, one signal, carrying the evidence.
        assert_eq!(gated.signals.len(), 1, "{:?}", gated.signals);
        let signal = &gated.signals[0];
        assert_eq!(
            (signal.kind, signal.endpoint.as_str(), signal.waiting_items),
            (NetworkSignalKind::EndpointOutage, HUB, 5)
        );
        let issue = network_signal_health_issue(signal, NOW);
        assert_eq!(
            (issue.kind.as_str(), issue.severity.as_str()),
            (INFRASTRUCTURE_OUTAGE_ISSUE_KIND, "error")
        );
        assert_eq!(
            issue.title,
            format!("{HUB} is unreachable: 5 stuck items are held until it answers")
        );
        for expected in [
            "NOT reachable",
            "General reachability is healthy",
            "raised once for the endpoint",
        ] {
            assert!(issue.body.contains(expected), "{expected}: {}", issue.body);
        }
        // No repair chore per item, no retry, no agent for the held items;
        // the unrelated failure still gets its agent.
        let tasks: i64 = fx
            .db
            .connect()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM tasks", [], |row| row.get(0))
            .unwrap();
        assert_eq!(tasks, 6, "nothing was filed");
        for item in &items {
            assert_eq!(fx.live_work(item), 0);
            assert_eq!(fx.progression_runs(item), 0);
        }
        assert_eq!(mint.minted.len(), 1);
        assert_eq!(mint.minted[0].0.work_item_id, unrelated);

        // Inside the probe interval a second pass re-probes nothing and
        // raises nothing new.
        let (again, _) = fx.pass(NOW + 60).await;
        assert_eq!(fx.prober.calls(), 3, "the stored probe is reused");
        assert_eq!(again.signals.len(), 1);
        assert_eq!(again.signals[0].waiting_items, 5);
        assert_eq!(again.signals[0].since_epoch_s, NOW, "the same signal, not a new one");

        // The endpoint answers again: the held items are restarted and the
        // signal clears.
        fx.prober.set_down(&[]);
        let (recovered, _) = fx.pass(NOW + 600).await;
        assert_eq!(recovered.retried, 5, "{recovered:?}");
        assert!(recovered.signals.is_empty());
    }

    #[tokio::test]
    async fn a_failing_endpoint_is_reprobed_on_a_backoff_however_often_the_sweep_runs() {
        let fx = fx();
        fx.prober.set_down(&[HUB]);
        fx.failed("Waiting on the hub", ERROR);

        // Intervals after each failed probe: 120 s, 240 s, 480 s.
        let mut probes = Vec::new();
        for offset in [0, 60, 120, 180, 240, 300, 360, 420, 480, 840] {
            fx.gate(NOW + offset).await;
            probes.push((offset, fx.prober.probed(HUB)));
        }

        assert_eq!(
            probes,
            vec![
                (0, 1),
                (60, 1),
                (120, 2),
                (180, 2),
                (240, 2),
                (300, 2),
                (360, 3),
                (420, 3),
                (480, 3),
                (840, 4)
            ],
            "ten passes, four probes"
        );
    }

    #[tokio::test]
    async fn the_retry_budget_is_bounded_and_ends_in_one_question_with_the_evidence() {
        let fx = fx();
        let item = fx.failed("Keeps failing on a slow link", ERROR);

        // Retry 1 at once; retry 2 only after the backoff; then no third.
        assert_eq!(fx.pass(NOW).await.0.retried, 1);
        fx.fail_again(&item, ERROR);
        let early = fx.pass(NOW + 300).await.0;
        assert_eq!((early.retried, early.held), (0, 1), "inside the backoff: {early:?}");
        assert_eq!(fx.live_work(&item), 0);
        assert_eq!(fx.pass(NOW + 600).await.0.retried, 1);
        fx.fail_again(&item, ERROR);

        let (spent, mint) = fx.pass(NOW + 7_200).await;

        assert_eq!((spent.retried, spent.asked), (0, 1), "{spent:?}");
        assert_eq!(fx.live_work(&item), 0, "no third retry");
        assert!(
            mint.minted.is_empty() && mint.asked.is_empty(),
            "the gate asked; the ladder did not"
        );
        assert_eq!(
            fx.task(&item).blocked_reason.as_deref(),
            Some("awaiting_operator_answer")
        );
        let questions = fx.db.list_operator_questions(&item).unwrap();
        assert_eq!(questions.len(), 1);
        let explanation = &questions[0].question.explanation;
        for expected in [
            "Failed to query remote execution capabilities",
            "Automatic retries spent: 2",
            HUB,
            "is reachable",
            "fastest 785 ms",
        ] {
            assert!(explanation.contains(expected), "{expected}: {explanation}");
        }
        // The question is the hold: later passes neither retry nor ask again.
        let after = fx.pass(NOW + 20_000).await.0;
        assert_eq!((after.retried, after.asked, after.held), (0, 0, 0), "{after:?}");
        assert_eq!(fx.db.list_operator_questions(&item).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_generic_failure_that_names_no_endpoint_is_left_to_an_agent_with_every_verb_available() {
        let fx = fx_with(NetworkGateConfig {
            references: references(),
            ..NetworkGateConfig::default()
        });
        // Nothing in this text names an endpoint, and no class implies one:
        // it reads as a code or test failure, and nothing can verify it.
        let item = fx.failed("Unnamed timeout", "operation failed: connection timed out");

        let (gated, mint) = fx.pass(NOW).await;

        assert_eq!(fx.prober.calls(), 0, "nothing was probed");
        assert!(gated.signals.is_empty(), "{:?}", gated.signals);
        assert_eq!((gated.retried, gated.held), (0, 0), "{gated:?}");
        assert!(gated.cleared.contains(&item), "{gated:?}");
        assert!(
            fx.db.progression_network_record(&item).unwrap().is_none(),
            "no network record: the verbs stay available"
        );
        let run = fx.start_progression(&mint, &item);
        fx.assert_verbs_not_refused_as_network(&run, &item);
    }

    #[tokio::test]
    async fn a_model_api_failure_that_names_no_host_is_not_checked_against_the_public_api() {
        let fx = fx();
        let item = fx.failed(
            "Model API unreachable",
            "API Error: Can't reach the API server (ENOTFOUND)",
        );

        let (gated, _) = fx.pass(NOW).await;

        // Which API the worker used is unknown (a gateway override or another
        // provider), so a healthy public API proves nothing about it.
        assert_eq!(fx.prober.probed("https://api.anthropic.com:443"), 0);
        assert_eq!((gated.retried, gated.held), (0, 0), "{gated:?}");
        let record = fx.db.progression_network_record(&item).unwrap().unwrap();
        assert_eq!(record.verdict, NetworkVerdict::Unverified);
    }

    #[tokio::test]
    async fn a_down_model_gateway_is_an_outage_while_the_public_api_is_healthy() {
        let fx = fx();
        fx.prober.set_down(&["https://llm-gateway.corp.example:443"]);
        let item = fx.failed(
            "Gateway unreachable",
            "API Error: Can't reach the API server (ENOTFOUND llm-gateway.corp.example)",
        );

        let (gated, _) = fx.pass(NOW).await;

        assert_eq!(fx.prober.probed("https://api.anthropic.com:443"), 0);
        assert_eq!((gated.retried, gated.held), (0, 1), "{gated:?}");
        let record = fx.db.progression_network_record(&item).unwrap().unwrap();
        assert_eq!(record.endpoint, "https://llm-gateway.corp.example:443");
        assert_eq!(record.verdict, NetworkVerdict::EndpointOutage);
    }

    #[tokio::test]
    async fn a_named_bare_address_with_no_configured_executor_is_not_called_an_outage_on_a_guessed_protocol() {
        let fx = fx_with_source(NetworkGateConfig::default(), Arc::new(|_, _| None));
        fx.prober.set_request_failing(&["grpcs://rbe.example.com:1985"]);
        let item = fx.failed(
            "Named executor address",
            "ERROR: Failed to query remote execution capabilities: connection timed out: rbe.example.com/203.0.113.7:1985",
        );

        let (gated, _) = fx.pass(NOW).await;

        assert_eq!(
            fx.prober.probed("grpcs://rbe.example.com:1985"),
            1,
            "Bazel's default scheme"
        );
        assert!(gated.signals.is_empty(), "{:?}", gated.signals);
        assert_eq!((gated.retried, gated.held), (0, 0), "{gated:?}");
        let record = fx.db.progression_network_record(&item).unwrap().unwrap();
        assert_eq!(record.verdict, NetworkVerdict::Unverified);
        assert!(record.evidence.contains("inferred"), "{}", record.evidence);
    }

    fn endpoints_from_files(files: &[(&str, &str)], failure_text: &str) -> Option<(Option<String>, Option<String>)> {
        let dir = tempfile::tempdir().unwrap();
        let roots: Vec<String> = files
            .iter()
            .map(|(name, contents)| {
                let path = dir.path().join(name);
                std::fs::write(&path, contents).unwrap();
                path.to_string_lossy().into_owned()
            })
            .collect();
        configured_remote_endpoints(&roots, &dir.path().to_string_lossy(), failure_text)
            .map(|found| (found.executor.map(|e| e.key()), found.cache.map(|e| e.key())))
    }

    #[test]
    fn rc_files_are_lexed_with_the_shared_lexer() {
        let text = "bazel build //...";
        // A continued line is one line: the later executor overrides the earlier.
        let continued = "build --remote_executor=grpc://old.example.net:1\n\
                         build \\\n  --remote_executor=grpc://new.example.net:1\n";
        assert_eq!(
            endpoints_from_files(&[("a.bazelrc", continued)], text),
            Some((Some("grpc://new.example.net:1".to_owned()), None))
        );
        // Quoted values keep a `#` and spaces, and quotes around a value are removed.
        let quoted = "build --remote_executor=\"grpc://quoted.example.net:1\" --remote_header='a=b #c'\n";
        assert_eq!(
            endpoints_from_files(&[("a.bazelrc", quoted)], text),
            Some((Some("grpc://quoted.example.net:1".to_owned()), None))
        );
        // Syntax the lexer rejects leaves no answer rather than an approximation.
        for malformed in [
            "build --remote_header='unterminated\n",
            "build --remote_executor=grpc://a.example.net:1 \\\n",
        ] {
            assert_eq!(
                endpoints_from_files(&[("a.bazelrc", malformed)], text),
                None,
                "{malformed}"
            );
        }
    }

    #[tokio::test]
    async fn a_loopback_executor_from_the_build_configuration_is_probed_for_work_that_ran_here() {
        let fx = fx_with_source(
            NetworkGateConfig::default(),
            Arc::new(|_, _| {
                Some(BazelRemoteEndpoints {
                    executor: Endpoint::parse("grpc://localhost:8980"),
                    ..BazelRemoteEndpoints::default()
                })
            }),
        );
        let item = fx.failed("Local bazel-remote", ERROR);

        let (gated, _) = fx.pass(NOW).await;

        assert_eq!(fx.prober.probed("grpc://localhost:8980"), 1);
        assert_eq!(gated.retried, 1, "{gated:?}");
        assert!(fx.db.progression_network_record(&item).unwrap().is_some());
    }

    #[tokio::test]
    async fn a_bare_address_in_a_remote_execution_failure_is_asked_what_bazel_asks() {
        let fx = fx();
        let item = fx.failed(
            "Named executor address",
            "ERROR: Failed to query remote execution capabilities: connection timed out: hub.example.net/203.0.113.7:8980",
        );

        let (gated, _) = fx.pass(NOW).await;

        assert_eq!(
            fx.prober.probed("grpc://hub.example.net:8980"),
            1,
            "{:?}",
            fx.prober.probes.lock().unwrap()
        );
        assert_eq!(fx.prober.probed("tcp://hub.example.net:8980"), 0);
        assert_eq!(gated.retried, 1, "{gated:?}");
        assert!(fx.db.progression_network_record(&item).unwrap().is_some());
    }

    #[tokio::test]
    async fn an_address_that_matches_only_the_configured_host_or_only_its_port_is_not_the_configured_service() {
        for (named, probed) in [
            // The same host on another port, and another host on the same port.
            ("hub.example.net/203.0.113.7:443", "grpcs://hub.example.net:443"),
            ("other.example.net/203.0.113.8:8980", "grpcs://other.example.net:8980"),
        ] {
            let fx = fx();
            fx.prober.set_request_failing(&[probed]);
            let item = fx.failed(
                "Named address",
                &format!("ERROR: Failed to query remote execution capabilities: connection timed out: {named}"),
            );

            let (gated, _) = fx.pass(NOW).await;

            assert_eq!(fx.prober.probed(probed), 1, "{:?}", fx.prober.probes.lock().unwrap());
            assert!(gated.signals.is_empty(), "{named}: {:?}", gated.signals);
            let record = fx.db.progression_network_record(&item).unwrap().unwrap();
            assert_eq!(record.verdict, NetworkVerdict::Unverified, "{named}");
            assert!(record.evidence.contains("inferred"), "{named}: {}", record.evidence);
        }
    }

    #[tokio::test]
    async fn a_loopback_executor_that_the_error_prints_by_address_is_probed_as_the_configured_service() {
        let fx = fx_with_source(
            NetworkGateConfig::default(),
            Arc::new(|_, _| {
                Some(BazelRemoteEndpoints {
                    executor: Endpoint::parse("grpc://localhost:8980"),
                    ..BazelRemoteEndpoints::default()
                })
            }),
        );
        let item = fx.failed(
            "Local bazel-remote, named in the error",
            "bazel build //... exited 34\nERROR: Failed to query remote execution capabilities: Connection refused: \
             localhost/127.0.0.1:8980",
        );

        let (gated, _) = fx.pass(NOW).await;

        assert_eq!(
            fx.prober.probed("grpc://localhost:8980"),
            1,
            "{:?}",
            fx.prober.probes.lock().unwrap()
        );
        assert_eq!(gated.retried, 1, "{gated:?}");
        assert!(fx.db.progression_network_record(&item).unwrap().is_some());

        // A loopback address that matches no configured service stays the
        // work's own, and is not probed.
        let other = fx.failed(
            "Its own server",
            "bazel build //... exited 34\nERROR: Failed to query remote execution capabilities: Connection refused: \
             localhost/127.0.0.1:41234",
        );
        let before = fx.prober.calls();
        let (gated, _) = fx.pass(NOW + 10).await;
        assert_eq!(fx.prober.calls(), before, "{:?}", fx.prober.probes.lock().unwrap());
        assert_eq!((gated.retried, gated.held), (0, 0), "{gated:?}");
        assert!(gated.cleared.contains(&other));
        assert!(fx.db.progression_network_record(&other).unwrap().is_none());
    }

    #[tokio::test]
    async fn an_executor_with_tls_settings_a_probe_cannot_reproduce_is_never_called_an_outage() {
        let fx = fx_with_source(
            NetworkGateConfig::default(),
            Arc::new(|_, _| {
                Some(BazelRemoteEndpoints {
                    executor: Endpoint::parse("grpcs://hub.example.net:8443"),
                    custom_tls: true,
                    ..BazelRemoteEndpoints::default()
                })
            }),
        );
        fx.prober.set_down(&["grpcs://hub.example.net:8443"]);
        let item = fx.failed("Private-CA executor", ERROR);

        let (gated, mint) = fx.pass(NOW).await;

        assert_eq!(fx.prober.probed("grpcs://hub.example.net:8443"), 0);
        assert!(gated.signals.is_empty(), "{:?}", gated.signals);
        assert_eq!((gated.retried, gated.held), (0, 0), "{gated:?}");
        assert_eq!(mint.minted.len(), 1);
        let record = fx.db.progression_network_record(&item).unwrap().unwrap();
        assert_eq!(record.verdict, NetworkVerdict::Unverified);
        assert!(record.evidence.contains("TLS settings"), "{}", record.evidence);
    }

    #[tokio::test]
    async fn a_failure_with_no_command_line_is_not_checked_against_a_default_endpoint() {
        // The real source: the failure text shows no Bazel command, so which
        // config it ran under is unknown even though the default is healthy.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(".bazelrc"),
            "build --remote_executor=grpc://hub.example.net:8980\n",
        )
        .unwrap();
        let workspace = dir.path().to_string_lossy().into_owned();
        let roots = vec![dir.path().join(".bazelrc").to_string_lossy().into_owned()];
        let fx = fx_with_source(
            NetworkGateConfig::default(),
            Arc::new(move |_, text| configured_remote_endpoints(&roots, &workspace, text)),
        );
        let item = fx.failed(
            "No command shown",
            "ERROR: Failed to query remote execution capabilities: connection timed out after 30000 ms",
        );

        let (gated, _) = fx.pass(NOW).await;

        assert_eq!(fx.prober.probed(HUB), 0, "{:?}", fx.prober.probes.lock().unwrap());
        assert_eq!(gated.retried, 0, "{gated:?}");
        assert_eq!(
            fx.db.progression_network_record(&item).unwrap().unwrap().verdict,
            NetworkVerdict::Unverified
        );
    }

    #[tokio::test]
    async fn a_service_that_only_accepts_connections_is_not_shown_to_have_recovered() {
        let fx = fx();
        fx.prober.set_connect_only(&[HUB]);
        let item = fx.failed("Accepts and never answers", ERROR);

        let (gated, mint) = fx.pass(NOW).await;

        assert_eq!((gated.retried, gated.held), (0, 0), "{gated:?}");
        assert_eq!(mint.minted.len(), 1, "an agent takes it, refused the guesses");
        assert_eq!(fx.live_work(&item), 0, "nothing was restarted");
        let record = fx.db.progression_network_record(&item).unwrap().unwrap();
        assert_eq!(record.verdict, NetworkVerdict::Unverified);
        assert!(
            record.evidence.contains("not that what failed would now succeed"),
            "{}",
            record.evidence
        );
    }

    #[tokio::test]
    async fn a_service_that_rejects_the_probe_is_not_shown_to_have_recovered() {
        let fx = fx();
        fx.prober.set_rejecting(&[HUB]);
        let item = fx.failed("Credentials expired", ERROR);

        let (gated, _) = fx.pass(NOW).await;

        assert_eq!((gated.retried, gated.held), (0, 0), "{gated:?}");
        assert_eq!(fx.live_work(&item), 0);
        assert_eq!(
            fx.db.progression_network_record(&item).unwrap().unwrap().verdict,
            NetworkVerdict::Unverified
        );
    }

    #[tokio::test]
    async fn a_loopback_test_server_failure_is_neither_probed_nor_held_and_the_verbs_stay_available() {
        for error in [
            "connect ECONNREFUSED 127.0.0.1:41234",
            "io.grpc.StatusRuntimeException: UNAVAILABLE: io exception ... Connection refused: localhost/127.0.0.1:41234",
            "grpc._channel._InactiveRpcError ... StatusCode.UNAVAILABLE ... ipv4:127.0.0.1:50051: Failed to connect to remote host: Connection refused",
            "connect ECONNREFUSED http://localhost:3000 and 127.0.0.1:3000",
        ] {
            let fx = fx();
            let item = fx.failed("Its own test server", error);

            let (gated, mint) = fx.pass(NOW).await;

            assert_eq!(fx.prober.calls(), 0, "nothing probed from the engine can answer for it");
            assert!(gated.signals.is_empty(), "{:?}", gated.signals);
            assert_eq!((gated.retried, gated.held), (0, 0), "{gated:?}");
            assert!(gated.cleared.contains(&item), "{gated:?}");
            assert_eq!(mint.minted.len(), 1);
            assert!(
                fx.db.progression_network_record(&item).unwrap().is_none(),
                "a service the work started itself is a code failure, not a network one"
            );
            let run = fx.start_progression(&mint, &item);
            fx.assert_verbs_not_refused_as_network(&run, &item);
        }
    }

    #[tokio::test]
    async fn a_model_api_failure_from_a_claude_run_is_probed_at_the_anthropic_api_and_retried_when_it_answers() {
        let fx = fx();
        let item = fx.failed(
            "Model API unreachable",
            "API Error: Can't reach the API server (ENOTFOUND)",
        );
        fx.sql(
            "UPDATE work_executions SET driver = 'claude', model = 'claude-opus-4-7' WHERE work_item_id = ?1",
            [&item],
        );

        let (gated, _) = fx.pass(NOW).await;

        assert_eq!(fx.prober.probed("https://api.anthropic.com:443"), 1);
        assert_eq!(gated.retried, 1, "{gated:?}");
        let record = fx.db.progression_network_record(&item).unwrap().unwrap();
        assert_eq!(record.endpoint, "https://api.anthropic.com:443");
        assert_eq!(record.failure_class, "model_api");
    }

    #[tokio::test]
    async fn a_claude_model_api_outage_is_raised_and_a_base_url_override_is_the_endpoint_probed() {
        let fx = fx_with(NetworkGateConfig {
            references: references(),
            model_api_urls: HashMap::from([("claude".into(), "https://llm-gateway.corp.example".into())]),
            ..NetworkGateConfig::default()
        });
        fx.prober.set_down(&["https://llm-gateway.corp.example:443"]);
        let item = fx.failed("Gateway down", "API Error: Can't reach the API server (ENOTFOUND)");
        fx.sql(
            "UPDATE work_executions SET driver = 'claude', model = 'claude-opus-4-7' WHERE work_item_id = ?1",
            [&item],
        );

        let (gated, _) = fx.pass(NOW).await;

        assert_eq!(fx.prober.probed("https://api.anthropic.com:443"), 0);
        assert_eq!((gated.retried, gated.held), (0, 1), "{gated:?}");
        let record = fx.db.progression_network_record(&item).unwrap().unwrap();
        assert_eq!(record.endpoint, "https://llm-gateway.corp.example:443");
        assert_eq!(record.verdict, NetworkVerdict::EndpointOutage);
    }

    #[tokio::test]
    async fn a_failure_naming_the_configured_loopback_model_gateway_is_probed_not_cleared() {
        let fx = fx_with(NetworkGateConfig {
            references: references(),
            model_api_urls: HashMap::from([("claude".into(), "http://localhost:4000".into())]),
            ..NetworkGateConfig::default()
        });
        fx.prober.set_down(&["http://localhost:4000"]);
        let item = fx.failed(
            "Local gateway down",
            "API Error: Can't reach the API server (ECONNREFUSED http://localhost:4000)",
        );
        fx.sql(
            "UPDATE work_executions SET driver = 'claude', model = 'claude-opus-4-7' WHERE work_item_id = ?1",
            [&item],
        );

        let (gated, _) = fx.pass(NOW).await;

        assert_eq!(gated.retried + gated.held, 1, "{gated:?}");
        assert!(fx.db.progression_network_record(&item).unwrap().is_some());
    }

    #[tokio::test]
    async fn a_pull_request_link_beside_a_remote_execution_timeout_does_not_redirect_the_probe() {
        let fx = fx();
        let item = fx.failed(
            "Revision of the parent",
            "Revision for https://github.com/acme/repo/pull/12 failed\nbazel test //... exited 34\nERROR: Failed \
             to query remote execution capabilities: connection timed out after 30000 ms\nsee \
             https://app.buildbuddy.io/invocation/abc for the build",
        );

        let (gated, _) = fx.pass(NOW).await;

        assert_eq!(fx.prober.probed(HUB), 1, "the configured executor is probed");
        assert_eq!(fx.prober.probed("https://github.com:443"), 0);
        assert_eq!(fx.prober.probed("https://app.buildbuddy.io:443"), 0);
        assert_eq!(gated.retried, 1, "{gated:?}");
        let record = fx.db.progression_network_record(&item).unwrap().unwrap();
        assert_eq!(record.failure_class, "remote_execution");
        assert_eq!(record.endpoint, HUB);
    }

    #[tokio::test]
    async fn the_builds_instance_name_and_headers_are_sent_on_the_probe_and_its_own_auth_is_not_probed() {
        let fx = fx_with_source(
            NetworkGateConfig::default(),
            Arc::new(|_, _| {
                let headers = |name: &str| {
                    boss_engine_network_verification::RemoteHeaders::from_pairs([(name.to_owned(), "k".to_owned())])
                };
                Some(BazelRemoteEndpoints {
                    executor: Endpoint::parse(HUB),
                    instance_name: "projects/p/instances/ci".to_owned(),
                    executor_headers: headers("x-api-key"),
                    ..BazelRemoteEndpoints::default()
                })
            }),
        );
        fx.failed("Needs the hub", ERROR);
        fx.pass(NOW).await;
        let options = fx.prober.options_for(HUB);
        assert_eq!(options.len(), 1);
        assert_eq!(options[0].instance_name, "projects/p/instances/ci");
        assert_eq!(options[0].headers, [("x-api-key".to_owned(), "k".to_owned())]);

        let fx = fx_with_source(
            NetworkGateConfig::default(),
            Arc::new(|_, _| {
                Some(BazelRemoteEndpoints {
                    executor: Endpoint::parse(HUB),
                    custom_auth: true,
                    ..BazelRemoteEndpoints::default()
                })
            }),
        );
        let item = fx.failed("Needs the hub", ERROR);
        let (gated, _) = fx.pass(NOW).await;
        assert_eq!(fx.prober.calls(), 0, "credentials a probe cannot reproduce: not probed");
        assert!(gated.cleared.contains(&item), "{gated:?}");
        let record = fx.db.progression_network_record(&item).unwrap().unwrap();
        assert_eq!(record.verdict, NetworkVerdict::Unverified);
        assert!(
            record.evidence.contains("credentials of its own"),
            "{}",
            record.evidence
        );
    }

    #[tokio::test]
    async fn the_backticked_incident_text_reads_the_real_rc_files() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().to_str().unwrap().to_owned();
        std::fs::write(
            dir.path().join(".bazelrc"),
            "build:ci --remote_executor=grpc://hub.example.net:8980\ntest --config=ci\n",
        )
        .unwrap();
        let roots = vec![format!("{workspace}/.bazelrc")];
        let text = "Ran `bazel test //...` which exited 34: ERROR: Failed to query remote execution capabilities";
        let found = configured_remote_endpoints(&roots, &workspace, text).expect("configuration read");
        assert_eq!(
            found.executor.map(|e| e.key()).as_deref(),
            Some("grpc://hub.example.net:8980")
        );
        // Without the config in the command, the test command's own line applies it.
        let plain = configured_remote_endpoints(&roots, &workspace, "$ bazel build --config=ci //...").unwrap();
        assert!(plain.executor.is_some());
    }

    #[tokio::test]
    async fn fresh_probes_in_one_pass_run_concurrently() {
        let fx = fx_with(NetworkGateConfig {
            references: references(),
            ..NetworkGateConfig::default()
        });
        fx.prober.set_down(&[HUB]);
        fx.failed("Needs the hub", ERROR);

        let (gated, _) = fx.pass(NOW).await;

        assert_eq!(fx.prober.calls(), 3, "{gated:?}");
        assert_eq!(
            fx.prober.max_in_flight(),
            2,
            "both references are probed together, not one after the other"
        );
    }

    fn remote_item(fx: &Fx, host: &str, error: &str) -> String {
        let count: i64 = fx
            .db
            .connect()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM tasks", [], |row| row.get(0))
            .unwrap();
        let item = fx.failed(&format!("Ran on a spoke {count}"), error);
        let execution: String = fx
            .db
            .connect()
            .unwrap()
            .query_row(
                "SELECT id FROM work_executions WHERE work_item_id = ?1",
                [&item],
                |row| row.get(0),
            )
            .unwrap();
        fx.sql(
            "INSERT INTO work_runs (id, execution_id, agent_id, status, created_at, host_id)
             VALUES (?1, ?2, 'worker-1', 'failed', '1', ?3)",
            [&format!("run_{item}"), &execution, host],
        );
        item
    }

    fn remote_prober(fx: &mut Fx) -> FakeProber {
        let prober = FakeProber::default();
        let remote = prober.clone();
        fx.gate.host_probe = Arc::new(move |host, endpoints| {
            assert_eq!(host, "spoke-1");
            remote.batches.lock().unwrap().push(endpoints.len());
            let remote = remote.clone();
            Box::pin(async move {
                let mut probes = Vec::new();
                for endpoint in endpoints {
                    probes.push(remote.probe(&endpoint).await);
                }
                Ok(probes)
            })
        });
        prober
    }

    #[tokio::test]
    async fn remote_probes_share_cadence_and_one_host_signal_then_recover() {
        let mut fx = fx();
        let remote = remote_prober(&mut fx);
        remote.set_down(&[HUB, REFERENCES[0], REFERENCES[1]]);
        let error = format!("connection timed out {HUB}");
        let first = remote_item(&fx, "spoke-1", &error);
        let second = remote_item(&fx, "spoke-1", &error);
        let local = fx.failed("Local host is healthy", &error);
        let (gated, mint) = fx.pass(NOW).await;
        assert_eq!((gated.retried, gated.held), (1, 2), "{gated:?}");
        assert_eq!(fx.live_work(&local), 1);
        assert_eq!(fx.live_work(&first), 0);
        assert_eq!(fx.live_work(&second), 0);
        assert!(mint.minted.is_empty());
        assert_eq!(remote.calls(), 3);
        assert_eq!(
            *remote.batches.lock().unwrap(),
            vec![1, 2],
            "references share one bounded command"
        );
        assert_eq!(remote.probed(HUB), 1);
        assert_eq!(fx.prober.calls(), 1);
        assert_eq!(gated.signals.len(), 1);
        assert_eq!(gated.signals[0].host_id, "spoke-1");
        assert_eq!(gated.signals[0].waiting_items, 2);
        assert!(gated.signals[0].evidence.contains("from host `spoke-1`"));
        assert_eq!(gated.signals[0].kind, NetworkSignalKind::HostNetworkDegraded);
        assert!(
            fx.db
                .network_probe_result(
                    "spoke-1",
                    &probe_key(&Endpoint::parse(HUB).unwrap(), &ProbeOptions::default())
                )
                .unwrap()
                .is_some()
        );
        remote.set_down(&[]);
        assert_eq!(fx.gate(NOW + 30).await.held, 2);
        assert_eq!(remote.calls(), 3, "reuse the host's cached failures");
        let recovered = fx.gate(NOW + 121).await;
        assert_eq!(recovered.retried, 2, "{recovered:?}");
        assert!(recovered.signals.is_empty());
        assert_eq!(remote.probed(HUB), 2);
    }

    #[tokio::test]
    async fn remote_private_ca_executor_is_unverified_with_healthy_references() {
        let mut fx = fx();
        let remote = remote_prober(&mut fx);
        let executor = "grpcs://private-executor.example:8443";
        // Default TLS cannot authenticate the private CA used by the build:
        // all TCP connects succeed, but the gRPC TLS handshake fails.
        remote.set_request_failing(&[executor]);
        let item = remote_item(
            &fx,
            "spoke-1",
            &format!("Failed to query remote execution capabilities: connection timed out {executor}"),
        );
        let gated = fx.gate(NOW).await;
        assert!(gated.signals.is_empty());
        assert!(gated.cleared.contains(&item));
        let record = fx.db.progression_network_record(&item).unwrap().unwrap();
        assert_eq!(record.verdict, NetworkVerdict::Unverified);
        assert!(record.evidence.contains("TLS configuration"));
        assert_eq!(remote.probed(executor), 1);
        assert_eq!(remote.probed(REFERENCES[0]), 1);
        assert_eq!(fx.prober.calls(), 0);
    }

    #[tokio::test]
    async fn remote_endpoint_outage_uses_remote_references() {
        let mut fx = fx();
        let remote = remote_prober(&mut fx);
        remote.set_down(&[HUB]);
        fx.prober.set_down(&[HUB, REFERENCES[0], REFERENCES[1]]);
        remote_item(&fx, "spoke-1", &format!("connection timed out {HUB}"));
        let gated = fx.gate(NOW).await;
        assert_eq!(gated.held, 1);
        assert_eq!(gated.signals.len(), 1);
        assert_eq!(gated.signals[0].kind, NetworkSignalKind::EndpointOutage);
        assert_eq!(gated.signals[0].host_id, "spoke-1");
        assert_eq!(fx.prober.calls(), 0);
    }

    #[tokio::test]
    async fn unavailable_and_unsupported_spokes_release_for_an_agent() {
        for reason in [
            HostProbeFailure::Unavailable,
            HostProbeFailure::Invalid("network-probe/1 unsupported".into()),
        ] {
            let mut fx = fx();
            fx.gate.host_probe = Arc::new(move |_, _| {
                let reason = reason.clone();
                Box::pin(async move { Err(reason) })
            });
            let item = remote_item(&fx, "spoke-1", &format!("connection timed out {HUB}"));
            let (gated, mint) = fx.pass(NOW).await;
            assert_eq!(gated.held, 0);
            assert!(gated.signals.is_empty());
            assert!(!mint.minted.is_empty());
            assert!(fx.db.progression_network_record(&item).unwrap().is_some());
            assert_eq!(fx.prober.calls(), 0);
        }
    }

    #[tokio::test]
    async fn remote_failure_without_endpoint_never_uses_hub_bazel_configuration() {
        let mut fx = fx();
        let remote = remote_prober(&mut fx);
        remote.set_down(&[REFERENCES[0], REFERENCES[1]]);
        remote_item(&fx, "spoke-1", ERROR);
        let gated = fx.gate(NOW).await;
        assert_eq!(gated.held, 1);
        assert_eq!(gated.signals[0].kind, NetworkSignalKind::HostNetworkDegraded);
        assert_eq!(remote.probed(HUB), 0);
        assert_eq!(remote.calls(), 2);
        assert_eq!(fx.prober.calls(), 0);
    }

    #[tokio::test]
    async fn a_failed_revision_on_a_green_pr_is_verified_and_retried_like_any_other_work() {
        let fx = fx();
        let revision = fx.failed_revision("Revision on the network", ERROR);
        let kind = fx
            .db
            .progression_network_candidates()
            .unwrap()
            .into_iter()
            .find(|candidate| candidate.work_item_id == revision)
            .map(|candidate| candidate.stuck_kind);
        assert_eq!(kind.as_deref(), Some("S13_revision_chain"));

        let (gated, mint) = fx.pass(NOW).await;

        assert_eq!((gated.retried, gated.held), (1, 0), "{gated:?}");
        assert!(mint.minted.is_empty(), "no agent is spent on a verified failure");
        assert_eq!(fx.live_work(&revision), 1);
    }

    #[tokio::test]
    async fn a_failed_revision_on_a_green_pr_that_is_not_verified_is_refused_repair_work() {
        let fx = fx();
        fx.prober.set_connect_only(&[HUB]);
        let revision = fx.failed_revision("Revision on the network", ERROR);

        let (_, mint) = fx.pass(NOW).await;

        let run = fx.start_progression(&mint, &revision);
        fx.assert_repair_and_blind_restart_refused(&run, &revision);
    }

    #[tokio::test]
    async fn the_verbs_stay_refused_while_the_agent_the_gate_cleared_is_still_running() {
        let fx = fx();
        fx.prober.set_connect_only(&[HUB]);
        let item = fx.failed("Unverified at the hub", ERROR);
        let (_, mint) = fx.pass(NOW).await;
        let run = fx.start_progression(&mint, &item);
        fx.assert_repair_and_blind_restart_refused(&run, &item);

        // The next sweep passes while the agent works: its item is not a
        // candidate now, and the record behind the refusals must survive that.
        let (later, _) = fx.pass(NOW + 60).await;

        assert!(!later.cleared.contains(&item), "{later:?}");
        let record = fx.db.progression_network_record(&item).unwrap().unwrap();
        assert!(record.active, "the record outlives the pass that cleared it");
        fx.assert_repair_and_blind_restart_refused(&run, &item);
    }

    #[tokio::test]
    async fn a_pass_with_no_room_left_to_probe_holds_the_item_without_deciding_anything() {
        let fx = fx_with(NetworkGateConfig {
            references: references(),
            max_probes_per_pass: 1,
            ..NetworkGateConfig::default()
        });
        fx.prober
            .set_down(&["tcp://203.0.113.7:8980", "tcp://203.0.113.8:8980"]);
        let first = fx.failed("First endpoint", "dial tcp 203.0.113.7:8980: i/o timeout");
        let second = fx.failed("Second endpoint", "dial tcp 203.0.113.8:8980: i/o timeout");

        let (gated, mint) = fx.pass(NOW).await;

        assert_eq!(fx.prober.calls(), 1, "one fresh probe per pass");
        assert_eq!(gated.held, 2, "{gated:?}");
        assert!(mint.minted.is_empty(), "an unexamined network failure reaches no agent");
        // The probed endpoint is down, but no reference has been probed yet,
        // so it cannot be told from a host problem; the other endpoint was
        // not probed at all. Nothing is decided and nothing is raised.
        let decided = |fx: &Fx| {
            [&first, &second]
                .iter()
                .filter(|item| fx.db.progression_network_record(item).unwrap().is_some())
                .count()
        };
        assert_eq!(decided(&fx), 0);
        assert!(gated.signals.is_empty(), "{:?}", gated.signals);

        // The next pass probes the second endpoint: still no reference.
        let (gated, _) = fx.pass(NOW + 10).await;
        assert_eq!((fx.prober.calls(), gated.held, decided(&fx)), (2, 2, 0), "{gated:?}");
        assert!(gated.signals.is_empty(), "{:?}", gated.signals);

        // The third reaches a reference, and it answers: the host's network
        // is healthy, so both endpoints are outages, one signal each.
        let (gated, mint) = fx.pass(NOW + 20).await;
        assert_eq!(fx.prober.calls(), 3);
        assert_eq!(fx.prober.probed(REFERENCES[0]), 1);
        assert_eq!((gated.held, decided(&fx)), (2, 2), "{gated:?}");
        assert_eq!(gated.signals.len(), 2, "{:?}", gated.signals);
        assert!(
            gated
                .signals
                .iter()
                .all(|signal| signal.kind == NetworkSignalKind::EndpointOutage && signal.waiting_items == 1)
        );
        assert!(mint.minted.is_empty());
    }

    #[tokio::test]
    async fn paused_github_does_not_starve_reference_probe_budget() {
        let fx = fx_with(NetworkGateConfig {
            references: references(),
            max_probes_per_pass: 1,
            ..NetworkGateConfig::default()
        });
        fx.prober.set_down(&[HUB]);
        fx.failed("Needs the hub", ERROR);
        boss_github::with_github_traffic_enabled_for_test(false, async {
            let (first, _) = fx.pass(NOW).await;
            assert!(first.signals.is_empty());
            let (second, _) = fx.pass(NOW + 10).await;
            assert_eq!(fx.prober.probed(REFERENCES[0]), 0);
            assert_eq!(fx.prober.probed(REFERENCES[1]), 1);
            assert_eq!(second.signals[0].kind, NetworkSignalKind::EndpointOutage);
        })
        .await;
    }

    #[tokio::test]
    async fn a_paused_github_reference_is_neither_network_evidence_nor_a_stored_failure() {
        let fx = fx_with(NetworkGateConfig {
            references: references(),
            max_probes_per_pass: 2,
            ..NetworkGateConfig::default()
        });
        fx.prober.set_down(&[HUB]);
        fx.prober.set_skipped(&[REFERENCES[0]]);
        let item = fx.failed("Needs the hub", ERROR);

        // The hub and GitHub are reached, but GitHub's probe is only a pause
        // skip and the independent reference has no room this pass. The skip
        // must not stand in for the missing real reference.
        let (gated, mint) = fx.pass(NOW).await;

        assert_eq!((gated.held, mint.minted.len()), (1, 0), "{gated:?}");
        assert!(gated.signals.is_empty(), "{:?}", gated.signals);
        assert!(fx.db.progression_network_record(&item).unwrap().is_none());
        let skipped_key = probe_key(&Endpoint::parse(REFERENCES[0]).unwrap(), &ProbeOptions::default());
        assert!(
            fx.db.network_probe_result("local", &skipped_key).unwrap().is_none(),
            "a paused skip must not be stored as a failed probe"
        );

        // The independent reference is reached on the next pass and answers:
        // only now is the hub an endpoint outage.
        let (gated, _) = fx.pass(NOW + 10).await;
        assert_eq!(gated.held, 1, "{gated:?}");
        assert_eq!(gated.signals.len(), 1, "{:?}", gated.signals);
        assert_eq!(gated.signals[0].kind, NetworkSignalKind::EndpointOutage);
    }

    #[tokio::test]
    async fn a_degraded_host_is_only_declared_once_every_reference_has_been_probed() {
        let fx = fx_with(NetworkGateConfig {
            references: references(),
            max_probes_per_pass: 2,
            ..NetworkGateConfig::default()
        });
        fx.prober.set_down(&[HUB, REFERENCES[0], REFERENCES[1]]);
        let item = fx.failed("Needs the hub", ERROR);

        // The hub and one reference are down; the other reference is unprobed
        // and might answer, so "degraded" is not yet shown.
        let (gated, _) = fx.pass(NOW).await;
        assert_eq!((fx.prober.calls(), gated.held), (2, 1), "{gated:?}");
        assert!(gated.signals.is_empty(), "{:?}", gated.signals);
        assert!(fx.db.progression_network_record(&item).unwrap().is_none());

        let (gated, _) = fx.pass(NOW + 10).await;
        assert_eq!(fx.prober.calls(), 3);
        assert_eq!(gated.signals.len(), 1, "{:?}", gated.signals);
        assert_eq!(gated.signals[0].kind, NetworkSignalKind::HostNetworkDegraded);
    }

    #[tokio::test]
    async fn a_stale_stored_probe_is_never_decided_from() {
        let fx = fx_with(NetworkGateConfig {
            references: references(),
            max_probes_per_pass: 0,
            ..NetworkGateConfig::default()
        });
        let item = fx.failed("Answered hours ago", ERROR);
        // The hub answered three hours ago; this pass has no room to ask again.
        let answered = EndpointProbe {
            endpoint: HUB.to_owned(),
            resolve: Stage::ok(2, "1 address"),
            connect_attempts: 3,
            connect_successes: 3,
            connect_millis: Some(40),
            connect_error: None,
            operation: Some(Stage::ok(40, "remote-execution capabilities query answered OK")),
        };
        fx.db
            .record_network_probe(
                "local",
                &probe_key(&Endpoint::parse(HUB).unwrap(), &ProbeOptions::default()),
                true,
                &serde_json::to_string(&answered).unwrap(),
                NOW - 10_800,
            )
            .unwrap();

        let (gated, mint) = fx.pass(NOW).await;

        assert_eq!(fx.prober.calls(), 0);
        assert_eq!(
            (gated.retried, gated.held),
            (0, 1),
            "an old answer is not a probe: {gated:?}"
        );
        assert_eq!(fx.live_work(&item), 0);
        assert!(mint.minted.is_empty());

        // The same answer, taken inside the probe interval, is shared.
        fx.db
            .record_network_probe(
                "local",
                &probe_key(&Endpoint::parse(HUB).unwrap(), &ProbeOptions::default()),
                true,
                &serde_json::to_string(&answered).unwrap(),
                NOW - 30,
            )
            .unwrap();
        let (gated, _) = fx.pass(NOW).await;
        assert_eq!((fx.prober.calls(), gated.retried), (0, 1), "{gated:?}");
    }

    #[tokio::test]
    async fn with_no_independent_reference_an_unreachable_endpoint_is_neither_an_outage_nor_degraded() {
        let fx = fx_with(NetworkGateConfig {
            references: Vec::new(),
            ..NetworkGateConfig::default()
        });
        fx.prober.set_down(&[HUB]);
        let item = fx.failed("Needs the hub", ERROR);

        let (gated, mint) = fx.pass(NOW).await;

        assert_eq!((gated.retried, gated.held), (0, 0), "{gated:?}");
        assert!(
            gated.signals.is_empty(),
            "nothing is claimed without a reference: {:?}",
            gated.signals
        );
        let record = fx.db.progression_network_record(&item).unwrap().unwrap();
        assert_eq!(record.verdict, NetworkVerdict::Unverified);
        assert!(record.evidence.contains("NOT reachable"), "{}", record.evidence);
        assert!(
            record.evidence.contains("No independent reference"),
            "{}",
            record.evidence
        );
        // It goes to an agent, which is refused repair work and a blind restart.
        assert_eq!(mint.minted.len(), 1);
        assert_eq!(fx.live_work(&item), 0);
    }

    #[tokio::test]
    async fn standing_down_releases_every_hold_and_its_signal() {
        let fx = fx();
        fx.prober.set_down(&[HUB]);
        fx.failed("Waiting on the hub", ERROR);
        assert_eq!(fx.gate(NOW).await.signals.len(), 1);

        fx.gate.stand_down(&fx.db).await;

        assert!(fx.db.progression_network_signals().unwrap().is_empty());
    }

    #[tokio::test]
    async fn resource_links_on_the_failing_line_never_confirm_recovery() {
        for error in ["connection timed out", "DNS resolution failed", "TLS handshake failed"] {
            let fx = fx();
            let item = fx.failed(
                "Failure with context",
                &format!("Revision for https://github.com/acme/repo/pull/12: {error}"),
            );
            let (gated, _) = fx.pass(NOW).await;
            assert!(gated.cleared.contains(&item));
            assert_eq!(gated.retried, 0);
            assert_eq!(fx.prober.calls(), 0);
        }
        let fx = fx();
        let item = fx.failed("Service failure", "Revision for https://github.com/acme/repo/pull/12: curl https://service.example.net/status failed: connection timed out");
        fx.pass(NOW).await;
        assert_eq!(fx.prober.probed("https://github.com:443"), 0);
        assert_eq!(fx.prober.probed("https://service.example.net:443"), 1);
        assert_eq!(
            fx.db.progression_network_record(&item).unwrap().unwrap().endpoint,
            "https://service.example.net:443"
        );
    }

    #[tokio::test]
    async fn registered_drivers_resolve_model_failures_despite_a_pr_link() {
        let registry = boss_engine_driver::DriverRegistry::shared();
        for slug in registry.slugs() {
            let fx = fx();
            let item = fx.failed(
                "Model service failure",
                "Revision for https://github.com/acme/repo/pull/12: API Error: Can't reach the API server (ENOTFOUND)",
            );
            fx.sql(
                "UPDATE work_executions SET driver = ?1, model = 'launched-model' WHERE work_item_id = ?2",
                rusqlite::params![slug, item],
            );
            let url = registry.get(slug).unwrap().model_api_base_url(&|_| None);
            let (gated, _) = fx.pass(NOW).await;
            if let Some(url) = url {
                let expected = Endpoint::parse(&url).unwrap();
                assert_eq!(fx.prober.probed(&expected.key()), 1, "{slug}");
            } else {
                assert_eq!(
                    fx.prober.calls(),
                    REFERENCES.len(),
                    "{slug}: only connectivity references"
                );
                for reference in REFERENCES {
                    assert_eq!(fx.prober.probed(reference), 1);
                }
                assert_eq!(fx.prober.probed("https://api.anthropic.com:443"), 0);
                assert_eq!((gated.retried, gated.held), (0, 0), "{gated:?}");
                let record = fx.db.progression_network_record(&item).unwrap().unwrap();
                assert_eq!(record.verdict, NetworkVerdict::Unverified);
            }
            assert_eq!(fx.prober.probed("https://github.com:443"), 0);
        }
        for (slug, variable) in [
            ("claude", "ANTHROPIC_BASE_URL"),
            ("codex", "OPENAI_BASE_URL"),
            ("grok", "GROK_CLI_CHAT_PROXY_BASE_URL"),
        ] {
            assert_eq!(
                registry
                    .get(slug)
                    .unwrap()
                    .model_api_base_url(&|name| (name == variable).then(|| "https://proxy.example.net".into()))
                    .as_deref(),
                Some("https://proxy.example.net")
            );
        }
    }

    #[tokio::test]
    async fn an_unconfigured_grpc_host_receives_no_executor_credentials() {
        let fx = fx_with_source(
            NetworkGateConfig::default(),
            Arc::new(|_, _| {
                Some(BazelRemoteEndpoints {
                    executor: Endpoint::parse(HUB),
                    instance_name: "private-instance".into(),
                    executor_headers: boss_engine_network_verification::RemoteHeaders::from_pairs([(
                        "authorization".into(),
                        "private-token".into(),
                    )]),
                    ..BazelRemoteEndpoints::default()
                })
            }),
        );
        fx.failed(
            "Another executor",
            "bazel test //...\nremote execution capabilities: grpcs://other.example.net:443 connection timed out",
        );
        fx.pass(NOW).await;
        assert_eq!(
            fx.prober.options_for("grpcs://other.example.net:443"),
            [ProbeOptions::default()]
        );
    }

    #[tokio::test]
    async fn application_probe_sharing_and_storage_require_matching_request_options() {
        let fx = fx();
        let endpoint = Endpoint::parse(HUB).unwrap();
        let options = [
            ProbeOptions {
                instance_name: "first".into(),
                ..ProbeOptions::default()
            },
            ProbeOptions {
                instance_name: "second".into(),
                ..ProbeOptions::default()
            },
            ProbeOptions {
                instance_name: "first".into(),
                headers: vec![("authorization".into(), "different-secret".into())],
            },
        ];
        let mut book = ProbeBook::new();
        let mut fresh = 0;
        fx.prober
            .request_options_failing
            .lock()
            .unwrap()
            .insert(probe_key(&endpoint, &options[1]));
        fx.prober
            .request_options_failing
            .lock()
            .unwrap()
            .insert(probe_key(&endpoint, &options[2]));
        fx.gate
            .shared_probes(
                &fx.db,
                options
                    .iter()
                    .map(|option| (boss_protocol::LOCAL_HOST_ID, &endpoint, option))
                    .collect(),
                NOW,
                &mut book,
                &mut fresh,
            )
            .await;
        assert_eq!(fresh, 3);
        assert_eq!(book.len(), 3);
        assert!(
            book[&(
                boss_protocol::LOCAL_HOST_ID.to_string(),
                probe_key(&endpoint, &options[0])
            )]
                .as_ref()
                .unwrap()
                .reachable()
        );
        assert!(
            !book[&(
                boss_protocol::LOCAL_HOST_ID.to_string(),
                probe_key(&endpoint, &options[1])
            )]
                .as_ref()
                .unwrap()
                .reachable()
        );
        assert!(
            !book[&(
                boss_protocol::LOCAL_HOST_ID.to_string(),
                probe_key(&endpoint, &options[2])
            )]
                .as_ref()
                .unwrap()
                .reachable()
        );
        assert_eq!(fx.prober.options_for(HUB).len(), 3);
        for option in &options {
            let key = probe_key(&endpoint, option);
            assert!(!key.contains("different-secret"));
            let stored = fx.db.network_probe_result("local", &key).unwrap().unwrap();
            assert!(!stored.evidence_json.contains("different-secret"));
        }
        book.clear();
        fx.gate
            .shared_probes(
                &fx.db,
                options
                    .iter()
                    .map(|option| (boss_protocol::LOCAL_HOST_ID, &endpoint, option))
                    .collect(),
                NOW + 1,
                &mut book,
                &mut fresh,
            )
            .await;
        assert_eq!(fresh, 3, "matching stored results are reused");
        assert!(
            book[&(
                boss_protocol::LOCAL_HOST_ID.to_string(),
                probe_key(&endpoint, &options[0])
            )]
                .as_ref()
                .unwrap()
                .reachable()
        );
        assert!(
            !book[&(
                boss_protocol::LOCAL_HOST_ID.to_string(),
                probe_key(&endpoint, &options[1])
            )]
                .as_ref()
                .unwrap()
                .reachable()
        );
        assert!(
            !book[&(
                boss_protocol::LOCAL_HOST_ID.to_string(),
                probe_key(&endpoint, &options[2])
            )]
                .as_ref()
                .unwrap()
                .reachable()
        );
        let changed = ProbeOptions {
            instance_name: "third".into(),
            ..ProbeOptions::default()
        };
        fx.gate
            .shared_probes(
                &fx.db,
                vec![(boss_protocol::LOCAL_HOST_ID, &endpoint, &changed)],
                NOW + 2,
                &mut book,
                &mut fresh,
            )
            .await;
        assert_eq!(fresh, 4, "a configuration change requires new evidence");
    }
}
