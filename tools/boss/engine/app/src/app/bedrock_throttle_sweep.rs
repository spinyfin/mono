//! Periodic Bedrock HTTP 429 telemetry sweep.
//!
//! Every [`SWEEP_INTERVAL`] this tails the throttle sidecar of each live
//! Bedrock worker, mirrors any in-flight retry onto that worker's live status
//! banner, and pushes engine health when the `driver_throttling_storm`
//! condition opens or clears. It only observes: nothing here touches dispatch,
//! concurrency, or `state.db`. The `bedrock_throttle_telemetry` flag turns it
//! off at runtime, clearing the retry text and the condition immediately.

use std::time::Duration;

use boss_feature_flags::BEDROCK_THROTTLE_TELEMETRY_FLAG;

use super::*;

const SWEEP_INTERVAL: Duration = Duration::from_secs(2);

impl ServerState {
    /// One sweep; `was_storming` carries the last published storm verdict.
    pub(super) async fn sweep_bedrock_throttle(self: &Arc<Self>, was_storming: &mut bool) {
        let now_ms = boss_engine_utils::epoch_time::now_epoch_secs().saturating_mul(1000);
        let enabled = self.feature_flags.is_enabled(BEDROCK_THROTTLE_TELEMETRY_FLAG);
        let sources = if enabled {
            self.acp_workers.throttle_sources()
        } else {
            Vec::new()
        };
        let monitor = Arc::clone(&self.bedrock_throttle);
        let (retries, storming) = tokio::task::spawn_blocking(move || {
            if !enabled {
                monitor.reset();
                return (Vec::new(), false);
            }
            monitor.sync_runs(&sources);
            let retries = monitor.poll(now_ms);
            (retries, monitor.snapshot(now_ms).storm.is_some())
        })
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "bedrock throttle sweep task failed");
            (Vec::new(), *was_storming)
        });

        let mut live_changed = false;
        for (run_id, retry) in &retries {
            live_changed |= self
                .live_worker_states
                .set_bedrock_retry_status_for_run(run_id, retry.as_ref().map(|retry| retry.label()));
        }
        if !enabled {
            // Flag turned off (or never on): withdraw any retry text still shown.
            for state in self.live_worker_states.snapshot() {
                live_changed |= self
                    .live_worker_states
                    .set_bedrock_retry_status_for_run(&state.run_id, None);
            }
        }
        if live_changed {
            self.broadcast_live_worker_states().await;
        }
        if storming != *was_storming {
            *was_storming = storming;
            tracing::info!(storming, "bedrock throttling storm condition changed");
            self.broadcast_engine_health().await;
        }
    }

    pub fn spawn_bedrock_throttle_sweep(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let weak_state = Arc::downgrade(self);
        boss_event_bus::spawn_supervised("engine_bedrock_throttle_sweep", move || {
            let weak_state = weak_state.clone();
            async move {
                let mut was_storming = false;
                let mut interval = tokio::time::interval(SWEEP_INTERVAL);
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    interval.tick().await;
                    let Some(state) = weak_state.upgrade() else {
                        return;
                    };
                    state.sweep_bedrock_throttle(&mut was_storming).await;
                }
            }
        })
    }
}
