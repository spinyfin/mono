//! Continuous-idle tracking and graceful reaping for secondary
//! `device:<device_id>` coordinator instances.
//!
//! The tracker and sweep live here, away from the engine app/core crates, so
//! the reaping policy stays small and independently testable. The engine
//! supplies a narrow [`SecondaryIdleRuntime`] adapter for live-service
//! inspection, per-instance lifecycle locks, handoff delivery, and teardown.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use tokio::sync::Mutex;

use crate::{CoordinatorInstanceId, MAIN_COORDINATOR_INSTANCE_ID};

/// One live secondary coordinator observation used by the idle policy.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct SecondaryIdleActivity {
    pub instance_id: String,
    pub generation_id: String,
    pub quiescent: bool,
    pub last_wire_seq: u64,
    pub last_intent_seq: u64,
    /// Sequence of the newest operator message. The engine's idle-handoff
    /// prompt does not advance this, so a completed user turn during the
    /// handoff window is still visible after the instance is quiescent again.
    #[builder(default)]
    pub last_operator_seq: u64,
    /// Number of open `WatchConversation` streams. A watched conversation is
    /// never reaped, so reconnecting to it cannot spawn a replacement.
    pub active_watchers: usize,
}

impl SecondaryIdleActivity {
    fn activity_marker(&self) -> (u64, u64) {
        (self.last_wire_seq, self.last_intent_seq)
    }
}

/// How many failed idle-handoff attempts a quiet secondary is allowed before
/// the reaper stops prompting it. The instance stays running so its context is
/// not discarded; a new operator message or a new generation allows it to be
/// prompted again.
pub const MAX_IDLE_HANDOFF_FAILURES: u32 = 3;

/// Outcome of asking a quiet secondary to write a fresh handoff.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleHandoffResult {
    /// A fresh handoff was written; the instance may be frozen and stopped.
    Written,
    /// No live tmux session or pane exists, so there is nothing to prompt.
    /// Safe to stop (the record is still retained for the next ensure).
    NoSession,
    /// The session is alive but did not write a usable handoff. Leave it
    /// running and retry, bounded by [`MAX_IDLE_HANDOFF_FAILURES`].
    Failed,
}

/// Outcome of the engine's under-lock, atomic quiescence check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReapPreparation {
    /// The service is frozen and safe to stop.
    Ready,
    /// The generation changed or became busy; leave it running.
    Busy,
    /// `client_api_limits` was disabled while the sweep was in flight.
    Disabled,
}

/// Engine operations the idle reaper needs. Implementations must serialize
/// `prepare_reap`/`stop_instance` with the instance's other lifecycle work by
/// holding the lock returned from [`Self::instance_lock`].
#[async_trait]
pub trait SecondaryIdleRuntime: Send + Sync {
    /// `None` when `client_api_limits` is off.
    fn idle_timeout(&self) -> Option<Duration>;

    /// Every secondary with a live chat service.
    async fn list_live_secondaries(&self) -> Vec<SecondaryIdleActivity>;

    /// Stable per-instance lifecycle lock.
    fn instance_lock(&self, instance_id: &str) -> Arc<Mutex<()>>;

    /// Current live activity, or `Ok(None)` when the service is gone.
    async fn live_activity(&self, instance_id: &str) -> Result<Option<SecondaryIdleActivity>, String>;

    /// Non-destructive DB/tmux preflight before asking the coordinator to
    /// write a handoff.
    async fn preflight_reap(&self, instance_id: &str) -> Result<(), String>;
    /// Ask the outgoing session to write a fresh handoff.
    async fn request_idle_handoff(&self, instance_id: &str) -> Result<IdleHandoffResult, String>;

    /// Recheck flags/generation and atomically freeze a quiescent service.
    async fn prepare_reap(&self, instance_id: &str, generation_id: &str) -> Result<ReapPreparation, String>;

    /// Detach the live service and tear down tmux. Returns an error after the
    /// service has been detached; the reaper then retries teardown.
    async fn stop_instance(&self, instance_id: &str) -> Result<(), String>;
}

/// Tracks continuous idleness of secondary `device:<id>` coordinator instances
/// so the engine can reap quiet instances after `T_idle` when `client_api_limits`
/// is enabled. `main` is never tracked or returned as due.
#[derive(Debug, Default)]
pub struct SecondaryIdleTracker {
    entries: BTreeMap<String, SecondaryIdleEntry>,
    /// Kept apart from `entries`: a failed handoff is itself a model turn, so
    /// it restarts the idle window and would otherwise reset its own count.
    handoff_failures: BTreeMap<String, HandoffFailures>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SecondaryIdleEntry {
    generation_id: String,
    idle_since: Instant,
    activity_marker: (u64, u64),
}

/// Failed handoff attempts against one generation with no operator message in
/// between.
#[derive(Debug, Clone, PartialEq, Eq)]
struct HandoffFailures {
    generation_id: String,
    operator_seq: u64,
    count: u32,
}

impl HandoffFailures {
    fn applies_to(&self, generation_id: &str, operator_seq: u64) -> bool {
        self.generation_id == generation_id && self.operator_seq == operator_seq
    }
}

impl SecondaryIdleTracker {
    /// Clears all tracked idle windows (e.g. when `client_api_limits` is turned
    /// off so re-enabling starts a fresh window rather than reaping immediately).
    pub fn clear(&mut self) {
        self.entries.clear();
        self.handoff_failures.clear();
    }

    /// Drops tracking for instances that are no longer live.
    pub fn retain_live(&mut self, live_ids: &BTreeSet<String>) {
        self.entries.retain(|id, _| live_ids.contains(id));
        self.handoff_failures.retain(|id, _| live_ids.contains(id));
    }

    /// Records one observation of `instance_id` and returns `true` when the
    /// same `generation_id` has remained continuously quiescent with an
    /// unchanged `(last_wire_seq, last_intent_seq)` marker for at least
    /// `idle_timeout`. Never returns `true` for `main`.
    pub fn observe(
        &mut self,
        instance_id: &str,
        generation_id: &str,
        quiescent: bool,
        activity_marker: (u64, u64),
        now: Instant,
        idle_timeout: Duration,
    ) -> bool {
        if instance_id == MAIN_COORDINATOR_INSTANCE_ID || !quiescent {
            self.entries.remove(instance_id);
            return false;
        }
        match self.entries.get_mut(instance_id) {
            Some(entry) if entry.generation_id == generation_id && entry.activity_marker == activity_marker => {
                now.saturating_duration_since(entry.idle_since) >= idle_timeout
            }
            Some(entry) => {
                entry.generation_id.clear();
                entry.generation_id.push_str(generation_id);
                entry.idle_since = now;
                entry.activity_marker = activity_marker;
                false
            }
            None => {
                self.entries.insert(
                    instance_id.to_owned(),
                    SecondaryIdleEntry {
                        generation_id: generation_id.to_owned(),
                        idle_since: now,
                        activity_marker,
                    },
                );
                false
            }
        }
    }

    /// Removes a reaped instance so a later respawn starts a fresh idle window.
    pub fn remove(&mut self, instance_id: &str) {
        self.entries.remove(instance_id);
    }

    fn handoff_failures(&self, instance_id: &str, generation_id: &str, operator_seq: u64) -> u32 {
        self.handoff_failures
            .get(instance_id)
            .filter(|failures| failures.applies_to(generation_id, operator_seq))
            .map_or(0, |failures| failures.count)
    }

    fn note_handoff_failure(&mut self, instance_id: &str, generation_id: &str, operator_seq: u64) -> u32 {
        let count = self
            .handoff_failures(instance_id, generation_id, operator_seq)
            .saturating_add(1);
        self.handoff_failures.insert(
            instance_id.to_owned(),
            HandoffFailures {
                generation_id: generation_id.to_owned(),
                operator_seq,
                count,
            },
        );
        count
    }

    pub fn tracked_count(&self) -> usize {
        self.entries.len()
    }
}

/// Owns secondary idle tracking, pending tmux retries, and the sweep that
/// combines them. All mutable bookkeeping uses short-lived locks; no lock is
/// held across an await.
#[derive(Debug, Default)]
pub struct SecondaryIdleReaper {
    tracker: StdMutex<SecondaryIdleTracker>,
    pending_teardown: StdMutex<BTreeSet<String>>,
    sweep_lock: Mutex<()>,
}

impl SecondaryIdleReaper {
    /// One full sweep: retry detached tmux teardown, then reap quiet
    /// secondaries whose handoff completed and whose service is still idle.
    pub async fn sweep<R: SecondaryIdleRuntime + ?Sized>(&self, runtime: &R, now: Instant) -> usize {
        let _sweep_guard = self.sweep_lock.lock().await;
        let mut reaped = self.retry_pending_teardown(runtime).await;
        let Some(idle_timeout) = runtime.idle_timeout() else {
            self.tracker.lock().expect("secondary idle tracker").clear();
            return reaped;
        };

        let live: Vec<SecondaryIdleActivity> = runtime
            .list_live_secondaries()
            .await
            .into_iter()
            .filter(|activity| is_secondary(&activity.instance_id))
            .collect();
        let live_ids: BTreeSet<String> = live.iter().map(|activity| activity.instance_id.clone()).collect();
        self.tracker
            .lock()
            .expect("secondary idle tracker")
            .retain_live(&live_ids);

        for activity in live {
            if activity.active_watchers > 0 {
                self.tracker
                    .lock()
                    .expect("secondary idle tracker")
                    .remove(&activity.instance_id);
                continue;
            }
            if !self.observe(&activity, now, idle_timeout) {
                continue;
            }

            // Recheck the flag and watchers before each handoff request so a
            // flip or a newly attached watch during an earlier instance's
            // handoff is seen before we prompt this one.
            let Some(idle_timeout) = runtime.idle_timeout() else {
                self.tracker.lock().expect("secondary idle tracker").clear();
                return reaped;
            };
            let pre_handoff = match runtime.live_activity(&activity.instance_id).await {
                Ok(Some(current)) => current,
                Ok(None) => {
                    self.tracker
                        .lock()
                        .expect("secondary idle tracker")
                        .remove(&activity.instance_id);
                    continue;
                }
                Err(error) => {
                    tracing::warn!(
                        instance_id = %activity.instance_id,
                        %error,
                        "could not recheck idle secondary coordinator before handoff"
                    );
                    continue;
                }
            };
            if pre_handoff.active_watchers > 0 {
                self.tracker
                    .lock()
                    .expect("secondary idle tracker")
                    .remove(&activity.instance_id);
                continue;
            }
            // The listing may predate an earlier instance's handoff wait, so
            // the idle window must still hold for what is there now.
            if !self.observe(&pre_handoff, now, idle_timeout) {
                continue;
            }

            // A handoff is an actual model turn, so wire/intent sequence
            // advance is expected. User activity is the last operator
            // message, compared after the handoff returns.
            let user_marker = pre_handoff.last_operator_seq;
            let failures = self.tracker.lock().expect("secondary idle tracker").handoff_failures(
                &activity.instance_id,
                &activity.generation_id,
                user_marker,
            );
            if failures >= MAX_IDLE_HANDOFF_FAILURES {
                continue;
            }
            if let Err(error) = runtime.preflight_reap(&activity.instance_id).await {
                tracing::warn!(
                    instance_id = %activity.instance_id,
                    %error,
                    "idle secondary coordinator reap preflight failed; will retry"
                );
                continue;
            }
            let failure = match runtime.request_idle_handoff(&activity.instance_id).await {
                Ok(IdleHandoffResult::Written) => None,
                Ok(IdleHandoffResult::NoSession) => {
                    tracing::info!(
                        instance_id = %activity.instance_id,
                        "idle secondary coordinator has no live session; stopping without a handoff"
                    );
                    None
                }
                Ok(IdleHandoffResult::Failed) => Some("no fresh handoff was written".to_owned()),
                Err(error) => Some(error),
            };
            if let Some(error) = failure {
                let failures = self
                    .tracker
                    .lock()
                    .expect("secondary idle tracker")
                    .note_handoff_failure(&activity.instance_id, &activity.generation_id, user_marker);
                tracing::warn!(
                    instance_id = %activity.instance_id,
                    %error,
                    failures,
                    max_failures = MAX_IDLE_HANDOFF_FAILURES,
                    "idle secondary coordinator handoff failed; leaving it running"
                );
                if failures >= MAX_IDLE_HANDOFF_FAILURES {
                    tracing::warn!(
                        instance_id = %activity.instance_id,
                        "giving up on the idle handoff until the next operator message; leaving the instance running"
                    );
                }
                continue;
            }

            let lock = runtime.instance_lock(&activity.instance_id);
            let _guard = lock.lock().await;

            if runtime.idle_timeout().is_none() {
                self.tracker.lock().expect("secondary idle tracker").clear();
                return reaped;
            }
            let current = match runtime.live_activity(&activity.instance_id).await {
                Ok(Some(current)) => current,
                Ok(None) => {
                    self.tracker
                        .lock()
                        .expect("secondary idle tracker")
                        .remove(&activity.instance_id);
                    continue;
                }
                Err(error) => {
                    tracing::warn!(
                        instance_id = %activity.instance_id,
                        %error,
                        "could not recheck idle secondary coordinator after handoff"
                    );
                    continue;
                }
            };
            if current.generation_id != activity.generation_id {
                self.observe(&current, now, idle_timeout);
                continue;
            }
            if current.active_watchers > 0 {
                self.tracker
                    .lock()
                    .expect("secondary idle tracker")
                    .remove(&activity.instance_id);
                continue;
            }
            if current.last_operator_seq != user_marker {
                tracing::info!(
                    instance_id = %activity.instance_id,
                    before = user_marker,
                    after = current.last_operator_seq,
                    "user activity during idle handoff; leaving the instance running"
                );
                self.observe(&current, now, idle_timeout);
                continue;
            }

            match runtime
                .prepare_reap(&activity.instance_id, &activity.generation_id)
                .await
            {
                Ok(ReapPreparation::Ready) => {}
                Ok(ReapPreparation::Busy) => {
                    self.tracker
                        .lock()
                        .expect("secondary idle tracker")
                        .remove(&activity.instance_id);
                    continue;
                }
                Ok(ReapPreparation::Disabled) => {
                    self.tracker.lock().expect("secondary idle tracker").clear();
                    return reaped;
                }
                Err(error) => {
                    tracing::warn!(
                        instance_id = %activity.instance_id,
                        %error,
                        "could not prepare idle secondary coordinator for reap"
                    );
                    continue;
                }
            }

            match runtime.stop_instance(&activity.instance_id).await {
                Ok(()) => {
                    self.tracker
                        .lock()
                        .expect("secondary idle tracker")
                        .remove(&activity.instance_id);
                    self.pending_teardown
                        .lock()
                        .expect("pending secondary teardown")
                        .remove(&activity.instance_id);
                    tracing::info!(
                        instance_id = %activity.instance_id,
                        idle_timeout_secs = idle_timeout.as_secs(),
                        "reaped idle secondary coordinator instance"
                    );
                    reaped += 1;
                }
                Err(error) => {
                    self.tracker
                        .lock()
                        .expect("secondary idle tracker")
                        .remove(&activity.instance_id);
                    self.pending_teardown
                        .lock()
                        .expect("pending secondary teardown")
                        .insert(activity.instance_id.clone());
                    tracing::warn!(
                        instance_id = %activity.instance_id,
                        %error,
                        "failed to kill tmux for detached idle secondary coordinator instance; queued for retry"
                    );
                }
            }
        }
        reaped
    }

    fn observe(&self, activity: &SecondaryIdleActivity, now: Instant, idle_timeout: Duration) -> bool {
        self.tracker.lock().expect("secondary idle tracker").observe(
            &activity.instance_id,
            &activity.generation_id,
            activity.quiescent,
            activity.activity_marker(),
            now,
            idle_timeout,
        )
    }

    /// Retry tmux teardown for instances detached by an earlier sweep. An
    /// instance that has since been re-ensured drops out of the retry set.
    async fn retry_pending_teardown<R: SecondaryIdleRuntime + ?Sized>(&self, runtime: &R) -> usize {
        let pending: Vec<String> = self
            .pending_teardown
            .lock()
            .expect("pending secondary teardown")
            .iter()
            .cloned()
            .collect();
        let mut completed = 0;
        for instance_id in pending {
            if !is_secondary(&instance_id) {
                self.pending_teardown
                    .lock()
                    .expect("pending secondary teardown")
                    .remove(&instance_id);
                continue;
            }
            let lock = runtime.instance_lock(&instance_id);
            let _guard = lock.lock().await;
            match runtime.live_activity(&instance_id).await {
                Ok(Some(_)) => {
                    self.pending_teardown
                        .lock()
                        .expect("pending secondary teardown")
                        .remove(&instance_id);
                    continue;
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(
                        instance_id,
                        %error,
                        "could not inspect pending secondary coordinator teardown"
                    );
                    continue;
                }
            }
            match runtime.stop_instance(&instance_id).await {
                Ok(()) => {
                    self.pending_teardown
                        .lock()
                        .expect("pending secondary teardown")
                        .remove(&instance_id);
                    tracing::info!(
                        instance_id,
                        "completed deferred tmux teardown for idle secondary coordinator instance"
                    );
                    completed += 1;
                }
                Err(error) => {
                    tracing::warn!(
                        instance_id,
                        %error,
                        "deferred tmux teardown for detached secondary coordinator instance still failing; will retry"
                    );
                }
            }
        }
        completed
    }

    /// Called when a lifecycle path installs a new live service, so a stale
    /// pending teardown cannot kill the replacement.
    pub fn clear_pending(&self, instance_id: &str) {
        self.pending_teardown
            .lock()
            .expect("pending secondary teardown")
            .remove(instance_id);
    }

    pub fn tracked_count(&self) -> usize {
        self.tracker.lock().expect("secondary idle tracker").tracked_count()
    }

    pub fn pending_contains(&self, instance_id: &str) -> bool {
        self.pending_teardown
            .lock()
            .expect("pending secondary teardown")
            .contains(instance_id)
    }

    #[cfg(test)]
    fn insert_pending_for_test(&self, instance_id: &str) {
        self.pending_teardown
            .lock()
            .expect("pending secondary teardown")
            .insert(instance_id.to_owned());
    }
}

fn is_secondary(instance_id: &str) -> bool {
    matches!(
        CoordinatorInstanceId::parse(instance_id),
        Ok(CoordinatorInstanceId::Device(_))
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct FakeState {
        timeout: Option<Duration>,
        live: BTreeMap<String, SecondaryIdleActivity>,
        locks: BTreeMap<String, Arc<Mutex<()>>>,
        handoff_result: Option<IdleHandoffResult>,
        bump_operator_on_handoff: bool,
        watchers_on_handoff: BTreeMap<String, usize>,
        /// The handoff prompt is a model turn, so it advances wire/intent.
        engine_turn_on_handoff: bool,
        /// Key: the instance being asked for a handoff. Value: the instance
        /// that receives an operator message while that request is waiting.
        messages_on_handoff: BTreeMap<String, String>,
        prepare: Option<ReapPreparation>,
        preflight_error: bool,
        fail_stops: usize,
        stopped: Vec<String>,
        handoffs: Vec<String>,
    }

    #[derive(Clone, Default)]
    struct FakeRuntime {
        state: Arc<StdMutex<FakeState>>,
    }

    impl FakeRuntime {
        fn new(timeout: Duration) -> Self {
            let runtime = Self::default();
            runtime.state.lock().unwrap().timeout = Some(timeout);
            runtime.state.lock().unwrap().handoff_result = Some(IdleHandoffResult::Written);
            runtime
        }

        fn insert(&self, activity: SecondaryIdleActivity) {
            let mut state = self.state.lock().unwrap();
            state
                .locks
                .entry(activity.instance_id.clone())
                .or_insert_with(|| Arc::new(Mutex::new(())));
            state.live.insert(activity.instance_id.clone(), activity);
        }

        fn lock(&self, instance_id: &str) -> Arc<Mutex<()>> {
            self.state
                .lock()
                .unwrap()
                .locks
                .entry(instance_id.to_owned())
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        }
    }

    #[async_trait]
    impl SecondaryIdleRuntime for FakeRuntime {
        fn idle_timeout(&self) -> Option<Duration> {
            self.state.lock().unwrap().timeout
        }

        async fn list_live_secondaries(&self) -> Vec<SecondaryIdleActivity> {
            self.state.lock().unwrap().live.values().cloned().collect()
        }

        fn instance_lock(&self, instance_id: &str) -> Arc<Mutex<()>> {
            self.lock(instance_id)
        }

        async fn live_activity(&self, instance_id: &str) -> Result<Option<SecondaryIdleActivity>, String> {
            Ok(self.state.lock().unwrap().live.get(instance_id).cloned())
        }

        async fn preflight_reap(&self, _instance_id: &str) -> Result<(), String> {
            if self.state.lock().unwrap().preflight_error {
                Err("preflight failed".to_owned())
            } else {
                Ok(())
            }
        }

        async fn request_idle_handoff(&self, instance_id: &str) -> Result<IdleHandoffResult, String> {
            let mut state = self.state.lock().unwrap();
            state.handoffs.push(instance_id.to_owned());
            if state.bump_operator_on_handoff
                && let Some(live) = state.live.get_mut(instance_id)
            {
                live.last_operator_seq = live.last_operator_seq.saturating_add(1);
                live.last_wire_seq = live.last_wire_seq.saturating_add(2);
            }
            if state.engine_turn_on_handoff
                && let Some(live) = state.live.get_mut(instance_id)
            {
                live.last_wire_seq = live.last_wire_seq.saturating_add(2);
                live.last_intent_seq = live.last_intent_seq.saturating_add(1);
            }
            if let Some(recipient) = state.messages_on_handoff.get(instance_id).cloned()
                && let Some(live) = state.live.get_mut(&recipient)
            {
                live.last_operator_seq = live.last_operator_seq.saturating_add(1);
                live.last_wire_seq = live.last_wire_seq.saturating_add(2);
            }
            for (id, watchers) in state.watchers_on_handoff.clone() {
                if let Some(live) = state.live.get_mut(&id) {
                    live.active_watchers = watchers;
                }
            }
            Ok(state.handoff_result.unwrap_or(IdleHandoffResult::Written))
        }

        async fn prepare_reap(&self, instance_id: &str, generation_id: &str) -> Result<ReapPreparation, String> {
            let mut state = self.state.lock().unwrap();
            if let Some(prepare) = state.prepare {
                return Ok(prepare);
            }
            let Some(live) = state.live.get(instance_id) else {
                return Ok(ReapPreparation::Busy);
            };
            if live.generation_id != generation_id || !live.quiescent {
                return Ok(ReapPreparation::Busy);
            }
            state.prepare = Some(ReapPreparation::Ready);
            Ok(ReapPreparation::Ready)
        }

        async fn stop_instance(&self, instance_id: &str) -> Result<(), String> {
            let mut state = self.state.lock().unwrap();
            state.stopped.push(instance_id.to_owned());
            state.live.remove(instance_id);
            if state.fail_stops > 0 {
                state.fail_stops -= 1;
                Err("tmux kill failed".to_owned())
            } else {
                Ok(())
            }
        }
    }

    fn activity(instance_id: &str, generation_id: &str) -> SecondaryIdleActivity {
        SecondaryIdleActivity {
            instance_id: instance_id.to_owned(),
            generation_id: generation_id.to_owned(),
            quiescent: true,
            last_wire_seq: 1,
            last_intent_seq: 1,
            last_operator_seq: 0,
            active_watchers: 0,
        }
    }

    #[test]
    fn tracker_never_reaps_main_and_resets_on_activity_generation_or_clear() {
        let start = Instant::now();
        let timeout = Duration::from_secs(60 * 60);
        let mut tracker = SecondaryIdleTracker::default();

        assert!(!tracker.observe("main", "gen-1", true, (1, 1), start, timeout));
        assert!(!tracker.observe("main", "gen-1", true, (1, 1), start + timeout * 2, timeout));

        assert!(!tracker.observe("device:a", "gen-1", true, (10, 2), start, timeout));
        assert!(!tracker.observe(
            "device:a",
            "gen-1",
            true,
            (10, 2),
            start + Duration::from_secs(59 * 60),
            timeout
        ));
        assert!(tracker.observe("device:a", "gen-1", true, (10, 2), start + timeout, timeout));

        assert!(!tracker.observe("device:a", "gen-2", true, (10, 2), start + timeout * 2, timeout));
        assert!(!tracker.observe(
            "device:a",
            "gen-2",
            true,
            (10, 2),
            start + timeout * 2 + Duration::from_secs(10),
            timeout
        ));
        assert!(tracker.observe("device:a", "gen-2", true, (10, 2), start + timeout * 3, timeout));

        assert!(!tracker.observe("device:a", "gen-2", true, (11, 2), start + timeout * 4, timeout));
        assert!(!tracker.observe(
            "device:a",
            "gen-2",
            true,
            (11, 2),
            start + timeout * 4 + Duration::from_secs(10),
            timeout
        ));
        assert!(tracker.observe("device:a", "gen-2", true, (11, 2), start + timeout * 5, timeout));

        assert!(!tracker.observe("device:a", "gen-2", false, (11, 2), start + timeout * 6, timeout));
        assert!(!tracker.observe("device:a", "gen-2", true, (11, 2), start + timeout * 6, timeout));
        tracker.clear();
        assert_eq!(tracker.tracked_count(), 0);
        assert!(!tracker.observe("device:a", "gen-2", true, (11, 2), start + timeout * 7, timeout));
    }

    #[tokio::test]
    async fn flag_off_clears_tracker_and_never_reaps() {
        let runtime = FakeRuntime::new(Duration::from_secs(60));
        runtime.insert(activity("device:a", "gen-1"));
        let reaper = SecondaryIdleReaper::default();
        let now = Instant::now();
        assert_eq!(reaper.sweep(&runtime, now).await, 0);
        assert_eq!(reaper.tracked_count(), 1);

        runtime.state.lock().unwrap().timeout = None;
        assert_eq!(reaper.sweep(&runtime, now + Duration::from_secs(120)).await, 0);
        assert_eq!(reaper.tracked_count(), 0);
        assert!(runtime.state.lock().unwrap().stopped.is_empty());
    }

    #[tokio::test]
    async fn main_is_never_tracked_and_non_quiescent_secondary_is_skipped() {
        let runtime = FakeRuntime::new(Duration::from_secs(60));
        runtime.insert(activity("main", "gen-main"));
        let mut busy = activity("device:busy", "gen-busy");
        busy.quiescent = false;
        runtime.insert(busy);
        let reaper = SecondaryIdleReaper::default();
        let now = Instant::now();
        assert_eq!(reaper.sweep(&runtime, now).await, 0);
        assert_eq!(reaper.sweep(&runtime, now + Duration::from_secs(120)).await, 0);
        assert_eq!(reaper.tracked_count(), 0);
        assert!(runtime.state.lock().unwrap().stopped.is_empty());
    }

    #[tokio::test]
    async fn stale_generation_does_not_reap_replacement_generation() {
        let runtime = FakeRuntime::new(Duration::from_secs(60));
        runtime.insert(activity("device:a", "gen-old"));
        let reaper = SecondaryIdleReaper::default();
        let now = Instant::now();
        assert_eq!(reaper.sweep(&runtime, now).await, 0);

        runtime.insert(activity("device:a", "gen-new"));
        assert_eq!(reaper.sweep(&runtime, now + Duration::from_secs(120)).await, 0);
        assert!(runtime.state.lock().unwrap().stopped.is_empty());
        assert!(runtime.state.lock().unwrap().live.contains_key("device:a"));
    }

    #[tokio::test]
    async fn quiescent_secondary_past_idle_timeout_writes_handoff_and_is_reaped() {
        let runtime = FakeRuntime::new(Duration::from_secs(60));
        runtime.insert(activity("device:a", "gen-1"));
        let reaper = SecondaryIdleReaper::default();
        let now = Instant::now();
        assert_eq!(reaper.sweep(&runtime, now).await, 0);
        assert_eq!(reaper.sweep(&runtime, now + Duration::from_secs(61)).await, 1);
        let state = runtime.state.lock().unwrap();
        assert_eq!(state.handoffs, ["device:a"]);
        assert_eq!(state.stopped, ["device:a"]);
        assert!(!state.live.contains_key("device:a"));
        assert_eq!(reaper.tracked_count(), 0);
    }

    #[tokio::test]
    async fn active_watcher_prevents_reap_so_the_session_never_respawns() {
        let runtime = FakeRuntime::new(Duration::from_secs(60));
        let mut watched = activity("device:a", "gen-1");
        watched.active_watchers = 1;
        runtime.insert(watched);
        let reaper = SecondaryIdleReaper::default();
        let now = Instant::now();
        assert_eq!(reaper.sweep(&runtime, now).await, 0);
        assert_eq!(reaper.sweep(&runtime, now + Duration::from_secs(120)).await, 0);
        let state = runtime.state.lock().unwrap();
        assert!(state.handoffs.is_empty());
        assert!(state.stopped.is_empty());
        assert!(state.live.contains_key("device:a"));
        assert_eq!(reaper.tracked_count(), 0);
    }

    #[tokio::test]
    async fn handoff_failure_leaves_the_session_running_and_resets_its_window() {
        let runtime = FakeRuntime::new(Duration::from_secs(60));
        runtime.insert(activity("device:a", "gen-1"));
        runtime.state.lock().unwrap().handoff_result = Some(IdleHandoffResult::Failed);
        let reaper = SecondaryIdleReaper::default();
        let now = Instant::now();
        assert_eq!(reaper.sweep(&runtime, now).await, 0);
        assert_eq!(reaper.sweep(&runtime, now + Duration::from_secs(61)).await, 0);
        let state = runtime.state.lock().unwrap();
        assert_eq!(state.handoffs, ["device:a"]);
        assert!(state.stopped.is_empty());
        assert!(state.live.contains_key("device:a"));
        assert_eq!(reaper.tracked_count(), 1);
    }

    #[tokio::test]
    async fn failed_tmux_kill_queues_pending_teardown_and_retries_next_sweep() {
        let runtime = FakeRuntime::new(Duration::from_secs(60));
        runtime.insert(activity("device:a", "gen-1"));
        runtime.state.lock().unwrap().fail_stops = 1;
        let reaper = SecondaryIdleReaper::default();
        let now = Instant::now();
        assert_eq!(reaper.sweep(&runtime, now).await, 0);
        assert_eq!(reaper.sweep(&runtime, now + Duration::from_secs(61)).await, 0);
        assert!(reaper.pending_contains("device:a"));
        assert_eq!(reaper.sweep(&runtime, now + Duration::from_secs(62)).await, 1);
        assert!(!reaper.pending_contains("device:a"));
    }

    #[tokio::test]
    async fn pending_teardown_is_dropped_when_instance_is_reensured() {
        let runtime = FakeRuntime::new(Duration::from_secs(60));
        let reaper = SecondaryIdleReaper::default();
        reaper.insert_pending_for_test("device:a");
        runtime.insert(activity("device:a", "gen-new"));
        assert_eq!(reaper.sweep(&runtime, Instant::now()).await, 0);
        assert!(!reaper.pending_contains("device:a"));
        assert!(runtime.state.lock().unwrap().live.contains_key("device:a"));
    }

    #[tokio::test]
    async fn under_lock_flag_off_does_not_reap() {
        let runtime = FakeRuntime::new(Duration::from_secs(60));
        runtime.insert(activity("device:a", "gen-1"));
        let reaper = Arc::new(SecondaryIdleReaper::default());
        let now = Instant::now();
        assert_eq!(reaper.sweep(&runtime, now).await, 0);

        let lock = runtime.lock("device:a");
        let guard = lock.lock().await;
        let sweep = {
            let runtime = runtime.clone();
            let reaper = reaper.clone();
            tokio::spawn(async move { reaper.sweep(&runtime, now + Duration::from_secs(120)).await })
        };
        tokio::task::yield_now().await;
        runtime.state.lock().unwrap().timeout = None;
        drop(guard);
        assert_eq!(sweep.await.unwrap(), 0);
        assert!(runtime.state.lock().unwrap().stopped.is_empty());
    }

    #[tokio::test]
    async fn under_lock_generation_replace_does_not_reap() {
        let runtime = FakeRuntime::new(Duration::from_secs(60));
        runtime.insert(activity("device:a", "gen-old"));
        let reaper = Arc::new(SecondaryIdleReaper::default());
        let now = Instant::now();
        assert_eq!(reaper.sweep(&runtime, now).await, 0);

        let lock = runtime.lock("device:a");
        let guard = lock.lock().await;
        let sweep = {
            let runtime = runtime.clone();
            let reaper = reaper.clone();
            tokio::spawn(async move { reaper.sweep(&runtime, now + Duration::from_secs(120)).await })
        };
        tokio::task::yield_now().await;
        runtime.insert(activity("device:a", "gen-new"));
        drop(guard);
        assert_eq!(sweep.await.unwrap(), 0);
        assert!(runtime.state.lock().unwrap().stopped.is_empty());
    }

    #[tokio::test]
    async fn under_lock_busy_freeze_does_not_reap() {
        let runtime = FakeRuntime::new(Duration::from_secs(60));
        runtime.insert(activity("device:a", "gen-1"));
        let reaper = SecondaryIdleReaper::default();
        let now = Instant::now();
        assert_eq!(reaper.sweep(&runtime, now).await, 0);
        runtime.state.lock().unwrap().prepare = Some(ReapPreparation::Busy);
        assert_eq!(reaper.sweep(&runtime, now + Duration::from_secs(120)).await, 0);
        assert!(runtime.state.lock().unwrap().stopped.is_empty());
        assert!(runtime.state.lock().unwrap().live.contains_key("device:a"));
    }

    #[tokio::test]
    async fn preflight_failure_never_requests_handoff_or_stops() {
        let runtime = FakeRuntime::new(Duration::from_secs(60));
        runtime.insert(activity("device:a", "gen-1"));
        runtime.state.lock().unwrap().preflight_error = true;
        let reaper = SecondaryIdleReaper::default();
        let now = Instant::now();
        assert_eq!(reaper.sweep(&runtime, now).await, 0);
        assert_eq!(reaper.sweep(&runtime, now + Duration::from_secs(61)).await, 0);
        let state = runtime.state.lock().unwrap();
        assert!(state.handoffs.is_empty());
        assert!(state.stopped.is_empty());
        assert!(state.live.contains_key("device:a"));
    }

    #[tokio::test]
    async fn user_activity_during_handoff_prevents_reap() {
        let runtime = FakeRuntime::new(Duration::from_secs(60));
        runtime.insert(activity("device:a", "gen-1"));
        runtime.state.lock().unwrap().bump_operator_on_handoff = true;
        let reaper = SecondaryIdleReaper::default();
        let now = Instant::now();
        assert_eq!(reaper.sweep(&runtime, now).await, 0);
        assert_eq!(reaper.sweep(&runtime, now + Duration::from_secs(61)).await, 0);
        let state = runtime.state.lock().unwrap();
        assert_eq!(state.handoffs, ["device:a"]);
        assert!(state.stopped.is_empty());
        assert!(state.live.contains_key("device:a"));
    }

    #[tokio::test]
    async fn missing_session_is_stopped_without_a_fresh_handoff() {
        let runtime = FakeRuntime::new(Duration::from_secs(60));
        runtime.insert(activity("device:a", "gen-1"));
        runtime.state.lock().unwrap().handoff_result = Some(IdleHandoffResult::NoSession);
        let reaper = SecondaryIdleReaper::default();
        let now = Instant::now();
        assert_eq!(reaper.sweep(&runtime, now).await, 0);
        assert_eq!(reaper.sweep(&runtime, now + Duration::from_secs(61)).await, 1);
        let state = runtime.state.lock().unwrap();
        assert_eq!(state.handoffs, ["device:a"]);
        assert_eq!(state.stopped, ["device:a"]);
        assert!(!state.live.contains_key("device:a"));
    }

    #[tokio::test]
    async fn repeated_handoff_failures_stop_prompting_without_reaping() {
        let runtime = FakeRuntime::new(Duration::from_secs(60));
        runtime.insert(activity("device:a", "gen-1"));
        runtime.state.lock().unwrap().handoff_result = Some(IdleHandoffResult::Failed);
        let reaper = SecondaryIdleReaper::default();
        let now = Instant::now();
        assert_eq!(reaper.sweep(&runtime, now).await, 0);
        for offset in 1..=MAX_IDLE_HANDOFF_FAILURES {
            assert_eq!(
                reaper
                    .sweep(&runtime, now + Duration::from_secs(60 + offset as u64))
                    .await,
                0
            );
        }
        let handoffs_after_cap = runtime.state.lock().unwrap().handoffs.len();
        assert_eq!(handoffs_after_cap, MAX_IDLE_HANDOFF_FAILURES as usize);
        assert_eq!(
            reaper
                .sweep(
                    &runtime,
                    now + Duration::from_secs(60 + MAX_IDLE_HANDOFF_FAILURES as u64 + 1)
                )
                .await,
            0
        );
        let state = runtime.state.lock().unwrap();
        assert_eq!(state.handoffs.len(), MAX_IDLE_HANDOFF_FAILURES as usize);
        assert!(state.stopped.is_empty());
        assert!(state.live.contains_key("device:a"));
    }

    #[tokio::test]
    async fn watcher_attaching_during_earlier_handoff_skips_the_next_instance() {
        let runtime = FakeRuntime::new(Duration::from_secs(60));
        runtime.insert(activity("device:a", "gen-1"));
        runtime.insert(activity("device:b", "gen-1"));
        runtime
            .state
            .lock()
            .unwrap()
            .watchers_on_handoff
            .insert("device:b".to_owned(), 1);
        let reaper = SecondaryIdleReaper::default();
        let now = Instant::now();
        assert_eq!(reaper.sweep(&runtime, now).await, 0);
        assert_eq!(reaper.sweep(&runtime, now + Duration::from_secs(61)).await, 1);
        let state = runtime.state.lock().unwrap();
        assert_eq!(state.handoffs, ["device:a"]);
        assert_eq!(state.stopped, ["device:a"]);
        assert!(state.live.contains_key("device:b"));
        assert!(!state.live.contains_key("device:a"));
    }

    /// Sweeps once per idle window, `windows` times, expecting no reap.
    async fn sweep_idle_windows(
        reaper: &SecondaryIdleReaper,
        runtime: &FakeRuntime,
        now: &mut Instant,
        windows: usize,
    ) {
        for _ in 0..windows {
            assert_eq!(reaper.sweep(runtime, *now).await, 0);
            *now += Duration::from_secs(61);
        }
    }

    #[tokio::test]
    async fn failed_handoff_turns_do_not_reset_the_failure_bound() {
        let runtime = FakeRuntime::new(Duration::from_secs(60));
        runtime.insert(activity("device:a", "gen-1"));
        {
            let mut state = runtime.state.lock().unwrap();
            state.handoff_result = Some(IdleHandoffResult::Failed);
            state.engine_turn_on_handoff = true;
        }
        let reaper = SecondaryIdleReaper::default();
        let bound = MAX_IDLE_HANDOFF_FAILURES as usize;
        let mut now = Instant::now();
        sweep_idle_windows(&reaper, &runtime, &mut now, bound * 4).await;
        assert_eq!(runtime.state.lock().unwrap().handoffs.len(), bound);

        // A new operator message is real use, so the handoff gets another try.
        {
            let mut state = runtime.state.lock().unwrap();
            let live = state.live.get_mut("device:a").unwrap();
            live.last_operator_seq += 1;
            live.last_wire_seq += 2;
        }
        sweep_idle_windows(&reaper, &runtime, &mut now, bound * 4).await;
        let state = runtime.state.lock().unwrap();
        assert_eq!(state.handoffs.len(), bound * 2);
        assert!(state.stopped.is_empty());
    }

    #[tokio::test]
    async fn message_to_a_later_instance_during_an_earlier_handoff_keeps_it_running() {
        let runtime = FakeRuntime::new(Duration::from_secs(60));
        runtime.insert(activity("device:a", "gen-1"));
        runtime.insert(activity("device:b", "gen-1"));
        runtime
            .state
            .lock()
            .unwrap()
            .messages_on_handoff
            .insert("device:a".to_owned(), "device:b".to_owned());
        let reaper = SecondaryIdleReaper::default();
        let now = Instant::now();
        assert_eq!(reaper.sweep(&runtime, now).await, 0);
        assert_eq!(reaper.sweep(&runtime, now + Duration::from_secs(61)).await, 1);
        let state = runtime.state.lock().unwrap();
        assert_eq!(state.handoffs, ["device:a"]);
        assert_eq!(state.stopped, ["device:a"]);
        assert!(state.live.contains_key("device:b"));
    }

    #[tokio::test]
    async fn watcher_attaching_while_no_session_is_found_prevents_the_stop() {
        let runtime = FakeRuntime::new(Duration::from_secs(60));
        runtime.insert(activity("device:a", "gen-1"));
        {
            let mut state = runtime.state.lock().unwrap();
            state.handoff_result = Some(IdleHandoffResult::NoSession);
            state.watchers_on_handoff.insert("device:a".to_owned(), 1);
        }
        let reaper = SecondaryIdleReaper::default();
        let now = Instant::now();
        assert_eq!(reaper.sweep(&runtime, now).await, 0);
        assert_eq!(reaper.sweep(&runtime, now + Duration::from_secs(61)).await, 0);
        let state = runtime.state.lock().unwrap();
        assert_eq!(state.handoffs, ["device:a"]);
        assert!(state.stopped.is_empty());
        assert!(state.live.contains_key("device:a"));
    }
}
