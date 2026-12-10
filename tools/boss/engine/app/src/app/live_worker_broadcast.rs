//! One trailing-edge publisher for every live-worker board invalidation.

use std::sync::Mutex;
use std::time::Duration;

use super::republish_coalescer::{ReopenOnDrop, RepublishCoalescer};
use super::{FrontendEventEnvelope, ServerState, TOPIC_WORKER_LIVE_STATES};

/// Bound whole-board reads to four per second, including separate idle bursts.
pub(super) const LIVE_WORKER_BROADCAST_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Default)]
pub(super) struct LiveWorkerBroadcast {
    flight: RepublishCoalescer,
    next_build: Mutex<Option<tokio::time::Instant>>,
    #[cfg(test)]
    observations: Mutex<Vec<(tokio::time::Instant, u64)>>,
    #[cfg(test)]
    completion_gate: Mutex<Option<(tokio::sync::oneshot::Sender<()>, std::sync::mpsc::Receiver<()>)>>,
}

impl ServerState {
    /// Request a fresh board push and return without waiting for database reads.
    /// Requests during the cooldown merge into its build; requests during a
    /// build or publish require another pass, including the final update.
    pub async fn broadcast_live_worker_states(&self) {
        if !self.background.live_worker_broadcast.flight.request() {
            return;
        }
        let weak = self._self_weak.clone();
        let mut reopen = ReopenOnDrop::armed(weak.clone(), |s: &ServerState| {
            &s.background.live_worker_broadcast.flight
        });
        boss_work_db::db_diagnostics::spawn(async move {
            loop {
                let Some(state) = weak.upgrade() else { return };
                let broadcast = &state.background.live_worker_broadcast;
                let deadline = *broadcast.next_build.lock().unwrap();
                if let Some(deadline) = deadline {
                    tokio::time::sleep_until(deadline).await;
                }
                broadcast.flight.begin_pass();
                let builder = state.clone();
                let result = boss_work_db::db_diagnostics::spawn_blocking(move || {
                    // Stamp the actual start on the blocking pool, not when
                    // its job was queued. Pool contention cannot bunch builds.
                    let started = tokio::time::Instant::now();
                    *builder.background.live_worker_broadcast.next_build.lock().unwrap() =
                        Some(started + LIVE_WORKER_BROADCAST_INTERVAL);
                    #[cfg(not(test))]
                    {
                        builder.live_worker_board_snapshot()
                    }
                    #[cfg(test)]
                    {
                        let (snapshot, reads) =
                            boss_work_db::db_diagnostics::read_volume::measure(|| builder.live_worker_board_snapshot());
                        builder
                            .background
                            .live_worker_broadcast
                            .observations
                            .lock()
                            .unwrap()
                            .push((started, reads.statements));
                        let gate = builder
                            .background
                            .live_worker_broadcast
                            .completion_gate
                            .lock()
                            .unwrap()
                            .take();
                        if let Some((entered, resume)) = gate {
                            entered.send(()).unwrap();
                            resume.recv().unwrap();
                        }
                        snapshot
                    }
                })
                .await;
                match result {
                    Ok(snapshot) => {
                        state
                            .topic_broker
                            .publish(TOPIC_WORKER_LIVE_STATES, FrontendEventEnvelope::push(snapshot))
                            .await;
                    }
                    Err(error) => {
                        tracing::warn!(%error, "live-worker board build failed; retrying latest state");
                        broadcast.flight.request();
                    }
                }
                if !broadcast.flight.finish_pass() {
                    reopen.disarm();
                    return;
                }
            }
        });
    }
}

#[cfg(test)]
#[path = "live_worker_broadcast_tests.rs"]
mod tests;
