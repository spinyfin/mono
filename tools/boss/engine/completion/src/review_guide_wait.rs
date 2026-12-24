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
#[cfg(any(test, feature = "test-support"))]
type ClockFn = Arc<dyn Fn() -> Instant + Send + Sync>;

const BUCKET_BOUNDS: [u32; 9] = [1, 5, 15, 30, 60, 120, 300, 600, 1800];

/// Snapshot of one observed open-to-guide wait for test failure diagnostics.
#[cfg(any(test, feature = "test-support"))]
#[derive(Clone, Debug)]
pub struct ReviewGuideWaitObservation {
    pub attempt_id: String,
    pub comparison_id: String,
    pub elapsed: Duration,
    pub bucket: String,
}

#[derive(Default)]
struct ReviewGuideWaitsState {
    pending: PendingOpens,
    #[cfg(any(test, feature = "test-support"))]
    clock: Option<ClockFn>,
    #[cfg(any(test, feature = "test-support"))]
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
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_review_guide_wait_clock(&self, now_fn: Arc<dyn Fn() -> Instant + Send + Sync>) {
        self.review_guide_waits.0.lock().unwrap().clock = Some(now_fn);
    }

    /// Enable recording each observed open-to-guide wait for failure diagnostics.
    #[cfg(any(test, feature = "test-support"))]
    pub fn enable_review_guide_wait_observations(&self) {
        self.review_guide_waits
            .0
            .lock()
            .unwrap()
            .observations
            .get_or_insert_with(Vec::new);
    }

    /// Snapshot recorded open-to-guide wait observations.
    #[cfg(any(test, feature = "test-support"))]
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
        #[cfg(any(test, feature = "test-support"))]
        {
            let clock = self.0.lock().unwrap().clock.clone();
            if let Some(now_fn) = clock {
                return now_fn();
            }
        }
        Instant::now()
    }

    /// [`crate::WorkerCompletionHandler::finish_review_guide_wait`] for a caller
    /// that holds the waits and registry rather than the handler (the
    /// single-call runner's spawned tasks).
    pub(crate) fn finish(&self, metrics: &boss_metrics::Registry, attempt: &PrReviewGuideAttempt, published: bool) {
        #[cfg(any(test, feature = "test-support"))]
        let (opens, clock, record_observations) = {
            let mut state = self.0.lock().unwrap();
            let opens = state
                .pending
                .remove(&(attempt.id.clone(), attempt.comparison_id.clone()))
                .unwrap_or_default();
            (opens, state.clock.clone(), state.observations.is_some())
        };
        #[cfg(not(any(test, feature = "test-support")))]
        let opens = self
            .0
            .lock()
            .unwrap()
            .pending
            .remove(&(attempt.id.clone(), attempt.comparison_id.clone()))
            .unwrap_or_default();
        if !published || opens.is_empty() {
            return;
        }
        #[cfg(any(test, feature = "test-support"))]
        let now = match clock {
            Some(now_fn) => now_fn(),
            None => Instant::now(),
        };
        #[cfg(not(any(test, feature = "test-support")))]
        let now = Instant::now();
        #[cfg(any(test, feature = "test-support"))]
        let mut recorded = if record_observations {
            Vec::with_capacity(opens.len())
        } else {
            Vec::new()
        };
        for opened_at in opens {
            let elapsed = now.saturating_duration_since(opened_at);
            observe(metrics, "review_guide.open_to_guide", elapsed);
            #[cfg(any(test, feature = "test-support"))]
            if record_observations {
                recorded.push((elapsed, bucket_for(elapsed)));
            }
        }
        #[cfg(any(test, feature = "test-support"))]
        if record_observations {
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
}

#[cfg(any(test, feature = "test-support"))]
fn bucket_for(elapsed: Duration) -> String {
    let secs = elapsed.as_secs_f64();
    match BUCKET_BOUNDS.iter().copied().find(|bound| secs <= f64::from(*bound)) {
        Some(bound) => format!("seconds_le_{bound}"),
        None => "seconds_le_inf".to_owned(),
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
