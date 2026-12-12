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
}

pub(crate) fn interested_urls(probe: &dyn MergeProbe) -> Vec<String> {
    probe
        .ci_observations()
        .map(CiObservations::interested_urls)
        .unwrap_or_default()
}

pub(crate) async fn wait_for_due(probe: &dyn MergeProbe) {
    let Some(service) = probe.ci_observations() else {
        return std::future::pending().await;
    };
    loop {
        let wait = service
            .next_due()
            .map(|due| due.saturating_duration_since(tokio::time::Instant::now()));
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

/// Omit active interests that are already being fetched or not due. In
/// particular do not replay cached lifecycle results with a fresh timestamp.
pub(crate) async fn probe_full_batch(
    probe: &dyn MergeProbe,
    urls: &[String],
) -> HashMap<String, Result<PrLifecycleProbe, String>> {
    let interested = interested_urls(probe);
    let mut claims = HashMap::new();
    let mut seen = std::collections::HashSet::new();
    let urls: Vec<_> = urls
        .iter()
        .filter(|url| seen.insert((*url).clone()))
        .filter(|url| {
            if !interested.contains(url) {
                return true;
            }
            if let Some(claim) = probe.ci_observations().and_then(|service| service.claim(url)) {
                claims.insert((*url).clone(), claim);
                true
            } else {
                false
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
