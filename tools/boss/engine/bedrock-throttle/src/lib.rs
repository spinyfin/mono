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
//! The monitor is read-only with respect to concurrency state: it never
//! touches the work database or dispatch. Consumers (conditions, live worker
//! state) read it; the adaptive concurrency limiter builds on it separately.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Mutex;

use boss_transcript_tail::raw;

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
    fn parse(line: &str) -> Option<Self> {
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

#[derive(Debug)]
struct RunTail {
    path: PathBuf,
    cursor: raw::Cursor,
    /// Bytes of a line still awaiting its newline.
    partial: Vec<u8>,
    /// Backoffs in flight, keyed by [`ThrottleEvent::call_id`].
    retries: HashMap<String, ActiveRetry>,
}

impl RunTail {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            cursor: raw::Cursor::default(),
            partial: Vec::new(),
            retries: HashMap::new(),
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
    retiring: Vec<RunTail>,
}

#[derive(Debug, Default)]
struct Inner {
    tails: Tails,
    window: VecDeque<Sample>,
    latest_request_id: Option<(i64, String)>,
    clock: ActiveClock,
    storm: StormTracker,
}

/// Time with at least one Bedrock turn in flight.
#[derive(Debug, Default)]
struct ActiveClock {
    active_ms: i64,
    last_tick_ms: Option<i64>,
    was_executing: bool,
}

impl ActiveClock {
    /// Credit the time since the previous tick, but only when a turn was in
    /// flight at both ends so idle time is never counted.
    fn tick(&mut self, now_ms: i64, executing: bool) {
        if let Some(last) = self.last_tick_ms
            && self.was_executing
            && executing
        {
            self.active_ms += now_ms.saturating_sub(last).clamp(0, MAX_ACTIVE_TICK_MS);
        }
        self.last_tick_ms = Some(now_ms);
        self.was_executing = executing;
    }
}

#[derive(Debug, Default)]
struct StormTracker {
    episodes: u64,
    current: Option<StormState>,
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
        let Tails { live: runs, retiring } = &mut guard.tails;
        let gone: Vec<String> = runs
            .iter()
            .filter(|(run_id, tail)| !live.iter().any(|(id, path)| id == *run_id && *path == tail.path))
            .map(|(run_id, _)| run_id.clone())
            .collect();
        retiring.extend(gone.iter().filter_map(|run_id| runs.remove(run_id)));
        for (run_id, path) in live {
            runs.entry(run_id.clone()).or_insert_with(|| RunTail::new(path.clone()));
        }
    }

    /// Forget every run, window sample and storm. Used when telemetry is
    /// switched off so nothing stale resurfaces when it is switched back on.
    pub fn reset(&self) {
        *self.inner.lock().expect("bedrock throttle monitor poisoned") = Inner::default();
    }

    /// Read newly appended records from every tailed run and fold them into
    /// the rolling metrics. `is_busy` reports whether each run has a turn
    /// in flight now; idle runs are tailed all the same. Returns each tailed
    /// run's current active retry.
    pub fn poll(&self, now_ms: i64, is_busy: impl Fn(&str) -> bool) -> Vec<(String, Option<ActiveRetry>)> {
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
                },
            ..
        } = &mut *inner;
        let mut breach: Option<(i64, StormReason, u32)> = None;
        let mut retired = std::mem::take(retiring);
        for tail in runs.values_mut().chain(retired.iter_mut()) {
            for event in read_new_events(tail) {
                // A clock-skewed record must not outlive the window.
                let ts_ms = event.ts_ms.min(now_ms);
                window.push_back(Sample {
                    ts_ms,
                    throttled: event.throttled(),
                    streak: event.streak,
                });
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
            tail.retries.retain(|_, retry| !retry.stale(now_ms));
        }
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
        }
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
        let mut executing = false;
        for (run_id, tail) in &mut inner.tails.live {
            if is_busy(run_id) {
                executing = true;
            } else {
                tail.retries.clear();
            }
        }
        inner.clock.tick(now_ms, executing);
        let mut retries: Vec<_> = inner
            .tails
            .live
            .iter()
            .map(|(run_id, tail)| (run_id.clone(), tail.retry()))
            .collect();
        retries.sort_by(|a, b| a.0.cmp(&b.0));
        retries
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
            .active_secs(u64::try_from(inner.clock.active_ms / 1000).unwrap_or(0))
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

/// Read complete lines appended since the last poll. A trailing partial line
/// is held back until its newline arrives; a truncated or replaced file is
/// re-read from the start. The sidecar sits in a worker-writable directory, so
/// it is only read while it is a real file inside that directory.
fn read_new_events(tail: &mut RunTail) -> Vec<ThrottleEvent> {
    let Ok(chunk) = raw::read_contained_sync(&tail.path, tail.path.parent(), &tail.cursor, MAX_READ_BYTES) else {
        return Vec::new();
    };
    tail.cursor = chunk.cursor;
    if chunk.replaced {
        tail.partial.clear();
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

#[cfg(test)]
mod tests;
