//! Open-to-publication guardrail. Pending opens live only until their attempt
//! terminates; attempt and comparison identity prevent later guides satisfying
//! an open for a different source comparison.
use boss_work_db::PrReviewGuideAttempt;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

type PendingOpens = HashMap<(String, String), Vec<Instant>>;
type ClockFn = Arc<dyn Fn() -> Instant + Send + Sync>;

const BUCKET_BOUNDS: [u32; 9] = [1, 5, 15, 30, 60, 120, 300, 600, 1800];

/// Snapshot of one observed open-to-guide wait for test failure diagnostics.
#[derive(Clone, Debug)]
pub struct ReviewGuideWaitObservation {
    pub attempt_id: String,
    pub comparison_id: String,
    pub elapsed: Duration,
    pub bucket: &'static str,
}

#[derive(Default)]
struct ReviewGuideWaitsState {
    pending: PendingOpens,
    clock: Option<ClockFn>,
    observations: Option<Vec<ReviewGuideWaitObservation>>,
}

#[derive(Clone, Default)]
pub(crate) struct ReviewGuideWaits(Arc<Mutex<ReviewGuideWaitsState>>);

impl crate::WorkerCompletionHandler {
    /// Current timestamp used for open-to-guide wait measurement.
    pub fn review_guide_wait_now(&self) -> Instant {
        self.review_guide_waits.now()
    }

    /// Override the clock used for open-to-guide wait measurement.
    pub fn set_review_guide_wait_clock(&self, now_fn: Arc<dyn Fn() -> Instant + Send + Sync>) {
        self.review_guide_waits.0.lock().unwrap().clock = Some(now_fn);
    }

    /// Enable recording each observed open-to-guide wait for failure diagnostics.
    pub fn enable_review_guide_wait_observations(&self) {
        self.review_guide_waits
            .0
            .lock()
            .unwrap()
            .observations
            .get_or_insert_with(Vec::new);
    }

    /// Snapshot recorded open-to-guide wait observations.
    pub fn review_guide_wait_observations(&self) -> Vec<ReviewGuideWaitObservation> {
        self.review_guide_waits
            .0
            .lock()
            .unwrap()
            .observations
            .clone()
            .unwrap_or_default()
    }

    /// Register each person-open separately, including coalesced requests.
    pub fn record_review_guide_wait(&self, attempt: &PrReviewGuideAttempt, opened_at: Instant) {
        self.review_guide_waits
            .0
            .lock()
            .unwrap()
            .pending
            .entry((attempt.id.clone(), attempt.comparison_id.clone()))
            .or_default()
            .push(opened_at);
        // Publication can race admission on another runtime thread. Recheck
        // after insertion so a finalizer that already ran cannot strand a wait.
        if let Ok(Some(stored)) = self.work_db.get_pr_review_guide_attempt(&attempt.id) {
            match stored.status.as_str() {
                "succeeded" => self.finish_review_guide_wait(&stored, true),
                "failed" | "cancelled" | "superseded" => self.finish_review_guide_wait(&stored, false),
                _ => {}
            }
        }
    }

    /// Terminal failures discard pending waits; only publication observes them.
    pub fn finish_review_guide_wait(&self, attempt: &PrReviewGuideAttempt, published: bool) {
        self.review_guide_waits.finish(&self.metrics, attempt, published);
    }
}

impl ReviewGuideWaits {
    fn now(&self) -> Instant {
        let clock = self.0.lock().unwrap().clock.clone();
        match clock {
            Some(now_fn) => now_fn(),
            None => Instant::now(),
        }
    }

    /// [`crate::WorkerCompletionHandler::finish_review_guide_wait`] for a caller
    /// that holds the waits and registry rather than the handler (the
    /// single-call runner's spawned tasks).
    pub(crate) fn finish(&self, metrics: &boss_metrics::Registry, attempt: &PrReviewGuideAttempt, published: bool) {
        let (opens, clock) = {
            let mut state = self.0.lock().unwrap();
            let opens = state
                .pending
                .remove(&(attempt.id.clone(), attempt.comparison_id.clone()))
                .unwrap_or_default();
            (opens, state.clock.clone())
        };
        if !published || opens.is_empty() {
            return;
        }
        let now = match clock {
            Some(now_fn) => now_fn(),
            None => Instant::now(),
        };
        let mut recorded = Vec::new();
        for opened_at in opens {
            let elapsed = now.saturating_duration_since(opened_at);
            observe(metrics, "review_guide.open_to_guide", elapsed);
            recorded.push((elapsed, bucket_for(elapsed)));
        }
        let mut state = self.0.lock().unwrap();
        if let Some(observations) = state.observations.as_mut() {
            for (elapsed, bucket) in recorded {
                observations.push(ReviewGuideWaitObservation {
                    attempt_id: attempt.id.clone(),
                    comparison_id: attempt.comparison_id.clone(),
                    elapsed,
                    bucket,
                });
            }
        }
    }
}

fn bucket_for(elapsed: Duration) -> &'static str {
    let secs = elapsed.as_secs_f64();
    if secs <= 1.0 {
        "seconds_le_1"
    } else if secs <= 5.0 {
        "seconds_le_5"
    } else if secs <= 15.0 {
        "seconds_le_15"
    } else if secs <= 30.0 {
        "seconds_le_30"
    } else if secs <= 60.0 {
        "seconds_le_60"
    } else if secs <= 120.0 {
        "seconds_le_120"
    } else if secs <= 300.0 {
        "seconds_le_300"
    } else if secs <= 600.0 {
        "seconds_le_600"
    } else if secs <= 1800.0 {
        "seconds_le_1800"
    } else {
        "seconds_le_inf"
    }
}

// The Metrics window exposes registry counters directly. Cumulative buckets
// provide a histogram without adding a second metrics transport or UI model.
fn observe(metrics: &boss_metrics::Registry, prefix: &str, elapsed: Duration) {
    metrics.counter_inc_by_dynamic(&format!("{prefix}.count"), "Guide opens satisfied by publication.", 1);
    metrics.counter_inc_by_dynamic(
        &format!("{prefix}.sum_ms"),
        "Total open-to-guide wait in milliseconds.",
        elapsed.as_millis().min(u64::MAX as u128) as u64,
    );
    for bound in BUCKET_BOUNDS {
        metrics.counter_inc_by_dynamic(
            &format!("{prefix}.seconds_le_{bound}"),
            "Cumulative open-to-guide wait histogram bucket (seconds).",
            u64::from(elapsed.as_secs_f64() <= f64::from(bound)),
        );
    }
    metrics.counter_inc_by_dynamic(
        &format!("{prefix}.seconds_le_inf"),
        "Open-to-guide wait histogram overflow bucket.",
        1,
    );
}
