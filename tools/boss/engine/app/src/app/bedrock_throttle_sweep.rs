//! Periodic Bedrock HTTP 429 telemetry and adaptive concurrency sweep.
//!
//! Every [`SWEEP_INTERVAL`] this tails the throttle sidecar of each live
//! Bedrock worker, mirrors any in-flight retry onto that worker's live status
//! banner, pushes engine health when the `driver_throttling_storm` condition
//! opens or clears, and feeds buffered activity / storm samples into
//! `work-db`'s Bedrock concurrency limiter. `bedrock_throttle_telemetry` turns
//! the telemetry sweep off at runtime (clearing retry text and the condition);
//! `bedrock_adaptive_concurrency` separately gates adaptive limiter stepping
//! (falling back to a static 1-worker Bedrock cap when disabled).
//!
//! The first sweep of an engine's life resumes counting from the point the
//! limiter last persisted; `boss_bedrock_throttle` defines active time. A run
//! whose execution has ended is never executing here, even while its session is
//! still attached with an unanswered prompt.

use std::collections::HashMap;
use std::time::Duration;

use boss_feature_flags::{BEDROCK_ADAPTIVE_CONCURRENCY_FLAG, BEDROCK_THROTTLE_TELEMETRY_FLAG};

use super::*;
use boss_engine_callback_loops as callbacks;

const SWEEP_INTERVAL: Duration = Duration::from_secs(2);

/// A run without an execution row, or whose row cannot be read, has not ended.
fn execution_has_ended(work_db: &WorkDb, run_id: &str) -> bool {
    work_db
        .get_execution(run_id)
        .is_ok_and(|execution| execution.status.is_terminal())
}

fn log_discarded_progress(discarded: &boss_bedrock_throttle::DiscardedBedrockProgress) {
    tracing::info!(
        occupancy = discarded.occupancy,
        active_secs = discarded.active_ms / 1000,
        admitted_requests = discarded.admitted_requests,
        throttled_attempts = discarded.throttled_attempts,
        reason = discarded.reason,
        "Bedrock buffered probe progress discarded"
    );
}

impl ServerState {
    /// One sweep; `was_storming` carries the last published storm verdict.
    pub(super) async fn sweep_bedrock_throttle(self: &Arc<Self>, was_storming: &mut bool) {
        let now_epoch_s = boss_engine_utils::epoch_time::now_epoch_secs();
        let now_ms = now_epoch_s.saturating_mul(1000);
        let enabled = self.feature_flags.is_enabled(BEDROCK_THROTTLE_TELEMETRY_FLAG);
        let request_confirmed = self
            .feature_flags
            .is_enabled(boss_feature_flags::BEDROCK_REQUEST_CONFIRMED_CREDITING_FLAG);
        let adaptive_enabled = self.feature_flags.is_enabled(BEDROCK_ADAPTIVE_CONCURRENCY_FLAG);
        let (sources, executing) = if enabled {
            (
                self.acp_workers.throttle_sources(),
                self.acp_workers.throttle_executing(),
            )
        } else {
            (Vec::new(), Vec::new())
        };
        let monitor = Arc::clone(&self.bedrock_throttle);
        let work_db = self.work_db.clone();
        let (retries, storming, limit_changed) = callbacks::spawn_blocking(move || {
            if !enabled {
                if let Some(discarded) = monitor.reset(now_ms) {
                    log_discarded_progress(&discarded);
                }
                return (Vec::new(), false, false);
            }
            if monitor.needs_resume_point() {
                match work_db.bedrock_counted_through_ms() {
                    Ok(counted_through_ms) => monitor.resume_from(counted_through_ms),
                    Err(error) => {
                        tracing::warn!(%error, "failed to read the bedrock throttle resume point; retrying");
                        return (Vec::new(), false, false);
                    }
                }
            }
            let executing: Vec<String> = executing
                .into_iter()
                .filter(|run_id| !execution_has_ended(&work_db, run_id))
                .collect();
            monitor.sync_runs(&sources);
            let poll = monitor.poll_for_concurrency_with_crediting(
                now_ms,
                |id| executing.iter().any(|busy| busy == id),
                request_confirmed,
            );
            for sidecar_error in &poll.sidecar_errors {
                tracing::warn!(
                    run_id = %sidecar_error.run_id,
                    path = %sidecar_error.path.display(),
                    error = %sidecar_error.error,
                    "failed to read Bedrock worker throttle sidecar"
                );
            }
            for discarded in &poll.discarded_progress {
                log_discarded_progress(discarded);
            }
            let mut limit_changed = false;
            let mut observed_status = None;
            if adaptive_enabled && let Some(sample) = poll.concurrency_sample {
                match work_db.observe_bedrock_throttle(&sample, now_epoch_s) {
                    Ok(update) => {
                        limit_changed = update.limit_changed;
                        if update.progress_recorded {
                            monitor.note_progress_recorded(&poll.sample_runs);
                        }
                        if sample.storm_evidence.is_some() && update.status.adaptive_enabled {
                            monitor.mark_storm_consumed();
                        }
                        observed_status = Some(update.status);
                    }
                    Err(error) => {
                        tracing::warn!(
                            %error,
                            "failed to record bedrock throttle telemetry for concurrency limiter"
                        );
                    }
                }
            }
            if monitor.has_pending_zero_progress_check(now_ms) {
                let (limit, occupancy) = observed_status
                    .or_else(|| work_db.bedrock_concurrency_status().ok())
                    .map_or((1, 0), |status| (status.limit, status.occupancy));
                for stalled in monitor.take_zero_progress_diagnostics(now_ms, adaptive_enabled, limit, occupancy) {
                    tracing::warn!(
                        run_id = %stalled.run_id,
                        elapsed_secs = stalled.elapsed_secs,
                        observed_requests = stalled.observed_requests,
                        counted_requests = stalled.counted_requests,
                        limit,
                        occupancy,
                        reason = %stalled.reason,
                        "Bedrock worker recorded zero step-up progress after making requests"
                    );
                }
            }
            (poll.retries, poll.storming, limit_changed)
        })
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "bedrock throttle sweep task failed");
            (Vec::new(), *was_storming, false)
        });

        // Every live worker is updated, so one that has left the tailed set
        // (disconnected, or telemetry switched off) loses its retry text.
        let labels: HashMap<String, String> = retries
            .into_iter()
            .filter_map(|(run_id, retry)| Some((run_id, retry?.label())))
            .collect();
        let mut live_changed = false;
        for state in self.live_worker_states.snapshot() {
            live_changed |= self
                .live_worker_states
                .set_bedrock_retry_status_for_run(&state.run_id, labels.get(&state.run_id).cloned());
        }
        if live_changed {
            self.broadcast_live_worker_states().await;
        }
        if limit_changed {
            self.execution_coordinator.kick();
            self.publish_driver_availability_if_changed().await;
        }
        if storming != *was_storming {
            *was_storming = storming;
            tracing::info!(storming, "bedrock throttling storm condition changed");
            self.broadcast_engine_health().await;
        }
    }

    pub fn spawn_bedrock_throttle_sweep(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let weak_state = Arc::downgrade(self);
        callbacks::spawn_custom(
            callbacks::Supervised("engine_bedrock_throttle_sweep"),
            callbacks::RegistrationSpec::new(
                "engine_bedrock_throttle_sweep",
                callbacks::CallbackKind::Sweep,
                callbacks::Schedule::fixed(SWEEP_INTERVAL),
            ),
            Arc::new(tokio::sync::Mutex::new(false)),
            move |pass_state: Arc<tokio::sync::Mutex<bool>>| {
                let weak_state = weak_state.clone();
                async move {
                    let Some(state) = weak_state.upgrade() else {
                        return false;
                    };
                    let mut pass_state = pass_state.lock().await;
                    state.sweep_bedrock_throttle(&mut *pass_state).await;
                    true
                }
            },
            move |callback| async move {
                let pass_state = Arc::new(tokio::sync::Mutex::new(false));
                let mut interval = tokio::time::interval(SWEEP_INTERVAL);
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    interval.tick().await;
                    if !callback.invoke(pass_state.clone()).await {
                        return;
                    }
                }
            },
        )
    }
}
