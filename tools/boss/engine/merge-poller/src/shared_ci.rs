//! Publication and scheduling seam for worker CI interests. All upstream IO
//! still goes through the existing MergeProbe and its batched transport.

use super::*;
use boss_observation_contracts::ci_observations::CiObservations;

pub struct CiObservationProbe {
    upstream: Arc<dyn MergeProbe>,
    observations: CiObservations,
}

impl CiObservationProbe {
    pub fn new(upstream: Arc<dyn MergeProbe>, observations: CiObservations) -> Self {
        Self { upstream, observations }
    }
}

#[async_trait]
impl MergeProbe for CiObservationProbe {
    fn ci_observations(&self) -> Option<&CiObservations> {
        Some(&self.observations)
    }

    async fn probe(&self, pr_url: &str) -> Result<PrLifecycleProbe> {
        self.upstream.probe(pr_url).await
    }

    async fn probe_batch(&self, urls: &[String]) -> HashMap<String, Result<PrLifecycleProbe, String>> {
        self.upstream.probe_batch(urls).await
    }

    async fn probe_shallow_batch(&self, urls: &[String]) -> HashMap<String, Result<ShallowProbe, String>> {
        self.upstream.probe_shallow_batch(urls).await
    }

    async fn is_pr_behind_base(&self, pr_url: &str, probe: &PrLifecycleProbe) -> Result<bool> {
        self.upstream.is_pr_behind_base(pr_url, probe).await
    }

    async fn probe_commit_ci(
        &self,
        pr_url: &str,
        sha: &str,
    ) -> Result<Option<boss_observation_contracts::ci_observations::CiChecks>> {
        self.upstream.probe_commit_ci(pr_url, sha).await
    }
}

pub(crate) fn interested_urls(probe: &dyn MergeProbe) -> Vec<String> {
    probe
        .ci_observations()
        .map(CiObservations::interested_urls)
        .unwrap_or_default()
}

pub(crate) fn due_urls(probe: &dyn MergeProbe) -> Vec<String> {
    probe
        .ci_observations()
        .map(CiObservations::due_urls)
        .unwrap_or_default()
}

pub(crate) fn due_within(probe: &dyn MergeProbe, window: Duration) -> Vec<String> {
    probe
        .ci_observations()
        .map(|service| service.due_within(window))
        .unwrap_or_default()
}

/// How long [`wait_for_due`] sleeps before the next interest batch, stretched
/// by the same GitHub-quota throttle as the full sweep and adaptive arm.
pub(crate) fn interest_wait(service: &CiObservations) -> Option<Duration> {
    let remaining = service
        .next_due()?
        .saturating_duration_since(tokio::time::Instant::now());
    let throttle = crate::poll_metrics::rate_limit_throttle_factor();
    Some(if throttle > 1.0 {
        remaining.mul_f64(throttle)
    } else {
        remaining
    })
}

pub(crate) async fn wait_for_due(probe: &dyn MergeProbe) {
    let Some(service) = probe.ci_observations() else {
        return std::future::pending().await;
    };
    loop {
        let wait = interest_wait(service);
        tokio::select! {
            _ = service.notified() => {},
            _ = async {
                match wait {
                    Some(wait) => tokio::time::sleep(wait).await,
                    None => std::future::pending().await,
                }
            } => return,
        }
    }
}

/// Probe every requested URL. A worker interest publishes only when its
/// claim succeeds; an in-flight claim is not duplicated.
///
/// Interest-only URLs (worker subscriptions with no live merge-poller
/// candidate) wait for a claim. Lifecycle candidates are always probed so
/// merge/close/conflict reaction is not throttled to the CI cadence; a
/// successful claim still publishes opportunistically.
pub(crate) async fn probe_full_batch(
    probe: &dyn MergeProbe,
    urls: &[String],
) -> HashMap<String, Result<PrLifecycleProbe, String>> {
    probe_full_batch_with_lifecycle(probe, urls, urls).await
}

pub(crate) async fn probe_full_batch_with_lifecycle(
    probe: &dyn MergeProbe,
    urls: &[String],
    lifecycle_urls: &[String],
) -> HashMap<String, Result<PrLifecycleProbe, String>> {
    let interested = interested_urls(probe);
    let lifecycle: std::collections::HashSet<&str> = lifecycle_urls.iter().map(String::as_str).collect();
    let mut claims = HashMap::new();
    let mut seen = std::collections::HashSet::new();
    let urls: Vec<_> = urls
        .iter()
        .filter(|url| seen.insert((*url).clone()))
        .filter(|url| {
            if !interested.contains(url) {
                return true;
            }
            let Some(service) = probe.ci_observations() else {
                return true;
            };
            if let Some(claim) = service.claim(url) {
                claims.insert((*url).clone(), claim);
                true
            } else if service.is_in_flight(url) {
                false
            } else {
                lifecycle.contains(url.as_str())
            }
        })
        .cloned()
        .collect();
    if urls.is_empty() {
        return HashMap::new();
    }
    let mut results = probe.probe_batch(&urls).await;
    for (url, claim) in claims {
        let result = results
            .entry(url.clone())
            .or_insert_with(|| Err("CI batch omitted requested PR".to_owned()));
        if !claim.publish(result) {
            results.remove(&url);
        }
    }
    results
}
