//! Bedrock HTTP `429` throttle telemetry ingestion.
//!
//! The Bedrock runtime plugin appends one JSON object per Bedrock HTTP
//! response to the run's `throttle-events.jsonl` sidecar:
//!
//! ```json
//! {"ts_ms":1765800000000,"call_id":"…","status":429,"attempt":1,"streak":2,"backoff_ms":4100,"x-amzn-requestid":"…"}
//! ```
//!
//! `streak` is the number of consecutive `429`s the current request has seen
//! (`0` on any non-`429` response) and `backoff_ms` is the delay before the
//! next transport retry (`0` once retries are exhausted). `call_id` names the
//! logical request and is shared by all its attempts: subagents retry
//! independently in one sidecar, so retries are tracked per call.
//!
//! [`BedrockThrottleMonitor`] tails those sidecars for every live run and
//! maintains, for the `bedrock` driver as a whole:
//!
//! - a per-run *active retry* (streak >= [`RETRY_STATUS_MIN_STREAK`]) that the
//!   engine shows on the worker's live state. Solo turns routinely see one
//!   throttled attempt, so shorter streaks are deliberately not shown;
//! - rolling `429` rate over [`ROLLING_WINDOW_MS`], the longest streak in that
//!   window and the latest request id;
//! - accumulated active execution time (only while some tailed run has a turn
//!   in flight) and the number of storm episodes;
//! - the *storm* verdict: a streak >= [`STORM_STREAK_THRESHOLD`], or a `429`
//!   share >= 50% across >= [`STORM_MIN_ATTEMPTS`] attempts in the rolling
//!   window. Both thresholds sit well above the measured healthy solo peak
//!   (streak 1–3, 9–15% `429`s). A storm clears itself after
//!   [`STORM_QUIET_CLEAR_MS`] without a further breach.
//!
//! # Active time
//!
//! A run is *active* while a prompt is in flight to its worker. That includes
//! everything the turn waits on: a model response, a `429` backoff, or a local
//! command, however long it runs, because the worker holds its slot throughout
//! and may call Bedrock again at any moment. Time between prompts, and time
//! with no Bedrock worker, is not active.
//!
//! For the limiter, active time counts only together with requests. Time since
//! the last counted response is held back until the next one arrives, and is
//! dropped if the runs in flight change or end first. A worker that stopped
//! calling Bedrock but still looks busy therefore earns nothing when it is the
//! sole executing run. With multiple runs, any run’s response confirms time at
//! their shared occupancy.
//!
//! The sweep clocks active time from one poll to the next, at most
//! [`MAX_ACTIVE_TICK_MS`] a poll. Traffic made while nothing was being clocked
//! (the engine was down, or its worker not yet re-adopted) is counted when the
//! run's sidecar is next read: its responses count in full, and the gap after
//! each one counts as active up to the same maximum. A run that ends while the
//! engine is down and is never re-adopted is not counted.
//!
//! Each sample carries `counted_through_ms`, which the limiter persists beside
//! its window. A new engine passes it to
//! [`BedrockThrottleMonitor::resume_from`], so a restart neither loses nor
//! repeats responses. The point is shared by all runs: what one run did
//! unobserved while another was being counted is left out.
//!
//! The monitor is read-only with respect to concurrency state: it never
//! touches the work database or dispatch. Consumers (conditions, live worker
//! state) read it; the adaptive concurrency limiter builds on it separately.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Mutex;

use boss_transcript_tail::raw;

mod activity;

use activity::{Activity, Response};

/// Streak at which an in-flight retry is shown on the worker's live state.
pub const RETRY_STATUS_MIN_STREAK: u32 = 2;
/// Consecutive-`429` streak that on its own constitutes a storm.
pub const STORM_STREAK_THRESHOLD: u32 = 5;
/// Minimum attempts in the rolling window before the share rule applies.
pub const STORM_MIN_ATTEMPTS: usize = 12;
/// Rolling window for the `429` share and max-streak metrics.
pub const ROLLING_WINDOW_MS: i64 = 120_000;
/// A storm clears after this long without a breach.
pub const STORM_QUIET_CLEAR_MS: i64 = 300_000;
/// How long past its announced backoff a retry is still considered in flight.
const RETRY_STALE_GRACE_MS: i64 = 60_000;
/// Longest gap credited to active execution time by one tick (laptop sleep,
/// stalled sweep).
const MAX_ACTIVE_TICK_MS: i64 = 30_000;
/// How far a response's own timestamp may run ahead of the poll that reads it:
/// the sweep's clock has whole-second resolution.
const CLOCK_SLACK_MS: i64 = 1_000;
/// Active execution buffer before flushing probe progress into `work-db`.
const PROBE_FLUSH_INTERVAL_MS: u64 = 30_000;
/// Response-count threshold that also triggers an immediate probe flush.
const PROBE_FLUSH_MIN_RESPONSES: u64 = 20;
/// Request duration after which zero recorded step-up progress is reported
/// once per run.
pub const ZERO_PROGRESS_WARN_AFTER_MS: i64 = 3 * 60 * 1_000;
/// Upper bound on bytes consumed from one sidecar per poll.
const MAX_READ_BYTES: usize = 1 << 20;

/// One parsed `throttle-events.jsonl` record.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct ThrottleEvent {
    pub ts_ms: i64,
    pub status: u16,
    pub streak: u32,
    pub backoff_ms: u64,
    pub request_id: Option<String>,
    /// Logical request this attempt belongs to; empty when not recorded.
    pub call_id: String,
}

impl ThrottleEvent {
    /// Parses one sidecar line; `None` for a damaged or unrecognised one.
    pub fn parse(line: &str) -> Option<Self> {
        let value: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
        let number = |key: &str| value.get(key).and_then(serde_json::Value::as_u64);
        Some(Self {
            ts_ms: value.get("ts_ms")?.as_i64()?,
            status: u16::try_from(number("status")?).ok()?,
            streak: u32::try_from(number("streak").unwrap_or(0)).unwrap_or(u32::MAX),
            backoff_ms: number("backoff_ms").unwrap_or(0),
            request_id: value
                .get("x-amzn-requestid")
                .and_then(serde_json::Value::as_str)
                .filter(|id| !id.is_empty())
                .map(str::to_owned),
            call_id: value
                .get("call_id")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        })
    }

    fn throttled(&self) -> bool {
        self.status == 429
    }
}

/// An HTTP `429` retry that is currently waiting out its backoff.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActiveRetry {
    pub streak: u32,
    pub backoff_ms: u64,
    observed_ms: i64,
}

impl ActiveRetry {
    /// Text shown on the worker's live state.
    pub fn label(&self) -> String {
        format!(
            "Retrying Bedrock 429 (attempt {}, backoff {:.1}s)",
            self.streak,
            self.backoff_ms as f64 / 1000.0
        )
    }

    fn stale(&self, now_ms: i64) -> bool {
        now_ms
            > self
                .observed_ms
                .saturating_add(i64::try_from(self.backoff_ms).unwrap_or(i64::MAX))
                .saturating_add(RETRY_STALE_GRACE_MS)
    }
}

/// Why the storm verdict is (or was last) raised.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StormReason {
    Streak { streak: u32 },
    Share { throttled: usize, attempts: usize },
}

impl StormReason {
    pub fn describe(&self) -> String {
        match self {
            Self::Streak { streak } => format!("a request hit {streak} consecutive HTTP 429s"),
            Self::Share { throttled, attempts } => format!(
                "{throttled} of {attempts} attempts ({}%) were HTTP 429 within {}s",
                throttled * 100 / (*attempts).max(1),
                ROLLING_WINDOW_MS / 1000
            ),
        }
    }
}

/// Active storm episode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StormSnapshot {
    pub since_epoch_s: i64,
    pub last_breach_epoch_s: i64,
    pub reason: StormReason,
    pub peak_streak: u32,
}

/// Point-in-time rolling metrics for the Bedrock driver.
#[derive(Debug, Clone, PartialEq, bon::Builder)]
#[builder(on(String, into))]
pub struct BedrockThrottleSnapshot {
    /// Runs currently being tailed.
    pub occupancy: usize,
    pub attempts_in_window: usize,
    pub throttled_in_window: usize,
    pub max_streak_in_window: u32,
    pub latest_request_id: Option<String>,
    /// Seconds with at least one Bedrock turn in flight, since the engine
    /// started tailing.
    pub active_secs: u64,
    /// Storm episodes begun since the engine started.
    pub storm_episodes: u64,
    pub storm: Option<StormSnapshot>,
}

impl BedrockThrottleSnapshot {
    /// `429` share of the rolling window, `0.0` when it is empty.
    pub fn throttled_share(&self) -> f64 {
        if self.attempts_in_window == 0 {
            0.0
        } else {
            self.throttled_in_window as f64 / self.attempts_in_window as f64
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Sample {
    ts_ms: i64,
    throttled: bool,
    streak: u32,
}

#[derive(Debug, bon::Builder)]
#[builder(on(String, into))]
struct RunTail {
    path: PathBuf,
    #[builder(default)]
    cursor: raw::Cursor,
    /// Bytes of a line still awaiting its newline.
    #[builder(default)]
    partial: Vec<u8>,
    /// Backoffs in flight, keyed by [`ThrottleEvent::call_id`].
    #[builder(default)]
    retries: HashMap<String, ActiveRetry>,
    /// Responses up to here were counted before this tail was opened.
    counted_through_ms: Option<i64>,
    /// Last non-`NotFound` error reported for this sidecar, so each distinct
    /// failure is emitted once instead of on every sweep.
    reported_read_error: Option<String>,
    /// Highest byte length observed on an unreadable sidecar or `usage.jsonl`
    /// fallback so ongoing requests are still noticed when sidecar reads fail.
    #[builder(default)]
    observed_external_bytes: u64,
    first_request_ms: Option<i64>,
    latest_request_ms: Option<i64>,
    #[builder(default)]
    active_ms_since_first_request: u64,
    #[builder(default)]
    observed_requests: u64,
    #[builder(default)]
    counted_requests: u64,
    #[builder(default)]
    recorded_progress: bool,
    #[builder(default)]
    zero_progress_logged: bool,
}

impl RunTail {
    fn new(path: PathBuf, counted_through_ms: Option<i64>) -> Self {
        Self::builder()
            .path(path)
            .maybe_counted_through_ms(counted_through_ms)
            .build()
    }

    fn note_external_request_bytes(&mut self, now_ms: i64, bytes: u64) {
        if bytes > self.observed_external_bytes {
            self.observed_external_bytes = bytes;
            self.first_request_ms.get_or_insert(now_ms);
            self.latest_request_ms = Some(self.latest_request_ms.map_or(now_ms, |prev| prev.max(now_ms)));
        }
    }

    fn pending_zero_progress_check(&self, now_ms: i64) -> bool {
        if self.recorded_progress || self.zero_progress_logged {
            return false;
        }
        let Some(first_ms) = self.first_request_ms else {
            return false;
        };
        let elapsed_ms = now_ms.saturating_sub(first_ms);
        if elapsed_ms < ZERO_PROGRESS_WARN_AFTER_MS {
            return false;
        }
        let request_span_ms = self.latest_request_ms.unwrap_or(first_ms).saturating_sub(first_ms);
        request_span_ms >= ZERO_PROGRESS_WARN_AFTER_MS
            || self.active_ms_since_first_request >= u64::try_from(ZERO_PROGRESS_WARN_AFTER_MS).unwrap_or(0)
    }

    /// Whether a response still has to be counted for the limiter. Without a
    /// usable resume point only recent ones are, so old traffic of unknown
    /// standing is left out.
    fn counts(&self, ts_ms: i64, now_ms: i64) -> bool {
        match self
            .counted_through_ms
            .filter(|through| *through <= now_ms.saturating_add(CLOCK_SLACK_MS))
        {
            Some(through) => ts_ms > through,
            None => now_ms.saturating_sub(ts_ms) <= ROLLING_WINDOW_MS,
        }
    }

    /// The retry to show for this run: the longest streak, then the latest.
    fn retry(&self) -> Option<ActiveRetry> {
        self.retries
            .values()
            .copied()
            .max_by_key(|retry| (retry.streak, retry.observed_ms, retry.backoff_ms))
    }
}

#[derive(Debug, Default)]
struct Tails {
    live: HashMap<String, RunTail>,
    /// Vanished runs awaiting their one final read.
    retiring: Vec<(String, RunTail)>,
}

/// Non-`NotFound` error encountered while reading a run's throttle sidecar,
/// emitted once per distinct error string on that run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BedrockSidecarReadError {
    pub run_id: String,
    pub path: PathBuf,
    pub error: String,
}

/// Buffered or unconfirmed probe progress discarded inside
/// [`BedrockThrottleMonitor`] before reaching `work-db`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscardedBedrockProgress {
    pub occupancy: u32,
    pub active_ms: u64,
    pub admitted_requests: u64,
    pub throttled_attempts: u64,
    pub reason: &'static str,
}

/// One-shot diagnostic emitted when a live Bedrock worker has made requests
/// for at least [`ZERO_PROGRESS_WARN_AFTER_MS`] while zero step-up progress
/// has been recorded for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZeroProgressRunDiagnostic {
    pub run_id: String,
    pub elapsed_secs: u64,
    pub observed_requests: u64,
    pub counted_requests: u64,
    pub reason: String,
}

/// Result of one [`BedrockThrottleMonitor::poll_for_concurrency`] pass.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct BedrockThrottlePoll {
    #[builder(default)]
    pub retries: Vec<(String, Option<ActiveRetry>)>,
    #[builder(default)]
    pub storming: bool,
    /// Concurrency probe or storm observation ready to fold into `work-db`.
    /// `None` while healthy probe progress is still buffering below the flush
    /// interval or while an already-reported storm continues without change.
    pub concurrency_sample: Option<boss_engine_storage_values::BedrockActivitySample>,
    /// Runs whose activity contributed to `concurrency_sample`.
    #[builder(default)]
    pub sample_runs: Vec<String>,
    /// Buffered or unconfirmed probe progress discarded during this poll.
    #[builder(default)]
    pub discarded_progress: Vec<DiscardedBedrockProgress>,
    /// New non-`NotFound` sidecar read failures observed during this poll.
    #[builder(default)]
    pub sidecar_errors: Vec<BedrockSidecarReadError>,
}

/// Progress at one occupancy that has not been handed over yet.
#[derive(Debug, Default)]
struct PendingProbe {
    activity: Activity,
    /// Active time since the last counted request. It joins `activity` with the
    /// next request at the same occupancy, and is dropped if none comes.
    unconfirmed_ms: u64,
    /// Responses up to here are in `activity` or were counted before it.
    counted_through_ms: i64,
    /// Run ids represented in `activity` or `unconfirmed_ms`.
    runs: HashSet<String>,
}

impl PendingProbe {
    fn has_data(&self) -> bool {
        self.activity.has_data()
    }

    /// Unconfirmed time only makes the progress before it due.
    fn ready_to_flush(&self) -> bool {
        self.activity.active_ms.saturating_add(self.unconfirmed_ms) >= PROBE_FLUSH_INTERVAL_MS
            || self.activity.admitted.saturating_add(self.activity.throttled) >= PROBE_FLUSH_MIN_RESPONSES
    }

    fn add(&mut self, activity: Activity, counted_through_ms: i64, contributing_runs: &HashSet<String>) {
        self.unconfirmed_ms = self.unconfirmed_ms.saturating_add(activity.active_ms);
        self.activity.occupancy = activity.occupancy;
        self.runs.extend(contributing_runs.iter().cloned());
        if !activity.has_requests() {
            return;
        }
        self.activity = Activity {
            occupancy: activity.occupancy,
            active_ms: self
                .activity
                .active_ms
                .saturating_add(std::mem::take(&mut self.unconfirmed_ms)),
            admitted: self.activity.admitted.saturating_add(activity.admitted),
            throttled: self.activity.throttled.saturating_add(activity.throttled),
        };
        self.counted_through_ms = counted_through_ms;
    }

    /// Hand over the confirmed progress while the same runs keep executing.
    fn flush(
        &mut self,
        still_executing: &HashSet<String>,
    ) -> Option<(boss_engine_storage_values::BedrockActivitySample, Vec<String>)> {
        let occupancy = self.activity.occupancy;
        let unconfirmed_ms = self.unconfirmed_ms;
        let sample = self.finish();
        self.activity.occupancy = occupancy;
        self.unconfirmed_ms = unconfirmed_ms;
        if unconfirmed_ms > 0 {
            self.runs.extend(still_executing.iter().cloned());
        }
        sample
    }

    /// Hand over the confirmed progress and drop the rest, because the runs
    /// that were executing changed.
    fn finish(&mut self) -> Option<(boss_engine_storage_values::BedrockActivitySample, Vec<String>)> {
        let Self {
            activity,
            counted_through_ms,
            runs,
            ..
        } = std::mem::take(self);
        if !activity.has_data() {
            return None;
        }
        let mut sample_runs: Vec<String> = runs.into_iter().collect();
        sample_runs.sort();
        Some((
            boss_engine_storage_values::BedrockActivitySample::builder()
                .active_occupancy(activity.occupancy)
                .active_ms(activity.active_ms)
                .admitted_requests(activity.admitted)
                .throttled_attempts(activity.throttled)
                .counted_through_ms(counted_through_ms)
                .build(),
            sample_runs,
        ))
    }

    fn discard(&mut self, reason: &'static str) -> Option<DiscardedBedrockProgress> {
        let taken = std::mem::take(self);
        let active_ms = taken.activity.active_ms.saturating_add(taken.unconfirmed_ms);
        if active_ms == 0 && !taken.activity.has_requests() {
            return None;
        }
        Some(DiscardedBedrockProgress {
            occupancy: taken.activity.occupancy,
            active_ms,
            admitted_requests: taken.activity.admitted,
            throttled_attempts: taken.activity.throttled,
            reason,
        })
    }

    fn discard_unconfirmed(&mut self, reason: &'static str) -> Option<DiscardedBedrockProgress> {
        let unconfirmed_ms = std::mem::take(&mut self.unconfirmed_ms);
        if unconfirmed_ms == 0 {
            return None;
        }
        if !self.activity.has_data() {
            self.runs.clear();
        }
        Some(DiscardedBedrockProgress {
            occupancy: self.activity.occupancy,
            active_ms: unconfirmed_ms,
            admitted_requests: 0,
            throttled_attempts: 0,
            reason,
        })
    }
}

#[derive(Debug, Default)]
struct ProbeTracker {
    clock: ActiveClock,
    pending: PendingProbe,
    /// Runs executing at the last poll.
    executing: HashSet<String>,
    /// Where counting stands; see [`BedrockThrottleMonitor::resume_from`].
    counted_through_ms: Option<i64>,
    resumed: bool,
}

#[derive(Debug, Default)]
struct Inner {
    tails: Tails,
    window: VecDeque<Sample>,
    latest_request_id: Option<(i64, String)>,
    probe: ProbeTracker,
    storm: StormTracker,
}

/// Time with at least one Bedrock turn in flight.
#[derive(Debug, Default)]
struct ActiveClock {
    active_ms: i64,
    last_tick_ms: Option<i64>,
    was_executing: bool,
    last_executing_runs: u32,
}

impl ActiveClock {
    /// Credit the time since the previous tick, but only when a turn was in
    /// flight at both ends so idle time is never counted. Returns
    /// `(delta_ms, conservative_occupancy)` for concurrency probing.
    fn tick(&mut self, now_ms: i64, executing_runs: u32) -> (u64, u32) {
        let executing = executing_runs > 0;
        let mut delta_ms = 0u64;
        let mut credited_occupancy = 0u32;
        if let Some(last) = self.last_tick_ms
            && self.was_executing
            && executing
        {
            let delta = now_ms.saturating_sub(last).clamp(0, MAX_ACTIVE_TICK_MS);
            self.active_ms += delta;
            delta_ms = u64::try_from(delta).unwrap_or(0);
            credited_occupancy = self.last_executing_runs.min(executing_runs);
        }
        self.last_tick_ms = Some(now_ms);
        self.was_executing = executing;
        self.last_executing_runs = executing_runs;
        (delta_ms, credited_occupancy)
    }
}

#[derive(Debug, Default)]
struct StormTracker {
    episodes: u64,
    current: Option<StormState>,
    /// Opening evidence of the current episode until the limiter has taken it.
    undelivered: Option<String>,
}

#[derive(Debug, Clone)]
struct StormState {
    since_ms: i64,
    last_breach_ms: i64,
    reason: StormReason,
    peak_streak: u32,
}

/// Tails every live Bedrock run's throttle sidecar. See the module docs.
#[derive(Debug, Default)]
pub struct BedrockThrottleMonitor {
    inner: Mutex<Inner>,
}

impl BedrockThrottleMonitor {
    pub fn new() -> Self {
        Self::default()
    }

    /// Reconcile the tailed set with the runs that are live now: new runs are
    /// tailed from the start of their sidecar, vanished runs are read one last
    /// time by the next [`Self::poll`] and then dropped.
    pub fn sync_runs(&self, live: &[(String, PathBuf)]) {
        let mut guard = self.inner.lock().expect("bedrock throttle monitor poisoned");
        let counted_through_ms = guard.probe.counted_through_ms;
        let Tails { live: runs, retiring } = &mut guard.tails;
        let gone: Vec<String> = runs
            .iter()
            .filter(|(run_id, tail)| !live.iter().any(|(id, path)| id == *run_id && *path == tail.path))
            .map(|(run_id, _)| run_id.clone())
            .collect();
        retiring.extend(
            gone.iter()
                .filter_map(|run_id| runs.remove(run_id).map(|tail| (run_id.clone(), tail))),
        );
        for (run_id, path) in live {
            runs.entry(run_id.clone())
                .or_insert_with(|| RunTail::new(path.clone(), counted_through_ms));
        }
    }

    /// Whether this monitor still needs [`Self::resume_from`].
    pub fn needs_resume_point(&self) -> bool {
        !self
            .inner
            .lock()
            .expect("bedrock throttle monitor poisoned")
            .probe
            .resumed
    }

    /// Continue counting where the last persisted sample left off. Call before
    /// the first [`Self::sync_runs`]: runs already tailed keep their own point.
    pub fn resume_from(&self, counted_through_ms: Option<i64>) {
        let probe = &mut self.inner.lock().expect("bedrock throttle monitor poisoned").probe;
        probe.counted_through_ms = counted_through_ms;
        probe.resumed = true;
    }

    /// Record that the limiter applied the current storm's opening signal.
    /// Until then every poll during the storm offers it again, so one taken
    /// while adaptive concurrency was off, or lost to a failed write, still
    /// steps the cap down.
    pub fn mark_storm_consumed(&self) {
        self.inner
            .lock()
            .expect("bedrock throttle monitor poisoned")
            .storm
            .undelivered = None;
    }

    /// Forget every run, window sample and storm. Used when telemetry is
    /// switched off so nothing stale resurfaces when it is switched back on;
    /// responses up to `now_ms` are never counted for the limiter.
    pub fn reset(&self, now_ms: i64) -> Option<DiscardedBedrockProgress> {
        let discarded = {
            let mut guard = self.inner.lock().expect("bedrock throttle monitor poisoned");
            let discarded = guard.probe.pending.discard("Bedrock throttle telemetry was turned off");
            *guard = Inner::default();
            discarded
        };
        self.resume_from(Some(now_ms));
        discarded
    }

    /// Record that `work-db` persisted step-up progress for `run_ids`.
    pub fn note_progress_recorded(&self, run_ids: &[String]) {
        if run_ids.is_empty() {
            return;
        }
        let mut guard = self.inner.lock().expect("bedrock throttle monitor poisoned");
        for run_id in run_ids {
            if let Some(tail) = guard.tails.live.get_mut(run_id) {
                tail.recorded_progress = true;
            }
        }
    }

    /// Whether any live run has crossed [`ZERO_PROGRESS_WARN_AFTER_MS`] of
    /// request activity without recording step-up progress or logging yet.
    pub fn has_pending_zero_progress_check(&self, now_ms: i64) -> bool {
        self.inner
            .lock()
            .expect("bedrock throttle monitor poisoned")
            .tails
            .live
            .values()
            .any(|tail| tail.pending_zero_progress_check(now_ms))
    }

    /// Emit at most one diagnostic per run when a worker has made requests for
    /// at least [`ZERO_PROGRESS_WARN_AFTER_MS`] while zero step-up progress
    /// has been recorded for it.
    pub fn take_zero_progress_diagnostics(
        &self,
        now_ms: i64,
        adaptive_enabled: bool,
        current_limit: u32,
        current_occupancy: u32,
    ) -> Vec<ZeroProgressRunDiagnostic> {
        let mut guard = self.inner.lock().expect("bedrock throttle monitor poisoned");
        let storm_active = guard
            .storm
            .current
            .as_ref()
            .is_some_and(|state| now_ms.saturating_sub(state.last_breach_ms) <= STORM_QUIET_CLEAR_MS);
        let executing = guard.probe.executing.clone();
        let mut diagnostics = Vec::new();
        for (run_id, tail) in &mut guard.tails.live {
            if !tail.pending_zero_progress_check(now_ms) {
                continue;
            }
            tail.zero_progress_logged = true;
            let first_ms = tail.first_request_ms.unwrap_or(now_ms);
            let elapsed_secs = u64::try_from(now_ms.saturating_sub(first_ms) / 1000).unwrap_or(0);
            let reason = if let Some(error) = &tail.reported_read_error {
                format!("throttle sidecar could not be read: {error}")
            } else if tail.observed_requests == 0 {
                "worker recorded model usage without any throttle-events.jsonl records".to_owned()
            } else if tail.counted_requests == 0 {
                "all throttle responses preceded the persisted resume point".to_owned()
            } else if !adaptive_enabled {
                "bedrock_adaptive_concurrency is disabled".to_owned()
            } else if storm_active {
                "a throttling storm is active".to_owned()
            } else if !executing.contains(run_id) && tail.active_ms_since_first_request == 0 {
                "worker was not counted as executing".to_owned()
            } else if current_occupancy < current_limit {
                format!("Bedrock occupancy ({current_occupancy}) is below the current limit ({current_limit})")
            } else {
                "no probe progress was recorded in the concurrency limiter".to_owned()
            };
            diagnostics.push(ZeroProgressRunDiagnostic {
                run_id: run_id.clone(),
                elapsed_secs,
                observed_requests: tail.observed_requests,
                counted_requests: tail.counted_requests,
                reason,
            });
        }
        diagnostics.sort_by(|a, b| a.run_id.cmp(&b.run_id));
        diagnostics
    }

    /// Read newly appended records from every tailed run and fold them into
    /// the rolling metrics. `is_busy` reports whether each run has a turn
    /// in flight now; idle runs are tailed all the same. Returns each tailed
    /// run's current active retry.
    pub fn poll(&self, now_ms: i64, is_busy: impl Fn(&str) -> bool) -> Vec<(String, Option<ActiveRetry>)> {
        self.poll_for_concurrency(now_ms, is_busy).retries
    }

    /// Same as [`Self::poll`], but also emits buffered activity / storm samples
    /// for `work-db`'s adaptive Bedrock concurrency limiter, counting the
    /// tailed runs `is_busy` reports as the current occupancy.
    pub fn poll_for_concurrency(&self, now_ms: i64, is_busy: impl Fn(&str) -> bool) -> BedrockThrottlePoll {
        self.poll_for_concurrency_with_crediting(now_ms, is_busy, true)
    }

    /// Poll with the runtime crediting policy. Disabling request confirmation
    /// restores independent accumulation of active time and requests.
    pub fn poll_for_concurrency_with_crediting(
        &self,
        now_ms: i64,
        is_busy: impl Fn(&str) -> bool,
        request_confirmed: bool,
    ) -> BedrockThrottlePoll {
        let mut guard = self.inner.lock().expect("bedrock throttle monitor poisoned");
        let inner = &mut *guard;
        let Inner {
            tails: Tails { live: runs, retiring },
            window,
            latest_request_id,
            storm:
                StormTracker {
                    current: storm,
                    episodes: storm_episodes,
                    undelivered,
                },
            probe: ProbeTracker {
                counted_through_ms: resume_point,
                ..
            },
        } = &mut *inner;
        let mut breach: Option<(i64, StormReason, u32)> = None;
        let mut counted_runs: Vec<Vec<Response>> = Vec::new();
        let mut contributing_runs: HashSet<String> = HashSet::new();
        let mut sidecar_errors: Vec<BedrockSidecarReadError> = Vec::new();
        let mut discarded_progress: Vec<DiscardedBedrockProgress> = Vec::new();
        let mut latest_ms = now_ms;
        let mut retired = std::mem::take(retiring);
        for (run_id, tail) in runs
            .iter_mut()
            .map(|(id, tail)| (id.as_str(), tail))
            .chain(retired.iter_mut().map(|(id, tail)| (id.as_str(), tail)))
        {
            let mut counted = Vec::new();
            for event in read_new_events(run_id, tail, *resume_point, now_ms, &mut sidecar_errors) {
                // A clock-skewed record must not outlive the window.
                let ts_ms = event.ts_ms.min(now_ms);
                tail.observed_requests = tail.observed_requests.saturating_add(1);
                tail.first_request_ms = Some(tail.first_request_ms.map_or(ts_ms, |first| first.min(ts_ms)));
                tail.latest_request_ms = Some(tail.latest_request_ms.map_or(ts_ms, |last| last.max(ts_ms)));
                window.push_back(Sample {
                    ts_ms,
                    throttled: event.throttled(),
                    streak: event.streak,
                });
                latest_ms = latest_ms.max(event.ts_ms);
                if tail.counts(event.ts_ms, now_ms) {
                    tail.counted_requests = tail.counted_requests.saturating_add(1);
                    counted.push(Response {
                        ts_ms,
                        status: event.status,
                        streak: event.streak,
                    });
                }
                if event.throttled()
                    && let Some(id) = &event.request_id
                    && latest_request_id.as_ref().is_none_or(|(at, _)| event.ts_ms >= *at)
                {
                    *latest_request_id = Some((event.ts_ms, id.clone()));
                }
                if event.throttled() && event.streak >= RETRY_STATUS_MIN_STREAK && event.backoff_ms > 0 {
                    tail.retries.insert(
                        event.call_id.clone(),
                        ActiveRetry {
                            streak: event.streak,
                            backoff_ms: event.backoff_ms,
                            observed_ms: ts_ms,
                        },
                    );
                } else {
                    tail.retries.remove(&event.call_id);
                }
                if event.throttled()
                    && event.streak >= STORM_STREAK_THRESHOLD
                    && now_ms.saturating_sub(ts_ms) <= STORM_QUIET_CLEAR_MS
                    && breach.as_ref().is_none_or(|(at, _, _)| ts_ms >= *at)
                {
                    breach = Some((ts_ms, StormReason::Streak { streak: event.streak }, event.streak));
                }
            }
            if tail.observed_requests == 0
                && let Some(usage_bytes) = regular_file_len(&tail.path.with_file_name("usage.jsonl"))
            {
                tail.note_external_request_bytes(now_ms, usage_bytes);
            }
            tail.retries.retain(|_, retry| !retry.stale(now_ms));
            if !counted.is_empty() {
                contributing_runs.insert(run_id.to_owned());
                counted_runs.push(counted);
            }
        }
        let counted_through_ms = latest_ms.min(now_ms.saturating_add(CLOCK_SLACK_MS));
        window.make_contiguous().sort_by_key(|sample| sample.ts_ms);
        while window
            .front()
            .is_some_and(|sample| now_ms.saturating_sub(sample.ts_ms) > ROLLING_WINDOW_MS)
        {
            window.pop_front();
        }
        let throttled = window.iter().filter(|sample| sample.throttled).count();
        if window.len() >= STORM_MIN_ATTEMPTS && throttled * 2 >= window.len() {
            let peak = window.iter().map(|sample| sample.streak).max().unwrap_or(0);
            let share = StormReason::Share {
                throttled,
                attempts: window.len(),
            };
            // A streak breach carries the more specific evidence; keep it.
            breach = Some(breach.map_or((now_ms, share, peak), |(at, reason, streak)| {
                (at.max(now_ms), reason, streak.max(peak))
            }));
        }
        let storm_still_active = storm
            .as_ref()
            .is_some_and(|state| now_ms.saturating_sub(state.last_breach_ms) <= STORM_QUIET_CLEAR_MS);
        if !storm_still_active {
            *storm = None;
            *undelivered = None;
        }
        let storm_already_open = storm.is_some();
        if let Some((at, reason, peak)) = breach {
            match storm {
                Some(state) => {
                    state.last_breach_ms = state.last_breach_ms.max(at);
                    state.peak_streak = state.peak_streak.max(peak);
                    state.reason = reason;
                }
                None => {
                    *storm = Some(StormState {
                        since_ms: at,
                        last_breach_ms: at,
                        reason,
                        peak_streak: peak,
                    });
                    *storm_episodes += 1;
                }
            }
        }
        let storming = storm.is_some();
        if !storm_already_open && let Some(state) = storm.as_ref() {
            *undelivered = Some(format_storm_evidence(
                &state.reason,
                latest_request_id.as_ref().map(|(_, id)| id.as_str()),
            ));
        }
        let live_runs = u32::try_from(inner.tails.live.len()).unwrap_or(u32::MAX);
        let prev_tick_ms = inner.probe.clock.last_tick_ms;
        let was_executing = inner.probe.clock.was_executing;
        let mut executing = HashSet::new();
        for (run_id, tail) in &mut inner.tails.live {
            if is_busy(run_id) {
                if was_executing
                    && let Some(prev_ms) = prev_tick_ms
                    && let Some(first_ms) = tail.first_request_ms
                {
                    let delta = now_ms
                        .saturating_sub(prev_ms.max(first_ms))
                        .clamp(0, MAX_ACTIVE_TICK_MS);
                    tail.active_ms_since_first_request = tail
                        .active_ms_since_first_request
                        .saturating_add(u64::try_from(delta).unwrap_or(0));
                }
                executing.insert(run_id.clone());
            } else {
                tail.retries.clear();
            }
        }
        let cur_executing = u32::try_from(executing.len()).unwrap_or(u32::MAX);
        let prev_executing = inner.probe.clock.last_executing_runs;
        if cur_executing > 0 {
            contributing_runs.extend(executing.iter().cloned());
        } else if prev_executing > 0 {
            contributing_runs.extend(inner.probe.executing.iter().cloned());
        }
        let runs_changed = executing != inner.probe.executing;
        inner.probe.executing = executing.clone();
        let (active_ms_delta, credited_occupancy) = inner.probe.clock.tick(now_ms, cur_executing);
        let activity = if prev_executing == 0 {
            Activity::reconstructed(&counted_runs, cur_executing, now_ms)
        } else {
            let occupancy = if cur_executing > 0 {
                credited_occupancy
            } else {
                prev_executing
            };
            Activity::clocked(occupancy, active_ms_delta, counted_runs.iter().flatten())
        };
        if storming || activity.has_data() {
            inner.probe.counted_through_ms = Some(counted_through_ms);
        }
        let pending = &mut inner.probe.pending;
        let (concurrency_sample, sample_runs) = if let Some(evidence) = inner.storm.undelivered.clone() {
            if let Some(discarded) = pending.discard("a throttling storm opened") {
                discarded_progress.push(discarded);
            }
            (
                Some(
                    boss_engine_storage_values::BedrockActivitySample::builder()
                        .active_occupancy(cur_executing.max(prev_executing).max(live_runs))
                        .storm_active(true)
                        .storm_evidence(evidence)
                        .counted_through_ms(counted_through_ms)
                        .build(),
                ),
                Vec::new(),
            )
        } else if storming {
            if let Some(discarded) = pending.discard("a throttling storm is active") {
                discarded_progress.push(discarded);
            }
            (None, Vec::new())
        } else {
            let mut emitted = None;
            if request_confirmed && runs_changed && cur_executing > 0 {
                // A response arriving on the swap poll cannot confirm the departed run.
                if let Some(discarded) =
                    pending.discard_unconfirmed("executing runs changed before a next request confirmed active time")
                {
                    discarded_progress.push(discarded);
                }
            }
            if activity.has_data() {
                if pending.has_data() && activity.occupancy != pending.activity.occupancy {
                    emitted = pending.finish();
                }
                pending.add(activity, counted_through_ms, &contributing_runs);
                if !request_confirmed {
                    pending.activity.active_ms = pending
                        .activity
                        .active_ms
                        .saturating_add(std::mem::take(&mut pending.unconfirmed_ms));
                    pending.counted_through_ms = counted_through_ms;
                }
            }
            if request_confirmed && runs_changed {
                // A later request cannot vouch for a run that has gone.
                if let Some(discarded) =
                    pending.discard_unconfirmed("executing runs changed before a next request confirmed active time")
                {
                    discarded_progress.push(discarded);
                }
            }
            if emitted.is_none() {
                if cur_executing == 0 {
                    emitted = pending.finish();
                } else if pending.has_data() && pending.ready_to_flush() {
                    emitted = pending.flush(&executing);
                }
            }
            match emitted {
                Some((sample, runs)) => (Some(sample), runs),
                None => (None, Vec::new()),
            }
        };
        let mut retries: Vec<_> = inner
            .tails
            .live
            .iter()
            .map(|(run_id, tail)| (run_id.clone(), tail.retry()))
            .collect();
        retries.sort_by(|a, b| a.0.cmp(&b.0));
        sidecar_errors.sort_by(|a, b| a.run_id.cmp(&b.run_id));
        BedrockThrottlePoll {
            retries,
            storming,
            concurrency_sample,
            sample_runs,
            discarded_progress,
            sidecar_errors,
        }
    }

    /// Rolling metrics as of `now_ms` (the verdict self-clears by time, so a
    /// reader never sees a storm that has outlived its quiet period).
    pub fn snapshot(&self, now_ms: i64) -> BedrockThrottleSnapshot {
        let inner = self.inner.lock().expect("bedrock throttle monitor poisoned");
        let in_window = |sample: &&Sample| now_ms.saturating_sub(sample.ts_ms) <= ROLLING_WINDOW_MS;
        BedrockThrottleSnapshot::builder()
            .occupancy(inner.tails.live.len())
            .attempts_in_window(inner.window.iter().filter(in_window).count())
            .throttled_in_window(inner.window.iter().filter(in_window).filter(|s| s.throttled).count())
            .max_streak_in_window(
                inner
                    .window
                    .iter()
                    .filter(in_window)
                    .map(|sample| sample.streak)
                    .max()
                    .unwrap_or(0),
            )
            .maybe_latest_request_id(inner.latest_request_id.as_ref().map(|(_, id)| id.clone()))
            .active_secs(u64::try_from(inner.probe.clock.active_ms / 1000).unwrap_or(0))
            .storm_episodes(inner.storm.episodes)
            .maybe_storm(
                inner
                    .storm
                    .current
                    .as_ref()
                    .filter(|state| now_ms.saturating_sub(state.last_breach_ms) <= STORM_QUIET_CLEAR_MS)
                    .map(|state| StormSnapshot {
                        since_epoch_s: state.since_ms.div_euclid(1000),
                        last_breach_epoch_s: state.last_breach_ms.div_euclid(1000),
                        reason: state.reason.clone(),
                        peak_streak: state.peak_streak,
                    }),
            )
            .build()
    }
}

fn regular_file_len(path: &std::path::Path) -> Option<u64> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    (!meta.file_type().is_symlink() && meta.is_file()).then_some(meta.len())
}

/// Read complete lines appended since the last poll. A trailing partial line
/// is held back until its newline arrives; a truncated or replaced file is
/// re-read from the start. The sidecar sits in a worker-writable directory, so
/// it is only read while it is a real file inside that directory. Responses a
/// re-read repeats, up to `counted_through_ms`, are not counted again.
fn read_new_events(
    run_id: &str,
    tail: &mut RunTail,
    counted_through_ms: Option<i64>,
    now_ms: i64,
    sidecar_errors: &mut Vec<BedrockSidecarReadError>,
) -> Vec<ThrottleEvent> {
    let chunk = match raw::read_contained_sync(&tail.path, tail.path.parent(), &tail.cursor, MAX_READ_BYTES) {
        Ok(chunk) => {
            tail.reported_read_error = None;
            chunk
        }
        Err(boss_transcript_tail::TailError::Io(ref err)) if err.kind() == std::io::ErrorKind::NotFound => {
            return Vec::new();
        }
        Err(error) => {
            let message = error.to_string();
            if tail.reported_read_error.as_deref() != Some(message.as_str()) {
                tail.reported_read_error = Some(message.clone());
                sidecar_errors.push(BedrockSidecarReadError {
                    run_id: run_id.to_owned(),
                    path: tail.path.clone(),
                    error: message,
                });
            }
            if let Some(bytes) = regular_file_len(&tail.path) {
                tail.note_external_request_bytes(now_ms, bytes);
            }
            return Vec::new();
        }
    };
    tail.cursor = chunk.cursor;
    if chunk.replaced {
        tail.partial.clear();
        tail.counted_through_ms = counted_through_ms;
    }
    tail.partial.extend_from_slice(&chunk.data);
    let Some(last_newline) = tail.partial.iter().rposition(|byte| *byte == b'\n') else {
        return Vec::new();
    };
    let rest = tail.partial.split_off(last_newline + 1);
    let complete = std::mem::replace(&mut tail.partial, rest);
    String::from_utf8_lossy(&complete)
        .lines()
        .filter_map(ThrottleEvent::parse)
        .collect()
}

fn format_storm_evidence(reason: &StormReason, request_id: Option<&str>) -> String {
    match request_id {
        Some(id) => format!("{} (x-amzn-requestid {id})", reason.describe()),
        None => reason.describe(),
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod concurrency_signal_tests {
    use std::io::Write;

    use super::*;

    const BASE_MS: i64 = 1_800_000_000_000;

    fn append_row(path: &std::path::Path, ts_ms: i64, status: u16, streak: u32, id: &str) {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        writeln!(
            file,
            r#"{{"ts_ms":{ts_ms},"status":{status},"streak":{streak},"backoff_ms":2000,"x-amzn-requestid":"{id}"}}"#
        )
        .unwrap();
    }

    #[test]
    fn storm_opening_emits_once_per_episode_and_re_emits_after_quiet_clear() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("throttle-events.jsonl");
        let monitor = BedrockThrottleMonitor::new();
        monitor.sync_runs(&[("run-1".to_owned(), path.clone())]);

        append_row(&path, BASE_MS, 429, 5, "req-storm-1");
        let first = monitor.poll_for_concurrency(BASE_MS, |_| true);
        assert!(first.storming);
        let sample = first.concurrency_sample.expect("storm opening emits immediately");
        assert!(sample.storm_active);
        assert!(
            sample
                .storm_evidence
                .as_deref()
                .unwrap()
                .contains("5 consecutive HTTP 429s")
        );
        assert!(sample.storm_evidence.as_deref().unwrap().contains("req-storm-1"));

        // Unacknowledged, the same signal is offered again.
        let retried = monitor.poll_for_concurrency(BASE_MS + 1_000, |_| true);
        assert_eq!(
            retried.concurrency_sample.and_then(|s| s.storm_evidence),
            sample.storm_evidence
        );
        monitor.mark_storm_consumed();

        // Ongoing storm on the next tick does not re-emit a step-down.
        let second = monitor.poll_for_concurrency(BASE_MS + 2_000, |_| true);
        assert!(second.storming);
        assert!(second.concurrency_sample.is_none());

        // After quiet clear, a fresh storm episode opens and emits again.
        let later = BASE_MS + STORM_QUIET_CLEAR_MS + 10_000;
        append_row(&path, later, 429, 6, "req-storm-2");
        let reopened = monitor.poll_for_concurrency(later, |_| true);
        assert!(reopened.storming);
        let second_sample = reopened.concurrency_sample.expect("second episode emits");
        assert!(second_sample.storm_evidence.as_deref().unwrap().contains("req-storm-2"));
    }

    #[test]
    fn activity_batches_flush_on_interval_and_when_run_goes_idle_without_crediting_silence() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("throttle-events.jsonl");
        let monitor = BedrockThrottleMonitor::new();
        monitor.sync_runs(&[("run-1".to_owned(), path.clone())]);

        // Idle ticks emit no activity sample.
        assert!(
            monitor
                .poll_for_concurrency(BASE_MS, |_| false)
                .concurrency_sample
                .is_none()
        );
        assert!(
            monitor
                .poll_for_concurrency(BASE_MS + 60_000, |_| false)
                .concurrency_sample
                .is_none()
        );

        // Executing at occupancy 1 buffers until PROBE_FLUSH_INTERVAL_MS (30s).
        // The 15 s after the last response are held back.
        assert!(
            monitor
                .poll_for_concurrency(BASE_MS + 60_000, |_| true)
                .concurrency_sample
                .is_none()
        );
        append_row(&path, BASE_MS + 70_000, 200, 0, "ok-1");
        append_row(&path, BASE_MS + 72_000, 429, 1, "t-1");
        assert!(
            monitor
                .poll_for_concurrency(BASE_MS + 75_000, |_| true)
                .concurrency_sample
                .is_none()
        );
        let flushed = monitor
            .poll_for_concurrency(BASE_MS + 90_000, |_| true)
            .concurrency_sample
            .expect("30s active flushes probe batch");
        assert_eq!(flushed.active_occupancy, 1);
        assert_eq!(flushed.active_ms, 15_000);
        assert_eq!(flushed.admitted_requests, 1);
        assert_eq!(flushed.throttled_attempts, 1);

        // Going idle flushes any trailing partial active window immediately,
        // with the time held back earlier but not the time after the response.
        append_row(&path, BASE_MS + 95_000, 200, 0, "ok-2");
        assert!(
            monitor
                .poll_for_concurrency(BASE_MS + 100_000, |_| true)
                .concurrency_sample
                .is_none()
        );
        let trailing = monitor
            .poll_for_concurrency(BASE_MS + 102_000, |_| false)
            .concurrency_sample
            .expect("going idle flushes partial batch");
        assert_eq!(trailing.active_occupancy, 1);
        assert_eq!(trailing.active_ms, 25_000);
        assert_eq!(trailing.admitted_requests, 1);
    }

    struct Runs {
        dir: tempfile::TempDir,
        monitor: BedrockThrottleMonitor,
    }

    impl Runs {
        /// A monitor of a new engine that resumes from `counted_through_ms`.
        fn resumed(counted_through_ms: i64) -> Self {
            let monitor = BedrockThrottleMonitor::new();
            assert!(monitor.needs_resume_point());
            monitor.resume_from(Some(counted_through_ms));
            assert!(!monitor.needs_resume_point());
            Self {
                dir: tempfile::tempdir().unwrap(),
                monitor,
            }
        }

        fn path(&self, run: &str) -> PathBuf {
            self.dir.path().join(run).join("throttle-events.jsonl")
        }

        /// Append one response per `(seconds after BASE_MS, status, streak)`.
        fn responses(&self, run: &str, rows: &[(i64, u16, u32)]) {
            std::fs::create_dir_all(self.path(run).parent().unwrap()).unwrap();
            for (at_s, status, streak) in rows {
                append_row(&self.path(run), BASE_MS + at_s * 1000, *status, *streak, "r");
            }
        }

        fn sweep(
            &self,
            at_s: i64,
            runs: &[&str],
            busy: bool,
        ) -> Option<boss_engine_storage_values::BedrockActivitySample> {
            let live: Vec<_> = runs.iter().map(|run| ((*run).to_owned(), self.path(run))).collect();
            self.monitor.sync_runs(&live);
            self.monitor
                .poll_for_concurrency(BASE_MS + at_s * 1000, |_| busy)
                .concurrency_sample
        }
    }

    fn totals(sample: &boss_engine_storage_values::BedrockActivitySample) -> (u32, u64, u64, u64) {
        (
            sample.active_occupancy,
            sample.active_ms / 1000,
            sample.admitted_requests,
            sample.throttled_attempts,
        )
    }

    #[test]
    fn a_readopted_run_is_counted_from_the_resume_point_with_long_gaps_capped() {
        let runs = Runs::resumed(BASE_MS);
        // The first two were counted by the previous engine.
        runs.responses("a", &[(-20, 200, 0), (0, 200, 0)]);
        runs.responses("a", &[(20, 200, 0), (40, 429, 1), (400, 200, 0), (410, 500, 0)]);
        // Sweeps before the worker is re-adopted must not move the resume point.
        assert_eq!(runs.sweep(380, &[], false), None);
        let sample = runs.sweep(415, &["a"], true).expect("downtime activity is flushed");
        // 20 s, 360 s capped to 30, 10 s, and 5 s up to now.
        assert_eq!(totals(&sample), (1, 65, 2, 1));
        assert_eq!(sample.counted_through_ms, Some(BASE_MS + 415_000));
        // Only clocked time follows, with the next request; nothing is counted twice.
        assert_eq!(runs.sweep(445, &["a"], true), None);
        runs.responses("a", &[(450, 200, 0)]);
        let next = runs.sweep(455, &["a"], true).unwrap();
        assert_eq!(totals(&next), (1, 40, 1, 0));
    }

    #[test]
    fn time_after_the_last_request_is_dropped_when_the_run_ends() {
        let runs = Runs::resumed(BASE_MS);
        runs.sweep(0, &["a"], true);
        runs.responses("a", &[(10, 200, 0)]);
        assert_eq!(totals(&runs.sweep(30, &["a"], true).unwrap()), (1, 30, 1, 0));
        for at_s in (40..=3_000).step_by(10) {
            assert_eq!(runs.sweep(at_s, &["a"], true), None);
        }
        assert_eq!(runs.sweep(3_010, &["a"], false), None);

        // The next run starts from nothing.
        runs.sweep(3_020, &["b"], true);
        runs.responses("b", &[(3_025, 200, 0)]);
        runs.sweep(3_030, &["b"], true);
        assert_eq!(totals(&runs.sweep(3_032, &["b"], false).unwrap()), (1, 10, 1, 0));
    }

    /// One run replacing another between two sweeps leaves the occupancy as it was.
    #[test]
    fn a_new_run_does_not_confirm_the_silence_of_the_one_before() {
        let runs = Runs::resumed(BASE_MS);
        runs.sweep(0, &["a"], true);
        runs.responses("a", &[(10, 200, 0)]);
        assert_eq!(totals(&runs.sweep(30, &["a"], true).unwrap()), (1, 30, 1, 0));
        for at_s in (40..=600).step_by(10) {
            assert_eq!(runs.sweep(at_s, &["a"], true), None);
        }
        runs.sweep(610, &["b"], true);
        runs.responses("b", &[(615, 200, 0)]);
        runs.sweep(620, &["b"], true);
        assert_eq!(totals(&runs.sweep(622, &["b"], false).unwrap()), (1, 10, 1, 0));
    }

    #[test]
    fn a_response_on_the_swap_poll_does_not_confirm_the_departed_run() {
        let runs = Runs::resumed(BASE_MS);
        runs.sweep(0, &["a"], true);
        runs.responses("a", &[(10, 200, 0)]);
        runs.sweep(30, &["a"], true).unwrap();
        for at_s in (40..=600).step_by(10) {
            assert_eq!(runs.sweep(at_s, &["a"], true), None);
        }
        runs.responses("b", &[(605, 200, 0)]);
        runs.sweep(610, &["b"], true);
        assert_eq!(totals(&runs.sweep(620, &["b"], false).unwrap()), (1, 10, 1, 0));
    }

    #[test]
    fn disabling_confirmation_credits_silent_time_and_can_be_reenabled() {
        let runs = Runs::resumed(BASE_MS);
        runs.monitor.sync_runs(&[("a".to_owned(), runs.path("a"))]);
        runs.monitor
            .poll_for_concurrency_with_crediting(BASE_MS, |_| true, false);
        let sample = runs
            .monitor
            .poll_for_concurrency_with_crediting(BASE_MS + 30_000, |_| true, false)
            .concurrency_sample
            .unwrap();
        assert_eq!(totals(&sample), (1, 30, 0, 0));
        assert_eq!(runs.sweep(60, &["a"], true), None);
        runs.responses("a", &[(70, 200, 0)]);
        assert_eq!(totals(&runs.sweep(70, &["a"], true).unwrap()), (1, 40, 1, 0));
    }

    /// Responses the previous engine already counted cannot confirm time that
    /// passes after the restart.
    #[test]
    fn requests_counted_before_a_restart_do_not_confirm_time_after_it() {
        let runs = Runs::resumed(BASE_MS);
        runs.responses("a", &[(-20, 200, 0), (0, 200, 0)]);
        for at_s in (0..=600).step_by(10) {
            assert_eq!(runs.sweep(at_s, &["a"], true), None);
        }
        assert_eq!(runs.sweep(610, &["a"], false), None);
    }

    #[test]
    fn a_restarted_monitor_continues_exactly_after_the_last_sample() {
        let first = Runs::resumed(BASE_MS);
        first.sweep(0, &["a"], true);
        first.responses("a", &[(10, 200, 0)]);
        let sample = first.sweep(30, &["a"], true).unwrap();
        // Buffered but never handed over, so the next engine has to count it.
        first.responses("a", &[(35, 200, 0)]);
        assert_eq!(first.sweep(36, &["a"], true), None);

        let second = Runs {
            dir: first.dir,
            monitor: BedrockThrottleMonitor::new(),
        };
        second.monitor.resume_from(sample.counted_through_ms);
        let resumed = second.sweep(45, &["a"], false).unwrap();
        assert_eq!(totals(&resumed), (1, 0, 1, 0));
    }

    #[test]
    fn a_new_run_gets_no_credit_for_the_idle_time_before_it() {
        let runs = Runs::resumed(BASE_MS);
        runs.responses("a", &[(3_600, 200, 0)]);
        runs.sweep(3_602, &["a"], true);
        let sample = runs.sweep(3_603, &["a"], false).unwrap();
        assert_eq!(totals(&sample), (1, 2, 1, 0));
    }

    #[test]
    fn runs_that_overlapped_while_unobserved_count_only_their_shared_span() {
        let runs = Runs::resumed(BASE_MS);
        runs.responses("a", &[(10, 200, 0), (30, 200, 0), (50, 200, 0)]);
        runs.responses("b", &[(30, 200, 0), (45, 200, 0), (60, 200, 0)]);
        let sample = runs.sweep(70, &["a", "b"], false).unwrap();
        assert_eq!(totals(&sample), (2, 20, 4, 0));
    }

    #[test]
    fn activity_up_to_a_storm_nobody_saw_is_dropped() {
        let runs = Runs::resumed(BASE_MS);
        runs.responses("a", &[(10, 200, 0), (20, 429, 5), (30, 200, 0), (40, 200, 0)]);
        // Long enough ago that the storm itself is over.
        let sample = runs.sweep(1_000, &["a"], false).unwrap();
        assert_eq!(totals(&sample), (1, 10, 2, 0));
    }

    #[test]
    fn traffic_while_telemetry_was_off_is_not_counted_afterwards() {
        let runs = Runs::resumed(BASE_MS);
        runs.responses("a", &[(10, 200, 0)]);
        runs.monitor.reset(BASE_MS + 20_000);
        assert_eq!(runs.sweep(22, &["a"], false), None);
        runs.responses("a", &[(23, 200, 0)]);
        assert_eq!(totals(&runs.sweep(24, &["a"], false).unwrap()), (1, 0, 1, 0));
    }
}
