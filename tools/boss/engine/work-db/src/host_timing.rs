//! Durable host-timing ledger: engine sessions, clock samples, suspension
//! brackets, and engine-availability intervals.
//!
//! This module stores what the paired-clock sampler actually observed. It
//! never fabricates sleep edges or crash instants: a crash is bounded by
//! last-observed → next-startup, and a measured bracket records only the
//! *quantity* of host suspension inside its wall window.
//!
//! `metadata['host_timing_since']` is stamped when the tables are created so
//! reports treat earlier history as unknown coverage rather than zero sleep
//! or zero downtime.

use std::fmt;
use std::str::FromStr;

use boss_host_suspension::{
    BracketConfig, BracketDiscontinuity, BracketOutcome, ClockPairKind, ClockUnits, HostClockSample, HostIdentity,
    SampleBracket, evaluate_bracket,
};

use super::*;

#[path = "host_timing_idle.rs"]
mod idle;
#[path = "host_timing_projection.rs"]
mod projection;
pub use idle::{ObservedHostIdle, STALE_WORKER_WAKE_GRACE_SECS};
pub(crate) use projection::{
    ExecutionTimingWindow, HostBracketWindows, WindowOverlap, classify_window_overlap, project_execution_timings,
};

pub(crate) const MIGRATION_ID: &str = "20261206_0408_host_timing";
pub(crate) const BRACKET_END_INDEX_MIGRATION_ID: &str = "20261228_1830_host_timing_bracket_end_idx";

/// `metadata.key` stamped once when the host-timing tables are created.
pub const HOST_TIMING_SINCE_METADATA_KEY: &str = "host_timing_since";

/// Hard cap on a single window query so ledger scans stay bounded.
pub const HOST_TIMING_WINDOW_QUERY_MAX: i64 = 10_000;

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS engine_host_sessions (
            id TEXT PRIMARY KEY NOT NULL,
            host_id TEXT NOT NULL,
            session_seq INTEGER NOT NULL DEFAULT 0,
            boot_id TEXT NOT NULL,
            machine_id TEXT,
            clock_pair TEXT NOT NULL,
            units TEXT NOT NULL DEFAULT 'ns',
            started_at_wall_unix_ms INTEGER NOT NULL,
            last_observed_wall_unix_ms INTEGER NOT NULL,
            last_observed_continuous_ns INTEGER NOT NULL,
            last_observed_awake_ns INTEGER NOT NULL,
            last_observed_read_uncertainty_ns INTEGER NOT NULL,
            shutdown_wall_unix_ms INTEGER,
            shutdown_continuous_ns INTEGER,
            shutdown_awake_ns INTEGER,
            shutdown_read_uncertainty_ns INTEGER,
            exit_kind TEXT NOT NULL CHECK (exit_kind IN ('live', 'orderly_shutdown', 'uncertain_exit'))
        );
        CREATE UNIQUE INDEX IF NOT EXISTS engine_host_sessions_one_live_per_host_idx
            ON engine_host_sessions(host_id)
            WHERE exit_kind = 'live';
        CREATE INDEX IF NOT EXISTS engine_host_sessions_host_started_idx
            ON engine_host_sessions(host_id, started_at_wall_unix_ms);
        CREATE INDEX IF NOT EXISTS engine_host_sessions_host_seq_idx
            ON engine_host_sessions(host_id, session_seq DESC);

        CREATE TABLE IF NOT EXISTS host_clock_samples (
            id TEXT PRIMARY KEY NOT NULL,
            session_id TEXT NOT NULL REFERENCES engine_host_sessions(id) ON DELETE CASCADE,
            host_id TEXT NOT NULL,
            boot_id TEXT NOT NULL,
            machine_id TEXT,
            clock_pair TEXT NOT NULL,
            units TEXT NOT NULL DEFAULT 'ns',
            wall_unix_ms INTEGER NOT NULL,
            continuous_ns INTEGER NOT NULL,
            awake_ns INTEGER NOT NULL,
            read_uncertainty_ns INTEGER NOT NULL,
            trigger TEXT NOT NULL CHECK (trigger IN (
                'startup', 'periodic', 'shutdown', 'execution_start', 'execution_end',
                'recovery', 'execution_recovery', 'execution_uncertain'
            )),
            execution_id TEXT
        );
        CREATE INDEX IF NOT EXISTS host_clock_samples_host_wall_idx
            ON host_clock_samples(host_id, wall_unix_ms);
        CREATE INDEX IF NOT EXISTS host_clock_samples_session_wall_idx
            ON host_clock_samples(session_id, wall_unix_ms);

        CREATE TABLE IF NOT EXISTS host_suspension_brackets (
            id TEXT PRIMARY KEY NOT NULL,
            session_id TEXT NOT NULL REFERENCES engine_host_sessions(id) ON DELETE CASCADE,
            host_id TEXT NOT NULL,
            start_sample_id TEXT REFERENCES host_clock_samples(id) ON DELETE SET NULL,
            end_sample_id TEXT REFERENCES host_clock_samples(id) ON DELETE SET NULL,
            start_wall_unix_ms INTEGER NOT NULL,
            end_wall_unix_ms INTEGER NOT NULL,
            window_start_wall_unix_ms INTEGER GENERATED ALWAYS AS (
                CASE
                    WHEN start_wall_unix_ms <= end_wall_unix_ms THEN start_wall_unix_ms
                    ELSE end_wall_unix_ms
                END
            ) STORED,
            window_end_wall_unix_ms INTEGER GENERATED ALWAYS AS (
                CASE
                    WHEN start_wall_unix_ms >= end_wall_unix_ms THEN start_wall_unix_ms
                    ELSE end_wall_unix_ms
                END
            ) STORED,
            outcome TEXT NOT NULL CHECK (outcome IN ('measured', 'discontinuity')),
            clock_pair TEXT,
            units TEXT NOT NULL DEFAULT 'ns',
            continuous_delta_ns INTEGER,
            awake_delta_ns INTEGER,
            suspended_ns INTEGER,
            suspended_min_ns INTEGER,
            suspended_max_ns INTEGER,
            read_uncertainty_ns INTEGER,
            epoch_discontinuity INTEGER NOT NULL DEFAULT 0 CHECK (epoch_discontinuity IN (0, 1)),
            epoch_wall_delta_ms INTEGER,
            epoch_continuous_delta_ms INTEGER,
            epoch_skew_ms INTEGER,
            discontinuity_kind TEXT
        );
        CREATE INDEX IF NOT EXISTS host_suspension_brackets_host_window_idx
            ON host_suspension_brackets(host_id, window_start_wall_unix_ms, window_end_wall_unix_ms);

        CREATE TABLE IF NOT EXISTS engine_availability_intervals (
            id TEXT PRIMARY KEY NOT NULL,
            host_id TEXT NOT NULL,
            previous_session_id TEXT REFERENCES engine_host_sessions(id) ON DELETE SET NULL,
            next_session_id TEXT REFERENCES engine_host_sessions(id) ON DELETE SET NULL,
            kind TEXT NOT NULL CHECK (kind IN ('orderly_unavailable', 'uncertain_exit')),
            lower_bound_wall_unix_ms INTEGER NOT NULL,
            upper_bound_wall_unix_ms INTEGER NOT NULL,
            window_start_wall_unix_ms INTEGER GENERATED ALWAYS AS (
                CASE
                    WHEN lower_bound_wall_unix_ms <= upper_bound_wall_unix_ms THEN lower_bound_wall_unix_ms
                    ELSE upper_bound_wall_unix_ms
                END
            ) STORED,
            window_end_wall_unix_ms INTEGER GENERATED ALWAYS AS (
                CASE
                    WHEN lower_bound_wall_unix_ms >= upper_bound_wall_unix_ms THEN lower_bound_wall_unix_ms
                    ELSE upper_bound_wall_unix_ms
                END
            ) STORED,
            confirmed INTEGER NOT NULL CHECK (confirmed IN (0, 1)),
            recovery_bracket_id TEXT REFERENCES host_suspension_brackets(id) ON DELETE SET NULL
        );
        CREATE UNIQUE INDEX IF NOT EXISTS engine_availability_intervals_previous_session_idx
            ON engine_availability_intervals(previous_session_id)
            WHERE previous_session_id IS NOT NULL;
        CREATE INDEX IF NOT EXISTS engine_availability_intervals_host_window_idx
            ON engine_availability_intervals(host_id, window_start_wall_unix_ms, window_end_wall_unix_ms);",
    )?;
    conn.execute(
        "INSERT OR IGNORE INTO metadata (key, value) VALUES (?1, CAST(strftime('%s', 'now') AS INTEGER))",
        params![HOST_TIMING_SINCE_METADATA_KEY],
    )?;
    Ok(())
}

pub(crate) fn migrate_bracket_end_idx(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS host_suspension_brackets_host_end_idx
            ON host_suspension_brackets(host_id, window_end_wall_unix_ms);",
    )?;
    Ok(())
}

/// Why a clock sample was taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HostClockSampleTrigger {
    Startup,
    Periodic,
    Shutdown,
    ExecutionStart,
    ExecutionEnd,
    /// Previous session's last-observed reading copied as the start anchor of a
    /// cross-session recovery bracket (`execution_id` is `None`).
    Recovery,
    /// Fresh clock reading taken on restart for an execution that is still live
    /// (`execution_id` is `Some(...)`).
    ExecutionRecovery,
    /// Fresh clock reading stored because this process observed a live execution
    /// with no `execution_start` or `execution_recovery` sample. The wall time
    /// is the observation, not a reconstructed start boundary.
    ExecutionUncertain,
}

impl HostClockSampleTrigger {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Startup => "startup",
            Self::Periodic => "periodic",
            Self::Shutdown => "shutdown",
            Self::ExecutionStart => "execution_start",
            Self::ExecutionEnd => "execution_end",
            Self::Recovery => "recovery",
            Self::ExecutionRecovery => "execution_recovery",
            Self::ExecutionUncertain => "execution_uncertain",
        }
    }
}

impl fmt::Display for HostClockSampleTrigger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for HostClockSampleTrigger {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "startup" => Ok(Self::Startup),
            "periodic" => Ok(Self::Periodic),
            "shutdown" => Ok(Self::Shutdown),
            "execution_start" => Ok(Self::ExecutionStart),
            "execution_end" => Ok(Self::ExecutionEnd),
            "recovery" => Ok(Self::Recovery),
            "execution_recovery" => Ok(Self::ExecutionRecovery),
            "execution_uncertain" => Ok(Self::ExecutionUncertain),
            other => bail!("unknown host clock sample trigger: {other}"),
        }
    }
}

/// How an engine host session ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EngineHostSessionExitKind {
    Live,
    OrderlyShutdown,
    UncertainExit,
}

impl EngineHostSessionExitKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::OrderlyShutdown => "orderly_shutdown",
            Self::UncertainExit => "uncertain_exit",
        }
    }
}

impl fmt::Display for EngineHostSessionExitKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for EngineHostSessionExitKind {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "live" => Ok(Self::Live),
            "orderly_shutdown" => Ok(Self::OrderlyShutdown),
            "uncertain_exit" => Ok(Self::UncertainExit),
            other => bail!("unknown engine host session exit kind: {other}"),
        }
    }
}

/// Kind of engine-unavailable interval between two sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EngineAvailabilityKind {
    OrderlyUnavailable,
    UncertainExit,
}

impl EngineAvailabilityKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OrderlyUnavailable => "orderly_unavailable",
            Self::UncertainExit => "uncertain_exit",
        }
    }

    pub const fn confirmed(self) -> bool {
        matches!(self, Self::OrderlyUnavailable)
    }
}

impl fmt::Display for EngineAvailabilityKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for EngineAvailabilityKind {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "orderly_unavailable" => Ok(Self::OrderlyUnavailable),
            "uncertain_exit" => Ok(Self::UncertainExit),
            other => bail!("unknown engine availability kind: {other}"),
        }
    }
}

/// Whether a stored bracket measured suspension or recorded a discontinuity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StoredHostTimingBracketOutcome {
    Measured,
    Discontinuity,
}

impl StoredHostTimingBracketOutcome {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Measured => "measured",
            Self::Discontinuity => "discontinuity",
        }
    }
}

impl fmt::Display for StoredHostTimingBracketOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for StoredHostTimingBracketOutcome {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "measured" => Ok(Self::Measured),
            "discontinuity" => Ok(Self::Discontinuity),
            other => bail!("unknown host timing bracket outcome: {other}"),
        }
    }
}

/// One engine process lifetime on one host.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct EngineHostSession {
    pub id: String,
    pub host_id: String,
    #[builder(default)]
    pub session_seq: i64,
    pub boot_id: String,
    pub machine_id: Option<String>,
    pub clock_pair: ClockPairKind,
    pub units: ClockUnits,
    pub started_at_wall_unix_ms: i64,
    pub last_observed_wall_unix_ms: i64,
    pub last_observed_continuous_ns: u64,
    pub last_observed_awake_ns: u64,
    pub last_observed_read_uncertainty_ns: u64,
    pub shutdown_wall_unix_ms: Option<i64>,
    pub shutdown_continuous_ns: Option<u64>,
    pub shutdown_awake_ns: Option<u64>,
    pub shutdown_read_uncertainty_ns: Option<u64>,
    pub exit_kind: EngineHostSessionExitKind,
}

/// One persisted paired-clock reading.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct StoredHostClockSample {
    pub id: String,
    pub session_id: String,
    pub sample: HostClockSample,
    pub trigger: HostClockSampleTrigger,
    pub execution_id: Option<String>,
}

/// One persisted measured bracket or explicit discontinuity.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct StoredHostTimingBracket {
    pub id: String,
    pub session_id: String,
    pub host_id: String,
    pub start_sample_id: Option<String>,
    pub end_sample_id: Option<String>,
    pub start_wall_unix_ms: i64,
    pub end_wall_unix_ms: i64,
    pub outcome: StoredHostTimingBracketOutcome,
    pub clock_pair: Option<ClockPairKind>,
    pub units: ClockUnits,
    pub measured: Option<SampleBracket>,
    pub discontinuity: Option<BracketDiscontinuity>,
}

/// Engine-unavailable bounds between two sessions.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct EngineAvailabilityInterval {
    pub id: String,
    pub host_id: String,
    pub previous_session_id: Option<String>,
    pub next_session_id: Option<String>,
    pub kind: EngineAvailabilityKind,
    pub lower_bound_wall_unix_ms: i64,
    pub upper_bound_wall_unix_ms: i64,
    pub confirmed: bool,
    pub recovery_bracket_id: Option<String>,
}

/// Startup sample used to open a new engine host session.
#[derive(Debug, Clone, bon::Builder)]
pub struct OpenEngineHostSession {
    pub sample: HostClockSample,
    #[builder(default)]
    pub bracket: BracketConfig,
}

/// Gap recovered when a new session starts after a previous one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveredEngineGap {
    pub previous_session_id: String,
    pub previous_exit_kind: EngineHostSessionExitKind,
    pub availability: EngineAvailabilityInterval,
    pub recovery_bracket: Option<StoredHostTimingBracket>,
}

/// Result of opening a new live engine host session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BeginEngineHostSessionOutcome {
    pub session: EngineHostSession,
    pub startup_sample_id: String,
    pub recovered: Option<RecoveredEngineGap>,
}

/// One sampler step to persist atomically.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct PersistHostTimingStep {
    pub session_id: String,
    pub sample: HostClockSample,
    pub trigger: HostClockSampleTrigger,
    pub execution_id: Option<String>,
    pub start_sample_id: Option<String>,
    pub outcome: Option<BracketOutcome>,
}

/// Ids written by [`WorkDb::persist_host_timing_step`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistedHostTimingStep {
    pub sample_id: String,
    pub bracket_id: Option<String>,
}

/// Atomic orderly-shutdown input: persists the freshly read shutdown sample,
/// its optional bracket, and closes the session with that sample's clocks.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct RecordOrderlyEngineShutdown {
    pub session_id: String,
    pub sample: HostClockSample,
    pub start_sample_id: Option<String>,
    pub outcome: Option<BracketOutcome>,
}

/// Bounded indexed window read.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct HostTimingWindowQuery {
    pub host_id: String,
    pub start_wall_unix_ms: i64,
    pub end_wall_unix_ms: i64,
    #[builder(default = HOST_TIMING_WINDOW_QUERY_MAX)]
    pub limit: i64,
}

const SESSION_COLUMNS: &str = "id, host_id, session_seq, boot_id, machine_id, clock_pair, units,
     started_at_wall_unix_ms, last_observed_wall_unix_ms, last_observed_continuous_ns,
     last_observed_awake_ns, last_observed_read_uncertainty_ns, shutdown_wall_unix_ms,
     shutdown_continuous_ns, shutdown_awake_ns, shutdown_read_uncertainty_ns, exit_kind";

const SAMPLE_COLUMNS: &str = "id, session_id, host_id, boot_id, machine_id, clock_pair, units,
     wall_unix_ms, continuous_ns, awake_ns, read_uncertainty_ns, trigger, execution_id";

const BRACKET_COLUMNS: &str = "id, session_id, host_id, start_sample_id, end_sample_id,
     start_wall_unix_ms, end_wall_unix_ms, outcome, clock_pair, units, continuous_delta_ns,
     awake_delta_ns, suspended_ns, suspended_min_ns, suspended_max_ns, read_uncertainty_ns,
     epoch_discontinuity, epoch_wall_delta_ms, epoch_continuous_delta_ms, epoch_skew_ms,
     discontinuity_kind";

const AVAILABILITY_COLUMNS: &str = "id, host_id, previous_session_id, next_session_id, kind,
     lower_bound_wall_unix_ms, upper_bound_wall_unix_ms, confirmed, recovery_bracket_id";

fn ns_i64(ns: u64) -> Result<i64> {
    i64::try_from(ns).context("clock nanosecond count exceeds SQLite INTEGER")
}

fn ns_u64(ns: i64) -> Result<u64> {
    u64::try_from(ns).context("stored clock nanosecond count is negative")
}

fn clamp_window_limit(limit: i64) -> i64 {
    if limit <= 0 {
        HOST_TIMING_WINDOW_QUERY_MAX
    } else {
        limit.min(HOST_TIMING_WINDOW_QUERY_MAX)
    }
}

fn map_session(row: &Row<'_>) -> rusqlite::Result<EngineHostSession> {
    let clock_pair_raw: String = row.get(5)?;
    let clock_pair = clock_pair_raw.parse::<ClockPairKind>().map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(5, rusqlite::types::Type::Text, Box::from(err.to_string()))
    })?;
    let units_raw: String = row.get(6)?;
    let units = units_raw.parse::<ClockUnits>().map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(6, rusqlite::types::Type::Text, Box::from(err.to_string()))
    })?;
    let exit_raw: String = row.get(16)?;
    let exit_kind = exit_raw.parse::<EngineHostSessionExitKind>().map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(16, rusqlite::types::Type::Text, Box::from(err.to_string()))
    })?;
    let last_continuous: i64 = row.get(9)?;
    let last_awake: i64 = row.get(10)?;
    let last_uncertainty: i64 = row.get(11)?;
    let shutdown_continuous: Option<i64> = row.get(13)?;
    let shutdown_awake: Option<i64> = row.get(14)?;
    let shutdown_uncertainty: Option<i64> = row.get(15)?;
    Ok(EngineHostSession {
        id: row.get(0)?,
        host_id: row.get(1)?,
        session_seq: row.get(2)?,
        boot_id: row.get(3)?,
        machine_id: row.get(4)?,
        clock_pair,
        units,
        started_at_wall_unix_ms: row.get(7)?,
        last_observed_wall_unix_ms: row.get(8)?,
        last_observed_continuous_ns: ns_u64(last_continuous).map_err(|err| {
            rusqlite::Error::FromSqlConversionFailure(9, rusqlite::types::Type::Integer, Box::from(err.to_string()))
        })?,
        last_observed_awake_ns: ns_u64(last_awake).map_err(|err| {
            rusqlite::Error::FromSqlConversionFailure(10, rusqlite::types::Type::Integer, Box::from(err.to_string()))
        })?,
        last_observed_read_uncertainty_ns: ns_u64(last_uncertainty).map_err(|err| {
            rusqlite::Error::FromSqlConversionFailure(11, rusqlite::types::Type::Integer, Box::from(err.to_string()))
        })?,
        shutdown_wall_unix_ms: row.get(12)?,
        shutdown_continuous_ns: shutdown_continuous.map(ns_u64).transpose().map_err(|err| {
            rusqlite::Error::FromSqlConversionFailure(13, rusqlite::types::Type::Integer, Box::from(err.to_string()))
        })?,
        shutdown_awake_ns: shutdown_awake.map(ns_u64).transpose().map_err(|err| {
            rusqlite::Error::FromSqlConversionFailure(14, rusqlite::types::Type::Integer, Box::from(err.to_string()))
        })?,
        shutdown_read_uncertainty_ns: shutdown_uncertainty.map(ns_u64).transpose().map_err(|err| {
            rusqlite::Error::FromSqlConversionFailure(15, rusqlite::types::Type::Integer, Box::from(err.to_string()))
        })?,
        exit_kind,
    })
}

fn map_sample(row: &Row<'_>) -> rusqlite::Result<StoredHostClockSample> {
    let clock_pair_raw: String = row.get(5)?;
    let clock_pair = clock_pair_raw.parse::<ClockPairKind>().map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(5, rusqlite::types::Type::Text, Box::from(err.to_string()))
    })?;
    let units_raw: String = row.get(6)?;
    let units = units_raw.parse::<ClockUnits>().map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(6, rusqlite::types::Type::Text, Box::from(err.to_string()))
    })?;
    let trigger_raw: String = row.get(11)?;
    let trigger = trigger_raw.parse::<HostClockSampleTrigger>().map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(11, rusqlite::types::Type::Text, Box::from(err.to_string()))
    })?;
    let continuous: i64 = row.get(8)?;
    let awake: i64 = row.get(9)?;
    let uncertainty: i64 = row.get(10)?;
    let host_id: String = row.get(2)?;
    let boot_id: String = row.get(3)?;
    let machine_id: Option<String> = row.get(4)?;
    let mut identity = HostIdentity::new(host_id, boot_id);
    if let Some(machine_id) = machine_id {
        identity = identity.with_machine_id(machine_id);
    }
    Ok(StoredHostClockSample {
        id: row.get(0)?,
        session_id: row.get(1)?,
        sample: HostClockSample {
            identity,
            clock_pair,
            units,
            wall_unix_ms: row.get(7)?,
            continuous_ns: ns_u64(continuous).map_err(|err| {
                rusqlite::Error::FromSqlConversionFailure(8, rusqlite::types::Type::Integer, Box::from(err.to_string()))
            })?,
            awake_ns: ns_u64(awake).map_err(|err| {
                rusqlite::Error::FromSqlConversionFailure(9, rusqlite::types::Type::Integer, Box::from(err.to_string()))
            })?,
            read_uncertainty_ns: ns_u64(uncertainty).map_err(|err| {
                rusqlite::Error::FromSqlConversionFailure(
                    10,
                    rusqlite::types::Type::Integer,
                    Box::from(err.to_string()),
                )
            })?,
        },
        trigger,
        execution_id: row.get(12)?,
    })
}

fn map_bracket(row: &Row<'_>) -> rusqlite::Result<StoredHostTimingBracket> {
    let outcome_raw: String = row.get(7)?;
    let outcome = outcome_raw.parse::<StoredHostTimingBracketOutcome>().map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(7, rusqlite::types::Type::Text, Box::from(err.to_string()))
    })?;
    let clock_pair_raw: Option<String> = row.get(8)?;
    let clock_pair = clock_pair_raw
        .as_deref()
        .map(str::parse::<ClockPairKind>)
        .transpose()
        .map_err(|err| {
            rusqlite::Error::FromSqlConversionFailure(8, rusqlite::types::Type::Text, Box::from(err.to_string()))
        })?;
    let units_raw: String = row.get(9)?;
    let units = units_raw.parse::<ClockUnits>().map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(9, rusqlite::types::Type::Text, Box::from(err.to_string()))
    })?;
    let discontinuity_raw: Option<String> = row.get(20)?;
    let discontinuity = discontinuity_raw
        .as_deref()
        .map(serde_json::from_str::<BracketDiscontinuity>)
        .transpose()
        .map_err(|err| {
            rusqlite::Error::FromSqlConversionFailure(20, rusqlite::types::Type::Text, Box::from(err.to_string()))
        })?;
    let host_id: String = row.get(2)?;
    let measured = if outcome == StoredHostTimingBracketOutcome::Measured {
        let sql_u64 = |idx: usize, value: i64| {
            ns_u64(value).map_err(|err| {
                rusqlite::Error::FromSqlConversionFailure(
                    idx,
                    rusqlite::types::Type::Integer,
                    Box::from(err.to_string()),
                )
            })
        };
        let continuous: i64 = row.get(10)?;
        let awake: i64 = row.get(11)?;
        let suspended: i64 = row.get(12)?;
        let suspended_min: i64 = row.get(13)?;
        let suspended_max: i64 = row.get(14)?;
        let uncertainty: i64 = row.get(15)?;
        let epoch = if row.get::<_, i64>(16)? != 0 {
            let continuous_delta: i64 = row.get(18)?;
            Some(boss_host_suspension::EpochDiscontinuity {
                wall_delta_ms: row.get(17)?,
                continuous_delta_ms: sql_u64(18, continuous_delta)?,
                skew_ms: row.get(19)?,
            })
        } else {
            None
        };
        Some(SampleBracket {
            identity: HostIdentity::new(host_id.clone(), String::new()),
            clock_pair: clock_pair.ok_or_else(|| {
                rusqlite::Error::FromSqlConversionFailure(
                    8,
                    rusqlite::types::Type::Text,
                    Box::from("measured bracket is missing clock_pair"),
                )
            })?,
            units,
            start_wall_unix_ms: row.get(5)?,
            end_wall_unix_ms: row.get(6)?,
            continuous_delta_ns: sql_u64(10, continuous)?,
            awake_delta_ns: sql_u64(11, awake)?,
            suspended_ns: sql_u64(12, suspended)?,
            suspended_min_ns: sql_u64(13, suspended_min)?,
            suspended_max_ns: sql_u64(14, suspended_max)?,
            read_uncertainty_ns: sql_u64(15, uncertainty)?,
            epoch_discontinuity: epoch,
        })
    } else {
        None
    };
    Ok(StoredHostTimingBracket {
        id: row.get(0)?,
        session_id: row.get(1)?,
        host_id,
        start_sample_id: row.get(3)?,
        end_sample_id: row.get(4)?,
        start_wall_unix_ms: row.get(5)?,
        end_wall_unix_ms: row.get(6)?,
        outcome,
        clock_pair,
        units,
        measured,
        discontinuity,
    })
}

fn map_availability(row: &Row<'_>) -> rusqlite::Result<EngineAvailabilityInterval> {
    let kind_raw: String = row.get(4)?;
    let kind = kind_raw.parse::<EngineAvailabilityKind>().map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(4, rusqlite::types::Type::Text, Box::from(err.to_string()))
    })?;
    let confirmed: i64 = row.get(7)?;
    Ok(EngineAvailabilityInterval {
        id: row.get(0)?,
        host_id: row.get(1)?,
        previous_session_id: row.get(2)?,
        next_session_id: row.get(3)?,
        kind,
        lower_bound_wall_unix_ms: row.get(5)?,
        upper_bound_wall_unix_ms: row.get(6)?,
        confirmed: confirmed != 0,
        recovery_bracket_id: row.get(8)?,
    })
}

fn recovery_anchor_sample(session: &EngineHostSession) -> HostClockSample {
    let mut identity = HostIdentity::new(session.host_id.clone(), session.boot_id.clone());
    if let Some(machine_id) = &session.machine_id {
        identity = identity.with_machine_id(machine_id.clone());
    }
    if session.exit_kind == EngineHostSessionExitKind::OrderlyShutdown
        && let (Some(wall), Some(continuous), Some(awake), Some(uncertainty)) = (
            session.shutdown_wall_unix_ms,
            session.shutdown_continuous_ns,
            session.shutdown_awake_ns,
            session.shutdown_read_uncertainty_ns,
        )
    {
        return HostClockSample {
            identity,
            clock_pair: session.clock_pair,
            units: session.units,
            wall_unix_ms: wall,
            continuous_ns: continuous,
            awake_ns: awake,
            read_uncertainty_ns: uncertainty,
        };
    }
    HostClockSample {
        identity,
        clock_pair: session.clock_pair,
        units: session.units,
        wall_unix_ms: session.last_observed_wall_unix_ms,
        continuous_ns: session.last_observed_continuous_ns,
        awake_ns: session.last_observed_awake_ns,
        read_uncertainty_ns: session.last_observed_read_uncertainty_ns,
    }
}

fn insert_sample_in_tx(
    tx: &rusqlite::Transaction<'_>,
    session_id: &str,
    sample: &HostClockSample,
    trigger: HostClockSampleTrigger,
    execution_id: Option<&str>,
) -> Result<String> {
    let id = next_id("hcs");
    tx.execute(
        "INSERT INTO host_clock_samples (
             id, session_id, host_id, boot_id, machine_id, clock_pair, units,
             wall_unix_ms, continuous_ns, awake_ns, read_uncertainty_ns, trigger, execution_id
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
        params![
            id,
            session_id,
            sample.identity.host_id,
            sample.identity.boot_id,
            sample.identity.machine_id,
            sample.clock_pair.as_str(),
            sample.units.as_str(),
            sample.wall_unix_ms,
            ns_i64(sample.continuous_ns)?,
            ns_i64(sample.awake_ns)?,
            ns_i64(sample.read_uncertainty_ns)?,
            trigger.as_str(),
            execution_id,
        ],
    )?;
    Ok(id)
}

fn touch_session_last_observed(
    tx: &rusqlite::Transaction<'_>,
    session_id: &str,
    sample: &HostClockSample,
) -> Result<()> {
    // Only advance last-observed clocks while the session is still live, and
    // never move continuous_ns backwards within the same (boot_id, clock_pair).
    tx.execute(
        "UPDATE engine_host_sessions
         SET last_observed_wall_unix_ms = ?2,
             last_observed_continuous_ns = ?3,
             last_observed_awake_ns = ?4,
             last_observed_read_uncertainty_ns = ?5,
             boot_id = ?6,
             machine_id = ?7,
             clock_pair = ?8,
             units = ?9
         WHERE id = ?1
           AND exit_kind = 'live'
           AND (
               boot_id != ?6
               OR clock_pair != ?8
               OR ?3 >= last_observed_continuous_ns
           )",
        params![
            session_id,
            sample.wall_unix_ms,
            ns_i64(sample.continuous_ns)?,
            ns_i64(sample.awake_ns)?,
            ns_i64(sample.read_uncertainty_ns)?,
            sample.identity.boot_id,
            sample.identity.machine_id,
            sample.clock_pair.as_str(),
            sample.units.as_str(),
        ],
    )?;
    Ok(())
}

#[derive(bon::Builder)]
struct BracketInsert<'a> {
    session_id: &'a str,
    host_id: &'a str,
    start_sample_id: Option<&'a str>,
    end_sample_id: Option<&'a str>,
    start_wall_unix_ms: i64,
    end_wall_unix_ms: i64,
    outcome: &'a BracketOutcome,
}

fn insert_outcome_in_tx(tx: &rusqlite::Transaction<'_>, insert: BracketInsert<'_>) -> Result<String> {
    let id = next_id("hsb");
    match insert.outcome {
        BracketOutcome::Measured(bracket) => {
            let epoch = bracket.epoch_discontinuity;
            let epoch_continuous_delta_ms = epoch
                .map(|e| i64::try_from(e.continuous_delta_ms).context("epoch continuous delta exceeds SQLite INTEGER"))
                .transpose()?;
            tx.execute(
                "INSERT INTO host_suspension_brackets (
                     id, session_id, host_id, start_sample_id, end_sample_id,
                     start_wall_unix_ms, end_wall_unix_ms, outcome, clock_pair, units,
                     continuous_delta_ns, awake_delta_ns, suspended_ns, suspended_min_ns,
                     suspended_max_ns, read_uncertainty_ns, epoch_discontinuity,
                     epoch_wall_delta_ms, epoch_continuous_delta_ms, epoch_skew_ms,
                     discontinuity_kind
                 ) VALUES (
                     ?1, ?2, ?3, ?4, ?5, ?6, ?7, 'measured', ?8, ?9,
                     ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, NULL
                 )",
                params![
                    id,
                    insert.session_id,
                    insert.host_id,
                    insert.start_sample_id,
                    insert.end_sample_id,
                    bracket.start_wall_unix_ms,
                    bracket.end_wall_unix_ms,
                    bracket.clock_pair.as_str(),
                    bracket.units.as_str(),
                    ns_i64(bracket.continuous_delta_ns)?,
                    ns_i64(bracket.awake_delta_ns)?,
                    ns_i64(bracket.suspended_ns)?,
                    ns_i64(bracket.suspended_min_ns)?,
                    ns_i64(bracket.suspended_max_ns)?,
                    ns_i64(bracket.read_uncertainty_ns)?,
                    i64::from(epoch.is_some()),
                    epoch.map(|e| e.wall_delta_ms),
                    epoch_continuous_delta_ms,
                    epoch.map(|e| e.skew_ms),
                ],
            )?;
        }
        BracketOutcome::Discontinuity(discontinuity) => {
            let kind = serde_json::to_string(discontinuity).context("serialize bracket discontinuity")?;
            tx.execute(
                "INSERT INTO host_suspension_brackets (
                     id, session_id, host_id, start_sample_id, end_sample_id,
                     start_wall_unix_ms, end_wall_unix_ms, outcome, clock_pair, units,
                     continuous_delta_ns, awake_delta_ns, suspended_ns, suspended_min_ns,
                     suspended_max_ns, read_uncertainty_ns, epoch_discontinuity,
                     epoch_wall_delta_ms, epoch_continuous_delta_ms, epoch_skew_ms,
                     discontinuity_kind
                 ) VALUES (
                     ?1, ?2, ?3, ?4, ?5, ?6, ?7, 'discontinuity', NULL, 'ns',
                     NULL, NULL, NULL, NULL, NULL, NULL, 0, NULL, NULL, NULL, ?8
                 )",
                params![
                    id,
                    insert.session_id,
                    insert.host_id,
                    insert.start_sample_id,
                    insert.end_sample_id,
                    insert.start_wall_unix_ms,
                    insert.end_wall_unix_ms,
                    kind,
                ],
            )?;
        }
    }
    Ok(id)
}

fn load_session(conn: &Connection, session_id: &str) -> Result<EngineHostSession> {
    conn.query_row(
        &format!("SELECT {SESSION_COLUMNS} FROM engine_host_sessions WHERE id = ?1"),
        params![session_id],
        map_session,
    )
    .optional()?
    .with_context(|| format!("engine host session {session_id} was not found"))
}

fn load_latest_session(conn: &Connection, host_id: &str) -> Result<Option<EngineHostSession>> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT {SESSION_COLUMNS} FROM engine_host_sessions
                 WHERE host_id = ?1
                 ORDER BY session_seq DESC, rowid DESC
                 LIMIT 1"
            ),
            params![host_id],
            map_session,
        )
        .optional()?)
}

fn availability_interval_exists(conn: &Connection, previous_session_id: &str) -> Result<bool> {
    let exists: i64 = conn.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM engine_availability_intervals
             WHERE previous_session_id = ?1
         )",
        params![previous_session_id],
        |row| row.get(0),
    )?;
    Ok(exists != 0)
}

fn next_session_seq(tx: &rusqlite::Transaction<'_>, host_id: &str) -> Result<i64> {
    let seq: i64 = tx.query_row(
        "SELECT COALESCE(MAX(session_seq), 0) + 1 FROM engine_host_sessions WHERE host_id = ?1",
        params![host_id],
        |row| row.get(0),
    )?;
    Ok(seq)
}

fn close_all_live_sessions_uncertain(tx: &rusqlite::Transaction<'_>, host_id: &str) -> Result<()> {
    tx.execute(
        "UPDATE engine_host_sessions
         SET exit_kind = 'uncertain_exit'
         WHERE host_id = ?1 AND exit_kind = 'live'",
        params![host_id],
    )?;
    Ok(())
}

fn load_bracket(conn: &Connection, bracket_id: &str) -> Result<StoredHostTimingBracket> {
    conn.query_row(
        &format!("SELECT {BRACKET_COLUMNS} FROM host_suspension_brackets WHERE id = ?1"),
        params![bracket_id],
        map_bracket,
    )
    .with_context(|| format!("host timing bracket {bracket_id} was not found"))
}

fn load_availability(conn: &Connection, interval_id: &str) -> Result<EngineAvailabilityInterval> {
    conn.query_row(
        &format!("SELECT {AVAILABILITY_COLUMNS} FROM engine_availability_intervals WHERE id = ?1"),
        params![interval_id],
        map_availability,
    )
    .with_context(|| format!("engine availability interval {interval_id} was not found"))
}

#[derive(bon::Builder)]
struct AvailabilityInsert<'a> {
    host_id: &'a str,
    previous_session_id: &'a str,
    next_session_id: &'a str,
    kind: EngineAvailabilityKind,
    lower_bound_wall_unix_ms: i64,
    upper_bound_wall_unix_ms: i64,
    recovery_bracket_id: Option<&'a str>,
}

fn insert_availability_in_tx(tx: &rusqlite::Transaction<'_>, insert: AvailabilityInsert<'_>) -> Result<String> {
    let id = next_id("eai");
    tx.execute(
        "INSERT INTO engine_availability_intervals (
             id, host_id, previous_session_id, next_session_id, kind,
             lower_bound_wall_unix_ms, upper_bound_wall_unix_ms, confirmed, recovery_bracket_id
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            id,
            insert.host_id,
            insert.previous_session_id,
            insert.next_session_id,
            insert.kind.as_str(),
            insert.lower_bound_wall_unix_ms,
            insert.upper_bound_wall_unix_ms,
            i64::from(insert.kind.confirmed()),
            insert.recovery_bracket_id,
        ],
    )?;
    Ok(id)
}

fn insert_bracket_for_step_in_tx(
    tx: &rusqlite::Transaction<'_>,
    session_id: &str,
    sample: &HostClockSample,
    start_sample_id: Option<&str>,
    end_sample_id: &str,
    outcome: &BracketOutcome,
) -> Result<String> {
    let start_wall = if let Some(start_id) = start_sample_id {
        tx.query_row(
            "SELECT wall_unix_ms FROM host_clock_samples WHERE id = ?1",
            params![start_id],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(sample.wall_unix_ms)
    } else {
        sample.wall_unix_ms
    };
    insert_outcome_in_tx(
        tx,
        BracketInsert {
            session_id,
            host_id: &sample.identity.host_id,
            start_sample_id,
            end_sample_id: Some(end_sample_id),
            start_wall_unix_ms: start_wall,
            end_wall_unix_ms: sample.wall_unix_ms,
            outcome,
        },
    )
}

pub(super) fn query_host_suspension_brackets(
    conn: &Connection,
    host_id: &str,
    start_wall_unix_ms: i64,
    end_wall_unix_ms: i64,
    limit: Option<i64>,
) -> Result<Vec<StoredHostTimingBracket>> {
    let limit = limit.map(clamp_window_limit).unwrap_or(-1);
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {BRACKET_COLUMNS} FROM host_suspension_brackets
         WHERE host_id = ?1
           AND window_end_wall_unix_ms >= ?2
           AND window_start_wall_unix_ms <= ?3
         ORDER BY window_start_wall_unix_ms ASC, window_end_wall_unix_ms ASC, id ASC
         LIMIT ?4"
    ))?;
    let rows = stmt
        .query_map(
            params![host_id, start_wall_unix_ms, end_wall_unix_ms, limit],
            map_bracket,
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

pub(super) fn query_engine_availability_intervals(
    conn: &Connection,
    host_id: &str,
    start_wall_unix_ms: i64,
    end_wall_unix_ms: i64,
    limit: Option<i64>,
) -> Result<Vec<EngineAvailabilityInterval>> {
    let limit = limit.map(clamp_window_limit).unwrap_or(-1);
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {AVAILABILITY_COLUMNS} FROM engine_availability_intervals
         WHERE host_id = ?1
           AND window_end_wall_unix_ms >= ?2
           AND window_start_wall_unix_ms <= ?3
         ORDER BY window_start_wall_unix_ms ASC, id ASC
         LIMIT ?4"
    ))?;
    let rows = stmt
        .query_map(
            params![host_id, start_wall_unix_ms, end_wall_unix_ms, limit],
            map_availability,
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Unix epoch seconds when host-timing instrumentation was installed, or
    /// `None` if the stamp is absent.
    pub fn host_timing_since(&self) -> Result<Option<i64>> {
        let conn = self.connect()?;
        read_metadata_epoch(&conn, HOST_TIMING_SINCE_METADATA_KEY)
    }

    /// Most recently started session for `host_id` (by monotonic sequence /
    /// insertion order, immune to backward wall-clock steps).
    pub fn latest_engine_host_session(&self, host_id: &str) -> Result<Option<EngineHostSession>> {
        let conn = self.connect()?;
        load_latest_session(&conn, host_id)
    }

    /// Close any previous live session, record availability bounds for the
    /// immediately preceding session if not yet recovered, and open a new live
    /// session around `input.sample`.
    ///
    /// A leftover live session (or a session closed as `uncertain_exit` after a
    /// failed shutdown read) is treated as an unconfirmed uncertain exit
    /// bounded by last-observed → this startup. An orderly shutdown with a
    /// persisted shutdown sample becomes a confirmed unavailability interval.
    /// Same-boot recovery may store a measured suspension quantity; a reboot or
    /// clock reset stores a discontinuity instead of sleep.
    pub fn begin_engine_host_session(&self, input: OpenEngineHostSession) -> Result<BeginEngineHostSessionOutcome> {
        let sample = input.sample;
        let host_id = sample.identity.host_id.clone();
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let previous = load_latest_session(&tx, &host_id)?;
        let session_seq = next_session_seq(&tx, &host_id)?;
        // Close any leftover live row for this host regardless of wall-clock
        // ordering so a backward wall step can never wedge future startups on
        // the unique live-session index.
        close_all_live_sessions_uncertain(&tx, &host_id)?;

        let session_id = next_id("ehs");
        tx.execute(
            "INSERT INTO engine_host_sessions (
                 id, host_id, session_seq, boot_id, machine_id, clock_pair, units,
                 started_at_wall_unix_ms, last_observed_wall_unix_ms,
                 last_observed_continuous_ns, last_observed_awake_ns,
                 last_observed_read_uncertainty_ns, exit_kind
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8, ?9, ?10, ?11, 'live')",
            params![
                session_id,
                host_id,
                session_seq,
                sample.identity.boot_id,
                sample.identity.machine_id,
                sample.clock_pair.as_str(),
                sample.units.as_str(),
                sample.wall_unix_ms,
                ns_i64(sample.continuous_ns)?,
                ns_i64(sample.awake_ns)?,
                ns_i64(sample.read_uncertainty_ns)?,
            ],
        )?;

        let mut recovered = None;
        if let Some(previous) = previous
            && !availability_interval_exists(&tx, &previous.id)?
        {
            let previous_anchor = recovery_anchor_sample(&previous);
            let recovery_sample_id = insert_sample_in_tx(
                &tx,
                &session_id,
                &previous_anchor,
                HostClockSampleTrigger::Recovery,
                None,
            )?;
            let startup_sample_id =
                insert_sample_in_tx(&tx, &session_id, &sample, HostClockSampleTrigger::Startup, None)?;
            let recovery_outcome = evaluate_bracket(&previous_anchor, &sample, &input.bracket);
            let recovery_bracket_id = insert_outcome_in_tx(
                &tx,
                BracketInsert {
                    session_id: &session_id,
                    host_id: &host_id,
                    start_sample_id: Some(&recovery_sample_id),
                    end_sample_id: Some(&startup_sample_id),
                    start_wall_unix_ms: previous_anchor.wall_unix_ms,
                    end_wall_unix_ms: sample.wall_unix_ms,
                    outcome: &recovery_outcome,
                },
            )?;
            let (kind, lower) = match (previous.exit_kind, previous.shutdown_wall_unix_ms) {
                (EngineHostSessionExitKind::OrderlyShutdown, Some(shutdown_wall)) => {
                    (EngineAvailabilityKind::OrderlyUnavailable, shutdown_wall)
                }
                _ => (
                    EngineAvailabilityKind::UncertainExit,
                    previous.last_observed_wall_unix_ms,
                ),
            };
            let interval_id = insert_availability_in_tx(
                &tx,
                AvailabilityInsert {
                    host_id: &host_id,
                    previous_session_id: &previous.id,
                    next_session_id: &session_id,
                    kind,
                    lower_bound_wall_unix_ms: lower,
                    upper_bound_wall_unix_ms: sample.wall_unix_ms,
                    recovery_bracket_id: Some(&recovery_bracket_id),
                },
            )?;
            let previous_exit_kind = match previous.exit_kind {
                EngineHostSessionExitKind::Live => EngineHostSessionExitKind::UncertainExit,
                other => other,
            };
            recovered = Some(RecoveredEngineGap {
                previous_session_id: previous.id,
                previous_exit_kind,
                availability: load_availability(&tx, &interval_id)?,
                recovery_bracket: Some(load_bracket(&tx, &recovery_bracket_id)?),
            });
            let session = load_session(&tx, &session_id)?;
            tx.commit()?;
            return Ok(BeginEngineHostSessionOutcome {
                session,
                startup_sample_id,
                recovered,
            });
        }

        let startup_sample_id = insert_sample_in_tx(&tx, &session_id, &sample, HostClockSampleTrigger::Startup, None)?;
        let session = load_session(&tx, &session_id)?;
        tx.commit()?;
        Ok(BeginEngineHostSessionOutcome {
            session,
            startup_sample_id,
            recovered,
        })
    }

    /// Persist one sample, refresh the session's last-observed clocks
    /// monotonically, and store a measured bracket or discontinuity when
    /// `outcome` is present. Rejects writes to sessions that are no longer
    /// `live`.
    pub fn persist_host_timing_step(&self, step: PersistHostTimingStep) -> Result<PersistedHostTimingStep> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let session = load_session(&tx, &step.session_id)?;
        anyhow::ensure!(
            session.exit_kind == EngineHostSessionExitKind::Live,
            "engine host session {} is not live (exit_kind={})",
            step.session_id,
            session.exit_kind.as_str()
        );
        let sample_id = insert_sample_in_tx(
            &tx,
            &step.session_id,
            &step.sample,
            step.trigger,
            step.execution_id.as_deref(),
        )?;
        touch_session_last_observed(&tx, &step.session_id, &step.sample)?;
        let bracket_id = if let Some(outcome) = &step.outcome {
            Some(insert_bracket_for_step_in_tx(
                &tx,
                &step.session_id,
                &step.sample,
                step.start_sample_id.as_deref(),
                &sample_id,
                outcome,
            )?)
        } else {
            None
        };
        tx.commit()?;
        Ok(PersistedHostTimingStep { sample_id, bracket_id })
    }

    /// Atomically persist a freshly read shutdown sample (and optional bracket)
    /// and mark the live session as `orderly_shutdown` using that sample's
    /// clocks. Never promotes an older `last_observed_*` reading into a
    /// confirmed shutdown timestamp. Idempotent when the session is already
    /// `orderly_shutdown`.
    pub fn record_orderly_engine_shutdown(&self, input: RecordOrderlyEngineShutdown) -> Result<EngineHostSession> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing = load_session(&tx, &input.session_id)?;
        match existing.exit_kind {
            EngineHostSessionExitKind::OrderlyShutdown => {
                tx.commit()?;
                return Ok(existing);
            }
            EngineHostSessionExitKind::UncertainExit => {
                bail!(
                    "engine host session {} already ended as an uncertain exit",
                    input.session_id
                );
            }
            EngineHostSessionExitKind::Live => {}
        }
        let sample_id = insert_sample_in_tx(
            &tx,
            &input.session_id,
            &input.sample,
            HostClockSampleTrigger::Shutdown,
            None,
        )?;
        touch_session_last_observed(&tx, &input.session_id, &input.sample)?;
        if let Some(outcome) = &input.outcome {
            insert_bracket_for_step_in_tx(
                &tx,
                &input.session_id,
                &input.sample,
                input.start_sample_id.as_deref(),
                &sample_id,
                outcome,
            )?;
        }
        tx.execute(
            "UPDATE engine_host_sessions
             SET exit_kind = 'orderly_shutdown',
                 shutdown_wall_unix_ms = ?2,
                 shutdown_continuous_ns = ?3,
                 shutdown_awake_ns = ?4,
                 shutdown_read_uncertainty_ns = ?5
             WHERE id = ?1 AND exit_kind = 'live'",
            params![
                input.session_id,
                input.sample.wall_unix_ms,
                ns_i64(input.sample.continuous_ns)?,
                ns_i64(input.sample.awake_ns)?,
                ns_i64(input.sample.read_uncertainty_ns)?,
            ],
        )?;
        let session = load_session(&tx, &input.session_id)?;
        tx.commit()?;
        Ok(session)
    }

    /// Close a live session as `uncertain_exit` without recording `shutdown_*`
    /// timestamps (used when a final shutdown clock read or orderly-shutdown
    /// persistence fails so the ledger never invents a confirmed shutdown
    /// edge from a stale observation).
    pub fn record_uncertain_engine_shutdown(&self, session_id: &str) -> Result<EngineHostSession> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing = load_session(&tx, session_id)?;
        if existing.exit_kind != EngineHostSessionExitKind::Live {
            tx.commit()?;
            return Ok(existing);
        }
        tx.execute(
            "UPDATE engine_host_sessions
             SET exit_kind = 'uncertain_exit'
             WHERE id = ?1 AND exit_kind = 'live'",
            params![session_id],
        )?;
        let session = load_session(&tx, session_id)?;
        tx.commit()?;
        Ok(session)
    }

    /// Non-terminal executions currently attributed to `host_id`.
    pub fn live_execution_ids_for_host(&self, host_id: &str) -> Result<Vec<String>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT id FROM work_executions
             WHERE COALESCE(host_id, 'local') = ?1
               AND status IN ('running', 'waiting_human')
             ORDER BY started_at ASC, id ASC",
        )?;
        let rows = stmt
            .query_map(params![host_id], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Non-terminal executions on `host_id` that have no start-boundary
    /// evidence (`execution_start`, `execution_recovery`, or
    /// `execution_uncertain`) in `session_id`.
    pub fn live_execution_ids_missing_start_samples(&self, host_id: &str, session_id: &str) -> Result<Vec<String>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT we.id FROM work_executions we
             WHERE COALESCE(we.host_id, 'local') = ?1
               AND we.status IN ('running', 'waiting_human')
               AND NOT EXISTS (
                   SELECT 1 FROM host_clock_samples s
                    WHERE s.execution_id = we.id
                      AND s.session_id = ?2
                      AND s.trigger IN ('execution_start', 'execution_recovery', 'execution_uncertain')
               )
             ORDER BY we.started_at ASC, we.id ASC",
        )?;
        let rows = stmt
            .query_map(params![host_id, session_id], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Clock samples in `[start, end]` for `query.host_id`, oldest first.
    pub fn list_host_clock_samples(&self, query: HostTimingWindowQuery) -> Result<Vec<StoredHostClockSample>> {
        let conn = self.connect()?;
        let limit = clamp_window_limit(query.limit);
        let mut stmt = conn.prepare(&format!(
            "SELECT {SAMPLE_COLUMNS} FROM host_clock_samples
             WHERE host_id = ?1
               AND wall_unix_ms >= ?2
               AND wall_unix_ms <= ?3
             ORDER BY wall_unix_ms ASC, id ASC
             LIMIT ?4"
        ))?;
        let rows = stmt
            .query_map(
                params![query.host_id, query.start_wall_unix_ms, query.end_wall_unix_ms, limit],
                map_sample,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Suspension brackets overlapping `[start, end]` for `query.host_id`,
    /// including reversed windows caused by backward wall-clock steps.
    pub fn list_host_suspension_brackets(&self, query: HostTimingWindowQuery) -> Result<Vec<StoredHostTimingBracket>> {
        let conn = self.connect()?;
        query_host_suspension_brackets(
            &conn,
            &query.host_id,
            query.start_wall_unix_ms,
            query.end_wall_unix_ms,
            Some(query.limit),
        )
    }

    /// Engine-availability intervals overlapping `[start, end]` for
    /// `query.host_id`, including reversed windows caused by backward
    /// wall-clock steps.
    pub fn list_engine_availability_intervals(
        &self,
        query: HostTimingWindowQuery,
    ) -> Result<Vec<EngineAvailabilityInterval>> {
        let conn = self.connect()?;
        query_engine_availability_intervals(
            &conn,
            &query.host_id,
            query.start_wall_unix_ms,
            query.end_wall_unix_ms,
            Some(query.limit),
        )
    }
}

#[cfg(test)]
#[path = "host_timing_tests.rs"]
mod tests;
