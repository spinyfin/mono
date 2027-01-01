//! Inline serve-boundary timers extracted from `server.rs`.
//!
//! Each timer is registered in the engine callback catalog so the fixture
//! driver can invoke the real production body without waiting for its cadence.

use super::*;
use boss_engine_callback_registry::{
    CallbackFn, CallbackKind, CallbackOutcome, FixtureControl, InvocationRequest, RegistrationSpec, Schedule,
    current_registry,
};
use std::sync::Arc;
use std::time::Duration;

fn register_fixed<F, Fut>(name: &'static str, interval: Duration, initial_delay: Duration, pass: F) -> FixtureControl
where
    F: FnMut() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = CallbackOutcome> + Send + 'static,
{
    let pass = Arc::new(tokio::sync::Mutex::new(pass));
    let callback: Arc<CallbackFn> = Arc::new(move |_request: InvocationRequest| {
        let pass = Arc::clone(&pass);
        Box::pin(async move {
            let mut pass = pass.lock().await;
            pass().await
        })
    });
    let spec = RegistrationSpec::new(
        name,
        CallbackKind::Sweep,
        Schedule::Fixed {
            interval,
            initial_delay,
        },
    );
    if let Some(registry) = current_registry() {
        registry.register_callback(spec, callback).fixture_control()
    } else {
        FixtureControl::standalone(spec, callback)
    }
}

fn fixture_scheduling() -> bool {
    current_registry()
        .is_some_and(|registry| registry.scheduling_mode() == boss_engine_callback_registry::SchedulingMode::Fixture)
}

fn spawn_timer(control: FixtureControl, interval: Duration, initial_delay: Duration, skip_timer: bool) {
    if skip_timer || fixture_scheduling() {
        drop(control);
        return;
    }
    boss_task_scope::spawn(async move {
        if initial_delay.is_zero() {
            let mut ticker = tokio::time::interval(interval);
            loop {
                ticker.tick().await;
                control.invoke_with(InvocationRequest::scheduled(), None).await;
            }
        } else {
            tokio::time::sleep(initial_delay).await;
            loop {
                control.invoke_with(InvocationRequest::scheduled(), None).await;
                tokio::time::sleep(interval).await;
            }
        }
    });
}

/// Periodic CLI-admission probe. Always registered; the production timer is
/// skipped when isolated-engine tests set `skip_cli_admission_probes`.
pub(super) fn spawn_cli_admission_probe(server_state: &Arc<ServerState>, skip_timer: bool) {
    let interval = Duration::from_secs(60);
    let state = Arc::clone(server_state);
    let control = register_fixed("cli_admission_probe", interval, interval, move || {
        let state = Arc::clone(&state);
        async move {
            super::super::conditions::observe_cli_admission(&state).await;
            CallbackOutcome::completed()
        }
    });
    spawn_timer(control, interval, interval, skip_timer);
}

/// Fleet-condition episode snapshot. The production loop uses a tokio interval
/// whose first tick is immediate, matching the previous serve-site loop.
pub(super) fn spawn_fleet_episode_sweep(server_state: &Arc<ServerState>) -> tokio::task::JoinHandle<()> {
    let interval = Duration::from_secs(15);
    let fleet_state = Arc::downgrade(server_state);
    let control = register_fixed("fleet_episode_sweep", interval, Duration::ZERO, move || {
        let fleet_state = fleet_state.clone();
        async move {
            let Some(state) = fleet_state.upgrade() else {
                return CallbackOutcome::completed();
            };
            if let Err(error) = super::super::conditions::record_fleet_episodes(&state) {
                tracing::warn!(?error, "fleet episode sweep failed");
                return CallbackOutcome::failed(format!("{error:#}"));
            }
            CallbackOutcome::completed()
        }
    });
    if fixture_scheduling() {
        drop(control);
        return tokio::spawn(std::future::pending());
    }
    let fleet_state = Arc::downgrade(server_state);
    boss_event_bus::spawn_supervised("fleet_condition_episodes", move || {
        let fleet_state = fleet_state.clone();
        let control = control.clone();
        async move {
            let mut interval = tokio::time::interval(Duration::from_secs(15));
            loop {
                interval.tick().await;
                if fleet_state.upgrade().is_none() {
                    break;
                }
                control.invoke_with(InvocationRequest::scheduled(), None).await;
            }
        }
    })
}

/// Stalled-spawn, stale-activity, and worker-liveness honesty timer.
pub(super) fn spawn_stalled_spawn_and_activity_sweep(server_state: &Arc<ServerState>) {
    let interval = Duration::from_secs(10);
    let live_worker_states = server_state.live_worker_states.clone();
    let server_clone = Arc::clone(server_state);
    let control = register_fixed("stalled_spawn_and_activity", interval, Duration::ZERO, move || {
        let live_worker_states = live_worker_states.clone();
        let server_clone = Arc::clone(&server_clone);
        async move {
            let now = boss_engine_utils::epoch_time::now_epoch_secs();
            let stalled = live_worker_states
                .mark_stalled_spawns(now, boss_engine_live_worker_state::STALLED_SPAWN_THRESHOLD_SECS);
            if !stalled.is_empty() {
                tracing::info!(
                    slots = ?stalled,
                    "stalled-spawn sweep: transitioned slots out of Spawning \
                     (WaitingForInput for a capability-backed directory-trust stall; \
                      Idle for a capability-less driver with driver-originated evidence)",
                );
                boss_engine_runtime::awaiting_input_status::mirror_stalled_spawn_waits(
                    &live_worker_states,
                    &server_clone.work_db,
                    &server_clone.publisher,
                    &stalled,
                )
                .await;
            }
            let downgraded = live_worker_states
                .downgrade_stale_activity(now, boss_engine_live_worker_state::STALE_ACTIVITY_DOWNGRADE_SECS);
            if !downgraded.is_empty() {
                tracing::info!(
                    slots = ?downgraded,
                    "stale-activity sweep: downgraded slots from Spawning to Idle \
                     (last_event_at aged out — events stream silent after at least one hook)",
                );
            }
            let liveness_changed = match server_clone.refresh_worker_liveness().await {
                Ok(changed) => changed,
                Err(error) => {
                    tracing::warn!(%error, "worker liveness sweep did not complete");
                    false
                }
            };
            if !stalled.is_empty() || !downgraded.is_empty() || liveness_changed {
                server_clone.broadcast_live_worker_states().await;
            }
            CallbackOutcome::completed()
        }
    });
    spawn_timer(control, interval, Duration::ZERO, false);
}

/// Engine→app outbound queue-depth logger. Emits only when the queue is
/// backed up; it does not touch SQL.
pub(super) fn spawn_engine_app_queue_logger(server_state: &Arc<ServerState>) {
    let interval = Duration::from_secs(15);
    let server_clone = Arc::clone(server_state);
    let control = register_fixed("engine_app_queue_logger", interval, Duration::ZERO, move || {
        let server_clone = Arc::clone(&server_clone);
        async move {
            const LOG_DEPTH_THRESHOLD: usize = 32;
            if let Some(stats) = server_clone.app_session_queue_stats().await
                && (stats.slow || stats.closed || stats.depth >= LOG_DEPTH_THRESHOLD)
            {
                tracing::warn!(
                    queue_depth = stats.depth,
                    priority_depth = stats.priority_depth,
                    oldest_age_ms = stats.oldest_age_ms,
                    slow = stats.slow,
                    closed = stats.closed,
                    "engine→app outbound queue backed up (periodic sample)",
                );
            }
            CallbackOutcome::completed()
        }
    });
    spawn_timer(control, interval, Duration::ZERO, false);
}

/// Signal that every production callback is in the catalog. Fixture drivers
/// wait on this instead of polling for selected names.
pub(super) fn mark_catalog_complete() {
    if let Some(registry) = current_registry() {
        registry.mark_catalog_complete();
    }
}

/// Register the worker-event fan-out so production and fixtures share one
/// invokable subscriber rather than a second hand-maintained list.
pub(super) fn register_worker_event_fanout(server_state: &Arc<ServerState>) {
    let Some(registry) = current_registry() else {
        return;
    };
    let state = Arc::clone(server_state);
    let _adapter = boss_engine_callback_registry::register_event_subscriber(
        &registry,
        "worker_event_fanout",
        Some(fixture_hook_event()),
        move |event| {
            let state = Arc::clone(&state);
            async move {
                super::super::worker_events::dispatch_staged_worker_event_fanout_body(&state, &event).await;
            }
        },
    );
}

fn fixture_hook_event() -> boss_engine_runtime::events_socket::IncomingHookEvent {
    boss_engine_runtime::events_socket::IncomingHookEvent::resolve(
        &boss_engine_driver::ClaudeDriver,
        boss_protocol::WorkerEvent::SessionStart {
            session_id: "__boss_fixture_missing_session__".to_owned(),
            source: boss_protocol::SessionStartSource::Startup,
            model: None,
        },
        Some("__boss_fixture_missing_run__".to_owned()),
        None,
        None,
    )
}
