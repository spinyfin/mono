//! Paired host-clock sampling and bounded suspension-quantity arithmetic.
//!
//! This crate measures how long the local host spent suspended between two
//! samples without relying on power-management notifications or wall-clock
//! gap heuristics:
//!
//! - On macOS, [`macos::MacosHostClock`] pairs `CLOCK_MONOTONIC_RAW`
//!   (advances during sleep, unslewed) with `CLOCK_UPTIME_RAW` (pauses during
//!   sleep, unslewed), matching `tools/boss/engine/spoke`.
//! - On Linux, [`linux::LinuxHostClock`] pairs `CLOCK_BOOTTIME` (advances
//!   during sleep) with `CLOCK_MONOTONIC` (pauses during sleep).
//! - On unsupported targets, [`UnsupportedHostClock`] returns
//!   [`ClockError::UnsupportedPlatform`] rather than fabricating an all-awake
//!   claim.
//!
//! Every sample carries logical host identity, optional physical machine
//! identity, kernel boot identity, wall-clock epoch anchor, units, and the
//! measured read-bracket uncertainty (`c0 -> awake -> wall -> c1`).
//!
//! Comparing two samples produces a [`SampleBracket`] measuring the *quantity*
//! of host sleep inside the bracket without fabricating exact sleep-edge
//! timestamps. Projecting brackets onto a query window via
//! [`bounded_suspension_overlap`] uses exact pigeonhole bounds and emits a
//! point estimate only when full coverage holds and uncertainty lies within
//! the requested measurement resolution.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(unix)]
mod posix;

/// Logical host id used by Boss for the engine's own host, matching
/// `work_executions.host_id` and `hosts.id`.
pub const LOCAL_HOST_ID: &str = "local";

/// Default maximum wall-vs-continuous discrepancy (in milliseconds) tolerated
/// before flagging a wall-clock step / epoch discontinuity, before adding
/// proportional drift and read-bracket allowance.
pub const DEFAULT_EPOCH_STEP_TOLERANCE_MS: u64 = 2_000;

/// Default proportional drift allowance (in parts per million) between wall
/// clock and the raw continuous counter across long brackets (1,000 ppm =
/// 0.1%, covering oscillator drift plus NTP frequency slewing).
pub const DEFAULT_EPOCH_DRIFT_PPM: u64 = 1_000;

/// Default tolerance (in nanoseconds) when checking whether `awake_delta`
/// exceeded `continuous_delta` beyond the combined read-bracket uncertainty.
pub const DEFAULT_AWAKE_SKEW_TOLERANCE_NS: u64 = 1_000_000;

/// Default resolution threshold (in milliseconds) below which coincident
/// overlap bounds emit a point suspension estimate (matches second-resolution
/// execution wall timestamps).
pub const DEFAULT_POINT_RESOLUTION_MS: u64 = 1_000;

/// Units of the monotonic clock readings on [`HostClockSample`] and
/// [`SampleBracket`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClockUnits {
    #[default]
    Nanoseconds,
}

/// Error returned when parsing a serialized [`ClockUnits`] or [`ClockPairKind`]
/// value fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseClockEnumError {
    kind: &'static str,
    raw: String,
}

impl std::fmt::Display for ParseClockEnumError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "unknown {}: {}", self.kind, self.raw)
    }
}

impl std::error::Error for ParseClockEnumError {}

impl ClockUnits {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Nanoseconds => "ns",
        }
    }

    pub fn from_str_opt(raw: &str) -> Option<Self> {
        match raw {
            "ns" => Some(Self::Nanoseconds),
            _ => None,
        }
    }
}

impl std::str::FromStr for ClockUnits {
    type Err = ParseClockEnumError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::from_str_opt(raw).ok_or_else(|| ParseClockEnumError {
            kind: "clock units",
            raw: raw.to_owned(),
        })
    }
}

/// Which continuous/awake clock pair produced a sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClockPairKind {
    /// macOS: `CLOCK_MONOTONIC_RAW` (continuous, unslewed) paired with
    /// `CLOCK_UPTIME_RAW` (awake, unslewed).
    MacosRawPair,
    /// Linux: `CLOCK_BOOTTIME` (continuous) paired with `CLOCK_MONOTONIC`
    /// (awake).
    LinuxBoottimePair,
    /// Injected synthetic clock for deterministic tests.
    Synthetic,
}

impl ClockPairKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MacosRawPair => "macos_raw_pair",
            Self::LinuxBoottimePair => "linux_boottime_pair",
            Self::Synthetic => "synthetic",
        }
    }

    pub fn from_str_opt(raw: &str) -> Option<Self> {
        match raw {
            "macos_raw_pair" => Some(Self::MacosRawPair),
            "linux_boottime_pair" => Some(Self::LinuxBoottimePair),
            "synthetic" => Some(Self::Synthetic),
            _ => None,
        }
    }

    pub const fn continuous_clock_name(self) -> &'static str {
        match self {
            Self::MacosRawPair => "CLOCK_MONOTONIC_RAW",
            Self::LinuxBoottimePair => "CLOCK_BOOTTIME",
            Self::Synthetic => "SYNTHETIC_CONTINUOUS",
        }
    }

    pub const fn awake_clock_name(self) -> &'static str {
        match self {
            Self::MacosRawPair => "CLOCK_UPTIME_RAW",
            Self::LinuxBoottimePair => "CLOCK_MONOTONIC",
            Self::Synthetic => "SYNTHETIC_AWAKE",
        }
    }
}

impl std::str::FromStr for ClockPairKind {
    type Err = ParseClockEnumError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::from_str_opt(raw).ok_or_else(|| ParseClockEnumError {
            kind: "clock pair",
            raw: raw.to_owned(),
        })
    }
}

/// Host and kernel boot identity attached to every sample.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct HostIdentity {
    /// Boss logical host id (for the engine host, [`LOCAL_HOST_ID`]).
    pub host_id: String,
    /// Optional physical host identifier (`gethostuuid(2)` on macOS,
    /// `/etc/machine-id` on Linux). When present on both samples, a mismatch
    /// prevents subtracting readings from a copied database across machines.
    pub machine_id: Option<String>,
    /// Per-boot kernel session identifier (`kern.bootsessionuuid` on macOS,
    /// `/proc/sys/kernel/random/boot_id` on Linux). Changes on every reboot.
    pub boot_id: String,
}

impl HostIdentity {
    pub fn new(host_id: impl Into<String>, boot_id: impl Into<String>) -> Self {
        Self {
            host_id: host_id.into(),
            machine_id: None,
            boot_id: boot_id.into(),
        }
    }

    pub fn with_machine_id(mut self, machine_id: impl Into<String>) -> Self {
        self.machine_id = Some(machine_id.into());
        self
    }
}

/// One bracketed reading of the host's paired clocks and wall-clock anchor.
#[derive(bon::Builder, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[builder(on(String, into))]
pub struct HostClockSample {
    /// Logical host, optional physical machine, and kernel boot identity.
    pub identity: HostIdentity,
    /// OS clock pair that produced `continuous_ns` and `awake_ns`.
    pub clock_pair: ClockPairKind,
    /// Explicit unit tag for all `*_ns` fields.
    #[builder(default = ClockUnits::Nanoseconds)]
    pub units: ClockUnits,
    /// Wall-clock anchor in Unix epoch milliseconds (`CLOCK_REALTIME`).
    pub wall_unix_ms: i64,
    /// Continuous monotonic counter that advances across host sleep (ns).
    /// Set to the midpoint of `[c0, c1]` from the read bracket.
    pub continuous_ns: u64,
    /// Awake monotonic counter that pauses during host sleep (ns).
    pub awake_ns: u64,
    /// Width `c1 - c0` (ns) of the `c0 -> awake -> wall -> c1` read bracket.
    /// Bounds the skew between `continuous_ns`, `awake_ns`, and `wall_unix_ms`.
    #[builder(default)]
    pub read_uncertainty_ns: u64,
}

impl HostClockSample {
    /// Lower endpoint `c0` of the continuous-clock read bracket (ns).
    pub const fn continuous_min_ns(&self) -> u64 {
        self.continuous_ns.saturating_sub(self.read_uncertainty_ns / 2)
    }

    /// Upper endpoint `c1` of the continuous-clock read bracket (ns).
    pub const fn continuous_max_ns(&self) -> u64 {
        self.continuous_ns.saturating_add(self.read_uncertainty_ns.div_ceil(2))
    }

    /// Cumulative suspended nanoseconds since boot at this sample's midpoint,
    /// or `None` if `awake_ns > continuous_ns`.
    pub const fn suspended_since_boot_ns(&self) -> Option<u64> {
        self.continuous_ns.checked_sub(self.awake_ns)
    }

    /// Conservative `[min_ns, max_ns]` bounds on cumulative suspended time
    /// since boot at the instant `awake_ns` was read. Returns `None` if
    /// `awake_ns` exceeds the upper bracket bound `continuous_max_ns()`.
    pub const fn suspended_since_boot_bounds_ns(&self) -> Option<(u64, u64)> {
        let max_c = self.continuous_max_ns();
        if self.awake_ns > max_c {
            return None;
        }
        let min_s = self.continuous_min_ns().saturating_sub(self.awake_ns);
        let max_s = max_c - self.awake_ns;
        Some((min_s, max_s))
    }
}

/// Failure modes when reading the host clock pair.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ClockError {
    /// No verified continuous/awake clock pair exists for this OS.
    #[error("host clock pair is unsupported on platform `{os}`")]
    UnsupportedPlatform { os: &'static str },
    /// Underlying OS clock syscall returned an error.
    #[error("host clock syscall `{call}` failed (errno={errno:?}): {detail}")]
    SyscallFailed {
        call: &'static str,
        errno: Option<i32>,
        detail: String,
    },
    /// Kernel boot identity could not be resolved.
    #[error("host boot identity unavailable: {detail}")]
    BootIdentityUnavailable { detail: String },
    /// Two reads of the same monotonic clock went backwards inside one sample.
    #[error("non-monotonic read on `{clock}`: before={before_ns}ns after={after_ns}ns")]
    NonMonotonicRead {
        clock: &'static str,
        before_ns: u64,
        after_ns: u64,
    },
    /// OS returned an out-of-range timespec.
    #[error("invalid value from `{clock}`: {detail}")]
    InvalidClockValue { clock: &'static str, detail: String },
}

impl ClockError {
    pub const fn is_unsupported(&self) -> bool {
        matches!(self, Self::UnsupportedPlatform { .. })
    }
}

/// Injectable source of paired host-clock samples.
pub trait HostClock: Send + Sync {
    /// Capture one bracketed clock sample, or return an explicit error.
    ///
    /// Unsupported platforms must return [`ClockError::UnsupportedPlatform`]
    /// rather than claiming zero suspended time.
    fn sample(&self) -> Result<HostClockSample, ClockError>;
}

impl HostClock for Box<dyn HostClock> {
    fn sample(&self) -> Result<HostClockSample, ClockError> {
        (**self).sample()
    }
}

impl HostClock for Arc<dyn HostClock> {
    fn sample(&self) -> Result<HostClockSample, ClockError> {
        (**self).sample()
    }
}

/// Clock implementation for targets without a verified continuous/awake clock
/// pair. Always returns [`ClockError::UnsupportedPlatform`].
#[derive(Debug, Clone, Copy)]
pub struct UnsupportedHostClock {
    os: &'static str,
}

impl UnsupportedHostClock {
    pub const fn new(os: &'static str) -> Self {
        Self { os }
    }

    pub const fn current_os() -> Self {
        Self {
            os: std::env::consts::OS,
        }
    }
}

impl HostClock for UnsupportedHostClock {
    fn sample(&self) -> Result<HostClockSample, ClockError> {
        Err(ClockError::UnsupportedPlatform { os: self.os })
    }
}

/// Construct the production [`HostClock`] for the current platform with
/// `host_id = LOCAL_HOST_ID`.
pub fn platform_clock() -> Box<dyn HostClock> {
    platform_clock_for_host(LOCAL_HOST_ID)
}

/// Construct the production [`HostClock`] for the current platform tagged with
/// an explicit logical `host_id`.
pub fn platform_clock_for_host(host_id: impl Into<String>) -> Box<dyn HostClock> {
    #[cfg(target_os = "macos")]
    {
        Box::new(macos::MacosHostClock::new(host_id))
    }
    #[cfg(target_os = "linux")]
    {
        Box::new(linux::LinuxHostClock::new(host_id))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = host_id.into();
        Box::new(UnsupportedHostClock::current_os())
    }
}

/// Configuration thresholds for [`evaluate_bracket`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BracketConfig {
    /// Fixed floor (ms) of wall-vs-continuous discrepancy allowed before
    /// flagging a wall-clock step / epoch discontinuity.
    pub epoch_step_tolerance_ms: u64,
    /// Proportional drift allowance (ppm) added to `epoch_step_tolerance_ms`
    /// for long brackets (e.g. across an engine restart).
    pub epoch_drift_ppm: u64,
    /// Additional tolerance (ns) beyond combined read-bracket uncertainty
    /// before flagging `awake_delta > continuous_delta` as a clock anomaly.
    pub awake_skew_tolerance_ns: u64,
}

impl Default for BracketConfig {
    fn default() -> Self {
        Self {
            epoch_step_tolerance_ms: DEFAULT_EPOCH_STEP_TOLERANCE_MS,
            epoch_drift_ppm: DEFAULT_EPOCH_DRIFT_PPM,
            awake_skew_tolerance_ns: DEFAULT_AWAKE_SKEW_TOLERANCE_NS,
        }
    }
}

/// Recorded wall-clock step / NTP jump inside an otherwise monotonic bracket.
///
/// The monotonic suspended quantity (`continuous_delta - awake_delta`) stays
/// valid because neither monotonic counter follows `settimeofday`, but
/// wall-epoch joins across this bracket cannot align timestamps reliably.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct EpochDiscontinuity {
    /// Signed change in `wall_unix_ms` across the bracket.
    pub wall_delta_ms: i64,
    /// Elapsed continuous monotonic milliseconds across the bracket.
    pub continuous_delta_ms: u64,
    /// Signed difference `wall_delta_ms - continuous_delta_ms`.
    pub skew_ms: i64,
}

/// Suspension evidence measured between two valid same-boot clock samples.
///
/// Captures the *quantity* of host suspension inside
/// `[start_wall_unix_ms, end_wall_unix_ms]` plus its read-bracket bounds,
/// without claiming where sleep edges occurred within the bracket.
#[derive(bon::Builder, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[builder(on(String, into))]
pub struct SampleBracket {
    pub identity: HostIdentity,
    pub clock_pair: ClockPairKind,
    #[builder(default = ClockUnits::Nanoseconds)]
    pub units: ClockUnits,
    /// Wall-clock epoch ms of the start sample.
    pub start_wall_unix_ms: i64,
    /// Wall-clock epoch ms of the end sample.
    pub end_wall_unix_ms: i64,
    /// Midpoint delta of the continuous counter (ns).
    pub continuous_delta_ns: u64,
    /// Delta of the awake counter (ns).
    pub awake_delta_ns: u64,
    /// Midpoint estimate of host suspended time in the bracket (ns).
    pub suspended_ns: u64,
    /// Conservative lower bound on host suspended time (ns).
    pub suspended_min_ns: u64,
    /// Conservative upper bound on host suspended time (ns).
    pub suspended_max_ns: u64,
    /// Combined read-bracket uncertainty `prev.read_uncertainty_ns + curr.read_uncertainty_ns` (ns).
    pub read_uncertainty_ns: u64,
    /// Present when `wall_unix_ms` stepped backwards or diverged from
    /// `continuous_delta_ns` beyond tolerance.
    pub epoch_discontinuity: Option<EpochDiscontinuity>,
}

impl SampleBracket {
    /// Signed wall-clock span in milliseconds (`end - start`).
    pub const fn wall_delta_ms(&self) -> i64 {
        self.end_wall_unix_ms.saturating_sub(self.start_wall_unix_ms)
    }

    /// Midpoint suspended duration rounded down to whole milliseconds.
    pub const fn suspended_ms(&self) -> u64 {
        self.suspended_ns / 1_000_000
    }

    /// Conservative lower bound on suspended duration (floor to whole ms).
    pub const fn suspended_min_ms(&self) -> u64 {
        self.suspended_min_ns / 1_000_000
    }

    /// Conservative upper bound on suspended duration (ceil to whole ms).
    pub const fn suspended_max_ms(&self) -> u64 {
        self.suspended_max_ns.div_ceil(1_000_000)
    }

    pub const fn continuous_delta_ms(&self) -> u64 {
        self.continuous_delta_ns / 1_000_000
    }

    pub const fn awake_delta_ms(&self) -> u64 {
        self.awake_delta_ns / 1_000_000
    }

    pub const fn has_epoch_discontinuity(&self) -> bool {
        self.epoch_discontinuity.is_some()
    }

    /// Signed difference `wall_delta_ms - continuous_delta_ms` (ms).
    ///
    /// Non-zero values below the discontinuity threshold represent tolerated
    /// sub-threshold wall-clock steps or oscillator/NTP drift that still
    /// widen wall-anchored overlap uncertainty.
    pub const fn epoch_skew_ms(&self) -> i64 {
        let wall = self.wall_delta_ms() as i128;
        let cont = (self.continuous_delta_ns / 1_000_000) as i128;
        clamp_i128_to_i64(wall - cont)
    }

    /// Conservative magnitude (ms) of the discrepancy between the bracket's
    /// wall-clock span and its monotonic continuous span.
    ///
    /// Returns `0` when `wall_delta_ms` lies within the `[floor, ceil]`
    /// millisecond truncation interval of `continuous_delta_ns`, and otherwise
    /// returns the distance outside that interval.
    pub const fn epoch_skew_abs_ms(&self) -> u64 {
        let wall_ms = self.wall_delta_ms();
        let cont_floor = self.continuous_delta_ns / 1_000_000;
        let cont_ceil = self.continuous_delta_ns.div_ceil(1_000_000);
        if wall_ms < 0 {
            wall_ms.unsigned_abs().saturating_add(cont_ceil)
        } else {
            let w = wall_ms as u64;
            if w < cont_floor {
                cont_floor - w
            } else {
                w.saturating_sub(cont_ceil)
            }
        }
    }
}

/// Reasons two consecutive samples cannot be subtracted to measure suspension.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BracketDiscontinuity {
    HostMismatch {
        prev_host_id: String,
        curr_host_id: String,
    },
    MachineMismatch {
        prev_machine_id: String,
        curr_machine_id: String,
    },
    BootChanged {
        prev_boot_id: String,
        curr_boot_id: String,
    },
    ClockPairChanged {
        prev: ClockPairKind,
        curr: ClockPairKind,
    },
    ContinuousClockReset {
        prev_ns: u64,
        curr_ns: u64,
    },
    AwakeClockReset {
        prev_ns: u64,
        curr_ns: u64,
    },
    AwakeExceededContinuous {
        continuous_delta_ns: u64,
        awake_delta_ns: u64,
        read_uncertainty_ns: u64,
    },
}

/// Result of comparing two consecutive [`HostClockSample`] readings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum BracketOutcome {
    Measured(SampleBracket),
    Discontinuity(BracketDiscontinuity),
}

/// Compute a [`SampleBracket`] (or an explicit [`BracketDiscontinuity`]) from
/// two consecutive samples `prev` and `curr`.
///
/// Never subtracts readings across different hosts, different boots,
/// mismatched clock pairs, or backwards monotonic resets.
pub fn evaluate_bracket(prev: &HostClockSample, curr: &HostClockSample, config: &BracketConfig) -> BracketOutcome {
    if prev.identity.host_id != curr.identity.host_id {
        return BracketOutcome::Discontinuity(BracketDiscontinuity::HostMismatch {
            prev_host_id: prev.identity.host_id.clone(),
            curr_host_id: curr.identity.host_id.clone(),
        });
    }
    if let (Some(prev_machine), Some(curr_machine)) = (&prev.identity.machine_id, &curr.identity.machine_id)
        && prev_machine != curr_machine
    {
        return BracketOutcome::Discontinuity(BracketDiscontinuity::MachineMismatch {
            prev_machine_id: prev_machine.clone(),
            curr_machine_id: curr_machine.clone(),
        });
    }
    if prev.identity.boot_id != curr.identity.boot_id {
        return BracketOutcome::Discontinuity(BracketDiscontinuity::BootChanged {
            prev_boot_id: prev.identity.boot_id.clone(),
            curr_boot_id: curr.identity.boot_id.clone(),
        });
    }
    if prev.clock_pair != curr.clock_pair {
        return BracketOutcome::Discontinuity(BracketDiscontinuity::ClockPairChanged {
            prev: prev.clock_pair,
            curr: curr.clock_pair,
        });
    }
    if curr.continuous_ns < prev.continuous_ns {
        return BracketOutcome::Discontinuity(BracketDiscontinuity::ContinuousClockReset {
            prev_ns: prev.continuous_ns,
            curr_ns: curr.continuous_ns,
        });
    }
    if curr.awake_ns < prev.awake_ns {
        return BracketOutcome::Discontinuity(BracketDiscontinuity::AwakeClockReset {
            prev_ns: prev.awake_ns,
            curr_ns: curr.awake_ns,
        });
    }

    let continuous_delta_ns = curr.continuous_ns - prev.continuous_ns;
    let awake_delta_ns = curr.awake_ns - prev.awake_ns;
    let read_uncertainty_ns = prev.read_uncertainty_ns.saturating_add(curr.read_uncertainty_ns);

    let dc_min = curr.continuous_min_ns().saturating_sub(prev.continuous_max_ns());
    let dc_max = curr.continuous_max_ns().saturating_sub(prev.continuous_min_ns());

    if awake_delta_ns > dc_max.saturating_add(config.awake_skew_tolerance_ns) {
        return BracketOutcome::Discontinuity(BracketDiscontinuity::AwakeExceededContinuous {
            continuous_delta_ns,
            awake_delta_ns,
            read_uncertainty_ns,
        });
    }

    let suspended_ns = continuous_delta_ns.saturating_sub(awake_delta_ns);
    let suspended_min_ns = dc_min.saturating_sub(awake_delta_ns);
    let suspended_max_ns = dc_max.saturating_sub(awake_delta_ns);

    let wall_delta_i128 = i128::from(curr.wall_unix_ms) - i128::from(prev.wall_unix_ms);
    let continuous_delta_ms = continuous_delta_ns / 1_000_000;
    let skew_i128 = wall_delta_i128 - i128::from(continuous_delta_ms);

    let drift_allowance_ms =
        u64::try_from((u128::from(continuous_delta_ms) * u128::from(config.epoch_drift_ppm)) / 1_000_000)
            .unwrap_or(u64::MAX);
    let read_uncertainty_ms = read_uncertainty_ns.div_ceil(1_000_000);
    let allowed_skew_ms = config
        .epoch_step_tolerance_ms
        .saturating_add(drift_allowance_ms)
        .saturating_add(read_uncertainty_ms);

    let epoch_discontinuity = if wall_delta_i128 < 0 || skew_i128.unsigned_abs() > u128::from(allowed_skew_ms) {
        Some(EpochDiscontinuity {
            wall_delta_ms: clamp_i128_to_i64(wall_delta_i128),
            continuous_delta_ms,
            skew_ms: clamp_i128_to_i64(skew_i128),
        })
    } else {
        None
    };

    BracketOutcome::Measured(
        SampleBracket::builder()
            .identity(curr.identity.clone())
            .clock_pair(curr.clock_pair)
            .units(curr.units)
            .start_wall_unix_ms(prev.wall_unix_ms)
            .end_wall_unix_ms(curr.wall_unix_ms)
            .continuous_delta_ns(continuous_delta_ns)
            .awake_delta_ns(awake_delta_ns)
            .suspended_ns(suspended_ns)
            .suspended_min_ns(suspended_min_ns)
            .suspended_max_ns(suspended_max_ns)
            .read_uncertainty_ns(read_uncertainty_ns)
            .maybe_epoch_discontinuity(epoch_discontinuity)
            .build(),
    )
}

const fn clamp_i128_to_i64(value: i128) -> i64 {
    if value < i64::MIN as i128 {
        i64::MIN
    } else if value > i64::MAX as i128 {
        i64::MAX
    } else {
        value as i64
    }
}

/// Coverage status of a query window against available host-clock brackets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverlapCoverage {
    /// Valid, non-overlapping brackets cover the entire query window with no
    /// discontinuities.
    Full,
    /// Valid brackets cover part of the query window, but gaps remain.
    Partial,
    /// No valid bracket on the requested host overlaps the query window.
    Uncovered,
    /// An epoch discontinuity, invalid query window, or overlapping/out-of-order
    /// bracket prevented reconciling timestamps across the query window.
    Discontinuity,
    /// Host platform does not support paired-clock sampling.
    Unsupported,
}

/// Three-valued sleep-overlap verdict for an execution or turn window.
///
/// Never guesses `None` from absent data or `Confirmed` from a partial bracket
/// where sleep could have occurred outside the query window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SleepOverlapTruth {
    /// Proven positive suspended overlap (`suspended_min_ms > 0`) with no
    /// timestamp discontinuity.
    Confirmed,
    /// Proven zero suspended overlap (full coverage, no discontinuities, and
    /// `suspended_max_ms == 0`).
    None,
    /// Insufficient coverage, discontinuity, or partial-bracket placement
    /// ambiguity (`suspended_min_ms == 0` while `suspended_max_ms > 0`).
    Unknown,
}

/// Bounded suspension overlap projected onto `[query_start_wall_unix_ms, query_end_wall_unix_ms]`.
#[derive(bon::Builder, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SuspensionOverlap {
    pub query_start_wall_unix_ms: i64,
    pub query_end_wall_unix_ms: i64,
    pub coverage: OverlapCoverage,
    /// Milliseconds of the query window covered by valid same-host brackets.
    pub covered_ms: u64,
    /// Milliseconds of the query window not covered by any valid bracket.
    pub uncovered_ms: u64,
    /// Conservative lower bound on suspended time inside the covered portion (ms).
    pub suspended_min_ms: u64,
    /// Conservative upper bound on suspended time inside the covered portion (ms).
    pub suspended_max_ms: u64,
    /// Point estimate emitted ONLY when `coverage == Full` and
    /// `uncertainty_ms <= resolution_ms`.
    pub point_suspended_ms: Option<u64>,
    /// Width `suspended_max_ms - suspended_min_ms` of the covered bounds (ms).
    pub uncertainty_ms: u64,
    /// Three-valued sleep-overlap verdict (`Confirmed`, `None`, or `Unknown`).
    pub sleep_overlap: SleepOverlapTruth,
    /// Number of discontinuities encountered while evaluating the window.
    pub discontinuity_count: usize,
    /// Resolution threshold (ms) used to decide whether `point_suspended_ms`
    /// may be emitted.
    pub resolution_ms: u64,
}

impl SuspensionOverlap {
    /// Construct an explicit unsupported result for platforms without a
    /// verified clock pair (never an all-awake zero claim).
    pub fn unsupported(query_start_wall_unix_ms: i64, query_end_wall_unix_ms: i64, resolution_ms: u64) -> Self {
        let span = query_end_wall_unix_ms
            .checked_sub(query_start_wall_unix_ms)
            .and_then(|d| u64::try_from(d).ok())
            .unwrap_or(0);
        Self::builder()
            .query_start_wall_unix_ms(query_start_wall_unix_ms)
            .query_end_wall_unix_ms(query_end_wall_unix_ms)
            .coverage(OverlapCoverage::Unsupported)
            .covered_ms(0)
            .uncovered_ms(span)
            .suspended_min_ms(0)
            .suspended_max_ms(0)
            .uncertainty_ms(0)
            .sleep_overlap(SleepOverlapTruth::Unknown)
            .discontinuity_count(0)
            .resolution_ms(resolution_ms)
            .build()
    }
}

/// Compute conservative pigeonhole suspension bounds for wall-epoch query
/// window `[query_start_wall_unix_ms, query_end_wall_unix_ms]` on `host_id`
/// from chronologically ordered, non-overlapping `brackets`.
///
/// For each valid bracket overlapping the query with wall-clock in-window
/// length `L_in`, out-of-window length `L_out`, and tolerated wall-vs-continuous
/// skew `K = bracket.epoch_skew_abs_ms()`:
///
/// - `max_overlap = min(suspended_max_ms, L_in + K)`
/// - `min_overlap = min(suspended_min_ms.saturating_sub(L_out + K), max_overlap)`
///
/// Carrying `K` keeps the monotonic suspension quantity distinct from
/// wall-epoch placement uncertainty: a sub-threshold wall step or long-bracket
/// drift cannot silently drop monotonic sleep, fabricate a `Confirmed` overlap,
/// or emit a zero-uncertainty point estimate. When `K == 0`, this reduces to
/// exact pigeonhole bounds.
///
/// A point estimate (`point_suspended_ms`) is emitted only when the entire
/// query window is covered (`uncovered_ms == 0`), zero discontinuities touched
/// the window, and `suspended_max_ms - suspended_min_ms <= resolution_ms`.
pub fn bounded_suspension_overlap(
    host_id: &str,
    query_start_wall_unix_ms: i64,
    query_end_wall_unix_ms: i64,
    brackets: &[SampleBracket],
    resolution_ms: u64,
) -> SuspensionOverlap {
    if query_end_wall_unix_ms < query_start_wall_unix_ms {
        return SuspensionOverlap::builder()
            .query_start_wall_unix_ms(query_start_wall_unix_ms)
            .query_end_wall_unix_ms(query_end_wall_unix_ms)
            .coverage(OverlapCoverage::Discontinuity)
            .covered_ms(0)
            .uncovered_ms(0)
            .suspended_min_ms(0)
            .suspended_max_ms(0)
            .uncertainty_ms(0)
            .sleep_overlap(SleepOverlapTruth::Unknown)
            .discontinuity_count(1)
            .resolution_ms(resolution_ms)
            .build();
    }

    let query_len =
        u64::try_from(i128::from(query_end_wall_unix_ms) - i128::from(query_start_wall_unix_ms)).unwrap_or(u64::MAX);

    if query_len == 0 {
        let mut covered = false;
        let mut discontinuity_count = 0usize;
        let mut prev_valid_end: Option<i64> = None;
        for bracket in brackets.iter().filter(|b| b.identity.host_id == host_id) {
            let b_lo = bracket.start_wall_unix_ms.min(bracket.end_wall_unix_ms);
            let b_hi = bracket.start_wall_unix_ms.max(bracket.end_wall_unix_ms);
            if query_start_wall_unix_ms < b_lo || query_start_wall_unix_ms > b_hi {
                continue;
            }
            if bracket.end_wall_unix_ms < bracket.start_wall_unix_ms || bracket.has_epoch_discontinuity() {
                discontinuity_count += 1;
                continue;
            }
            if let Some(prev_end) = prev_valid_end
                && bracket.start_wall_unix_ms < prev_end
            {
                discontinuity_count += 1;
                continue;
            }
            covered = true;
            prev_valid_end = Some(bracket.end_wall_unix_ms);
        }
        let (coverage, point_suspended_ms, sleep_overlap) = if discontinuity_count > 0 {
            (OverlapCoverage::Discontinuity, None, SleepOverlapTruth::Unknown)
        } else if covered {
            (OverlapCoverage::Full, Some(0), SleepOverlapTruth::None)
        } else {
            (OverlapCoverage::Uncovered, None, SleepOverlapTruth::Unknown)
        };
        return SuspensionOverlap::builder()
            .query_start_wall_unix_ms(query_start_wall_unix_ms)
            .query_end_wall_unix_ms(query_end_wall_unix_ms)
            .coverage(coverage)
            .covered_ms(0)
            .uncovered_ms(0)
            .suspended_min_ms(0)
            .suspended_max_ms(0)
            .maybe_point_suspended_ms(point_suspended_ms)
            .uncertainty_ms(0)
            .sleep_overlap(sleep_overlap)
            .discontinuity_count(discontinuity_count)
            .resolution_ms(resolution_ms)
            .build();
    }

    let mut covered_ms: u64 = 0;
    let mut total_min_ms: u64 = 0;
    let mut total_max_ms: u64 = 0;
    let mut discontinuity_count: usize = 0;
    let mut prev_valid_end: Option<i64> = None;

    for bracket in brackets.iter().filter(|b| b.identity.host_id == host_id) {
        let b_lo = bracket.start_wall_unix_ms.min(bracket.end_wall_unix_ms);
        let b_hi = bracket.start_wall_unix_ms.max(bracket.end_wall_unix_ms);

        // Disjoint from the open interior `(query_start, query_end)`.
        if b_hi <= query_start_wall_unix_ms || b_lo >= query_end_wall_unix_ms {
            continue;
        }

        if bracket.end_wall_unix_ms < bracket.start_wall_unix_ms || bracket.has_epoch_discontinuity() {
            discontinuity_count += 1;
            continue;
        }

        if let Some(prev_end) = prev_valid_end
            && bracket.start_wall_unix_ms < prev_end
        {
            discontinuity_count += 1;
            continue;
        }

        let ov_start = bracket.start_wall_unix_ms.max(query_start_wall_unix_ms);
        let ov_end = bracket.end_wall_unix_ms.min(query_end_wall_unix_ms);
        if ov_end <= ov_start {
            continue;
        }

        let l_in = u64::try_from(i128::from(ov_end) - i128::from(ov_start)).unwrap_or(u64::MAX);
        let b_len = u64::try_from(i128::from(bracket.end_wall_unix_ms) - i128::from(bracket.start_wall_unix_ms))
            .unwrap_or(u64::MAX);
        let l_out = b_len.saturating_sub(l_in);

        let s_min = bracket.suspended_min_ms();
        let s_max = bracket.suspended_max_ms();
        let skew_ms = bracket.epoch_skew_abs_ms();

        let max_ov = s_max.min(l_in.saturating_add(skew_ms));
        let min_ov = s_min.saturating_sub(l_out.saturating_add(skew_ms)).min(max_ov);

        covered_ms = covered_ms.saturating_add(l_in);
        total_min_ms = total_min_ms.saturating_add(min_ov);
        total_max_ms = total_max_ms.saturating_add(max_ov);
        prev_valid_end = Some(bracket.end_wall_unix_ms);
    }

    let uncovered_ms = query_len.saturating_sub(covered_ms);
    let coverage = if discontinuity_count > 0 {
        OverlapCoverage::Discontinuity
    } else if covered_ms == 0 {
        OverlapCoverage::Uncovered
    } else if uncovered_ms == 0 {
        OverlapCoverage::Full
    } else {
        OverlapCoverage::Partial
    };

    let uncertainty_ms = total_max_ms.saturating_sub(total_min_ms);
    let point_suspended_ms = if coverage == OverlapCoverage::Full && uncertainty_ms <= resolution_ms {
        Some(total_min_ms.saturating_add(uncertainty_ms / 2))
    } else {
        None
    };

    let sleep_overlap = if discontinuity_count > 0 {
        SleepOverlapTruth::Unknown
    } else if total_min_ms > 0 {
        SleepOverlapTruth::Confirmed
    } else if coverage == OverlapCoverage::Full && total_max_ms == 0 {
        SleepOverlapTruth::None
    } else {
        SleepOverlapTruth::Unknown
    };

    SuspensionOverlap::builder()
        .query_start_wall_unix_ms(query_start_wall_unix_ms)
        .query_end_wall_unix_ms(query_end_wall_unix_ms)
        .coverage(coverage)
        .covered_ms(covered_ms)
        .uncovered_ms(uncovered_ms)
        .suspended_min_ms(total_min_ms)
        .suspended_max_ms(total_max_ms)
        .maybe_point_suspended_ms(point_suspended_ms)
        .uncertainty_ms(uncertainty_ms)
        .sleep_overlap(sleep_overlap)
        .discontinuity_count(discontinuity_count)
        .resolution_ms(resolution_ms)
        .build()
}

/// Availability status tracked by [`HostClockSampler`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SamplerAvailability {
    /// No sample has been taken yet.
    Uninitialized,
    /// Platform clock pair is functioning.
    Supported,
    /// Platform does not provide a verified clock pair.
    Unsupported { os: String },
    /// Most recent sample failed with a non-unsupported error.
    Degraded { last_error: String },
}

/// Output of one [`HostClockSampler::poll`] step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SampleStep {
    /// First successful sample — establishes the anchor for future brackets.
    Initial(HostClockSample),
    /// Subsequent sample paired with the evaluated bracket or discontinuity.
    Transition {
        sample: HostClockSample,
        outcome: BracketOutcome,
    },
}

/// Snapshot of diagnostic counters maintained by [`HostClockSampler`].
#[derive(bon::Builder, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SamplerDiagnostics {
    pub availability: SamplerAvailability,
    pub samples_taken: u64,
    pub brackets_measured: u64,
    pub discontinuities: u64,
    pub epoch_discontinuities: u64,
    pub total_suspended_ns: u64,
    pub consecutive_errors: u64,
    pub last_sample: Option<HostClockSample>,
}

impl SamplerDiagnostics {
    pub const fn total_suspended_ms(&self) -> u64 {
        self.total_suspended_ns / 1_000_000
    }
}

/// Pure, synchronous state machine that samples a [`HostClock`] and computes
/// consecutive [`BracketOutcome`] transitions.
pub struct HostClockSampler {
    clock: Box<dyn HostClock>,
    config: BracketConfig,
    diagnostics: SamplerDiagnostics,
}

impl HostClockSampler {
    pub fn new(clock: Box<dyn HostClock>, config: BracketConfig) -> Self {
        Self {
            clock,
            config,
            diagnostics: SamplerDiagnostics::builder()
                .availability(SamplerAvailability::Uninitialized)
                .samples_taken(0)
                .brackets_measured(0)
                .discontinuities(0)
                .epoch_discontinuities(0)
                .total_suspended_ns(0)
                .consecutive_errors(0)
                .build(),
        }
    }

    /// Take one sample from the underlying clock and advance the sampler state.
    ///
    /// On a discontinuity (such as a reboot or clock reset), the anchor is
    /// replaced with the fresh sample so subsequent ticks resume cleanly from
    /// the new boot/baseline without fabricating a cross-boundary delta.
    pub fn poll(&mut self) -> Result<SampleStep, ClockError> {
        let sample = match self.clock.sample() {
            Ok(sample) => {
                self.diagnostics.availability = SamplerAvailability::Supported;
                self.diagnostics.consecutive_errors = 0;
                self.diagnostics.samples_taken = self.diagnostics.samples_taken.saturating_add(1);
                sample
            }
            Err(err) => {
                self.diagnostics.consecutive_errors = self.diagnostics.consecutive_errors.saturating_add(1);
                match &err {
                    ClockError::UnsupportedPlatform { os } => {
                        self.diagnostics.availability = SamplerAvailability::Unsupported { os: (*os).to_owned() };
                    }
                    other => {
                        self.diagnostics.availability = SamplerAvailability::Degraded {
                            last_error: other.to_string(),
                        };
                    }
                }
                return Err(err);
            }
        };

        let Some(prev) = self.diagnostics.last_sample.replace(sample.clone()) else {
            return Ok(SampleStep::Initial(sample));
        };

        let outcome = evaluate_bracket(&prev, &sample, &self.config);
        match &outcome {
            BracketOutcome::Measured(bracket) => {
                self.diagnostics.brackets_measured = self.diagnostics.brackets_measured.saturating_add(1);
                self.diagnostics.total_suspended_ns =
                    self.diagnostics.total_suspended_ns.saturating_add(bracket.suspended_ns);
                if bracket.has_epoch_discontinuity() {
                    self.diagnostics.epoch_discontinuities = self.diagnostics.epoch_discontinuities.saturating_add(1);
                }
            }
            BracketOutcome::Discontinuity(_) => {
                self.diagnostics.discontinuities = self.diagnostics.discontinuities.saturating_add(1);
            }
        }
        Ok(SampleStep::Transition { sample, outcome })
    }

    /// Snapshot current diagnostic counters and last observed sample.
    pub fn diagnostics(&self) -> SamplerDiagnostics {
        self.diagnostics.clone()
    }
}

#[derive(Debug, Clone)]
struct FakeClockState {
    sample: HostClockSample,
    error: Option<ClockError>,
}

/// Thread-safe injectable [`HostClock`] for deterministic unit and engine
/// tests. Lets tests advance awake time and asleep time independently, step
/// the wall clock, reboot, or inject anomalies and syscall errors.
#[derive(Debug, Clone)]
pub struct FakeHostClock {
    state: Arc<Mutex<FakeClockState>>,
}

impl FakeHostClock {
    pub fn new(host_id: impl Into<String>, boot_id: impl Into<String>, initial_wall_unix_ms: i64) -> Self {
        let sample = HostClockSample::builder()
            .identity(HostIdentity::new(host_id, boot_id))
            .clock_pair(ClockPairKind::Synthetic)
            .units(ClockUnits::Nanoseconds)
            .wall_unix_ms(initial_wall_unix_ms)
            .continuous_ns(0)
            .awake_ns(0)
            .read_uncertainty_ns(0)
            .build();
        Self::with_initial(sample)
    }

    pub fn with_initial(sample: HostClockSample) -> Self {
        Self {
            state: Arc::new(Mutex::new(FakeClockState { sample, error: None })),
        }
    }

    /// Advance wall, continuous, and awake clocks together by `duration`.
    pub fn advance_awake(&self, duration: Duration) {
        let mut guard = self.state.lock().expect("fake clock mutex poisoned");
        let ns = duration_to_u64_ns(duration);
        let ms = duration_to_i64_ms(duration);
        guard.sample.wall_unix_ms = guard.sample.wall_unix_ms.saturating_add(ms);
        guard.sample.continuous_ns = guard.sample.continuous_ns.saturating_add(ns);
        guard.sample.awake_ns = guard.sample.awake_ns.saturating_add(ns);
    }

    /// Advance wall and continuous clocks by `duration` while holding
    /// `awake_ns` frozen (simulates host suspension).
    pub fn advance_asleep(&self, duration: Duration) {
        let mut guard = self.state.lock().expect("fake clock mutex poisoned");
        let ns = duration_to_u64_ns(duration);
        let ms = duration_to_i64_ms(duration);
        guard.sample.wall_unix_ms = guard.sample.wall_unix_ms.saturating_add(ms);
        guard.sample.continuous_ns = guard.sample.continuous_ns.saturating_add(ns);
    }

    /// Step the wall clock by a signed millisecond delta without moving either
    /// monotonic counter (simulates NTP step or manual clock change).
    pub fn step_wall_clock_ms(&self, delta_ms: i64) {
        let mut guard = self.state.lock().expect("fake clock mutex poisoned");
        guard.sample.wall_unix_ms = guard.sample.wall_unix_ms.saturating_add(delta_ms);
    }

    /// Simulate an OS reboot: changes `boot_id`, resets both monotonic
    /// counters to zero, and advances wall time by `wall_advance`.
    pub fn reboot(&self, new_boot_id: impl Into<String>, wall_advance: Duration) {
        let mut guard = self.state.lock().expect("fake clock mutex poisoned");
        guard.sample.identity.boot_id = new_boot_id.into();
        guard.sample.wall_unix_ms = guard
            .sample
            .wall_unix_ms
            .saturating_add(duration_to_i64_ms(wall_advance));
        guard.sample.continuous_ns = 0;
        guard.sample.awake_ns = 0;
    }

    pub fn set_continuous_ns(&self, continuous_ns: u64) {
        let mut guard = self.state.lock().expect("fake clock mutex poisoned");
        guard.sample.continuous_ns = continuous_ns;
    }

    pub fn set_awake_ns(&self, awake_ns: u64) {
        let mut guard = self.state.lock().expect("fake clock mutex poisoned");
        guard.sample.awake_ns = awake_ns;
    }

    pub fn set_read_uncertainty_ns(&self, read_uncertainty_ns: u64) {
        let mut guard = self.state.lock().expect("fake clock mutex poisoned");
        guard.sample.read_uncertainty_ns = read_uncertainty_ns;
    }

    pub fn set_clock_pair(&self, clock_pair: ClockPairKind) {
        let mut guard = self.state.lock().expect("fake clock mutex poisoned");
        guard.sample.clock_pair = clock_pair;
    }

    pub fn set_host_id(&self, host_id: impl Into<String>) {
        let mut guard = self.state.lock().expect("fake clock mutex poisoned");
        guard.sample.identity.host_id = host_id.into();
    }

    pub fn set_machine_id(&self, machine_id: Option<String>) {
        let mut guard = self.state.lock().expect("fake clock mutex poisoned");
        guard.sample.identity.machine_id = machine_id;
    }

    pub fn set_error(&self, error: Option<ClockError>) {
        let mut guard = self.state.lock().expect("fake clock mutex poisoned");
        guard.error = error;
    }

    pub fn current_sample(&self) -> HostClockSample {
        self.state.lock().expect("fake clock mutex poisoned").sample.clone()
    }
}

impl HostClock for FakeHostClock {
    fn sample(&self) -> Result<HostClockSample, ClockError> {
        let guard = self.state.lock().expect("fake clock mutex poisoned");
        if let Some(err) = &guard.error {
            return Err(err.clone());
        }
        Ok(guard.sample.clone())
    }
}

fn duration_to_u64_ns(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

fn duration_to_i64_ms(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests;
