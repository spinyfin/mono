//! Bounded active-build polling (`10s -> 20s -> 30s`, max `30m`).
//!
//! Only in-flight Buildkite builds and ASC `PROCESSING` builds are polled.
//! Polling runs only while the runbook has active stream subscribers or within
//! 30 minutes of a triggered build step action (`ApproveStepAction`), and
//! cancels immediately on terminal states, `RUNBOOK_SURFACE` shutoff, or expiry.
//! `engine_state: paired_device_connected` never polls.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Mutex;
use tokio::time::Instant;

/// Progressive backoff intervals before capping at 30 seconds.
pub const POLL_BACKOFF_STEPS: &[Duration] = &[
    Duration::from_secs(10),
    Duration::from_secs(20),
    Duration::from_secs(30),
];

/// Maximum wall-clock duration any active-build poll may stay armed.
pub const DEFAULT_MAX_POLL_DURATION: Duration = Duration::from_secs(30 * 60);

/// Return the delay before attempt `attempt` (0-indexed).
/// Sequence: `0 -> 10s`, `1 -> 20s`, `2+ -> 30s`.
pub fn next_poll_delay(attempt: usize) -> Duration {
    POLL_BACKOFF_STEPS
        .get(attempt)
        .copied()
        .unwrap_or_else(|| *POLL_BACKOFF_STEPS.last().expect("non-empty backoff schedule"))
}

/// Unique key identifying a polled step within a runbook run.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PollTargetKey {
    pub run_id: String,
    pub step_id: String,
}

/// Tracking state for one armed active-build poll.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct PollTarget {
    pub work_item_id: String,
    pub key: PollTargetKey,
    pub attempt: usize,
    pub armed_at: Instant,
    pub next_due_at: Instant,
    pub max_duration: Duration,
    /// True when armed by `ApproveStepAction` (keeps polling up to 30m even
    /// if stream subscribers disconnect).
    pub action_triggered: bool,
}

impl PollTarget {
    /// Whether this target has exceeded its bounded poll lifetime.
    pub fn is_expired(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.armed_at) >= self.max_duration
    }

    /// Whether this target is allowed to poll given active subscriber presence.
    pub fn should_poll(&self, has_subscribers: bool, now: Instant) -> bool {
        !self.is_expired(now) && (has_subscribers || self.action_triggered)
    }

    /// Advance the backoff counter and schedule the next poll time.
    pub fn schedule_next(&mut self, now: Instant) {
        let delay = next_poll_delay(self.attempt);
        self.attempt = self.attempt.saturating_add(1);
        self.next_due_at = now + delay;
    }
}

/// Coordinates armed active-build polls and subscriber counts across runs.
#[derive(Clone)]
pub struct ActiveBuildPoller {
    inner: Arc<Mutex<PollerState>>,
    max_duration: Duration,
}

#[derive(Default)]
struct PollerState {
    targets: HashMap<PollTargetKey, PollTarget>,
    subscribers: HashMap<String, usize>,
}

impl Default for ActiveBuildPoller {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_POLL_DURATION)
    }
}

impl ActiveBuildPoller {
    pub fn new(max_duration: Duration) -> Self {
        Self {
            inner: Arc::new(Mutex::new(PollerState::default())),
            max_duration,
        }
    }

    /// Register or remove an active stream subscriber for `run_id`.
    pub async fn set_subscribers(&self, run_id: &str, count: usize) {
        let mut state = self.inner.lock().await;
        if count == 0 {
            state.subscribers.remove(run_id);
        } else {
            state.subscribers.insert(run_id.to_owned(), count);
        }
    }

    /// Increment active subscriber count for `run_id`.
    pub async fn add_subscriber(&self, run_id: &str) {
        let mut state = self.inner.lock().await;
        *state.subscribers.entry(run_id.to_owned()).or_insert(0) += 1;
    }

    /// Decrement active subscriber count for `run_id`.
    pub async fn remove_subscriber(&self, run_id: &str) {
        let mut state = self.inner.lock().await;
        if let Some(count) = state.subscribers.get_mut(run_id) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                state.subscribers.remove(run_id);
            }
        }
    }

    /// Arm or refresh polling for `(run_id, step_id)` at `now`.
    ///
    /// If already armed, keeps the existing `armed_at` deadline and backoff
    /// progression while upgrading `action_triggered` if requested.
    pub async fn arm(
        &self,
        work_item_id: impl Into<String>,
        run_id: impl Into<String>,
        step_id: impl Into<String>,
        action_triggered: bool,
        now: Instant,
    ) {
        let mut state = self.inner.lock().await;
        let key = PollTargetKey {
            run_id: run_id.into(),
            step_id: step_id.into(),
        };
        if let Some(existing) = state.targets.get_mut(&key) {
            existing.action_triggered |= action_triggered;
            return;
        }
        let delay = next_poll_delay(0);
        state.targets.insert(
            key.clone(),
            PollTarget {
                work_item_id: work_item_id.into(),
                key,
                attempt: 1,
                armed_at: now,
                next_due_at: now + delay,
                max_duration: self.max_duration,
                action_triggered,
            },
        );
    }

    /// Cancel polling for a specific step (e.g. on terminal build state).
    pub async fn cancel(&self, run_id: &str, step_id: &str) {
        let mut state = self.inner.lock().await;
        state.targets.remove(&PollTargetKey {
            run_id: run_id.to_owned(),
            step_id: step_id.to_owned(),
        });
    }

    /// Cancel every armed poll (e.g. when `RUNBOOK_SURFACE` is turned off).
    pub async fn cancel_all(&self) {
        let mut state = self.inner.lock().await;
        state.targets.clear();
    }

    /// Return the number of currently armed poll targets.
    pub async fn armed_count(&self) -> usize {
        self.inner.lock().await.targets.len()
    }

    /// Return snapshot of a target's current state (for diagnostics and tests).
    pub async fn get(&self, run_id: &str, step_id: &str) -> Option<PollTarget> {
        self.inner
            .lock()
            .await
            .targets
            .get(&PollTargetKey {
                run_id: run_id.to_owned(),
                step_id: step_id.to_owned(),
            })
            .cloned()
    }

    /// Collect all targets due at `now`, dropping expired or unsubscribed non-action targets.
    ///
    /// Advances each returned target's backoff deadline; callers must call
    /// [`Self::cancel`] once the check reports a terminal state (no poll hints).
    pub async fn take_due(&self, now: Instant) -> Vec<PollTarget> {
        let mut state = self.inner.lock().await;
        let subscribers = state.subscribers.clone();
        let mut due = Vec::new();
        let mut drop_keys = Vec::new();

        for (key, target) in &mut state.targets {
            let has_subs = subscribers.get(&key.run_id).copied().unwrap_or(0) > 0;
            if target.is_expired(now) || (!has_subs && !target.action_triggered) {
                drop_keys.push(key.clone());
                continue;
            }
            if now >= target.next_due_at {
                due.push(target.clone());
                target.schedule_next(now);
            }
        }
        for key in drop_keys {
            state.targets.remove(&key);
        }
        due
    }
}
