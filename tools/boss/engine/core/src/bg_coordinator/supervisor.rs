use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use anyhow::Result;
use boss_feature_flags::FeatureFlagsStore;
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

use super::{
    dispatcher::BgCoordinatorDispatcher,
    lifecycle::{Host, Session},
};
use crate::gatekeeper_timeout_sweep::GatekeeperTimeoutSweep;
use crate::work::GatekeeperSessionEndOutcome;

const POLL: Duration = Duration::from_secs(10);
/// First wait after a transient start failure, before jitter.
pub const START_RETRY_INITIAL: Duration = Duration::from_secs(30);
/// Cap on a single start-retry wait, before jitter (about 10 minutes).
pub const START_RETRY_MAX: Duration = Duration::from_secs(600);
// Seven days of coordinator_usage_slices, observed via boss cost rows on
// 2026-12-04: 81 measured hourly slices across six sessions; first-slice
// peaks 92,143..116,568, median overall 230,160, p95 365,353. 150k leaves
// 28% headroom above the largest first slice while bounding accumulated
// history below the interactive median. Background usage may be absent
// before its capture is enabled; the resolved-event/idle limit still applies.
pub const ROTATION_CONTEXT_TOKENS: u64 = 150_000;

pub fn should_rotate(idle: bool, peak_context: u64, resolved: u64, idle_for: Duration) -> bool {
    idle && (peak_context >= ROTATION_CONTEXT_TOKENS || (resolved >= 20 && idle_for >= Duration::from_secs(300)))
}

#[derive(bon::Builder)]
pub struct Supervisor {
    pub host: Host,
    pub feature_flags: Arc<FeatureFlagsStore>,
    pub publisher: Arc<dyn boss_execution_contracts::ExecutionPublisher>,
    pub design_docs: Arc<boss_engine_design_docs::DesignDocsService>,
    /// Optional wakeup signal fired when background coordinator settings change.
    pub wake: Option<Arc<tokio::sync::Notify>>,
    #[builder(default = POLL)]
    pub poll_interval: Duration,
    #[builder(default = Duration::from_secs(boss_protocol::GATEKEEPER_TIMEOUT_SWEEP_INTERVAL_SECS))]
    pub sweep_interval: Duration,
    #[builder(default = crate::work::GATEKEEPER_QUEUED_DEADLINE_SECS)]
    pub queued_deadline_secs: i64,
    #[builder(default = crate::work::GATEKEEPER_QUEUE_BOUND_SECS)]
    pub queue_bound_secs: i64,
    #[builder(default = crate::work::GATEKEEPER_EVALUATION_DEADLINE_SECS)]
    pub evaluation_deadline_secs: i64,
    #[builder(default = START_RETRY_INITIAL)]
    pub retry_initial: Duration,
    #[builder(default = START_RETRY_MAX)]
    pub retry_max: Duration,
    /// When set, backoff jitter uses this unit (`0.0..=1.0`) instead of a
    /// random draw so tests can drive the retry clock deterministically.
    pub retry_jitter_unit: Option<f64>,
    /// When set and true, the timeout sweep skips overdue promotion.
    pub pause_overdue_promotion: Option<Arc<AtomicBool>>,
}

#[derive(Clone)]
enum SupervisorInvocation {
    Startup,
    Poll,
    Cancel(String),
    Shutdown,
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct SupervisorState {
    session: Option<Session>,
    #[builder(default)]
    consecutive_failures: u32,
    #[builder(default = Instant::now())]
    retry_at: Instant,
    #[builder(default = Instant::now())]
    last_active: Instant,
    #[builder(default)]
    started: bool,
    #[builder(default)]
    demand: bool,
    flag_generation: Option<(u64, u64)>,
    #[builder(default)]
    stop_retrying: bool,
    cancelled_at: Option<Instant>,
}

/// Dropping/sending shutdown detaches the service but leaves tmux alive for
/// the next engine.
pub fn spawn_bg_coordinator_supervisor(supervisor: Supervisor) -> (watch::Sender<bool>, tokio::task::JoinHandle<()>) {
    use boss_engine_callback_loops as callbacks;
    let (shutdown, stop) = watch::channel(false);
    let available = Arc::new(AtomicBool::new(true));
    let probe = available.clone();
    let (cancel_tx, cancels) = mpsc::unbounded_channel();
    let sweep = Arc::new(
        GatekeeperTimeoutSweep::builder()
            .work_db(supervisor.host.db.clone())
            .feature_flags(supervisor.feature_flags.clone())
            .queued_deadline_secs(supervisor.queued_deadline_secs)
            .queue_bound_secs(supervisor.queue_bound_secs)
            .evaluation_deadline_secs(supervisor.evaluation_deadline_secs)
            .publisher(supervisor.publisher.clone())
            .is_available(Arc::new(move || probe.load(Ordering::Acquire)))
            .on_cancel(Arc::new(move |summary| {
                let _ = cancel_tx.send(summary.event_id.clone());
            }))
            .maybe_pause_overdue_promotion(supervisor.pause_overdue_promotion.clone())
            .build(),
    );
    let dispatcher = Arc::new(
        BgCoordinatorDispatcher::builder()
            .db(supervisor.host.db.clone())
            .observer(supervisor.host.observer.clone())
            .generations(supervisor.host.paths.generations.clone())
            .sweep(sweep.clone())
            .design_docs(supervisor.design_docs.clone())
            .feature_flags(supervisor.feature_flags.clone())
            .build(),
    );

    let state = Arc::new(tokio::sync::Mutex::new(SupervisorState::builder().build()));
    let supervisor = Arc::new(supervisor);
    let poll = supervisor.poll_interval;
    let wake = supervisor.wake.clone();
    let scheduler_sweep = sweep.clone();
    let sweep_interval = supervisor.sweep_interval;
    // Fixture mode parks spawn_custom before make_loop, so the timeout sweep
    // that production starts after Startup never registers. Register it
    // independently here; production still starts it after Startup below.
    if boss_engine_callback_loops::fixture_scheduling() {
        let sweep = scheduler_sweep.clone();
        boss_engine_callback_registry::with_registration_name("gatekeeper_timeout_sweep", || {
            crate::gatekeeper_timeout_sweep::spawn_loop_with_interval(sweep, sweep_interval)
        });
    }
    let mut scheduler = Some((stop, cancels));
    let handle = callbacks::spawn_custom(
        callbacks::Tokio,
        callbacks::RegistrationSpec::new(
            "background_coordinator_supervisor",
            callbacks::CallbackKind::Sweep,
            callbacks::Schedule::Adaptive {
                initial_delay: Duration::ZERO,
                cadence_poll_interval: poll,
            },
        ),
        SupervisorInvocation::Poll,
        move |request| {
            let supervisor = supervisor.clone();
            let sweep = sweep.clone();
            let dispatcher = dispatcher.clone();
            let available = available.clone();
            let state = state.clone();
            async move {
                let mut guard = state.lock().await;
                let state = &mut *guard;
                match request {
                    SupervisorInvocation::Startup => {
                        sweep
                            .run_startup_reconciliation(boss_engine_utils::epoch_time::now_epoch_secs())
                            .await;
                        return Duration::ZERO;
                    }
                    SupervisorInvocation::Shutdown => {
                        if let Some(session) = state.session.take() {
                            session.service.shutdown().await;
                        }
                        return Duration::ZERO;
                    }
                    SupervisorInvocation::Cancel(event) => {
                        if let Some(session) = &state.session {
                            match dispatcher.cancel(session, &event).await {
                                Ok(true) => {
                                    state.cancelled_at.get_or_insert(Instant::now());
                                }
                                Ok(false) => {}
                                Err(error) => {
                                    tracing::warn!(?error, "background timeout cancellation failed");
                                    state.cancelled_at = Some(Instant::now() - poll);
                                }
                            }
                        }
                        return Duration::ZERO;
                    }
                    SupervisorInvocation::Poll => {}
                }
                let (_, background_generation) =
                    supervisor.feature_flags.value_and_generation("background_coordinator");
                let (fleet_review, fleet_generation) = supervisor
                    .feature_flags
                    .value_and_generation(boss_feature_flags::FLEET_EPISODE_REVIEW_FLAG);
                let generation = (background_generation, fleet_generation);
                if state.flag_generation != Some(generation)
                    && let Err(error) = supervisor.host.db.set_fleet_episode_review(fleet_review)
                {
                    tracing::error!(?error, "failed to synchronize fleet review authority");
                }
                if !supervisor
                    .feature_flags
                    .is_enabled(boss_feature_flags::CI_STALL_DETECTION_FLAG)
                    && let Err(error) = supervisor.host.db.close_ci_fleet_episodes()
                {
                    tracing::error!(?error, "failed to close disabled CI episodes");
                }
                if state.flag_generation != Some(generation) {
                    // A disable/enable toggle retries immediately, so corrected
                    // configuration takes effect after a permanent error.
                    state.retry_at = Instant::now();
                    state.stop_retrying = false;
                    if state.session.is_none() {
                        state.started = false;
                    }
                    state.consecutive_failures = 0;
                }
                if !state.stop_retrying && Instant::now() >= state.retry_at {
                    let cancel_stalled = if let (Some(since), Some(live)) = (state.cancelled_at, &state.session) {
                        if live.service.is_idle().await.unwrap_or(false) {
                            state.cancelled_at = None;
                            false
                        } else {
                            since.elapsed() >= poll
                        }
                    } else {
                        false
                    };
                    let result = if cancel_stalled {
                        Err(anyhow::anyhow!("background turn did not finish after cancellation"))
                    } else {
                        supervisor
                            .pass(
                                &mut state.session,
                                &mut state.started,
                                &mut state.demand,
                                &mut state.last_active,
                                &mut state.cancelled_at,
                                &dispatcher,
                            )
                            .await
                    };
                    match result {
                        Ok(healthy) => {
                            available.store(true, Ordering::Release);
                            if let Err(error) = supervisor.host.db.set_bg_coordinator_available(true) {
                                tracing::error!(?error, "background ingress availability update failed");
                            }
                            supervisor.host.observer.health(None);
                            if healthy {
                                state.consecutive_failures = 0;
                            }
                        }
                        Err(error) => {
                            if let Some(live) = state.session.as_ref() {
                                match supervisor.host.db.requeue_evaluating_gatekeeper_events_for_session(
                                    &live.record.spawn_token,
                                    "background coordinator session ended",
                                ) {
                                    Ok(outcomes) => {
                                        let promoted: Vec<_> = outcomes
                                            .into_iter()
                                            .filter_map(|outcome| match outcome {
                                                GatekeeperSessionEndOutcome::Passthrough(summary) => Some(*summary),
                                                GatekeeperSessionEndOutcome::Requeued { .. } => None,
                                            })
                                            .collect();
                                        sweep.notify_promoted(&promoted).await;
                                    }
                                    Err(requeue_error) => {
                                        tracing::error!(
                                            ?requeue_error,
                                            "failed to requeue evaluating gatekeeper events after session end"
                                        );
                                    }
                                }
                            }
                            // Preserve requeued evaluations during a session restart.
                            // A failed replacement start still fails open immediately.
                            if state.session.is_none() {
                                available.store(false, Ordering::Release);
                                let _ = supervisor.host.db.set_bg_coordinator_available(false);
                            }
                            state.consecutive_failures = state.consecutive_failures.saturating_add(1);
                            let message = format!("{error:#}");
                            if is_permanent_start_error(&error) {
                                state.stop_retrying = true;
                                tracing::error!(
                                    attempt = state.consecutive_failures,
                                    error = %message,
                                    "background coordinator start failed permanently"
                                );
                                supervisor.host.observer.health(Some(unavailable_health_body(
                                    state.consecutive_failures,
                                    &message,
                                    None,
                                    true,
                                )));
                            } else {
                                let delay = supervisor.delay_after_failure(state.consecutive_failures);
                                state.retry_at = Instant::now() + delay;
                                tracing::warn!(
                                    attempt = state.consecutive_failures,
                                    error = %message,
                                    retry_in_secs = delay.as_secs(),
                                    "background coordinator start failed; retrying"
                                );
                                supervisor.host.observer.health(Some(unavailable_health_body(
                                    state.consecutive_failures,
                                    &message,
                                    Some(delay),
                                    false,
                                )));
                            }
                            if let Err(retire) = supervisor.host.retire(state.session.take()).await {
                                tracing::error!(?retire, "background coordinator teardown failed");
                            }
                            state.started = false;
                            state.cancelled_at = None;
                            if state.stop_retrying {
                                available.store(false, Ordering::Release);
                                let _ = supervisor.host.db.set_bg_coordinator_available(false);
                            }
                            sweep.run_pass(boss_engine_utils::epoch_time::now_epoch_secs()).await;
                        }
                    }
                }
                state.flag_generation = Some(generation);

                if state.retry_at > Instant::now() {
                    poll.min(state.retry_at.saturating_duration_since(Instant::now()))
                } else {
                    poll
                }
            }
        },
        move |callback| {
            let (mut stop, mut cancels) = scheduler.take().expect("background supervisor runs once");
            let sweep = scheduler_sweep.clone();
            let wake = wake.clone();
            async move {
                callback.invoke(SupervisorInvocation::Startup).await;
                let timeout_task = crate::gatekeeper_timeout_sweep::spawn_loop_with_interval(sweep, sweep_interval);
                loop {
                    let delay = callback.invoke(SupervisorInvocation::Poll).await;
                    tokio::select! {
                        _ = stop.changed() => break,
                        _ = async {
                            match &wake {
                                Some(notify) => notify.notified().await,
                                None => std::future::pending::<()>().await,
                            }
                        } => {}
                        Some(event) = cancels.recv() => { callback.invoke(SupervisorInvocation::Cancel(event)).await; }
                        _ = tokio::time::sleep(delay) => {}
                    }
                }
                timeout_task.abort();
                let _ = timeout_task.await;
                callback.invoke(SupervisorInvocation::Shutdown).await;
            }
        },
    );
    (shutdown, handle)
}

impl Supervisor {
    async fn pass(
        &self,
        session: &mut Option<Session>,
        started: &mut bool,
        demand: &mut bool,
        last_active: &mut Instant,
        cancelled_at: &mut Option<Instant>,
        dispatcher: &BgCoordinatorDispatcher,
    ) -> Result<bool> {
        if !*started {
            // Only adopt after full setup was durably acknowledged. Fresh
            // engines preflight without creating an agent or tmux session.
            *session = self.host.adopt().await?;
            if session.is_none() {
                self.host.preflight().await?;
            }
            *started = true;
        }
        let events = self.host.db.active_bg_coordinator_events()?;
        *demand |= !events.is_empty();
        let healthy = session.is_some();
        let mut checked = false;
        // Retire a running or adopted session whose (model, effort) no longer
        // matches desired settings BEFORE `dispatcher.drain` can assign a
        // queued event to the stale generation — strictly at an idle boundary.
        if let Some(live) = session.as_ref() {
            self.host.check(live).await?;
            checked = true;
            if !self.host.session_matches_desired_config(&live.record) {
                let has_evaluating = events
                    .iter()
                    .any(|event| event.state == boss_protocol::GatekeeperEventState::Evaluating);
                let service_idle = live.service.is_idle().await?;
                if !has_evaluating && service_idle {
                    tracing::info!(
                        running_model = %live.record.model,
                        running_effort = ?live.record.effort,
                        desired_model = %self.host.desired_model(),
                        desired_effort = %self.host.desired_effort(),
                        "background coordinator settings changed; retiring idle session"
                    );
                    self.host.retire(session.take()).await?;
                    *demand = !events.is_empty();
                    checked = false;
                }
            }
        }
        if session.is_none() && *demand {
            *session = Some(self.host.launch().await?);
            *last_active = Instant::now();
            checked = false;
        }
        if let Some(live) = session.as_ref() {
            if !checked {
                self.host.check(live).await?;
            }
            // When the live session's (model, effort) differs from desired settings,
            // only reconcile existing Evaluating events; do not claim new Queued
            // events onto the stale generation. Once idle, retire below, launch the
            // replacement, and claim from there.
            let cancelled = if self.host.session_matches_desired_config(&live.record) {
                dispatcher.drain(live).await?
            } else {
                dispatcher.drain_reconcile_only(live).await?
            };
            if cancelled {
                cancelled_at.get_or_insert(Instant::now());
            }
            let current_events = self.host.db.active_bg_coordinator_events()?;
            let service_idle = live.service.is_idle().await?;
            let has_evaluating = current_events
                .iter()
                .any(|event| event.state == boss_protocol::GatekeeperEventState::Evaluating);
            let idle = service_idle && current_events.is_empty();
            if !idle {
                *last_active = Instant::now();
            }
            let config_mismatch_idle =
                !self.host.session_matches_desired_config(&live.record) && !has_evaluating && service_idle;
            let peak_context = self
                .host
                .db
                .bg_coordinator_peak_context(&live.record.spawn_token)?
                .max(live.service.peak_context_tokens().await?);
            if config_mismatch_idle {
                tracing::info!(
                    running_model = %live.record.model,
                    running_effort = ?live.record.effort,
                    desired_model = %self.host.desired_model(),
                    desired_effort = %self.host.desired_effort(),
                    "background coordinator settings changed; retiring newly idle session"
                );
                self.host.retire(session.take()).await?;
                *demand = !current_events.is_empty();
                if *demand {
                    *session = Some(self.host.launch().await?);
                    *last_active = Instant::now();
                    if let Some(replacement) = session.as_ref()
                        && self.host.session_matches_desired_config(&replacement.record)
                        && dispatcher.drain(replacement).await?
                    {
                        cancelled_at.get_or_insert(Instant::now());
                    }
                }
            } else if should_rotate(
                idle,
                peak_context,
                self.host.db.bg_coordinator_finished_count(&live.record.spawn_token)?,
                last_active.elapsed(),
            ) {
                self.host.retire(session.take()).await?;
                // Stay lazy after rotation; the next event starts a generation.
                *demand = false;
            }
        }
        Ok(healthy)
    }

    fn delay_after_failure(&self, consecutive_failures: u32) -> Duration {
        start_retry_delay(
            consecutive_failures,
            self.retry_initial,
            self.retry_max,
            self.retry_jitter_unit,
        )
    }
}

/// Wait after `consecutive_failures` transient start failures. `None` jitter
/// unit draws randomly; tests pass a fixed unit so the clock is deterministic.
pub fn start_retry_delay(
    consecutive_failures: u32,
    initial: Duration,
    max: Duration,
    jitter_unit: Option<f64>,
) -> Duration {
    let doublings = consecutive_failures.saturating_sub(1);
    let base = boss_backoff::exponential_delay(initial, max, doublings);
    match jitter_unit {
        Some(unit) => boss_backoff::jitter_at(base, 0.75, 1.25, unit),
        None => boss_backoff::jitter(base, 0.75, 1.25),
    }
}

/// Unambiguous missing-binary / invalid-config errors. Timeouts and other
/// spawn failures keep retrying even when the message mentions preflight.
pub fn is_permanent_start_error(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<crate::coordinator_tmux::chat_backend::PreflightConfigurationError>()
        .is_some()
}

pub fn unavailable_health_body(attempt: u32, error: &str, retry_in: Option<Duration>, permanent: bool) -> String {
    let last = format!("Last error: {error}");
    if permanent {
        return format!(
            "Worker questions pass directly to you while recovery is unavailable. \
             Attempt {attempt} failed with a configuration error that waiting will not fix. \
             Fix the error below, then disable and re-enable the background coordinator to retry. {last}"
        );
    }
    match retry_in {
        Some(delay) => {
            format!(
                "Worker questions pass directly to you while recovery is unavailable. \
                 Attempt {attempt} failed; next retry in {} ({}). {last}",
                format_delay(delay),
                boss_engine_utils::format_local::format_local_epoch(
                    boss_engine_utils::epoch_time::now_epoch_secs().saturating_add(delay.as_secs() as i64)
                )
            )
        }
        None => format!(
            "Worker questions pass directly to you while recovery is unavailable. \
             Attempt {attempt} failed; retrying. {last}"
        ),
    }
}

fn format_delay(delay: Duration) -> String {
    let secs = delay.as_secs();
    match (secs / 60, secs % 60) {
        (0, s) => format!("{s}s"),
        (m, 0) => format!("{m}m"),
        (m, s) => format!("{m}m {s}s"),
    }
}

#[cfg(test)]
mod retry_tests {
    use super::*;

    struct UnavailablePreflight;
    #[async_trait::async_trait]
    impl crate::coordinator_tmux::chat_backend::ChatPreflightProbe for UnavailablePreflight {
        async fn check(
            &self,
            _: Option<&[String]>,
        ) -> Result<crate::coordinator_tmux::chat_backend::ChatPreflightResult> {
            Err(crate::coordinator_tmux::chat_backend::PreflightConfigurationError("fixture unavailable".into()).into())
        }
    }

    struct NoSessionTmux;
    #[async_trait::async_trait]
    impl boss_tmux::CommandRunner for NoSessionTmux {
        async fn run(
            &self,
            _: &std::path::Path,
            args: &[std::ffi::OsString],
            _: Option<&std::path::Path>,
        ) -> std::io::Result<boss_tmux::CommandOutput> {
            assert_eq!(args[2], "show-environment");
            Ok(boss_tmux::CommandOutput {
                success: false,
                code: Some(1),
                stdout: String::new(),
                stderr: "can't find session: boss-bg-coordinator".into(),
            })
        }
    }

    #[derive(Default)]
    struct HealthObserver(std::sync::Mutex<Option<String>>);
    impl crate::bg_coordinator::BgCoordinatorObserver for HealthObserver {
        fn trust_root(&self, _: Option<libc::pid_t>) {}
        fn bind(&self, _: Option<boss_work_db::gatekeeper_guard::GatekeeperBinding>) {}
        fn unbind(&self, _: &str) {}
        fn health(&self, failure: Option<String>) {
            *self.0.lock().unwrap() = failure;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn fixture_supervisor_attributes_failure_recovery_without_starting_retry_timers() {
        use crate::coordinator_tmux::chat_backend::ChatLaunchContext;
        use boss_engine_callback_registry::{CallbackRegistry, FixtureDriver, StatementCoverage};
        let (dir, db) = crate::test_support::open_db_arc();
        let observer = Arc::new(HealthObserver::default());
        let flags = Arc::new(FeatureFlagsStore::new(dir.path().join("flags.toml")));
        flags.set("background_coordinator", true).unwrap();
        let host = Host::builder()
            .db(db.clone())
            .tmux(
                boss_tmux::Tmux::with_runner_and_socket(
                    "/fake/tmux",
                    Arc::new(NoSessionTmux),
                    dir.path().join("tmux.sock"),
                )
                .unwrap(),
            )
            .paths(crate::bg_coordinator::environment::Paths::under(dir.path()))
            .engine_socket(dir.path().join("engine.sock"))
            .observer(observer.clone())
            .feature_flags(flags.clone())
            .chat(
                ChatLaunchContext::builder()
                    .preflight_override(Arc::new(UnavailablePreflight))
                    .build(),
            )
            .build();
        let registry = CallbackRegistry::for_fixtures();
        let (_stop, task) = registry.sync_scope(|| {
            spawn_bg_coordinator_supervisor(
                Supervisor::builder()
                    .host(host)
                    .feature_flags(flags)
                    .publisher(Arc::new(crate::test_support::RecordingPublisher::default()))
                    .design_docs(Arc::new(boss_engine_design_docs::DesignDocsService::new(
                        dir.path().join("docs"),
                    )))
                    .build(),
            )
        });
        let coverage = Arc::new(StatementCoverage::new());
        let driver = FixtureDriver::new(registry.clone(), coverage.clone());
        let start = Instant::now();
        let timeout = registry
            .find_by_name("gatekeeper_timeout_sweep")
            .pop()
            .expect("timeout sweep must register independently of the parked scheduler");
        for registration in registry.registrations() {
            driver.invoke(registration.id()).await.unwrap();
            assert!(coverage.statement_count(registration.id()) > 0);
        }
        let product = crate::test_support::create_product(&db);
        let chore = crate::test_support::create_active_chore(&db, &product, "Overdue");
        let exec = crate::test_support::create_execution_started_now(&db, &chore);
        db.enqueue_gatekeeper_live_signal(&exec, boss_protocol::GatekeeperTriggerKind::LiveBlocked, "{}")
            .unwrap();
        let overdue = boss_engine_utils::epoch_time::now_epoch_secs() - 10_000;
        db.connect()
            .unwrap()
            .execute("UPDATE gatekeeper_events SET created_at = ?1", [overdue.to_string()])
            .unwrap();
        driver.invoke(timeout.id()).await.unwrap();
        let events = db.list_gatekeeper_events_for_item(&chore).unwrap();
        assert!(
            events
                .iter()
                .any(|event| event.state == boss_protocol::GatekeeperEventState::Passthrough),
            "timeout sweep must fail-open the overdue event: {events:?}"
        );
        assert!(coverage.statement_count(timeout.id()) > 0);
        assert_eq!(Instant::now(), start);
        assert!(
            observer
                .0
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .contains("fixture unavailable")
        );
        task.abort();
    }

    #[test]
    fn start_retry_delay_doubles_then_caps_before_jitter() {
        let unit = Some(0.0);
        assert_eq!(
            start_retry_delay(1, START_RETRY_INITIAL, START_RETRY_MAX, unit),
            Duration::from_millis(22_500)
        );
        assert_eq!(
            start_retry_delay(2, START_RETRY_INITIAL, START_RETRY_MAX, unit),
            Duration::from_secs(45)
        );
        assert_eq!(
            start_retry_delay(6, START_RETRY_INITIAL, START_RETRY_MAX, unit),
            Duration::from_secs(450)
        );
        assert_eq!(
            start_retry_delay(7, START_RETRY_INITIAL, START_RETRY_MAX, unit),
            Duration::from_secs(450),
            "capped 10m * 0.75 jitter"
        );
    }

    #[test]
    fn timeouts_keep_retrying_and_missing_binaries_do_not() {
        for message in [
            "ACP session/new: timed out waiting for ACP response",
            "ACP session/new: model was not found",
            "health check: response is empty",
            "chat backend preflight failed: `claude --version` exited with 1: config is empty",
        ] {
            assert!(!is_permanent_start_error(&anyhow::anyhow!(message)));
        }
        let error = anyhow::Error::new(crate::coordinator_tmux::chat_backend::PreflightConfigurationError(
            "bundled ACP adapter was not found".into(),
        ))
        .context("launch");
        assert!(is_permanent_start_error(&error));
    }

    #[test]
    fn health_banner_names_the_attempt_and_next_retry() {
        let body = unavailable_health_body(
            5,
            "ACP session/new: timed out waiting for ACP response",
            Some(Duration::from_secs(30)),
            false,
        );
        assert!(body.contains("Attempt 5 failed"));
        assert!(body.contains("next retry in 30s"));
        let deadline = body.split('(').nth(1).unwrap().split(')').next().unwrap();
        assert!(chrono::DateTime::parse_from_rfc3339(deadline).is_ok());
        assert!(body.contains("timed out waiting for ACP response"));
        let permanent = unavailable_health_body(1, "bundled ACP adapter was not found", None, true);
        assert!(permanent.contains("waiting will not fix"));
        assert!(!permanent.contains("next retry"));
        assert!(permanent.contains("bundled ACP adapter was not found"));
    }
}
