//! Guard against hammering GitHub's merge mutations while they are refused.
//!
//! Mirrors the engine's `merge_mutation_rate_limit_guard` feature flag. When
//! on, a failed merge withdrawal starts a per-PR exponential backoff during
//! which that pending disarm stands down (the obligation stays recorded and
//! is retried once the delay ends), a withdrawal skips dequeue and
//! disable-auto-merge when nothing is queued or armed, and the merge command
//! does not fall through to another mechanism after GitHub failed to answer.
//!
//! Backoff is keyed by work item so a refusal on one PR does not delay a
//! withdrawal that would have succeeded on another. The first attempt is
//! never delayed.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use boss_backoff::exponential_delay;

/// Full sweep is 60s; hot adaptive polling is 40s (`PollTier::Hot`). A
/// failed withdrawal therefore retries no sooner than three hot intervals
/// / two full sweeps, with doubling up to a quarter-hour — the same
/// envelope the poller already uses for transient per-URL probe errors
/// (`TRANSIENT_FAILURE_BASE_SECS` / `TRANSIENT_FAILURE_MAX_SECS`).
pub const DISARM_BACKOFF_INITIAL: Duration = Duration::from_secs(2 * 60);
pub const DISARM_BACKOFF_MAX: Duration = Duration::from_secs(15 * 60);

static GUARD_ENABLED: AtomicBool = AtomicBool::new(true);

/// Turn the merge-mutation rate-limit guard on or off.
pub fn set_merge_mutation_rate_limit_guard_enabled(enabled: bool) {
    let was = GUARD_ENABLED.swap(enabled, Ordering::Relaxed);
    if was != enabled {
        tracing::info!(enabled, "merge mutation rate-limit guard toggled");
    }
}

/// Whether the merge-mutation rate-limit guard is on.
pub fn merge_mutation_rate_limit_guard_enabled() -> bool {
    GUARD_ENABLED.load(Ordering::Relaxed)
}

#[derive(Debug, Clone, Copy)]
struct BackoffEntry {
    failures: u32,
    until: Instant,
}

/// Per-work-item exponential backoff for failed merge withdrawals.
#[derive(Debug, Default)]
pub struct DisarmBackoff {
    by_id: Mutex<HashMap<String, BackoffEntry>>,
}

impl DisarmBackoff {
    pub fn new() -> Self {
        Self {
            by_id: Mutex::new(HashMap::new()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, BackoffEntry>> {
        self.by_id.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Delay after `failures` consecutive refusals (`failures >= 1`).
    pub fn delay_after(failures: u32) -> Duration {
        let doublings = failures.saturating_sub(1);
        exponential_delay(DISARM_BACKOFF_INITIAL, DISARM_BACKOFF_MAX, doublings)
    }

    /// Record a refusal for `work_item_id` at `now`. Returns the delay until
    /// the next attempt.
    pub fn note_failure(&self, work_item_id: &str, now: Instant) -> Duration {
        let mut map = self.lock();
        map.retain(|id, entry| id == work_item_id || now < entry.until);
        let failures = map.get(work_item_id).map(|entry| entry.failures).unwrap_or(0) + 1;
        let delay = Self::delay_after(failures);
        map.insert(
            work_item_id.to_owned(),
            BackoffEntry {
                failures,
                until: now + delay,
            },
        );
        delay
    }

    /// Whether `work_item_id` should skip a withdrawal attempt at `now`.
    pub fn cooling_down(&self, work_item_id: &str, now: Instant) -> bool {
        let map = self.lock();
        map.get(work_item_id).is_some_and(|entry| now < entry.until)
    }

    /// Forget backoff after a successful withdrawal (or a retired obligation).
    pub fn clear(&self, work_item_id: &str) {
        self.lock().remove(work_item_id);
    }

    /// Pretend the delay has elapsed so a later attempt can run in tests.
    pub fn expire(&self, work_item_id: &str, now: Instant) {
        let mut map = self.lock();
        if let Some(entry) = map.get_mut(work_item_id) {
            entry.until = now;
        }
    }
}

static DISARM_BACKOFF: OnceLock<DisarmBackoff> = OnceLock::new();

fn disarm_backoff() -> &'static DisarmBackoff {
    DISARM_BACKOFF.get_or_init(DisarmBackoff::new)
}

/// Record that a merge withdrawal failed: that work item stands down for
/// [`DisarmBackoff::delay_after`] the new consecutive-failure count.
pub fn note_merge_disarm_failure(work_item_id: &str) {
    if !merge_mutation_rate_limit_guard_enabled() {
        return;
    }
    let delay = disarm_backoff().note_failure(work_item_id, Instant::now());
    tracing::warn!(
        work_item_id,
        backoff_secs = delay.as_secs(),
        "merge withdrawal failed; backing off this pending disarm"
    );
}

/// Record that GitHub rate limited or did not answer a merge withdrawal.
pub fn note_merge_disarm_unanswered(work_item_id: &str) {
    note_merge_disarm_failure(work_item_id);
}

/// Whether this work item's pending merge disarm should wait.
pub fn merge_disarm_cooling_down(work_item_id: &str) -> bool {
    merge_mutation_rate_limit_guard_enabled() && disarm_backoff().cooling_down(work_item_id, Instant::now())
}

/// Drop backoff after the obligation is finished or a later attempt should
/// run immediately.
pub fn clear_merge_disarm_backoff(work_item_id: &str) {
    disarm_backoff().clear(work_item_id);
}

/// Treat this work item's backoff as elapsed without waiting.
pub fn expire_merge_disarm_backoff(work_item_id: &str) {
    disarm_backoff().expire(work_item_id, Instant::now());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delay_doubles_from_two_minutes_and_caps_at_fifteen() {
        assert_eq!(DisarmBackoff::delay_after(1), Duration::from_secs(2 * 60));
        assert_eq!(DisarmBackoff::delay_after(2), Duration::from_secs(4 * 60));
        assert_eq!(DisarmBackoff::delay_after(3), Duration::from_secs(8 * 60));
        assert_eq!(DisarmBackoff::delay_after(4), Duration::from_secs(15 * 60));
        assert_eq!(DisarmBackoff::delay_after(99), Duration::from_secs(15 * 60));
    }

    #[test]
    fn first_attempt_is_not_cooling_and_a_failure_starts_backoff() {
        let backoff = DisarmBackoff::new();
        let now = Instant::now();
        assert!(!backoff.cooling_down("a", now));
        let delay = backoff.note_failure("a", now);
        assert_eq!(delay, DISARM_BACKOFF_INITIAL);
        assert!(backoff.cooling_down("a", now));
        assert!(backoff.cooling_down("a", now + delay - Duration::from_secs(1)));
        assert!(!backoff.cooling_down("a", now + delay));
    }

    #[test]
    fn a_later_failure_on_the_same_item_extends_the_delay() {
        let backoff = DisarmBackoff::new();
        let now = Instant::now();
        backoff.note_failure("a", now);
        let after_first = now + DISARM_BACKOFF_INITIAL;
        assert!(!backoff.cooling_down("a", after_first));
        let delay = backoff.note_failure("a", after_first);
        assert_eq!(delay, Duration::from_secs(4 * 60));
        assert!(backoff.cooling_down("a", after_first + Duration::from_secs(2 * 60)));
        assert!(!backoff.cooling_down("a", after_first + delay));
    }

    #[test]
    fn backoff_on_one_item_does_not_delay_another() {
        let backoff = DisarmBackoff::new();
        let now = Instant::now();
        backoff.note_failure("a", now);
        assert!(backoff.cooling_down("a", now));
        assert!(
            !backoff.cooling_down("b", now),
            "a successful disarm on another PR is not delayed"
        );
    }

    #[test]
    fn clear_lets_the_next_attempt_run_immediately() {
        let backoff = DisarmBackoff::new();
        let now = Instant::now();
        backoff.note_failure("a", now);
        backoff.clear("a");
        assert!(!backoff.cooling_down("a", now));
        let delay = backoff.note_failure("a", now);
        assert_eq!(
            delay, DISARM_BACKOFF_INITIAL,
            "a new obligation starts at the initial delay"
        );
    }
}
