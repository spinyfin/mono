//! Engine diagnostic caller for paired host-clock sampling.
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
//!
//! Scope boundary: this module is purely diagnostic. It does not persist
//! brackets to `work-db`, does not modify duration reports, and does not
//! change any operational worker/sweep horizon.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub use boss_host_suspension::{
    BracketConfig, BracketDiscontinuity, BracketOutcome, ClockError, ClockPairKind, ClockUnits, EpochDiscontinuity,
    FakeHostClock, HostClock, HostClockSample, HostClockSampler, HostIdentity, LOCAL_HOST_ID, OverlapCoverage,
    SampleBracket, SampleStep, SamplerAvailability, SamplerDiagnostics, SleepOverlapTruth, SuspensionOverlap,
    UnsupportedHostClock, bounded_suspension_overlap, evaluate_bracket, platform_clock,
};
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

struct HostTimingState {
    sampler: Mutex<HostClockSampler>,
    config: HostTimingConfig,
    shutdown_recorded: AtomicBool,
    error_logged: AtomicBool,
}

impl HostTimingState {
    fn poll_once(&self, trigger: &'static str) -> Result<SampleStep, ClockError> {
        let mut sampler = self.sampler.lock().expect("host_timing sampler mutex poisoned");
        let step = sampler.poll();
        let diag = sampler.diagnostics();
        drop(sampler);

        match &step {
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
                log_transition(
                    trigger,
                    sample,
                    outcome,
                    &diag,
                    self.config.suspension_info_threshold_ms,
                );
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
        step
    }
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
    handle: Option<JoinHandle<()>>,
}

impl HostTimingMonitor {
    /// Inspect the latest diagnostic counters and last sample.
    pub fn diagnostics(&self) -> SamplerDiagnostics {
        self.state
            .sampler
            .lock()
            .expect("host_timing sampler mutex poisoned")
            .diagnostics()
    }

    /// Force one immediate sample with the given trigger label.
    pub fn poll_now(&self, trigger: &'static str) -> Result<SampleStep, ClockError> {
        self.state.poll_once(trigger)
    }

    /// Record one final diagnostic sample on orderly shutdown and log the
    /// session summary. Idempotent: subsequent calls return the recorded
    /// snapshot without taking another sample.
    pub fn record_shutdown(&self, reason: &str) -> SamplerDiagnostics {
        if self.state.shutdown_recorded.swap(true, Ordering::AcqRel) {
            return self.diagnostics();
        }
        let current = self.diagnostics();
        if !matches!(current.availability, SamplerAvailability::Unsupported { .. }) {
            let _ = self.state.poll_once("shutdown");
        }
        let summary = self.diagnostics();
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
        if let Some(handle) = &self.handle {
            handle.abort();
        }
    }
}

/// Start the diagnostic host-timing sampler using the production platform
/// clock and environment-backed configuration.
pub fn spawn_default() -> HostTimingMonitor {
    spawn_with_clock(platform_clock(), HostTimingConfig::from_env())
}

/// Start the diagnostic host-timing sampler with an injected [`HostClock`] and
/// explicit [`HostTimingConfig`].
pub fn spawn_with_clock(clock: Box<dyn HostClock>, config: HostTimingConfig) -> HostTimingMonitor {
    let state = Arc::new(HostTimingState {
        sampler: Mutex::new(HostClockSampler::new(clock, config.bracket)),
        config,
        shutdown_recorded: AtomicBool::new(false),
        error_logged: AtomicBool::new(false),
    });

    let initial = state.poll_once("startup");
    if matches!(initial, Err(ClockError::UnsupportedPlatform { .. })) {
        return HostTimingMonitor { state, handle: None };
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
    let handle = boss_task_scope::spawn(async move {
        loop {
            ticker.tick().await;
            if loop_state.shutdown_recorded.load(Ordering::Acquire) {
                break;
            }
            if matches!(
                loop_state.poll_once("periodic"),
                Err(ClockError::UnsupportedPlatform { .. })
            ) {
                break;
            }
        }
    });

    HostTimingMonitor {
        state,
        handle: Some(handle),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE_WALL_MS: i64 = 1_796_400_000_000;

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
        let final_diag = monitor.record_shutdown("signal:SIGTERM");
        assert_eq!(final_diag.samples_taken, 4);
        assert_eq!(final_diag.brackets_measured, 3);
        assert_eq!(final_diag.total_suspended_ms(), 270_000);

        // Subsequent record_shutdown call is idempotent.
        clock.advance_asleep(Duration::from_secs(60));
        let second = monitor.record_shutdown("normal");
        assert_eq!(second, final_diag);

        monitor.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn monitor_handles_unsupported_platform_without_spawning_loop() {
        let monitor = spawn_with_clock(
            Box::new(UnsupportedHostClock::new("plan9")),
            HostTimingConfig::default(),
        );
        assert!(monitor.handle.is_none());
        let diag = monitor.diagnostics();
        assert_eq!(
            diag.availability,
            SamplerAvailability::Unsupported { os: "plan9".to_owned() }
        );
        assert_eq!(diag.samples_taken, 0);

        // Orderly shutdown does not fabricate any sample on unsupported platforms.
        let summary = monitor.record_shutdown("rpc");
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
        assert!(monitor.handle.is_some());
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
        let final_diag = monitor.record_shutdown("test");
        assert_eq!(final_diag.samples_taken, 2);
        assert_eq!(final_diag.brackets_measured, 1);
        assert_eq!(final_diag.discontinuities, 0);
        monitor.abort();
    }
}
