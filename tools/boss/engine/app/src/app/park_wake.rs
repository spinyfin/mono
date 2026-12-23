//! The engine side of dated parks: the wake scheduler's source, the kill
//! switch, and the workers a new dated park releases.
//!
//! The state and its transitions live in `boss_work_db::park_wake`; the
//! scheduler is `boss_timer_wheel::wake`.

use std::future::Future;
use std::pin::Pin;

use boss_feature_flags::PARK_UNTIL_WAKE_FLAG;
use boss_protocol::ParkWake;
use boss_timer_wheel::wake::{WakeSource, spawn_wake_loop, system_clock};

use super::*;

const DEADLINE_ID: &str = "park_wake";

struct ParkWakeSource(Arc<ServerState>);

impl ParkWakeSource {
    fn enabled(&self) -> bool {
        self.0.feature_flags.is_enabled(PARK_UNTIL_WAKE_FLAG)
    }
}

impl WakeSource for ParkWakeSource {
    fn next_due(&self) -> Option<i64> {
        if !self.enabled() {
            return None;
        }
        self.0.work_db.next_park_wake().unwrap_or_else(|err| {
            tracing::warn!(?err, "failed to read the next park wake");
            None
        })
    }

    fn fire_due(&self, now: i64) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            let server_state = &self.0;
            let woken = match server_state.work_db.wake_due_parks(now) {
                Ok(woken) => woken,
                Err(err) => {
                    tracing::warn!(?err, "failed to wake due parks");
                    return;
                }
            };
            for park in woken {
                server_state
                    .begin_unpark_reconcile(boss_protocol::LAST_STATUS_ACTOR_ENGINE, &park.work_item_id, park.report)
                    .await;
            }
            server_state.execution_coordinator.kick();
        })
    }
}

/// Start the wake scheduler. Wakes that came due while the engine was down
/// fire on its first pass.
pub(super) fn spawn(server_state: Arc<ServerState>, wheel: Arc<TimerWheel>) -> tokio::task::JoinHandle<()> {
    let bus = server_state.event_bus.clone();
    spawn_wake_loop(
        wheel,
        &bus,
        DEADLINE_ID,
        Arc::new(ParkWakeSource(server_state)),
        system_clock(),
    )
}

/// Refuse setting a wake time while the feature is switched off. Removing one
/// and starting early stay available.
pub(super) fn admit_wake(server_state: &ServerState, wake: Option<&ParkWake>) -> anyhow::Result<()> {
    anyhow::ensure!(
        !matches!(wake, Some(ParkWake::At(_))) || server_state.feature_flags.is_enabled(PARK_UNTIL_WAKE_FLAG),
        "parking until a date is turned off (feature flag `{PARK_UNTIL_WAKE_FLAG}`)"
    );
    Ok(())
}

/// Stop the workers of the executions a dated park cancelled, so the park
/// holds no slot.
pub(super) fn release_workers(server_state: &ServerState, execution_ids: Vec<String>) {
    for execution_id in execution_ids {
        server_state.wait_registry.forget(&execution_id);
        let active_runs = server_state
            .work_db
            .active_run_ids_for_execution(&execution_id)
            .unwrap_or_default();
        let handler = server_state.completion_handler.clone();
        boss_task_scope::spawn(async move {
            for run_id in active_runs {
                handler.force_release(&run_id).await;
            }
            // Keyed by the execution too, so a lease with no active run is
            // released.
            handler.force_release(&execution_id).await;
        });
    }
}

#[cfg(test)]
mod tests {
    use boss_engine_utils::epoch_time::now_epoch_secs;
    use boss_engine_utils::iso8601::format_epoch_iso8601;
    use boss_protocol::{CreateChoreInput, CreateProductInput, LAST_STATUS_ACTOR_HUMAN};
    use boss_work_db::WorkDbTestCreators as _;

    use super::*;

    #[tokio::test]
    async fn switched_off_refuses_new_dates_and_wakes_nothing() {
        let (server_state, _dir) = super::super::tests::test_server_state();
        let db = &server_state.work_db;
        let product = db
            .create_product(
                CreateProductInput::builder()
                    .name("Boss")
                    .repo_remote_url("git@github.com:spinyfin/mono.git")
                    .build(),
            )
            .unwrap();
        let chore = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(product.id)
                    .name("measure")
                    .autostart(false)
                    .build(),
            )
            .unwrap();
        let due = now_epoch_secs() + 86_400;
        let wake = ParkWake::At(format_epoch_iso8601(due));
        db.park_work_item_with_wake(&chore.id, true, None, Some(&wake), LAST_STATUS_ACTOR_HUMAN)
            .unwrap();
        let source = ParkWakeSource(server_state.clone());
        assert_eq!(source.next_due(), Some(due));

        server_state.feature_flags.set(PARK_UNTIL_WAKE_FLAG, false).unwrap();

        assert_eq!(source.next_due(), None);
        assert!(admit_wake(&server_state, Some(&wake)).is_err());
        admit_wake(&server_state, Some(&ParkWake::Clear)).unwrap();
        admit_wake(&server_state, None).unwrap();
    }
}
