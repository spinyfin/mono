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
    /// First time a GitHub head disagreed with the announced one. Cleared
    /// when they match. [`CiInterest::current`] turns a waiter of the
    /// announced head from Pending to Stale once this outlives
    /// [`CI_FRESHNESS`], so a head that moved without `announce_head`
    /// cannot hang waiters while polling continues.
    mismatch_since: Option<Instant>,
    updates: watch::Sender<CiReading>,
}

#[derive(Default)]
struct State {
    entries: HashMap<String, Entry>,
    generation: u64,
}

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
        let entry = state.entries.entry(pr_url.to_owned()).or_insert_with(|| {
            Entry::builder()
                .generation(generation)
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
    /// No retained interest means no cached result exists to invalidate.
    pub fn announce_head(&self, pr_url: &str, head_sha: &str) {
        let mut state = self.state.lock().unwrap();
        state.generation += 1;
        let generation = state.generation;
        if let Some(entry) = state.entries.get_mut(pr_url)
            && entry.head.as_deref() != Some(head_sha)
        {
            entry.generation = generation;
            entry.head = Some(head_sha.to_owned());
            entry.in_flight = false;
            entry.due = Instant::now();
            entry.interval = MIN_CI_INTERVAL;
            entry.observed = None;
            entry.mismatch_since = None;
            entry.updates.send_replace(CiReading::Pending);
            self.wake.notify_one();
        }
    }

    pub fn interested_urls(&self) -> Vec<String> {
        let mut state = self.state.lock().unwrap();
        state.entries.retain(|_, e| e.updates.receiver_count() != 0);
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
        state.entries.retain(|_, e| e.updates.receiver_count() != 0);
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
        // Announced head never arrived; GitHub has been on a different head
        // long enough that waiting further cannot help this consumer.
        if entry.head.as_deref() == Some(expected_head)
            && entry.mismatch_since.is_some_and(|at| at.elapsed() >= CI_FRESHNESS)
        {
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
    /// Returns false only when this fetch was invalidated by a newer
    /// `announce_head` (generation changed). That response must not reach
    /// lifecycle writes.
    ///
    /// A GitHub head that differs from the announced one is still published,
    /// tagged with GitHub's head. [`CiInterest::current`] rejects it for a
    /// consumer expecting the announced head, the normal unchanged-result
    /// backoff applies, and waiters of the announced head become Stale once
    /// the mismatch outlives [`CI_FRESHNESS`].
    pub fn publish(self, result: &Result<PrLifecycleProbe, String>) -> bool {
        let mut state = self.service.state.lock().unwrap();
        let Some(entry) = state.entries.get_mut(&self.pr_url) else {
            return false;
        };
        if entry.generation != self.generation {
            return false;
        }
        let head = result.as_ref().ok().and_then(|p| p.head_ref_oid.clone());
        if entry.head.is_some() && head.is_some() && entry.head != head {
            if entry.mismatch_since.is_none() {
                entry.mismatch_since = Some(self.started);
            }
        } else {
            entry.mismatch_since = None;
        }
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
        entry.interval = if unchanged && !settled {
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
}
