//! Branch-scoped GitHub merge-queue capability, independent of PR auto-merge.
use crate::PrLifecycleProbe;
use crate::probe::CommandMergeProbe;
use std::time::{Duration, Instant};

pub(crate) type CapabilityCache = std::collections::HashMap<(String, String, String), (bool, Instant)>;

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
        // Membership itself proves support without another API call.
        let available = if probe.in_merge_queue {
            true
        } else {
            let query = MERGE_QUEUE_CAPABILITY_QUERY;
            let output = self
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
                .ok()?;
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                if crate::is_rate_limit_error(&stderr) {
                    crate::record_rate_limit_remaining(0, "rate_limit_rejection");
                    let _ = crate::probe::RATE_LIMIT_REJECTED.try_with(|flag| flag.set(true));
                }
                tracing::warn!(owner, repo, branch, %stderr, "GitHub merge queue capability lookup failed");
                return None;
            }
            let body: serde_json::Value = serde_json::from_slice(&output.stdout).ok()?;
            parse_capability(&body)?
        };
        self.merge_queue_cache
            .lock()
            .unwrap()
            .insert(key, (available, Instant::now()));
        Some(available)
    }
}

/// Whether `$branch` of `$owner/$repo` has a GitHub merge queue.
pub(crate) const MERGE_QUEUE_CAPABILITY_QUERY: &str = "query($owner:String!,$repo:String!,$branch:String!) { repository(owner:$owner,name:$repo) { mergeQueue(branch:$branch) { id } } }";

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
