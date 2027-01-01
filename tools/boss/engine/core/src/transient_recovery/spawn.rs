//! Periodic sweep and event-driven spawn path for transient recovery.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use boss_event_bus::Event;

use crate::coordinator::ExecutionCoordinator;
use crate::dispatch_events::DispatchEventSink;
use crate::live_worker_state::LiveWorkerStateRegistry;
use crate::transient_error::RecoveryPolicy;
use crate::work::WorkDb;

use super::sweep_deadline;
use super::{CreditRecoveryThrottle, RecoveryContext, RecoveryWorkers, run_for_execution, run_one_pass};

/// Spawn a tokio task that runs [`run_one_pass`] forever at `interval`,
/// firing immediately on spawn. Between sweeps, `transient_error_idle` —
/// a subscription to the [`Event::TransientErrorIdle`] topic — reconciles
/// just the named execution immediately via [`run_for_execution`], so a
/// worker wedged on a transient API error gets nudged/resumed the moment
/// the hook-ingress path in `events_socket.rs` observes the trailing
/// error, instead of waiting for the next `interval` tick. The periodic
/// sweep remains the correctness backstop for any event the best-effort
/// bus drops or that predates this subscription (e.g. a worker that
/// stalled while the engine was offline).
#[derive(Clone)]
struct TransientErrorIdleEvent {
    execution_id: String,
}

pub fn spawn_loop(
    work_db: Arc<WorkDb>,
    live_states: Arc<LiveWorkerStateRegistry>,
    coordinator: Arc<ExecutionCoordinator>,
    dispatch_events: Arc<dyn DispatchEventSink>,
    workers: RecoveryWorkers,
    interval: Duration,
    mut transient_error_idle: boss_event_bus::Subscription,
) -> tokio::task::JoinHandle<()> {
    let policy = Arc::new(RecoveryPolicy::default());
    // Execution IDs that received a runtime nudge this engine session.
    // On the next sweep pass, if the error is still present, we skip
    // the nudge and fall through to orphan+respawn. Keyed by the
    // original execution ID (not the replacement), so stale entries
    // from completed/orphaned executions are harmless.
    let nudged_executions = Arc::new(tokio::sync::Mutex::new(HashSet::<String>::new()));
    let throttle = Arc::new(std::sync::Mutex::new(CreditRecoveryThrottle::default()));
    let control = crate::sweep_loop::register_named_callback(
        "transient_recovery",
        boss_engine_callback_registry::CallbackKind::Sweep,
        boss_engine_callback_registry::Schedule::fixed(interval),
        {
            let work_db = Arc::clone(&work_db);
            let live_states = Arc::clone(&live_states);
            let coordinator = Arc::clone(&coordinator);
            let dispatch_events = Arc::clone(&dispatch_events);
            let workers = workers.clone();
            let policy = Arc::clone(&policy);
            let nudged_executions = Arc::clone(&nudged_executions);
            let throttle = Arc::clone(&throttle);
            move || {
                let work_db = Arc::clone(&work_db);
                let live_states = Arc::clone(&live_states);
                let coordinator = Arc::clone(&coordinator);
                let dispatch_events = Arc::clone(&dispatch_events);
                let workers = workers.clone();
                let policy = Arc::clone(&policy);
                let nudged_executions = Arc::clone(&nudged_executions);
                let throttle = Arc::clone(&throttle);
                async move {
                    let now = boss_engine_utils::epoch_time::now_epoch_secs();
                    let mut nudged_executions = nudged_executions.lock().await;
                    let cx = RecoveryContext {
                        work_db: work_db.as_ref(),
                        live_states: live_states.as_ref(),
                        coordinator,
                        dispatch_events: dispatch_events.as_ref(),
                        policy: policy.as_ref(),
                        nudger: workers.nudger.as_ref(),
                        reaper: workers.reaper.as_ref(),
                        cube_client: workers.cube_client.as_ref(),
                        host_adapters: workers.host_adapters.as_ref(),
                        throttle: throttle.as_ref(),
                    };
                    let outcome = run_one_pass(&cx, &mut nudged_executions, now).await;
                    if outcome.has_activity() {
                        tracing::info!(
                            nudged = outcome.nudged,
                            resumed = outcome.resumed,
                            escalated = outcome.escalated,
                            "transient-recovery sweep: pass complete",
                        );
                    }
                    boss_engine_callback_registry::CallbackOutcome {
                        activity: outcome.has_activity(),
                        next_interval: None,
                        error: None,
                    }
                }
            }
        },
    );
    let event_adapter = boss_engine_callback_registry::current_registry().map(|registry| {
        let work_db = Arc::clone(&work_db);
        let live_states = Arc::clone(&live_states);
        let coordinator = Arc::clone(&coordinator);
        let dispatch_events = Arc::clone(&dispatch_events);
        let workers = workers.clone();
        let policy = Arc::clone(&policy);
        let nudged_executions = Arc::clone(&nudged_executions);
        let throttle = Arc::clone(&throttle);
        boss_engine_callback_registry::EventSubscriberAdapter::register(
            &registry,
            "transient_recovery_event",
            Some(TransientErrorIdleEvent {
                execution_id: "__boss_fixture_missing_execution__".to_owned(),
            }),
            move |event: TransientErrorIdleEvent| {
                let work_db = Arc::clone(&work_db);
                let live_states = Arc::clone(&live_states);
                let coordinator = Arc::clone(&coordinator);
                let dispatch_events = Arc::clone(&dispatch_events);
                let workers = workers.clone();
                let policy = Arc::clone(&policy);
                let nudged_executions = Arc::clone(&nudged_executions);
                let throttle = Arc::clone(&throttle);
                async move {
                    let now = boss_engine_utils::epoch_time::now_epoch_secs();
                    let mut nudged_executions = nudged_executions.lock().await;
                    let cx = RecoveryContext {
                        work_db: work_db.as_ref(),
                        live_states: live_states.as_ref(),
                        coordinator,
                        dispatch_events: dispatch_events.as_ref(),
                        policy: policy.as_ref(),
                        nudger: workers.nudger.as_ref(),
                        reaper: workers.reaper.as_ref(),
                        cube_client: workers.cube_client.as_ref(),
                        host_adapters: workers.host_adapters.as_ref(),
                        throttle: throttle.as_ref(),
                    };
                    let outcome = run_for_execution(&cx, &mut nudged_executions, now, &event.execution_id).await;
                    if outcome.has_activity() {
                        tracing::info!(
                            execution_id = event.execution_id,
                            nudged = outcome.nudged,
                            resumed = outcome.resumed,
                            escalated = outcome.escalated,
                            "transient-recovery: TransientErrorIdle event reconciled",
                        );
                    }
                }
            },
        )
    });
    if let Some(handle) = crate::sweep_loop::pending_if_fixture() {
        drop((control, event_adapter, transient_error_idle));
        return handle;
    }
    boss_task_scope::spawn(async move {
        let mut subscription_closed = false;
        loop {
            control
                .invoke_with(boss_engine_callback_registry::InvocationRequest::scheduled(), None)
                .await;

            // Wait for either the next full-sweep tick or a
            // TransientErrorIdle event naming one execution to reconcile
            // immediately. The event arm never resets the sweep timer —
            // a targeted reconcile is not a full pass.
            let deadline = tokio::time::Instant::now() + interval;
            'wait: loop {
                tokio::select! {
                    biased;
                    _ = sweep_deadline::wait(deadline, interval, workers.nudger.feature_enabled(
                        crate::feature_flags::TRANSIENT_RECOVERY_SWEEP_DEADLINE_FLAG,
                    )) => {
                        break 'wait;
                    }
                    event = transient_error_idle.recv(), if !subscription_closed => {
                        match event {
                            Some(Event::TransientErrorIdle { execution_id }) => {
                                if let Some(adapter) = &event_adapter {
                                    adapter.dispatch(TransientErrorIdleEvent { execution_id }).await;
                                } else {
                                    let now = boss_engine_utils::epoch_time::now_epoch_secs();
                                    let mut nudged_executions = nudged_executions.lock().await;
                                    let cx = RecoveryContext {
                                        work_db: work_db.as_ref(),
                                        live_states: live_states.as_ref(),
                                        coordinator: coordinator.clone(),
                                        dispatch_events: dispatch_events.as_ref(),
                                        policy: policy.as_ref(),
                                        nudger: workers.nudger.as_ref(),
                                        reaper: workers.reaper.as_ref(),
                                        cube_client: workers.cube_client.as_ref(),
                                        host_adapters: workers.host_adapters.as_ref(),
                                        throttle: throttle.as_ref(),
                                    };
                                    let outcome = run_for_execution(&cx, &mut nudged_executions, now, &execution_id).await;
                                    if outcome.has_activity() {
                                        tracing::info!(
                                            execution_id,
                                            nudged = outcome.nudged,
                                            resumed = outcome.resumed,
                                            escalated = outcome.escalated,
                                            "transient-recovery: TransientErrorIdle event reconciled",
                                        );
                                    }
                                }
                            }
                            Some(_) => {
                                tracing::warn!(
                                    "transient-recovery: transient_error_idle subscription received an \
                                     unexpected event kind (the subscribing filter should have excluded it)",
                                );
                            }
                            None => {
                                subscription_closed = true;
                                tracing::warn!(
                                    "transient-recovery: transient_error_idle subscription closed \
                                     (event bus dropped) — the periodic sweep remains the backstop",
                                );
                            }
                        }
                        // continue listening; an event reconcile is not a full sweep
                    }
                }
            }
        }
    })
}
