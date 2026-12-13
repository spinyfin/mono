//! Guard against hammering GitHub's merge mutations while they are refused.
//!
//! Mirrors the engine's `merge_mutation_rate_limit_guard` feature flag. When
//! on, a rate-limited or unanswered merge withdrawal starts an engine-wide
//! cooldown during which the pending-disarm drain stands down (the pending
//! withdrawals stay recorded and are retried once it ends), and the merge
//! command does not fall through to another mechanism after GitHub failed to
//! answer.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// How long the pending-disarm drain stands down after GitHub rate limits or
/// fails to answer a merge withdrawal.
pub const MERGE_DISARM_COOLDOWN: Duration = Duration::from_secs(12 * 60);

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

/// An in-memory cooldown deadline.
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

    /// Whether the cooldown is still running at `now`.
    pub fn active(&self, now: Instant) -> bool {
        let guard = self.until.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.is_some_and(|until| now < until)
    }
}

static DISARM_COOLDOWN: Cooldown = Cooldown::new();

/// Record that GitHub rate limited or did not answer a merge withdrawal: the
/// pending-disarm drain stands down for [`MERGE_DISARM_COOLDOWN`].
pub fn note_merge_disarm_unanswered() {
    DISARM_COOLDOWN.start(Instant::now(), MERGE_DISARM_COOLDOWN);
    tracing::warn!(
        cooldown_secs = MERGE_DISARM_COOLDOWN.as_secs(),
        "merge withdrawal was rate limited or unanswered; pausing pending merge disarms"
    );
}

/// Whether pending merge disarms should wait (guard on and cooling down).
pub fn merge_disarm_cooling_down() -> bool {
    merge_mutation_rate_limit_guard_enabled() && DISARM_COOLDOWN.active(Instant::now())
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
}
