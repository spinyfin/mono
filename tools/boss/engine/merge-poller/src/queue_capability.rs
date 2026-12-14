//! Branch-scoped GitHub merge-queue capability, independent of PR auto-merge.
use crate::PrLifecycleProbe;
use crate::probe::CommandMergeProbe;
use std::time::{Duration, Instant};

pub(crate) type CapabilityCache = std::collections::HashMap<(String, String, String), (bool, Instant)>;
pub(crate) type CapabilityFailureBackoff = std::collections::HashMap<(String, String, String), (Instant, u32)>;

const CAPABILITY_FAILURE_BASE_SECS: u64 = 30;
const CAPABILITY_FAILURE_MAX_SECS: u64 = 300;

impl CommandMergeProbe {
    pub(super) async fn enrich_queue_capabilities(
        &self,
        results: &mut std::collections::HashMap<String, Result<PrLifecycleProbe, String>>,
        deadline: tokio::time::Instant,
    ) {
        for result in results.values_mut() {
            let Ok(probe) = result else { continue };
            if matches!(probe.state, crate::PrLifecycleState::Open(_)) {
                probe.github_merge_queue_available = self.queue_capability_with_deadline(probe, deadline).await;
            }
        }
    }

    async fn queue_capability_with_deadline(
        &self,
        probe: &PrLifecycleProbe,
        deadline: tokio::time::Instant,
    ) -> Option<bool> {
        let (owner, repo, _) = crate::parse_pr_url_parts(&probe.url)?;
        let branch = probe.base_ref_name.as_deref()?;
        let key = (owner.to_owned(), repo.to_owned(), branch.to_owned());
        let cached = self.merge_queue_cache.lock().unwrap().get(&key).copied();
        let limited = crate::probe::RATE_LIMIT_REJECTED
            .try_with(|flag| flag.get())
            .unwrap_or(false);
        if limited && !probe.in_merge_queue {
            return cached.map(|(value, _)| value);
        }
        let refreshed = tokio::time::timeout_at(deadline, self.github_merge_queue_available(probe))
            .await
            .ok()
            .flatten();
        if refreshed.is_none() {
            // Back off failed refreshes while preserving the last known answer.
            if let Some((value, _)) = cached {
                self.merge_queue_cache
                    .lock()
                    .unwrap()
                    .insert(key, (value, Instant::now() - Duration::from_secs(270)));
            }
        }
        refreshed.or_else(|| cached.map(|(value, _)| value))
    }

    pub(crate) async fn github_merge_queue_available(&self, probe: &PrLifecycleProbe) -> Option<bool> {
        let (owner, repo, _) = crate::parse_pr_url_parts(&probe.url)?;
        let branch = probe.base_ref_name.as_deref().filter(|branch| !branch.is_empty())?;
        let key = (owner.to_owned(), repo.to_owned(), branch.to_owned());
        let cached = self.merge_queue_cache.lock().unwrap().get(&key).copied();
        if !probe.in_merge_queue
            && let Some((available, checked)) = cached
            && checked.elapsed() < Duration::from_secs(300)
        {
            return Some(available);
        }
        if !probe.in_merge_queue
            && let Some((retry_after, _)) = self.merge_queue_failure_backoff.lock().unwrap().get(&key).copied()
            && Instant::now() < retry_after
        {
            return cached.map(|(available, _)| available);
        }
        // Membership itself proves support without another API call.
        let available = if probe.in_merge_queue {
            true
        } else {
            let query = MERGE_QUEUE_CAPABILITY_QUERY;
            let Some(output) = self
                .output(&[
                    "api",
                    "graphql",
                    "-f",
                    &format!("query={query}"),
                    "-f",
                    &format!("owner={owner}"),
                    "-f",
                    &format!("repo={repo}"),
                    "-f",
                    &format!("branch={branch}"),
                ])
                .await
                .ok()
            else {
                self.record_capability_failure(&key);
                return None;
            };
            let parsed_body = serde_json::from_slice::<serde_json::Value>(&output.stdout).ok();
            if let Some(ref body) = parsed_body {
                crate::record_rate_limit(body);
            }
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                if crate::is_rate_limit_error(&stderr)
                    || parsed_body
                        .as_ref()
                        .is_some_and(crate::probe::body_has_rate_limit_error)
                {
                    crate::record_rate_limit_remaining(0, "rate_limit_rejection");
                    let _ = crate::probe::RATE_LIMIT_REJECTED.try_with(|flag| flag.set(true));
                } else {
                    self.record_capability_failure(&key);
                }
                tracing::warn!(owner, repo, branch, %stderr, "GitHub merge queue capability lookup failed");
                return None;
            }
            let Some(body) = parsed_body else {
                self.record_capability_failure(&key);
                return None;
            };
            if crate::probe::body_has_rate_limit_error(&body) {
                crate::record_rate_limit_remaining(0, "rate_limit_rejection");
                let _ = crate::probe::RATE_LIMIT_REJECTED.try_with(|flag| flag.set(true));
                return None;
            }
            let Some(available) = parse_capability(&body) else {
                self.record_capability_failure(&key);
                return None;
            };
            available
        };
        self.merge_queue_failure_backoff.lock().unwrap().remove(&key);
        self.merge_queue_cache
            .lock()
            .unwrap()
            .insert(key, (available, Instant::now()));
        Some(available)
    }

    fn record_capability_failure(&self, key: &(String, String, String)) {
        let mut backoff = self.merge_queue_failure_backoff.lock().unwrap();
        let failures = backoff.get(key).map(|(_, count)| count.saturating_add(1)).unwrap_or(1);
        let delay = boss_backoff::exponential_delay(
            Duration::from_secs(CAPABILITY_FAILURE_BASE_SECS),
            Duration::from_secs(CAPABILITY_FAILURE_MAX_SECS),
            failures.saturating_sub(1),
        );
        backoff.insert(key.clone(), (Instant::now() + delay, failures));
    }
}

/// Whether `$branch` of `$owner/$repo` has a GitHub merge queue.
pub(crate) const MERGE_QUEUE_CAPABILITY_QUERY: &str = "query($owner:String!,$repo:String!,$branch:String!) { rateLimit { cost limit remaining used resetAt } repository(owner:$owner,name:$repo) { mergeQueue(branch:$branch) { id } } }";

pub(crate) fn parse_capability(body: &serde_json::Value) -> Option<bool> {
    if body
        .get("errors")
        .and_then(|errors| errors.as_array())
        .is_some_and(|errors| !errors.is_empty())
    {
        return None;
    }
    let queue = body.get("data")?.get("repository")?.get("mergeQueue")?;
    if queue.is_null() {
        Some(false)
    } else {
        queue.get("id")?.as_str().map(|_| true)
    }
}
