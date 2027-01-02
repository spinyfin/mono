//! Engine caller for paired host-clock sampling and durable persistence.
//!
//! Wires [`boss_host_suspension`] into the engine lifecycle:
//!
//! - Takes an initial sample at engine start and logs the resolved host/boot
//!   identity, clock pair, units, and read-bracket uncertainty.
//! - Polls periodically through `boss_task_scope::spawn` so shutdown cancels
//!   and drains the loop cleanly. Awake ticks log at `debug`; brackets with
//!   measured host suspension (`>= 1 s` by default) log at `info`; clock
//!   discontinuities and error transitions log at `warn`.
//! - Takes one final sample on orderly shutdown so the final bracket is
//!   evaluated and summarized before exit.
//! - When a [`WorkDb`] is supplied, persists sessions, samples, suspension
//!   brackets, and engine-availability bounds. Persist failures log and
//!   leave diagnostic sampling running. The ledger never fabricates crash
//!   or sleep edges that were not observed.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::work::{
    BeginEngineHostSessionOutcome, HostClockSampleTrigger, OpenEngineHostSession, PersistHostTimingStep,
    RecordOrderlyEngineShutdown, WorkDb,
};
use boss_engine_callback_loops as callbacks;
use boss_event_bus::{Event, EventBus, EventKind, TopicFilter};
use boss_host_suspension::{
    BracketConfig, BracketOutcome, ClockError, HostClock, HostClockSample, HostClockSampler, SampleStep,
    SamplerAvailability, SamplerDiagnostics, evaluate_bracket, platform_clock,
};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

/// Optional environment override for the diagnostic sampling interval in
/// seconds (clamped to `1..=3600`). Useful for isolated acceptance runs.
pub const INTERVAL_ENV: &str = "BOSS_HOST_TIMING_INTERVAL_SECONDS";
pub const DEFAULT_SAMPLE_INTERVAL_SECONDS: u64 = 15;
pub const MIN_SAMPLE_INTERVAL_SECONDS: u64 = 1;
pub const MAX_SAMPLE_INTERVAL_SECONDS: u64 = 3600;
/// Minimum measured suspension inside a bracket (ms) that promotes a periodic
/// sample log from `debug` to `info`.
pub const DEFAULT_SUSPENSION_INFO_THRESHOLD_MS: u64 = 1_000;

/// Configuration for the engine's diagnostic host-timing sampler.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostTimingConfig {
    pub interval: Duration,
    pub bracket: BracketConfig,
    pub suspension_info_threshold_ms: u64,
}

impl Default for HostTimingConfig {
    fn default() -> Self {
        Self {
            interval: Duration::from_secs(DEFAULT_SAMPLE_INTERVAL_SECONDS),
            bracket: BracketConfig::default(),
            suspension_info_threshold_ms: DEFAULT_SUSPENSION_INFO_THRESHOLD_MS,
        }
    }
}

impl HostTimingConfig {
    /// Load configuration using the optional [`INTERVAL_ENV`] override.
    pub fn from_env() -> Self {
        let seconds = boss_engine_utils::env_parse::env_parsed_or(INTERVAL_ENV, DEFAULT_SAMPLE_INTERVAL_SECONDS)
            .clamp(MIN_SAMPLE_INTERVAL_SECONDS, MAX_SAMPLE_INTERVAL_SECONDS);
        Self {
            interval: Duration::from_secs(seconds),
            ..Self::default()
        }
    }
}

struct HostTimingStore {
    work_db: Arc<WorkDb>,
    session_id: Option<String>,
    last_sample_id: Option<String>,
    last_persisted_sample: Option<HostClockSample>,
}

struct HostTimingRuntime {
    sampler: HostClockSampler,
    store: Option<HostTimingStore>,
    first_sample: Option<HostClockSample>,
}

struct HostTimingShutdown {
    started: AtomicBool,
    recorded: AtomicBool,
    notify: Notify,
}

struct HostTimingState {
    runtime: Mutex<HostTimingRuntime>,
    config: HostTimingConfig,
    shutdown: HostTimingShutdown,
    error_logged: AtomicBool,
}

struct MonitorHandles {
    periodic: Option<JoinHandle<()>>,
    events: Option<JoinHandle<()>>,
}

impl HostTimingState {
    fn poll_once(&self, trigger: &'static str) -> Result<SampleStep, ClockError> {
        self.poll_once_for(trigger, None)
    }

    fn poll_once_for(&self, trigger: &'static str, execution_id: Option<&str>) -> Result<SampleStep, ClockError> {
        let mut rt = self.runtime.lock().expect("host_timing runtime mutex poisoned");
        if self.shutdown.recorded.load(Ordering::Acquire) {
            // Once shutdown has started, do not advance the sampler or persist
            // additional periodic/event samples into the closing session.
            return Err(ClockError::SyscallFailed {
                call: "host_timing_shutdown",
                errno: None,
                detail: "monitor shutdown already recorded".to_owned(),
            });
        }
        self.poll_and_persist_locked(&mut rt, trigger, execution_id)
    }

    fn poll_and_persist_locked(
        &self,
        rt: &mut HostTimingRuntime,
        trigger: &'static str,
        execution_id: Option<&str>,
    ) -> Result<SampleStep, ClockError> {
        let step = rt.sampler.poll();
        let diag = rt.sampler.diagnostics();
        self.log_step(trigger, &step, &diag);

        if let Ok(step_ref) = &step {
            let sample = step_sample(step_ref).clone();
            if rt.first_sample.is_none() {
                rt.first_sample = Some(sample.clone());
            }
            let needs_session = rt.store.as_ref().is_some_and(|store| store.session_id.is_none());
            if needs_session {
                let startup_anchor = rt.first_sample.clone().unwrap_or_else(|| sample.clone());
                let live_ids = self.begin_stored_session_locked(rt, &startup_anchor);
                if rt.store.as_ref().is_some_and(|store| store.session_id.is_some()) {
                    if !same_clock_reading(&startup_anchor, &sample) {
                        // Persist the later reading without a bracket so the
                        // unobserved gap between first_sample and this retry
                        // stays explicitly unbracketed.
                        self.persist_sample_locked(rt, trigger, execution_id, &sample, false);
                    }
                    self.recover_live_executions_locked(rt, execution_id, live_ids);
                    self.reconcile_missing_execution_starts_locked(rt);
                }
                return step;
            }
            self.persist_sample_locked(rt, trigger, execution_id, &sample, true);
            if trigger == "periodic" {
                self.reconcile_missing_execution_starts_locked(rt);
            }
        }
        step
    }

    fn log_step(&self, trigger: &'static str, step: &Result<SampleStep, ClockError>, diag: &SamplerDiagnostics) {
        match step {
            Ok(SampleStep::Initial(sample)) => {
                self.error_logged.store(false, Ordering::Release);
                tracing::info!(
                    trigger,
                    host_id = %sample.identity.host_id,
                    boot_id = %sample.identity.boot_id,
                    machine_id = ?sample.identity.machine_id,
                    clock_pair = sample.clock_pair.as_str(),
                    continuous_clock = sample.clock_pair.continuous_clock_name(),
                    awake_clock = sample.clock_pair.awake_clock_name(),
                    units = sample.units.as_str(),
                    wall_unix_ms = sample.wall_unix_ms,
                    continuous_ns = sample.continuous_ns,
                    awake_ns = sample.awake_ns,
                    suspended_since_boot_ms = sample.suspended_since_boot_ns().map(|ns| ns / 1_000_000),
                    read_uncertainty_ns = sample.read_uncertainty_ns,
                    interval_seconds = self.config.interval.as_secs(),
                    "host_timing: diagnostic sampler initialized",
                );
            }
            Ok(SampleStep::Transition { sample, outcome }) => {
                self.error_logged.store(false, Ordering::Release);
                log_transition(trigger, sample, outcome, diag, self.config.suspension_info_threshold_ms);
            }
            Err(ClockError::UnsupportedPlatform { os }) => {
                if !self.error_logged.swap(true, Ordering::AcqRel) {
                    tracing::warn!(
                        trigger,
                        os,
                        "host_timing: platform clock pair unsupported; host timing coverage unavailable",
                    );
                }
            }
            Err(err) => {
                if !self.error_logged.swap(true, Ordering::AcqRel) {
                    tracing::warn!(
                        trigger,
                        %err,
                        consecutive_errors = diag.consecutive_errors,
                        "host_timing: clock sample failed; continuing diagnostic sampling",
                    );
                }
            }
        }
    }

    fn persist_sample_locked(
        &self,
        rt: &mut HostTimingRuntime,
        trigger: &'static str,
        execution_id: Option<&str>,
        sample: &HostClockSample,
        with_durable_bracket: bool,
    ) {
        let Some(store) = rt.store.as_mut() else {
            return;
        };
        let Some(session_id) = store.session_id.clone() else {
            return;
        };
        let (start_sample_id, outcome) = if with_durable_bracket {
            let outcome = store
                .last_persisted_sample
                .as_ref()
                .map(|prev| evaluate_bracket(prev, sample, &self.config.bracket));
            (store.last_sample_id.clone(), outcome)
        } else {
            (None, None)
        };
        let result = store.work_db.persist_host_timing_step(
            PersistHostTimingStep::builder()
                .session_id(session_id)
                .sample(sample.clone())
                .trigger(persist_trigger(trigger))
                .maybe_execution_id(execution_id.map(str::to_owned))
                .maybe_start_sample_id(start_sample_id)
                .maybe_outcome(outcome)
                .build(),
        );
        match result {
            Ok(persisted) => {
                store.last_sample_id = Some(persisted.sample_id);
                store.last_persisted_sample = Some(sample.clone());
            }
            Err(err) => {
                tracing::warn!(
                    trigger,
                    execution_id,
                    %err,
                    "host_timing: failed to persist sample; continuing diagnostic sampling",
                );
            }
        }
    }

    fn begin_stored_session_locked(&self, rt: &mut HostTimingRuntime, sample: &HostClockSample) -> Vec<String> {
        let Some(store) = rt.store.as_mut() else {
            return Vec::new();
        };
        match store.work_db.begin_engine_host_session(
            OpenEngineHostSession::builder()
                .sample(sample.clone())
                .bracket(self.config.bracket)
                .build(),
        ) {
            Ok(BeginEngineHostSessionOutcome {
                session,
                startup_sample_id,
                recovered,
            }) => {
                store.session_id = Some(session.id.clone());
                store.last_sample_id = Some(startup_sample_id);
                store.last_persisted_sample = Some(sample.clone());
                if let Some(recovered) = recovered {
                    tracing::info!(
                        previous_session_id = %recovered.previous_session_id,
                        previous_exit_kind = recovered.previous_exit_kind.as_str(),
                        availability_kind = recovered.availability.kind.as_str(),
                        confirmed = recovered.availability.confirmed,
                        lower_bound_wall_unix_ms = recovered.availability.lower_bound_wall_unix_ms,
                        upper_bound_wall_unix_ms = recovered.availability.upper_bound_wall_unix_ms,
                        "host_timing: recovered previous engine session",
                    );
                }
                match store
                    .work_db
                    .live_execution_ids_missing_start_samples(&sample.identity.host_id, &session.id)
                {
                    Ok(ids) => ids,
                    Err(err) => {
                        tracing::warn!(
                            %err,
                            "host_timing: failed to list live executions for recovery samples",
                        );
                        Vec::new()
                    }
                }
            }
            Err(err) => {
                tracing::warn!(
                    %err,
                    "host_timing: failed to open engine host session; continuing diagnostic sampling",
                );
                Vec::new()
            }
        }
    }

    fn recover_live_executions_locked(
        &self,
        rt: &mut HostTimingRuntime,
        skip_execution_id: Option<&str>,
        live_ids: Vec<String>,
    ) {
        for live_exec_id in live_ids {
            if skip_execution_id == Some(live_exec_id.as_str()) {
                continue;
            }
            let recovery_step = rt.sampler.poll();
            let recovery_diag = rt.sampler.diagnostics();
            self.log_step("execution_recovery", &recovery_step, &recovery_diag);
            if let Ok(recovery_ref) = &recovery_step {
                self.persist_sample_locked(
                    rt,
                    "execution_recovery",
                    Some(&live_exec_id),
                    step_sample(recovery_ref),
                    true,
                );
            }
        }
    }

    fn reconcile_missing_execution_starts_locked(&self, rt: &mut HostTimingRuntime) {
        let Some(store) = rt.store.as_ref() else {
            return;
        };
        let Some(session_id) = store.session_id.clone() else {
            return;
        };
        let Some(sample) = store
            .last_persisted_sample
            .as_ref()
            .or(rt.first_sample.as_ref())
            .cloned()
        else {
            return;
        };
        let missing = match store
            .work_db
            .live_execution_ids_missing_start_samples(&sample.identity.host_id, &session_id)
        {
            Ok(ids) => ids,
            Err(err) => {
                tracing::warn!(
                    %err,
                    "host_timing: failed to list executions missing start-boundary samples",
                );
                return;
            }
        };
        for exec_id in missing {
            let step = rt.sampler.poll();
            let diag = rt.sampler.diagnostics();
            self.log_step("execution_uncertain", &step, &diag);
            if let Ok(step_ref) = &step {
                self.persist_sample_locked(rt, "execution_uncertain", Some(&exec_id), step_sample(step_ref), true);
            }
        }
    }

    fn apply_boundary_event(&self, event: Event) {
        match event {
            Event::ExecutionTerminal { execution_id, .. } => {
                let _ = self.poll_once_for("execution_end", Some(&execution_id));
            }
            Event::ExecutionStatusChanged {
                execution_id, status, ..
            } if status == "running" => {
                let _ = self.poll_once_for("execution_start", Some(&execution_id));
            }
            _ => {}
        }
    }
}

fn step_sample(step: &SampleStep) -> &HostClockSample {
    match step {
        SampleStep::Initial(sample) | SampleStep::Transition { sample, .. } => sample,
    }
}

fn persist_trigger(trigger: &str) -> HostClockSampleTrigger {
    match trigger {
        "startup" => HostClockSampleTrigger::Startup,
        "shutdown" => HostClockSampleTrigger::Shutdown,
        "execution_start" => HostClockSampleTrigger::ExecutionStart,
        "execution_end" => HostClockSampleTrigger::ExecutionEnd,
        "recovery" => HostClockSampleTrigger::Recovery,
        "execution_recovery" => HostClockSampleTrigger::ExecutionRecovery,
        "execution_uncertain" => HostClockSampleTrigger::ExecutionUncertain,
        _ => HostClockSampleTrigger::Periodic,
    }
}

fn same_clock_reading(left: &HostClockSample, right: &HostClockSample) -> bool {
    left.identity == right.identity
        && left.wall_unix_ms == right.wall_unix_ms
        && left.continuous_ns == right.continuous_ns
        && left.awake_ns == right.awake_ns
}

fn log_transition(
    trigger: &'static str,
    sample: &HostClockSample,
    outcome: &BracketOutcome,
    diag: &SamplerDiagnostics,
    info_threshold_ms: u64,
) {
    match outcome {
        BracketOutcome::Measured(bracket) => {
            if let Some(epoch_disc) = bracket.epoch_discontinuity {
                tracing::warn!(
                    trigger,
                    host_id = %bracket.identity.host_id,
                    boot_id = %bracket.identity.boot_id,
                    clock_pair = bracket.clock_pair.as_str(),
                    start_wall_unix_ms = bracket.start_wall_unix_ms,
                    end_wall_unix_ms = bracket.end_wall_unix_ms,
                    wall_delta_ms = epoch_disc.wall_delta_ms,
                    continuous_delta_ms = epoch_disc.continuous_delta_ms,
                    epoch_skew_ms = epoch_disc.skew_ms,
                    awake_delta_ms = bracket.awake_delta_ms(),
                    suspended_ms = bracket.suspended_ms(),
                    suspended_min_ms = bracket.suspended_min_ms(),
                    suspended_max_ms = bracket.suspended_max_ms(),
                    read_uncertainty_ns = bracket.read_uncertainty_ns,
                    session_suspended_total_ms = diag.total_suspended_ms(),
                    "host_timing: wall-clock epoch discontinuity observed across bracket",
                );
            } else if bracket.suspended_ms() >= info_threshold_ms {
                tracing::info!(
                    trigger,
                    host_id = %bracket.identity.host_id,
                    boot_id = %bracket.identity.boot_id,
                    clock_pair = bracket.clock_pair.as_str(),
                    units = bracket.units.as_str(),
                    start_wall_unix_ms = bracket.start_wall_unix_ms,
                    end_wall_unix_ms = bracket.end_wall_unix_ms,
                    wall_delta_ms = bracket.wall_delta_ms(),
                    continuous_delta_ms = bracket.continuous_delta_ms(),
                    awake_delta_ms = bracket.awake_delta_ms(),
                    suspended_ms = bracket.suspended_ms(),
                    suspended_min_ms = bracket.suspended_min_ms(),
                    suspended_max_ms = bracket.suspended_max_ms(),
                    read_uncertainty_ns = bracket.read_uncertainty_ns,
                    session_suspended_total_ms = diag.total_suspended_ms(),
                    "host_timing: host suspension measured across bracket",
                );
            } else {
                tracing::debug!(
                    trigger,
                    host_id = %bracket.identity.host_id,
                    boot_id = %bracket.identity.boot_id,
                    wall_delta_ms = bracket.wall_delta_ms(),
                    continuous_delta_ms = bracket.continuous_delta_ms(),
                    awake_delta_ms = bracket.awake_delta_ms(),
                    suspended_ns = bracket.suspended_ns,
                    read_uncertainty_ns = bracket.read_uncertainty_ns,
                    "host_timing: awake bracket sampled",
                );
            }
        }
        BracketOutcome::Discontinuity(discontinuity) => {
            tracing::warn!(
                trigger,
                host_id = %sample.identity.host_id,
                boot_id = %sample.identity.boot_id,
                ?discontinuity,
                discontinuities = diag.discontinuities,
                "host_timing: monotonic clock discontinuity detected; reset anchor",
            );
        }
    }
}

/// Lifecycle handle for the engine's diagnostic host-timing sampler.
///
/// Spawned during server startup and finalized via [`Self::record_shutdown`]
/// on orderly exit.
pub struct HostTimingMonitor {
    state: Arc<HostTimingState>,
    handles: Mutex<MonitorHandles>,
}

/// On-demand reader sharing the monitor's sampler and durable anchor.
struct HostTimingReader(Arc<HostTimingState>);

impl HostClock for HostTimingReader {
    fn sample(&self) -> Result<HostClockSample, ClockError> {
        self.0
            .poll_once("stale_worker_idle")
            .map(|step| step_sample(&step).clone())
    }
}

impl HostTimingMonitor {
    /// Fresh operational reads use the same serialized sampler and persistence
    /// path as periodic reads, so a wake advances the shared anchor once.
    pub fn idle_clock(&self) -> Arc<dyn HostClock> {
        Arc::new(HostTimingReader(Arc::clone(&self.state)))
    }

    /// Inspect the latest diagnostic counters and last sample.
    pub fn diagnostics(&self) -> SamplerDiagnostics {
        self.state
            .runtime
            .lock()
            .expect("host_timing runtime mutex poisoned")
            .sampler
            .diagnostics()
    }

    /// Force one immediate sample with the given trigger label.
    pub fn poll_now(&self, trigger: &'static str) -> Result<SampleStep, ClockError> {
        self.state.poll_once(trigger)
    }

    /// Record one final diagnostic sample on orderly shutdown and log the
    /// session summary. Idempotent: subsequent calls return the recorded
    /// snapshot without taking another sample.
    ///
    /// Orderly shutdown is persisted atomically with the freshly read shutdown
    /// sample. If the shutdown clock read or orderly-shutdown persistence
    /// fails, the session is closed as `uncertain_exit` rather than promoting a
    /// stale observation to a confirmed shutdown timestamp.
    ///
    /// Queued execution-boundary events are drained and persisted before the
    /// session closes. Call this before cancelling the engine task scope so
    /// the event task can finish that drain.
    pub async fn record_shutdown(&self, reason: &str) -> SamplerDiagnostics {
        if self.state.shutdown.started.swap(true, Ordering::AcqRel) {
            return self.diagnostics();
        }
        let (periodic, events) = {
            let mut handles = self.handles.lock().expect("host_timing handles mutex poisoned");
            (handles.periodic.take(), handles.events.take())
        };
        if let Some(handle) = periodic {
            handle.abort();
        }
        self.state.shutdown.notify.notify_one();
        if let Some(handle) = events {
            let _ = handle.await;
        }
        self.state.shutdown.recorded.store(true, Ordering::Release);

        let summary = {
            let mut rt = self.state.runtime.lock().expect("host_timing runtime mutex poisoned");
            let current = rt.sampler.diagnostics();
            let step = if !matches!(current.availability, SamplerAvailability::Unsupported { .. }) {
                let step = rt.sampler.poll();
                let diag = rt.sampler.diagnostics();
                self.state.log_step("shutdown", &step, &diag);
                Some(step)
            } else {
                None
            };

            if let Some(store) = rt.store.as_mut()
                && let Some(session_id) = store.session_id.clone()
            {
                match step {
                    Some(Ok(step)) => {
                        let sample = step_sample(&step).clone();
                        let outcome = store
                            .last_persisted_sample
                            .as_ref()
                            .map(|prev| evaluate_bracket(prev, &sample, &self.state.config.bracket));
                        let shutdown_input = RecordOrderlyEngineShutdown::builder()
                            .session_id(session_id.clone())
                            .sample(sample)
                            .maybe_start_sample_id(store.last_sample_id.clone())
                            .maybe_outcome(outcome)
                            .build();
                        if let Err(err) = store.work_db.record_orderly_engine_shutdown(shutdown_input) {
                            tracing::warn!(
                                session_id,
                                %err,
                                "host_timing: failed to persist orderly shutdown; closing session as uncertain_exit",
                            );
                            if let Err(uncertain_err) = store.work_db.record_uncertain_engine_shutdown(&session_id) {
                                tracing::warn!(
                                    session_id,
                                    err = %uncertain_err,
                                    "host_timing: failed to mark session uncertain_exit after orderly shutdown error",
                                );
                            }
                        }
                    }
                    Some(Err(_)) | None => {
                        if let Err(err) = store.work_db.record_uncertain_engine_shutdown(&session_id) {
                            tracing::warn!(
                                session_id,
                                %err,
                                "host_timing: failed to close session as uncertain_exit after shutdown clock error",
                            );
                        }
                    }
                }
            }
            rt.sampler.diagnostics()
        };

        let last = summary.last_sample.as_ref();
        tracing::info!(
            reason,
            availability = ?summary.availability,
            samples_taken = summary.samples_taken,
            brackets_measured = summary.brackets_measured,
            discontinuities = summary.discontinuities,
            epoch_discontinuities = summary.epoch_discontinuities,
            session_suspended_total_ms = summary.total_suspended_ms(),
            last_host_id = last.map(|s| s.identity.host_id.as_str()),
            last_boot_id = last.map(|s| s.identity.boot_id.as_str()),
            last_wall_unix_ms = last.map(|s| s.wall_unix_ms),
            last_continuous_ns = last.map(|s| s.continuous_ns),
            last_awake_ns = last.map(|s| s.awake_ns),
            last_read_uncertainty_ns = last.map(|s| s.read_uncertainty_ns),
            "host_timing: diagnostic sampler shutdown",
        );
        summary
    }

    /// Cancel the background loop (useful in unit tests running outside a
    /// `boss_task_scope`).
    pub fn abort(&self) {
        let handles = self.handles.lock().expect("host_timing handles mutex poisoned");
        if let Some(handle) = &handles.periodic {
            handle.abort();
        }
        if let Some(handle) = &handles.events {
            handle.abort();
        }
    }
}

/// Start the host-timing sampler using the production platform clock,
/// environment-backed configuration, and durable work-db persistence.
pub fn spawn_default(work_db: Arc<WorkDb>, event_bus: Arc<EventBus>) -> HostTimingMonitor {
    spawn_with_store(platform_clock(), HostTimingConfig::from_env(), work_db, event_bus)
}

/// Start the diagnostic host-timing sampler with an injected [`HostClock`] and
/// explicit [`HostTimingConfig`], without persisting to work-db.
pub fn spawn_with_clock(clock: Box<dyn HostClock>, config: HostTimingConfig) -> HostTimingMonitor {
    spawn_inner(clock, config, None, None)
}

/// Start the host-timing sampler with an injected clock and persist every
/// sample, bracket, and session boundary to `work_db`.
pub fn spawn_with_store(
    clock: Box<dyn HostClock>,
    config: HostTimingConfig,
    work_db: Arc<WorkDb>,
    event_bus: Arc<EventBus>,
) -> HostTimingMonitor {
    spawn_inner(
        clock,
        config,
        Some(HostTimingStore {
            work_db,
            session_id: None,
            last_sample_id: None,
            last_persisted_sample: None,
        }),
        Some(event_bus),
    )
}

fn spawn_inner(
    clock: Box<dyn HostClock>,
    config: HostTimingConfig,
    store: Option<HostTimingStore>,
    event_bus: Option<Arc<EventBus>>,
) -> HostTimingMonitor {
    let state = Arc::new(HostTimingState {
        runtime: Mutex::new(HostTimingRuntime {
            sampler: HostClockSampler::new(clock, config.bracket),
            store,
            first_sample: None,
        }),
        config,
        shutdown: HostTimingShutdown {
            started: AtomicBool::new(false),
            recorded: AtomicBool::new(false),
            notify: Notify::new(),
        },
        error_logged: AtomicBool::new(false),
    });

    // Subscribe before the startup live-execution query so executions that
    // reach running during session open are queued rather than missed.
    let mut event_subscription = event_bus.map(|event_bus| {
        event_bus.subscribe_unbounded(TopicFilter::kinds([
            EventKind::ExecutionTerminal,
            EventKind::ExecutionStatusChanged,
        ]))
    });

    let initial = state.poll_once("startup");
    if matches!(initial, Err(ClockError::UnsupportedPlatform { .. })) {
        return HostTimingMonitor {
            state,
            handles: Mutex::new(MonitorHandles {
                periodic: None,
                events: None,
            }),
        };
    }

    let loop_state = Arc::clone(&state);
    let interval = config.interval;
    // Anchor the first periodic tick at spawn time rather than on the task's
    // first poll: startup already ran synchronously above, so the first
    // periodic sample fires after one full interval.
    let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + interval, interval);
    // After a host suspension, one fresh post-wake sample is wanted rather
    // than a catch-up burst of ticks.
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let periodic = callbacks::spawn_custom(
        callbacks::TaskScope,
        callbacks::RegistrationSpec::new(
            "host_timing_periodic",
            callbacks::CallbackKind::Sweep,
            callbacks::Schedule::Fixed {
                interval,
                initial_delay: interval,
            },
        ),
        (),
        move |()| {
            let state = loop_state.clone();
            async move {
                if state.shutdown.started.load(Ordering::Acquire) {
                    return false;
                }
                !matches!(state.poll_once("periodic"), Err(ClockError::UnsupportedPlatform { .. }))
            }
        },
        {
            let mut ticker = Some(ticker);
            move |callback| {
                let mut ticker = ticker.take().expect("host timing runs once");
                async move {
                    loop {
                        ticker.tick().await;
                        if !callback.invoke(()).await {
                            break;
                        }
                    }
                }
            }
        },
    );

    let events = event_subscription.take().map(|events| {
        let event_state = Arc::clone(&state);
        let handler_state = Arc::clone(&state);
        let mut events = Some(events);
        callbacks::spawn_custom(
            callbacks::TaskScope,
            callbacks::RegistrationSpec::new(
                "host_timing_events",
                callbacks::CallbackKind::EventSubscriber,
                callbacks::Schedule::EventDriven {
                    initial_delay: Duration::ZERO,
                },
            ),
            Event::ExecutionStatusChanged {
                execution_id: "fixture-execution".into(),
                task_id: "fixture-task".into(),
                status: "running".into(),
            },
            move |event| {
                let state = handler_state.clone();
                async move {
                    state.apply_boundary_event(event);
                }
            },
            move |callback| {
                let mut events = events.take().expect("host timing events run once");
                let event_state = event_state.clone();
                async move {
                    loop {
                        if event_state.shutdown.started.load(Ordering::Acquire) {
                            while let Ok(event) = events.try_recv() {
                                callback.invoke(event).await;
                            }
                            break;
                        }
                        tokio::select! {
                            biased;
                            _ = event_state.shutdown.notify.notified() => {
                                while let Ok(event) = events.try_recv() { callback.invoke(event).await; }
                                break;
                            }
                            event = events.recv() => match event {
                                Some(event) => { callback.invoke(event).await; }
                                None => break,
                            }
                        }
                    }
                }
            },
        )
    });

    HostTimingMonitor {
        state,
        handles: Mutex::new(MonitorHandles {
            periodic: Some(periodic),
            events,
        }),
    }
}

#[cfg(test)]
mod tests {
    use boss_host_suspension::{FakeHostClock, LOCAL_HOST_ID, UnsupportedHostClock};

    use super::*;

    const BASE_WALL_MS: i64 = 1_796_400_000_000;

    #[tokio::test(start_paused = true)]
    async fn registered_host_timing_passes_attribute_persisted_samples_without_waiting() {
        use boss_engine_callback_registry::{CallbackRegistry, FixtureDriver, StatementCoverage};
        let (_dir, db) = crate::test_support::open_db_arc();
        let clock = FakeHostClock::new(LOCAL_HOST_ID, "fixture-boot", BASE_WALL_MS);
        let registry = CallbackRegistry::for_fixtures();
        let monitor = registry.sync_scope(|| {
            spawn_with_store(
                Box::new(clock.clone()),
                HostTimingConfig::default(),
                db.clone(),
                Arc::new(EventBus::new()),
            )
        });
        let before = monitor.diagnostics().samples_taken;
        clock.advance_awake(Duration::from_secs(5));
        let coverage = Arc::new(StatementCoverage::new());
        let driver = FixtureDriver::new(registry.clone(), coverage.clone());
        let start = tokio::time::Instant::now();
        for registration in registry.registrations() {
            driver.invoke(registration.id()).await.unwrap();
            assert!(coverage.statement_count(registration.id()) > 0);
        }
        assert_eq!(tokio::time::Instant::now(), start);
        assert!(monitor.diagnostics().samples_taken > before);
        assert!(db.latest_engine_host_session(LOCAL_HOST_ID).unwrap().is_some());
        monitor.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn monitor_samples_startup_periodic_sleep_and_orderly_shutdown() {
        let clock = FakeHostClock::new(LOCAL_HOST_ID, "boot-1", BASE_WALL_MS);
        let config = HostTimingConfig {
            interval: Duration::from_secs(5),
            ..HostTimingConfig::default()
        };
        let monitor = spawn_with_clock(Box::new(clock.clone()), config);

        // Startup sample ran synchronously before spawn returned.
        let initial = monitor.diagnostics();
        assert_eq!(initial.availability, SamplerAvailability::Supported);
        assert_eq!(initial.samples_taken, 1);
        assert_eq!(initial.brackets_measured, 0);

        // First periodic tick: 5s awake -> zero suspension.
        clock.advance_awake(Duration::from_secs(5));
        tokio::time::advance(Duration::from_secs(5)).await;
        tokio::task::yield_now().await;
        let after_awake = monitor.diagnostics();
        assert_eq!(after_awake.samples_taken, 2);
        assert_eq!(after_awake.brackets_measured, 1);
        assert_eq!(after_awake.total_suspended_ms(), 0);

        // Second periodic tick: 5s awake + 4 minutes asleep -> 240s suspension.
        clock.advance_awake(Duration::from_secs(5));
        clock.advance_asleep(Duration::from_secs(240));
        tokio::time::advance(Duration::from_secs(5)).await;
        tokio::task::yield_now().await;
        let after_sleep = monitor.diagnostics();
        assert_eq!(after_sleep.samples_taken, 3);
        assert_eq!(after_sleep.brackets_measured, 2);
        assert_eq!(after_sleep.total_suspended_ms(), 240_000);

        // Orderly shutdown captures a final sample (including 30s sleep since last tick).
        clock.advance_awake(Duration::from_secs(2));
        clock.advance_asleep(Duration::from_secs(30));
        let final_diag = monitor.record_shutdown("signal:SIGTERM").await;
        assert_eq!(final_diag.samples_taken, 4);
        assert_eq!(final_diag.brackets_measured, 3);
        assert_eq!(final_diag.total_suspended_ms(), 270_000);

        // Subsequent record_shutdown call is idempotent.
        clock.advance_asleep(Duration::from_secs(60));
        let second = monitor.record_shutdown("normal").await;
        assert_eq!(second, final_diag);

        monitor.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn monitor_handles_unsupported_platform_without_spawning_loop() {
        let monitor = spawn_with_clock(
            Box::new(UnsupportedHostClock::new("plan9")),
            HostTimingConfig::default(),
        );
        assert!(monitor.handles.lock().expect("handles").periodic.is_none());
        let diag = monitor.diagnostics();
        assert_eq!(
            diag.availability,
            SamplerAvailability::Unsupported { os: "plan9".to_owned() }
        );
        assert_eq!(diag.samples_taken, 0);

        // Orderly shutdown does not fabricate any sample on unsupported platforms.
        let summary = monitor.record_shutdown("rpc").await;
        assert_eq!(summary.samples_taken, 0);
        assert_eq!(summary.brackets_measured, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn monitor_recovers_from_startup_error_and_reboot_discontinuity() {
        let clock = FakeHostClock::new(LOCAL_HOST_ID, "boot-1", BASE_WALL_MS);
        clock.set_error(Some(ClockError::SyscallFailed {
            call: "CLOCK_MONOTONIC_RAW",
            errno: Some(libc::EAGAIN),
            detail: "transient".to_owned(),
        }));

        let config = HostTimingConfig {
            interval: Duration::from_secs(5),
            ..HostTimingConfig::default()
        };
        let monitor = spawn_with_clock(Box::new(clock.clone()), config);
        assert!(monitor.handles.lock().expect("handles").periodic.is_some());
        assert_eq!(monitor.diagnostics().consecutive_errors, 1);

        // Clear error; first good tick establishes the initial anchor.
        clock.set_error(None);
        tokio::time::advance(Duration::from_secs(5)).await;
        tokio::task::yield_now().await;
        assert_eq!(monitor.diagnostics().samples_taken, 1);
        assert_eq!(monitor.diagnostics().consecutive_errors, 0);

        // Simulate reboot and poll: counts discontinuity without fabricating sleep.
        clock.reboot("boot-2", Duration::from_secs(30));
        tokio::time::advance(Duration::from_secs(5)).await;
        tokio::task::yield_now().await;
        let after_reboot = monitor.diagnostics();
        assert_eq!(after_reboot.discontinuities, 1);
        assert_eq!(after_reboot.total_suspended_ms(), 0);

        // Wall-clock jump increments epoch_discontinuities while preserving monotonic sleep.
        clock.advance_awake(Duration::from_secs(5));
        clock.advance_asleep(Duration::from_secs(10));
        clock.step_wall_clock_ms(-120_000);
        tokio::time::advance(Duration::from_secs(5)).await;
        tokio::task::yield_now().await;
        let after_jump = monitor.diagnostics();
        assert_eq!(after_jump.epoch_discontinuities, 1);
        assert_eq!(after_jump.total_suspended_ms(), 10_000);

        monitor.abort();
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn default_monitor_exercises_real_platform_clock() {
        let monitor = spawn_with_clock(
            platform_clock(),
            HostTimingConfig {
                interval: Duration::from_secs(60),
                ..HostTimingConfig::default()
            },
        );
        let initial = monitor.diagnostics();
        assert_eq!(initial.availability, SamplerAvailability::Supported);
        assert_eq!(initial.samples_taken, 1);
        let sample = initial.last_sample.expect("startup sample must exist");
        assert_eq!(sample.identity.host_id, LOCAL_HOST_ID);
        assert!(!sample.identity.boot_id.is_empty());

        tokio::time::sleep(Duration::from_millis(20)).await;
        let final_diag = monitor.record_shutdown("test").await;
        assert_eq!(final_diag.samples_taken, 2);
        assert_eq!(final_diag.brackets_measured, 1);
        assert_eq!(final_diag.discontinuities, 0);
        monitor.abort();
    }
}
