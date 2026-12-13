//! Guard against hammering GitHub's merge mutations while they are refused.
//!
//! Mirrors the engine's `merge_mutation_rate_limit_guard` feature flag. When
//! on:
//! - a rate-limited or unanswered merge withdrawal starts an engine-wide
//!   cooldown (`MERGE_DISARM_COOLDOWN`) during which all pending disarms stand
//!   down before probing or mutating (GitHub rate limits are account-wide),
//! - any failed merge withdrawal also records a per-PR exponential backoff
//!   (`DisarmBackoff`) so a single PR's repeated non-rate-limit failure backs
//!   off without delaying withdrawals on other PRs,
//! - a withdrawal skips dequeue and disable-auto-merge when nothing is queued
//!   or armed, and
//! - the merge command does not fall through to another mechanism after GitHub
//!   failed to answer.
//!
//! The first attempt on a PR is never delayed unless the engine-wide
//! rate-limit cooldown is active.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use boss_backoff::exponential_delay;

/// How long the pending-disarm drain stands down engine-wide after GitHub rate
/// limits or fails to answer a merge withdrawal.
pub const MERGE_DISARM_COOLDOWN: Duration = Duration::from_secs(12 * 60);

/// Provisional per-PR disarm backoff defaults aligned with the poller's
/// configured cadences (40s `PollTier::Hot` adaptive poll, 60s full sweep) and
/// the existing transient per-URL probe backoff
/// (`TRANSIENT_FAILURE_BASE_SECS` / `TRANSIENT_FAILURE_MAX_SECS`).
///
/// Calibration against measured live production disarm traffic and an explicit
/// traffic margin is deferred: worker sessions cannot access production
/// telemetry or databases.
pub const DISARM_BACKOFF_INITIAL: Duration = Duration::from_secs(2 * 60);
pub const DISARM_BACKOFF_MAX: Duration = Duration::from_secs(15 * 60);

/// Drop per-PR backoff entries only after they have sat past their deadline
/// for this long without another failure or `clear()`, so an item due to retry
/// keeps its consecutive-failure count while abandoned obligations cannot leak
/// unboundedly.
const DISARM_BACKOFF_STALE_AFTER: Duration = Duration::from_secs(24 * 60 * 60);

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

/// An in-memory engine-wide cooldown deadline for account-wide GitHub refusals.
#[derive(Debug, Default)]
pub struct Cooldown {
    until: Mutex<Option<Instant>>,
}

impl Cooldown {
    pub const fn new() -> Self {
        Self {
            until: Mutex::new(None),
        }
    }

    /// Start (or extend) the cooldown so it lasts `duration` from `now`.
    pub fn start(&self, now: Instant, duration: Duration) {
        let until = now + duration;
        let mut guard = self.until.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.is_none_or(|current| current < until) {
            *guard = Some(until);
        }
    }

    /// Whether `now` is still before the cooldown deadline.
    pub fn active(&self, now: Instant) -> bool {
        let guard = self.until.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.is_some_and(|until| now < until)
    }

    /// Pretend the cooldown has elapsed so a later attempt can run in tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn expire(&self, now: Instant) {
        let mut guard = self.until.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.is_some() {
            *guard = Some(now);
        }
    }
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
        map.retain(|id, entry| {
            id == work_item_id || now.saturating_duration_since(entry.until) < DISARM_BACKOFF_STALE_AFTER
        });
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
    #[cfg(any(test, feature = "test-support"))]
    pub fn expire(&self, work_item_id: &str, now: Instant) {
        let mut map = self.lock();
        if let Some(entry) = map.get_mut(work_item_id) {
            entry.until = now;
        }
    }
}

static DISARM_COOLDOWN: Cooldown = Cooldown::new();
static MERGE_COOLDOWN: Cooldown = Cooldown::new();

/// Whether a failed GitHub command message indicates a rate limit or abuse throttle.
pub fn is_rate_limit_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("rate limit") || lower.contains("rate_limit") || lower.contains("abuse detection")
}

static DISARM_BACKOFF: OnceLock<DisarmBackoff> = OnceLock::new();

#[cfg(any(test, feature = "test-support"))]
tokio::task_local! {
    static TASK_DISARM_COOLDOWN: std::sync::Arc<Cooldown>;
}

fn with_disarm_cooldown<R>(f: impl FnOnce(&Cooldown) -> R) -> R {
    #[cfg(any(test, feature = "test-support"))]
    if let Ok(cooldown) = TASK_DISARM_COOLDOWN.try_with(std::sync::Arc::clone) {
        return f(&cooldown);
    }
    f(&DISARM_COOLDOWN)
}

fn disarm_backoff() -> &'static DisarmBackoff {
    DISARM_BACKOFF.get_or_init(DisarmBackoff::new)
}

/// Scope an isolated engine-wide disarm cooldown around a test future so
/// parallel tests that trigger rate-limit stand-down do not interfere.
#[cfg(any(test, feature = "test-support"))]
pub async fn with_isolated_merge_disarm_cooldown<F: std::future::Future>(fut: F) -> F::Output {
    TASK_DISARM_COOLDOWN
        .scope(std::sync::Arc::new(Cooldown::new()), fut)
        .await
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

/// Record that GitHub rate limited or did not answer a merge withdrawal:
/// pauses pending disarms engine-wide for [`MERGE_DISARM_COOLDOWN`] and also
/// records the failure against `work_item_id`'s per-PR backoff.
pub fn note_merge_disarm_unanswered(work_item_id: &str) {
    if !merge_mutation_rate_limit_guard_enabled() {
        return;
    }
    let now = Instant::now();
    with_disarm_cooldown(|cooldown| cooldown.start(now, MERGE_DISARM_COOLDOWN));
    let delay = disarm_backoff().note_failure(work_item_id, now);
    tracing::warn!(
        work_item_id,
        cooldown_secs = MERGE_DISARM_COOLDOWN.as_secs(),
        backoff_secs = delay.as_secs(),
        "merge withdrawal was rate limited or unanswered; pausing pending merge disarms"
    );
}

/// Whether the engine-wide merge-disarm cooldown is active.
pub fn merge_disarm_global_cooling_down() -> bool {
    merge_mutation_rate_limit_guard_enabled() && with_disarm_cooldown(|cooldown| cooldown.active(Instant::now()))
}

/// Whether this work item's pending merge disarm should wait (either because
/// the engine-wide rate-limit cooldown is active or this work item is in
/// per-PR backoff).
pub fn merge_disarm_cooling_down(work_item_id: &str) -> bool {
    if !merge_mutation_rate_limit_guard_enabled() {
        return false;
    }
    let now = Instant::now();
    with_disarm_cooldown(|cooldown| cooldown.active(now)) || disarm_backoff().cooling_down(work_item_id, now)
}

/// Drop backoff after the obligation is finished or a later attempt should
/// run immediately.
pub fn clear_merge_disarm_backoff(work_item_id: &str) {
    disarm_backoff().clear(work_item_id);
}

/// Treat this work item's per-PR backoff as elapsed without waiting.
#[cfg(any(test, feature = "test-support"))]
pub fn expire_merge_disarm_backoff(work_item_id: &str) {
    disarm_backoff().expire(work_item_id, Instant::now());
}

/// Treat the engine-wide disarm cooldown as elapsed without waiting.
#[cfg(any(test, feature = "test-support"))]
pub fn expire_merge_disarm_cooldown() {
    with_disarm_cooldown(|cooldown| cooldown.expire(Instant::now()));
}

/// Process-wide cooldown shared by automatic merge/enqueue retries after
/// GitHub rate limits a merge mutation.
pub fn merge_mutation_cooldown() -> &'static Cooldown {
    &MERGE_COOLDOWN
}

/// Record that GitHub rate limited a merge/enqueue mutation: automatic merge
/// retries stand down for [`MERGE_DISARM_COOLDOWN`].
pub fn note_merge_mutation_rate_limited() {
    MERGE_COOLDOWN.start(Instant::now(), MERGE_DISARM_COOLDOWN);
    tracing::warn!(
        cooldown_secs = MERGE_DISARM_COOLDOWN.as_secs(),
        "GitHub rate limited a merge mutation; pausing automatic merge retries"
    );
}

/// Whether automatic merge/enqueue retries should wait (guard on and cooling down).
pub fn merge_mutation_cooling_down() -> bool {
    merge_mutation_rate_limit_guard_enabled() && MERGE_COOLDOWN.active(Instant::now())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cooldown_is_inactive_until_started_and_expires() {
        let cooldown = Cooldown::new();
        let now = Instant::now();
        assert!(!cooldown.active(now));
        cooldown.start(now, MERGE_DISARM_COOLDOWN);
        assert!(cooldown.active(now));
        assert!(cooldown.active(now + MERGE_DISARM_COOLDOWN - Duration::from_secs(1)));
        assert!(!cooldown.active(now + MERGE_DISARM_COOLDOWN));
    }

    #[test]
    fn a_later_failure_extends_but_never_shortens_the_cooldown() {
        let cooldown = Cooldown::new();
        let now = Instant::now();
        cooldown.start(now, Duration::from_secs(600));
        cooldown.start(now, Duration::from_secs(60));
        assert!(cooldown.active(now + Duration::from_secs(300)));
        cooldown.start(now + Duration::from_secs(300), Duration::from_secs(600));
        assert!(cooldown.active(now + Duration::from_secs(700)));
        assert!(!cooldown.active(now + Duration::from_secs(900)));
    }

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
    fn recording_one_failure_preserves_other_due_items_backoff_history() {
        let backoff = DisarmBackoff::new();
        let t0 = Instant::now();
        assert_eq!(backoff.note_failure("a", t0), Duration::from_secs(2 * 60));
        assert_eq!(backoff.note_failure("b", t0), Duration::from_secs(2 * 60));

        // Both items are due at t1; failing "a" first must not wipe "b"'s failure count.
        let t1 = t0 + Duration::from_secs(2 * 60);
        assert!(!backoff.cooling_down("a", t1));
        assert!(!backoff.cooling_down("b", t1));
        assert_eq!(backoff.note_failure("a", t1), Duration::from_secs(4 * 60));
        assert_eq!(backoff.note_failure("b", t1), Duration::from_secs(4 * 60));

        // Both continue escalating through 8m and 15m.
        let t2 = t1 + Duration::from_secs(4 * 60);
        assert_eq!(backoff.note_failure("a", t2), Duration::from_secs(8 * 60));
        assert_eq!(backoff.note_failure("b", t2), Duration::from_secs(8 * 60));

        // An abandoned entry well past the staleness TTL is eventually pruned.
        let t_stale = t2 + Duration::from_secs(8 * 60) + DISARM_BACKOFF_STALE_AFTER;
        assert_eq!(backoff.note_failure("a", t_stale), Duration::from_secs(15 * 60));
        assert_eq!(backoff.note_failure("b", t_stale), DISARM_BACKOFF_INITIAL);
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
