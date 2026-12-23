//! Shared, process-local CI observations. This service performs no network IO.
//! Consumers hold interests; the merge poller claims due fetches and publishes
//! their results. Dropping the last interest releases the retained state.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use boss_github::LeafVerdict;
use tokio::sync::{Notify, watch};
use tokio::time::Instant;

use crate::{OpenPrCiStatus, PrLifecycleProbe};

/// Unchanged nonterminal results (including errors) double this interval up
/// to MAX_CI_INTERVAL. Progress, terminal results and new heads reset it.
pub const MIN_CI_INTERVAL: Duration = Duration::from_secs(30);
pub const MAX_CI_INTERVAL: Duration = Duration::from_secs(240);
/// Even terminal results expire if the poller stops making progress.
pub const CI_FRESHNESS: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckRole {
    Ci,
    Review,
    MergeQueue,
}

/// Raw outcome and link are retained even for optional and human-gated checks.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct CiCheck {
    pub name: String,
    pub verdict: LeafVerdict,
    pub details_url: Option<String>,
    pub required: bool,
    pub role: CheckRole,
    pub status: Option<String>,
    pub conclusion: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CiCompleteness {
    Complete,
    /// The API did not prove that every context was returned, or returned
    /// malformed leaves. Preserve the available leaves for diagnostics.
    Incomplete {
        reason: String,
    },
    Missing,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CiChecks {
    pub checks: Vec<CiCheck>,
    pub completeness: CiCompleteness,
    /// Existing required-check classification, including review/queue exclusions.
    pub required_status: OpenPrCiStatus,
}

impl CiChecks {
    /// An empty or partial response cannot authorize completion. Review and
    /// merge-queue leaves are kept for diagnostics and never count as CI
    /// evidence: success requires at least one CI-role check.
    pub fn settled(&self) -> bool {
        self.completeness == CiCompleteness::Complete
            && self.checks.iter().any(|c| c.role == CheckRole::Ci)
            && !matches!(self.required_status, OpenPrCiStatus::InFlight)
            && self
                .checks
                .iter()
                .filter(|c| c.required && c.role == CheckRole::Ci)
                .all(|c| c.verdict != LeafVerdict::InFlight)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CiObservation {
    pub pr_url: String,
    pub head_sha: Option<String>,
    /// Start of the fetch, so a slow response does not acquire a fresh age.
    pub observed_at: SystemTime,
    pub result: Result<CiChecks, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CiReading {
    Pending,
    Stale,
    Observed(Arc<CiObservation>),
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct Entry {
    generation: u64,
    head: Option<String>,
    in_flight: bool,
    due: Instant,
    interval: Duration,
    observed: Option<Instant>,
    updates: watch::Sender<CiReading>,
    #[builder(default)]
    terminal: bool,
}

#[derive(Default)]
struct State {
    entries: HashMap<String, Entry>,
    /// Authoritative latest-push SHA per PR, retained even with no interest
    /// so a push that lands before the first `boss pr checks` subscribe is
    /// not forgotten. Never sourced from a cached observation or DB head.
    /// Entries are dropped when the PR closes or merges, and the map is
    /// bounded so a long-lived engine cannot grow without limit.
    latest_heads: HashMap<String, LatestHead>,
    generation: u64,
}

impl State {
    fn prune(&mut self) {
        self.entries.retain(|url, entry| {
            if entry.updates.receiver_count() != 0 {
                return true;
            }
            if entry.terminal {
                self.latest_heads.remove(url);
            }
            false
        });
    }
}

struct LatestHead {
    sha: String,
    at: Instant,
}

const MAX_LATEST_HEADS: usize = 4096;

/// Cloneable service handle shared by the poller and future request handlers.
#[derive(Clone, Default)]
pub struct CiObservations {
    state: Arc<Mutex<State>>,
    wake: Arc<Notify>,
}

impl CiObservations {
    /// Subscribe without changing the announced head. In particular a late
    /// consumer of an older head cannot roll back a newer push announcement.
    /// Use the canonical GitHub PR URL, as stored on the owning work item.
    pub fn subscribe(&self, pr_url: &str) -> CiInterest {
        let mut state = self.state.lock().unwrap();
        state.generation += 1;
        let generation = state.generation;
        let latest = state.latest_heads.get(pr_url).map(|head| head.sha.clone());
        let entry = state.entries.entry(pr_url.to_owned()).or_insert_with(|| {
            Entry::builder()
                .generation(generation)
                .maybe_head(latest)
                .in_flight(false)
                .due(Instant::now())
                .interval(MIN_CI_INTERVAL)
                .updates(watch::channel(CiReading::Pending).0)
                .build()
        });
        let receiver = entry.updates.subscribe();
        self.wake.notify_one();
        CiInterest {
            service: self.clone(),
            pr_url: pr_url.to_owned(),
            receiver,
        }
    }

    /// Call after an authoritative push/head announcement, never from a cached
    /// consumer request. Invalidates observations AND already-started fetches.
    /// The SHA is retained even with no current interest so a later subscribe
    /// does not treat an older observed head as the latest push.
    pub fn announce_head(&self, pr_url: &str, head_sha: &str) {
        let mut state = self.state.lock().unwrap();
        let previous = state.latest_heads.insert(
            pr_url.to_owned(),
            LatestHead {
                sha: head_sha.to_owned(),
                at: Instant::now(),
            },
        );
        if state.latest_heads.len() > MAX_LATEST_HEADS
            && let Some(oldest) = state
                .latest_heads
                .iter()
                .filter(|(url, _)| {
                    url.as_str() != pr_url
                        && state
                            .entries
                            .get(*url)
                            .is_none_or(|entry| entry.updates.receiver_count() == 0)
                })
                .min_by_key(|(_, head)| head.at)
                .map(|(url, _)| url.clone())
        {
            state.latest_heads.remove(&oldest);
        }
        if previous.as_ref().is_some_and(|head| head.sha == head_sha) {
            if let Some(entry) = state.entries.get_mut(pr_url) {
                entry.head = Some(head_sha.to_owned());
            }
            return;
        }
        state.generation += 1;
        let generation = state.generation;
        if let Some(entry) = state.entries.get_mut(pr_url) {
            entry.generation = generation;
            entry.terminal = false;
            entry.head = Some(head_sha.to_owned());
            entry.in_flight = false;
            entry.due = Instant::now();
            entry.interval = MIN_CI_INTERVAL;
            entry.observed = None;
            entry.updates.send_replace(CiReading::Pending);
            self.wake.notify_one();
        }
    }

    /// A push without a verified SHA must not leave old checks authoritative.
    pub fn invalidate_head(&self, pr_url: &str) {
        let mut state = self.state.lock().unwrap();
        state.latest_heads.remove(pr_url);
        state.generation += 1;
        let generation = state.generation;
        if let Some(entry) = state.entries.get_mut(pr_url) {
            entry.generation = generation;
            entry.head = None;
            entry.observed = None;
            entry.in_flight = false;
            entry.terminal = false;
            entry.due = Instant::now();
            entry.updates.send_replace(CiReading::Pending);
        }
        self.wake.notify_one();
    }

    /// Latest push SHA announced for `pr_url`, if any. Independent of whether
    /// an interest currently exists.
    pub fn announced_head(&self, pr_url: &str) -> Option<String> {
        self.state
            .lock()
            .unwrap()
            .latest_heads
            .get(pr_url)
            .map(|head| head.sha.clone())
    }

    pub fn interested_urls(&self) -> Vec<String> {
        let mut state = self.state.lock().unwrap();
        state.prune();
        let mut urls: Vec<_> = state.entries.keys().cloned().collect();
        urls.sort();
        urls
    }

    pub fn next_due(&self) -> Option<Instant> {
        self.state
            .lock()
            .unwrap()
            .entries
            .values()
            .filter(|e| e.updates.receiver_count() != 0 && !e.in_flight)
            .map(|e| e.due)
            .min()
    }

    /// Interests whose cadence has elapsed and that are not already in flight.
    pub fn due_urls(&self) -> Vec<String> {
        self.due_within(Duration::ZERO)
    }

    /// Interests due now, plus those due within `window`. URLs still in the
    /// future are pulled forward to now so a following [`Self::claim`] can
    /// take them in the same batch — the coalescing the poller applies to
    /// staggered adaptive timers.
    pub fn due_within(&self, window: Duration) -> Vec<String> {
        let mut state = self.state.lock().unwrap();
        state.prune();
        let now = Instant::now();
        let cutoff = now + window;
        let mut urls: Vec<_> = state
            .entries
            .iter()
            .filter(|(_, e)| !e.in_flight && e.due <= cutoff)
            .map(|(url, _)| url.clone())
            .collect();
        urls.sort();
        if !window.is_zero() {
            for url in &urls {
                if let Some(entry) = state.entries.get_mut(url)
                    && entry.due > now
                {
                    entry.due = now;
                }
            }
        }
        urls
    }

    /// Push idle due interests forward so a missed claim cannot spin a waiter.
    pub fn defer_due(&self) {
        let mut state = self.state.lock().unwrap();
        let now = Instant::now();
        let later = now + MIN_CI_INTERVAL;
        for entry in state.entries.values_mut() {
            if entry.updates.receiver_count() != 0 && !entry.in_flight && entry.due <= now {
                entry.due = later;
            }
        }
    }

    pub fn is_in_flight(&self, pr_url: &str) -> bool {
        self.state
            .lock()
            .unwrap()
            .entries
            .get(pr_url)
            .is_some_and(|e| e.in_flight)
    }

    pub async fn notified(&self) {
        self.wake.notified().await;
    }

    /// Only one caller can claim a URL per interval. A claim is also a
    /// cancellation guard: dropping a timed-out pass cannot strand waiters.
    pub fn claim(&self, pr_url: &str) -> Option<CiFetch> {
        let mut state = self.state.lock().unwrap();
        let entry = state.entries.get_mut(pr_url)?;
        let started = Instant::now();
        if entry.in_flight || entry.due > started || entry.updates.receiver_count() == 0 {
            return None;
        }
        entry.in_flight = true;
        Some(CiFetch {
            service: self.clone(),
            pr_url: pr_url.to_owned(),
            generation: entry.generation,
            started,
            observed_at: SystemTime::now(),
        })
    }
}

/// Hold this for the duration of a worker request or declared interest.
pub struct CiInterest {
    service: CiObservations,
    pr_url: String,
    receiver: watch::Receiver<CiReading>,
}

impl CiInterest {
    /// Re-check eligibility immediately before acting. Previously copied
    /// observations are historical data, not permission to finish a new head.
    pub fn current(&self, expected_head: &str) -> CiReading {
        let state = self.service.state.lock().unwrap();
        let Some(entry) = state.entries.get(&self.pr_url) else {
            return CiReading::Pending;
        };
        if entry.observed.is_some_and(|at| at.elapsed() >= CI_FRESHNESS) {
            return CiReading::Stale;
        }
        match &*entry.updates.borrow() {
            CiReading::Observed(observation)
                if observation.head_sha.as_deref() == Some(expected_head)
                    || (observation.head_sha.is_none() && observation.result.is_err()) =>
            {
                CiReading::Observed(observation.clone())
            }
            _ => CiReading::Pending,
        }
    }

    /// Head reported by the retained observation, whatever head the caller
    /// expects, with the time its fetch started. `None` when nothing fresh has
    /// been observed or the probe reported no head.
    pub fn observed_head(&self) -> Option<(String, Instant)> {
        let state = self.service.state.lock().unwrap();
        let entry = state.entries.get(&self.pr_url)?;
        let at = entry.observed.filter(|at| at.elapsed() < CI_FRESHNESS)?;
        match &*entry.updates.borrow() {
            CiReading::Observed(observation) => observation.head_sha.clone().map(|head| (head, at)),
            _ => None,
        }
    }

    /// Notification only: always use `current` to validate head and freshness.
    pub async fn changed(&mut self) -> Result<(), watch::error::RecvError> {
        self.receiver.changed().await
    }
}

pub struct CiFetch {
    service: CiObservations,
    pr_url: String,
    generation: u64,
    started: Instant,
    observed_at: SystemTime,
}

impl CiFetch {
    /// Returns false only when this claim was invalidated and the probe is
    /// nonterminal; the caller then drops the result. Terminal lifecycle
    /// observations survive invalidation. A mismatched head suppresses CI
    /// briefly while GitHub catches up with a publication.
    pub fn publish(self, result: &Result<PrLifecycleProbe, String>) -> bool {
        let mut state = self.service.state.lock().unwrap();
        let terminal = result.as_ref().is_ok_and(|probe| {
            matches!(
                probe.state,
                crate::PrLifecycleState::Merged | crate::PrLifecycleState::ClosedUnmerged
            )
        });
        if state
            .entries
            .get(&self.pr_url)
            .is_none_or(|entry| entry.generation != self.generation)
        {
            return terminal;
        }
        let grace = state
            .latest_heads
            .get(&self.pr_url)
            .is_some_and(|head| head.at.elapsed() < Duration::from_secs(90));
        let head = result.as_ref().ok().and_then(|p| p.head_ref_oid.clone());
        let mismatch = state
            .entries
            .get(&self.pr_url)
            .is_some_and(|entry| entry.head.is_some() && head.is_some() && entry.head != head);
        if mismatch
            && (!grace || terminal)
            && let Some(sha) = &head
        {
            state.latest_heads.insert(
                self.pr_url.clone(),
                LatestHead {
                    sha: sha.clone(),
                    at: Instant::now(),
                },
            );
        }
        let Some(entry) = state.entries.get_mut(&self.pr_url) else {
            return terminal;
        };
        if mismatch && grace && !terminal {
            entry.in_flight = false;
            entry.observed = None;
            entry.updates.send_replace(CiReading::Pending);
            entry.due = Instant::now() + MIN_CI_INTERVAL;
            return true;
        }
        if mismatch {
            entry.head = head.clone();
        }
        entry.terminal = terminal;
        let result = result.as_ref().map_err(Clone::clone).and_then(|p| {
            if p.head_ref_oid.is_none() {
                return Err("CI probe omitted the PR head SHA".to_owned());
            }
            p.ci_checks
                .clone()
                .ok_or_else(|| "CI probe omitted check data".to_owned())
        });
        let observed_head = head.or_else(|| entry.head.clone());
        let unchanged = match &*entry.updates.borrow() {
            CiReading::Observed(old) => old.head_sha == observed_head && old.result == result,
            _ => false,
        };
        let settled = result.as_ref().is_ok_and(CiChecks::settled);
        entry.interval = if unchanged && (!settled || terminal) {
            (entry.interval * 2).min(MAX_CI_INTERVAL)
        } else {
            MIN_CI_INTERVAL
        };
        entry.observed = Some(self.started);
        entry.due = Instant::now() + entry.interval;
        entry.in_flight = false;
        entry.updates.send_replace(CiReading::Observed(Arc::new(CiObservation {
            pr_url: self.pr_url.clone(),
            head_sha: observed_head,
            observed_at: self.observed_at,
            result,
        })));
        self.service.wake.notify_one();
        true
    }
}

impl Drop for CiFetch {
    fn drop(&mut self) {
        let mut state = self.service.state.lock().unwrap();
        if let Some(entry) = state.entries.get_mut(&self.pr_url)
            && entry.generation == self.generation
            && entry.in_flight
        {
            entry.in_flight = false;
            entry.due = Instant::now() + MIN_CI_INTERVAL;
            entry.observed = Some(self.started);
            entry.updates.send_replace(CiReading::Observed(Arc::new(CiObservation {
                pr_url: self.pr_url.clone(),
                head_sha: entry.head.clone(),
                observed_at: self.observed_at,
                result: Err("CI observation fetch was cancelled before completion".to_owned()),
            })));
            self.service.wake.notify_one();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(name: &str, role: CheckRole, verdict: LeafVerdict, required: bool) -> CiCheck {
        CiCheck::builder()
            .name(name)
            .verdict(verdict)
            .required(required)
            .role(role)
            .build()
    }

    #[test]
    fn settled_requires_a_complete_ci_role_leaf() {
        let review_only = CiChecks {
            checks: vec![check("Owner Approval", CheckRole::Review, LeafVerdict::Pass, true)],
            completeness: CiCompleteness::Complete,
            required_status: OpenPrCiStatus::Clean,
        };
        assert!(!review_only.settled());

        let queue_only = CiChecks {
            checks: vec![check(
                "Trunk Merge Queue (main)",
                CheckRole::MergeQueue,
                LeafVerdict::Pass,
                true,
            )],
            completeness: CiCompleteness::Complete,
            required_status: OpenPrCiStatus::Clean,
        };
        assert!(!queue_only.settled());

        let with_ci = CiChecks {
            checks: vec![
                check("Owner Approval", CheckRole::Review, LeafVerdict::Pass, true),
                check("build", CheckRole::Ci, LeafVerdict::Pass, true),
            ],
            completeness: CiCompleteness::Complete,
            required_status: OpenPrCiStatus::Clean,
        };
        assert!(with_ci.settled());
    }

    #[test]
    fn announce_before_subscribe_is_remembered() {
        let service = CiObservations::default();
        service.announce_head("https://github.com/foo/bar/pull/1", "new");
        assert_eq!(
            service.announced_head("https://github.com/foo/bar/pull/1").as_deref(),
            Some("new")
        );
        let interest = service.subscribe("https://github.com/foo/bar/pull/1");
        assert_eq!(interest.current("new"), CiReading::Pending);
        assert_eq!(interest.current("old"), CiReading::Pending);
    }

    #[test]
    fn newer_announce_invalidates_an_older_observation() {
        let service = CiObservations::default();
        let interest = service.subscribe("https://github.com/foo/bar/pull/1");
        service.announce_head("https://github.com/foo/bar/pull/1", "old");
        service.announce_head("https://github.com/foo/bar/pull/1", "new");
        assert_eq!(
            service.announced_head("https://github.com/foo/bar/pull/1").as_deref(),
            Some("new")
        );
        assert_eq!(interest.current("old"), CiReading::Pending);
        assert_eq!(interest.current("new"), CiReading::Pending);
    }

    #[test]
    fn merged_head_remains_readable_until_interest_is_pruned() {
        let service = CiObservations::default();
        let url = "https://github.com/foo/bar/pull/1";
        let interest = service.subscribe(url);
        service.announce_head(url, "deadbeef");
        let fetch = service.claim(url).expect("subscribed PR is claimable");
        let probe = crate::PrLifecycleProbe::builder()
            .url(url.to_owned())
            .state(crate::PrLifecycleState::Merged)
            .labels(Vec::new())
            .review(crate::PrReviewState::Unknown)
            .head_ref_oid("deadbeef")
            .build();
        fetch.publish(&Ok(probe));
        assert_eq!(service.announced_head(url).as_deref(), Some("deadbeef"));
        assert!(matches!(interest.current("deadbeef"), CiReading::Observed(_)));
        drop(interest);
        service.interested_urls();
        assert!(service.announced_head(url).is_none());
    }
    fn moved_probe(url: &str, head: &str, state: crate::PrLifecycleState) -> PrLifecycleProbe {
        PrLifecycleProbe::builder()
            .url(url)
            .state(state)
            .labels(Vec::new())
            .review(crate::PrReviewState::Unknown)
            .head_ref_oid(head)
            .build()
    }

    #[tokio::test(start_paused = true)]
    async fn external_head_move_recovers_after_grace_then_merges() {
        let service = CiObservations::default();
        let url = "https://github.com/foo/bar/pull/1";
        service.announce_head(url, "published");
        let interest = service.subscribe(url);
        let moved = moved_probe(
            url,
            "external",
            crate::PrLifecycleState::Open(crate::OpenPrStatus::clean()),
        );
        assert!(service.claim(url).unwrap().publish(&Ok(moved.clone())));
        assert_eq!(interest.current("published"), CiReading::Pending);
        tokio::time::advance(Duration::from_secs(90)).await;
        assert!(service.claim(url).unwrap().publish(&Ok(moved)));
        assert_eq!(service.announced_head(url).as_deref(), Some("external"));
        assert!(matches!(interest.current("external"), CiReading::Observed(_)));
        tokio::time::advance(MIN_CI_INTERVAL).await;
        assert!(
            service
                .claim(url)
                .unwrap()
                .publish(&Ok(moved_probe(url, "merged", crate::PrLifecycleState::Merged)))
        );
        assert_eq!(service.announced_head(url).as_deref(), Some("merged"));
        drop(interest);
        service.interested_urls();
        assert!(service.announced_head(url).is_none());
    }

    #[test]
    fn terminal_results_survive_head_and_generation_changes() {
        for state in [crate::PrLifecycleState::Merged, crate::PrLifecycleState::ClosedUnmerged] {
            let service = CiObservations::default();
            let url = "https://github.com/foo/bar/pull/1";
            service.announce_head(url, "old");
            let _interest = service.subscribe(url);
            let claim = service.claim(url).unwrap();
            service.announce_head(url, "new");
            assert!(claim.publish(&Ok(moved_probe(url, "external", state.clone()))));
            assert!(
                service
                    .claim(url)
                    .unwrap()
                    .publish(&Ok(moved_probe(url, "external", state)))
            );
            assert_eq!(service.announced_head(url).as_deref(), Some("external"));
        }
    }

    #[test]
    fn unverified_push_clears_head_and_invalidates_in_flight_ci() {
        let service = CiObservations::default();
        let url = "https://github.com/foo/bar/pull/1";
        service.announce_head(url, "old");
        let interest = service.subscribe(url);
        let claim = service.claim(url).unwrap();
        service.invalidate_head(url);
        assert!(!claim.publish(&Ok(moved_probe(
            url,
            "old",
            crate::PrLifecycleState::Open(crate::OpenPrStatus::clean())
        ))));
        assert!(service.announced_head(url).is_none());
        assert_eq!(interest.current("old"), CiReading::Pending);
    }
}
