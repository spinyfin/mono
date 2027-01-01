//! Adaptive per-driver concurrency caps for Kiro and Amazon Bedrock.
//!
//! Each driver uses its own policy profile and metadata keys:
//!
//! - **Kiro (`kiro`)**: unlimited until a real credit-rate signal arrives
//!   (mid-session credit-rate message or a run ending on a Kiro 429 /
//!   `CREDIT_CONSUMPTION_RATE_EXCEEDED`). A signal sets a cap just below live
//!   Kiro occupancy, lowers it on later signals (never below 1), steps up
//!   additively after a configurable wall-clock quiet interval, and lifts back
//!   to unlimited once it passes the occupancy observed at the last signal.
//! - **Bedrock (`bedrock`)**: a hard cap whose live limit starts at **1**
//!   concurrent worker (`min_limit = 1`, `initial_limit = 1` in
//!   `bedrock_concurrency_config`) and may adapt up to a configurable maximum
//!   (`max_limit`, default **2**, settable from 1 to
//!   [`BEDROCK_MAX_WORKERS_UPPER_BOUND`]). Unlike Kiro, Bedrock is never
//!   uncapped and never steps up from idle wall-clock silence: stepping up
//!   requires sustained active execution time at `occupancy == limit`
//!   (`>= 30` active minutes covering `>= 100` admitted requests) with zero
//!   storm events and `< 15%` HTTP 429 share. Active time is time with a prompt
//!   in flight, waits on local commands and retries included (see the
//!   `boss-bedrock-throttle` crate docs). A window that completes without
//!   raising the limit is logged and starts again. Windows fill the same way at
//!   `max_limit`, so progress survives the maximum being raised, but only a
//!   completed window ever steps up. A throttling storm or terminal
//!   retry-exhausted Bedrock 429 steps the cap down toward 1 and clears probe
//!   progress. Disabling the default-on `bedrock_adaptive_concurrency` kill
//!   switch pins Bedrock to a static 1-worker cap.
//!
//! For both drivers, configured traffic shares are never rewritten: unpinned
//! work that hashes to a capped driver overflows onto remaining eligible
//! drivers (`REASON_ALLOCATION_OVERFLOW`), while explicit pins hold cleanly
//! until a slot frees. Running workers are untouched.

use boss_engine_driver::AgentDriver;
use boss_protocol::{
    BedrockConcurrencyLimit, BedrockMaxWorkersSetting, DRIVER_SLUG_BEDROCK, DRIVER_SLUG_KIRO, DriverTrafficSplit,
    KiroConcurrencyLimit,
};
use rusqlite::{Connection, OptionalExtension, params};

use super::*;

pub use boss_engine_storage_values::BedrockActivitySample;

const STATE_KEY: &str = "kiro_concurrency";
const CONFIG_KEY: &str = "kiro_concurrency_config";
const BEDROCK_STATE_KEY: &str = "bedrock_concurrency";
const BEDROCK_CONFIG_KEY: &str = "bedrock_concurrency_config";
/// Metadata mirror key for the default-on `bedrock_adaptive_concurrency`
/// engine feature flag. Absent or anything other than `"false"` is enabled.
pub const BEDROCK_ADAPTIVE_CONCURRENCY_FLAG: &str = "bedrock_adaptive_concurrency";
/// Metadata mirror of the telemetry kill switch, written by the app.
const BEDROCK_THROTTLE_TELEMETRY_FLAG: &str = "bedrock_throttle_telemetry";
/// Metadata mirror of the `bedrock_concurrency_cap` kill switch; absent means on.
pub const BEDROCK_CONCURRENCY_CAP_FLAG: &str = "bedrock_concurrency_cap";
/// Quiet interval after the last signal before the first additive step-up.
/// Longer than the five-minute in-place Kiro resume backoff so a recovering
/// session is not immediately joined by a new admission.
pub const DEFAULT_QUIET_INTERVAL_SECS: i64 = 10 * 60;
/// Additive increase applied after each quiet interval or qualifying probe.
pub const DEFAULT_INCREASE_STEP: u32 = 1;
/// Subtracted from occupancy (first signal) or the current cap (later
/// signals). Floor is still 1.
pub const DEFAULT_DECREASE_STEP: u32 = 1;
/// Recheck parked overflow-holds so occupancy dropping can admit work
/// before the next step-up.
pub const CONCURRENCY_RECHECK_SECS: i64 = 60;
/// Default Bedrock minimum, initial, maximum, and kill-switch static cap.
pub const DEFAULT_BEDROCK_MIN_LIMIT: u32 = 1;
pub const DEFAULT_BEDROCK_INITIAL_LIMIT: u32 = 1;
pub const DEFAULT_BEDROCK_MAX_LIMIT: u32 = 2;
pub const DEFAULT_BEDROCK_STATIC_LIMIT: u32 = 1;
/// Largest Bedrock maximum the engine accepts: the highest concurrency the
/// account's throttling was measured at (a 1-to-8 worker ramp). Comfortable
/// capacity there was far lower, so this leaves room for a raised AWS quota
/// without allowing a value nothing is known about.
pub const BEDROCK_MAX_WORKERS_UPPER_BOUND: u32 = 8;
/// Minimum active execution seconds at `occupancy == limit` before Bedrock
/// may step up when `max_limit > 1`.
pub const DEFAULT_BEDROCK_STEP_UP_ACTIVE_SECS: u64 = 30 * 60;
/// Minimum admitted (HTTP 2xx) requests in the probe window before Bedrock
/// may step up when `max_limit > 1`.
pub const DEFAULT_BEDROCK_STEP_UP_MIN_ADMITTED: u64 = 100;
/// Maximum HTTP 429 share (strictly less than, in basis points: 1500 = 15.00%)
/// required for Bedrock step-up.
pub const DEFAULT_BEDROCK_STEP_UP_MAX_THROTTLED_BPS: u32 = 1500;
/// Default per-attempt cooldown after a terminal retry-exhausted Bedrock 429
/// (full token-bucket refill).
pub const DEFAULT_BEDROCK_RATE_LIMIT_COOLDOWN_SECS: i64 = 90;
const LAST_SIGNAL_MAX_BYTES: usize = 512;

const LIVE_DRIVER_STATUSES: &str = "'claimed','running','waiting_human'";

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct KiroConcurrencyConfig {
    pub quiet_interval_secs: i64,
    pub increase_step: u32,
    pub decrease_step: u32,
}

impl Default for KiroConcurrencyConfig {
    fn default() -> Self {
        Self {
            quiet_interval_secs: DEFAULT_QUIET_INTERVAL_SECS,
            increase_step: DEFAULT_INCREASE_STEP,
            decrease_step: DEFAULT_DECREASE_STEP,
        }
    }
}

impl KiroConcurrencyConfig {
    fn clamped(&self) -> Self {
        Self {
            quiet_interval_secs: self.quiet_interval_secs.max(1),
            increase_step: self.increase_step.max(1),
            decrease_step: self.decrease_step.max(1),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct StoredLimit {
    limit: u32,
    occupancy_at_signal: u32,
    last_signal_epoch_s: i64,
    next_increase_epoch_s: i64,
    last_signal: String,
}

/// Configurable bounds and activity-gated probing thresholds for Bedrock's
/// concurrency limiter, stored in `metadata['bedrock_concurrency_config']`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, bon::Builder)]
#[serde(default)]
pub struct BedrockConcurrencyConfig {
    #[builder(default = DEFAULT_BEDROCK_MIN_LIMIT)]
    pub min_limit: u32,
    #[builder(default = DEFAULT_BEDROCK_INITIAL_LIMIT)]
    pub initial_limit: u32,
    #[builder(default = DEFAULT_BEDROCK_MAX_LIMIT)]
    pub max_limit: u32,
    #[builder(default = DEFAULT_INCREASE_STEP)]
    pub increase_step: u32,
    #[builder(default = DEFAULT_DECREASE_STEP)]
    pub decrease_step: u32,
    #[builder(default = DEFAULT_BEDROCK_STEP_UP_ACTIVE_SECS)]
    pub step_up_min_active_secs: u64,
    #[builder(default = DEFAULT_BEDROCK_STEP_UP_MIN_ADMITTED)]
    pub step_up_min_admitted_requests: u64,
    /// Strict upper bound on HTTP 429 share in basis points (`1500` = `< 15%`).
    #[builder(default = DEFAULT_BEDROCK_STEP_UP_MAX_THROTTLED_BPS)]
    pub step_up_max_throttled_bps: u32,
}

impl Default for BedrockConcurrencyConfig {
    fn default() -> Self {
        Self {
            min_limit: DEFAULT_BEDROCK_MIN_LIMIT,
            initial_limit: DEFAULT_BEDROCK_INITIAL_LIMIT,
            max_limit: DEFAULT_BEDROCK_MAX_LIMIT,
            increase_step: DEFAULT_INCREASE_STEP,
            decrease_step: DEFAULT_DECREASE_STEP,
            step_up_min_active_secs: DEFAULT_BEDROCK_STEP_UP_ACTIVE_SECS,
            step_up_min_admitted_requests: DEFAULT_BEDROCK_STEP_UP_MIN_ADMITTED,
            step_up_max_throttled_bps: DEFAULT_BEDROCK_STEP_UP_MAX_THROTTLED_BPS,
        }
    }
}

impl BedrockConcurrencyConfig {
    fn clamped(&self) -> Self {
        let max_limit = self.max_limit.clamp(1, BEDROCK_MAX_WORKERS_UPPER_BOUND);
        let min_limit = self.min_limit.clamp(1, max_limit);
        let initial_limit = self.initial_limit.clamp(min_limit, max_limit);
        Self {
            min_limit,
            initial_limit,
            max_limit,
            increase_step: self.increase_step.max(1),
            decrease_step: self.decrease_step.max(1),
            step_up_min_active_secs: self.step_up_min_active_secs.max(1),
            step_up_min_admitted_requests: self.step_up_min_admitted_requests.max(1),
            step_up_max_throttled_bps: self.step_up_max_throttled_bps.min(10_000),
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct BedrockProbeWindow {
    probe_active_ms: u64,
    probe_admitted_requests: u64,
    probe_throttled_attempts: u64,
}

impl BedrockProbeWindow {
    /// Active time without a single request cannot have come from a working
    /// run, so it is no evidence for a higher limit.
    fn is_time_without_requests(&self) -> bool {
        self.probe_active_ms > 0 && self.probe_admitted_requests == 0 && self.probe_throttled_attempts == 0
    }
}

/// Progress that was thrown away, kept so the caller can log it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DiscardedWindow {
    limit: u32,
    probe: BedrockProbeWindow,
    reason: &'static str,
}

impl DiscardedWindow {
    fn log(&self) {
        tracing::info!(
            limit = self.limit,
            active_secs = self.probe.probe_active_ms / 1000,
            admitted_requests = self.probe.probe_admitted_requests,
            throttled_attempts = self.probe.probe_throttled_attempts,
            reason = self.reason,
            "Bedrock step-up window reset"
        );
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct StoredBedrockLimit {
    limit: u32,
    #[serde(flatten)]
    probe: BedrockProbeWindow,
    last_signal_epoch_s: Option<i64>,
    last_signal: Option<String>,
    /// Epoch milliseconds up to which responses have been counted or
    /// deliberately left out. Outlives the probe window.
    counted_through_ms: Option<i64>,
}

impl Default for StoredBedrockLimit {
    fn default() -> Self {
        Self {
            limit: DEFAULT_BEDROCK_INITIAL_LIMIT,
            probe: BedrockProbeWindow::default(),
            last_signal_epoch_s: None,
            last_signal: None,
            counted_through_ms: None,
        }
    }
}

impl StoredBedrockLimit {
    /// Empty the window. Returns what was lost, or `None` if it was empty.
    fn take_probe(&mut self, reason: &'static str) -> Option<DiscardedWindow> {
        let probe = std::mem::take(&mut self.probe);
        (probe != BedrockProbeWindow::default()).then_some(DiscardedWindow {
            limit: self.limit,
            probe,
            reason,
        })
    }

    /// Empty the window and log why, unless it was already empty.
    fn reset_probe(&mut self, reason: &'static str) {
        if let Some(discarded) = self.take_probe(reason) {
            discarded.log();
        }
    }

    /// Pull the limit inside the configured bounds and drop a window that
    /// cannot count towards the next increase.
    fn repair(&mut self, config: &BedrockConcurrencyConfig, request_confirmed: bool) -> Option<DiscardedWindow> {
        let clamped = self.limit.clamp(config.min_limit, config.max_limit);
        if clamped != self.limit {
            let discarded = self.take_probe("the limit moved inside the configured bounds");
            self.limit = clamped;
            return discarded;
        }
        if request_confirmed && self.probe.is_time_without_requests() {
            return self.take_probe("the stored window had active time but no requests");
        }
        None
    }
}

/// Live Bedrock concurrency cap, occupancy, and adaptive probing snapshot.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct BedrockConcurrencyStatus {
    /// Effective maximum concurrent Bedrock executions currently enforced.
    /// Pinned to `1` when `bedrock_adaptive_concurrency` is disabled.
    pub limit: u32,
    /// Configured floor (`>= 1`).
    pub min_limit: u32,
    /// Configured ceiling (default `2`).
    pub max_limit: u32,
    /// Live Bedrock `claimed`/`running`/`waiting_human` executions.
    pub occupancy: u32,
    /// Whether `bedrock_adaptive_concurrency` is enabled.
    pub adaptive_enabled: bool,
    /// Active execution seconds accrued at `occupancy == limit` in the current probe window.
    pub probe_active_secs: u64,
    /// Admitted (HTTP 2xx) requests observed in the current probe window.
    pub probe_admitted_requests: u64,
    /// HTTP 429 throttled attempts observed in the current probe window.
    pub probe_throttled_attempts: u64,
    /// Unix epoch seconds of the last storm or terminal-429 step-down, if any.
    pub last_signal_epoch_s: Option<i64>,
    /// Evidence string from the last step-down signal, clipped for display.
    pub last_signal: Option<String>,
}

/// Outcome of folding one throttle observation into Bedrock's concurrency state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BedrockThrottleUpdate {
    pub status: BedrockConcurrencyStatus,
    pub limit_changed: bool,
    /// Whether this sample added active time or requests to the step-up window
    /// (including when doing so completed the window).
    pub progress_recorded: bool,
}

/// Lower the cap by `step` from live occupancy, and at least `step` below
/// the current cap when already limited. Floor is 1.
pub(crate) fn decrease_limit(current: Option<u32>, occupancy: u32, step: u32) -> u32 {
    let step = step.max(1);
    let below_occupancy = occupancy.saturating_sub(step).max(1);
    match current {
        None => below_occupancy,
        Some(limit) => limit.saturating_sub(step).min(below_occupancy).max(1),
    }
}

fn load_config(conn: &Connection) -> Result<KiroConcurrencyConfig> {
    let raw: Option<String> = conn
        .query_row("SELECT value FROM metadata WHERE key=?1", [CONFIG_KEY], |r| r.get(0))
        .optional()?;
    let Some(raw) = raw else {
        return Ok(KiroConcurrencyConfig::default());
    };
    match serde_json::from_str::<KiroConcurrencyConfig>(&raw) {
        Ok(config) => Ok(config.clamped()),
        Err(error) => {
            tracing::warn!(%error, "discarding unreadable Kiro concurrency config");
            Ok(KiroConcurrencyConfig::default())
        }
    }
}

fn store_config(conn: &Connection, config: &KiroConcurrencyConfig) -> Result<()> {
    conn.execute(
        "INSERT INTO metadata(key,value) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        params![CONFIG_KEY, serde_json::to_string(&config.clamped())?],
    )?;
    Ok(())
}

fn load_state(conn: &Connection) -> Result<Option<StoredLimit>> {
    let raw: Option<String> = conn
        .query_row("SELECT value FROM metadata WHERE key=?1", [STATE_KEY], |r| r.get(0))
        .optional()?;
    let Some(raw) = raw else {
        return Ok(None);
    };
    match serde_json::from_str(&raw) {
        Ok(state) => Ok(Some(state)),
        Err(error) => {
            tracing::warn!(%error, "discarding unreadable Kiro concurrency state");
            conn.execute("DELETE FROM metadata WHERE key=?1", [STATE_KEY])?;
            Ok(None)
        }
    }
}

fn store_state(conn: &Connection, state: Option<&StoredLimit>) -> Result<()> {
    match state {
        Some(state) => {
            conn.execute(
                "INSERT INTO metadata(key,value) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                params![STATE_KEY, serde_json::to_string(state)?],
            )?;
        }
        None => {
            conn.execute("DELETE FROM metadata WHERE key=?1", [STATE_KEY])?;
        }
    }
    Ok(())
}

fn recover(mut state: StoredLimit, now: i64, config: &KiroConcurrencyConfig) -> Option<StoredLimit> {
    let interval = config.quiet_interval_secs.max(1);
    let step = config.increase_step.max(1);
    while now >= state.next_increase_epoch_s {
        let next = state.limit.saturating_add(step);
        if next > state.occupancy_at_signal {
            return None;
        }
        state.limit = next.max(1);
        state.next_increase_epoch_s = state.next_increase_epoch_s.saturating_add(interval);
    }
    Some(state)
}

/// Live executions for `driver` that consume its concurrency budget. `exclude`
/// is the execution currently being allocated or signalling, so a claimed row
/// can still fill a slot it already holds.
pub(crate) fn driver_occupancy(conn: &Connection, driver: &str, exclude: Option<&str>) -> Result<u32> {
    let count: i64 = match exclude {
        Some(id) => conn.query_row(
            &format!(
                "SELECT COUNT(*) FROM work_executions
                  WHERE driver = ?1 AND status IN ({LIVE_DRIVER_STATUSES}) AND id != ?2"
            ),
            params![driver, id],
            |r| r.get(0),
        )?,
        None => conn.query_row(
            &format!(
                "SELECT COUNT(*) FROM work_executions
                  WHERE driver = ?1 AND status IN ({LIVE_DRIVER_STATUSES})"
            ),
            params![driver],
            |r| r.get(0),
        )?,
    };
    Ok(u32::try_from(count.max(0)).unwrap_or(u32::MAX))
}

/// Every execution [`driver_occupancy`] counts for a capped driver, by id.
pub(crate) fn slot_holders(conn: &Connection) -> Result<std::collections::BTreeMap<String, String>> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT id, driver FROM work_executions
          WHERE driver IN (?1, ?2) AND status IN ({LIVE_DRIVER_STATUSES})"
    ))?;
    let holders = stmt
        .query_map(params![DRIVER_SLUG_KIRO, DRIVER_SLUG_BEDROCK], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(holders)
}

/// Live Kiro sessions that consume the credit-rate budget.
pub(crate) fn kiro_occupancy(conn: &Connection, exclude: Option<&str>) -> Result<u32> {
    driver_occupancy(conn, DRIVER_SLUG_KIRO, exclude)
}

/// Live Bedrock sessions that consume Bedrock's concurrency cap.
pub(crate) fn bedrock_occupancy(conn: &Connection, exclude: Option<&str>) -> Result<u32> {
    driver_occupancy(conn, DRIVER_SLUG_BEDROCK, exclude)
}

fn bedrock_request_confirmed_crediting_enabled(conn: &Connection) -> Result<bool> {
    let value: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key=?1",
            [boss_feature_flags::BEDROCK_REQUEST_CONFIRMED_CREDITING_FLAG],
            |row| row.get(0),
        )
        .optional()?;
    Ok(value.as_deref() != Some("false"))
}

fn bedrock_concurrency_cap_enabled(conn: &Connection) -> Result<bool> {
    let value: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key=?1",
            [BEDROCK_CONCURRENCY_CAP_FLAG],
            |r| r.get(0),
        )
        .optional()?;
    Ok(value.as_deref() != Some("false"))
}

pub(crate) fn bedrock_adaptive_concurrency_enabled(conn: &Connection) -> Result<bool> {
    let value: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key=?1",
            [BEDROCK_ADAPTIVE_CONCURRENCY_FLAG],
            |r| r.get(0),
        )
        .optional()?;
    Ok(value.as_deref() != Some("false"))
}

/// Mirror of the `bedrock_throttle_telemetry` kill switch. Off means nothing
/// feeds the limiter, so no window can progress.
fn bedrock_throttle_telemetry_enabled(conn: &Connection) -> Result<bool> {
    let value: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key=?1",
            [BEDROCK_THROTTLE_TELEMETRY_FLAG],
            |r| r.get(0),
        )
        .optional()?;
    Ok(value.as_deref() != Some("false"))
}

fn load_bedrock_config(conn: &Connection) -> Result<BedrockConcurrencyConfig> {
    let raw: Option<String> = conn
        .query_row("SELECT value FROM metadata WHERE key=?1", [BEDROCK_CONFIG_KEY], |r| {
            r.get(0)
        })
        .optional()?;
    let Some(raw) = raw else {
        return Ok(BedrockConcurrencyConfig::default());
    };
    match serde_json::from_str::<BedrockConcurrencyConfig>(&raw) {
        Ok(config) => Ok(config.clamped()),
        Err(error) => {
            tracing::warn!(%error, "discarding unreadable Bedrock concurrency config");
            Ok(BedrockConcurrencyConfig::default())
        }
    }
}

fn store_bedrock_config(conn: &Connection, config: &BedrockConcurrencyConfig) -> Result<()> {
    conn.execute(
        "INSERT INTO metadata(key,value) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        params![BEDROCK_CONFIG_KEY, serde_json::to_string(&config.clamped())?],
    )?;
    Ok(())
}

/// The stored maximum as the settings surfaces show it, reported whether or not
/// the cap is currently enforced.
pub(crate) fn bedrock_max_workers_setting(conn: &Connection) -> Result<BedrockMaxWorkersSetting> {
    Ok(BedrockMaxWorkersSetting {
        max_workers: load_bedrock_config(conn)?.max_limit,
        upper_bound: BEDROCK_MAX_WORKERS_UPPER_BOUND,
        cap_enabled: bedrock_concurrency_cap_enabled(conn)?,
    })
}

/// Move a stored `step_up_max_throttled_bps` equal to the former 5% default
/// (`500`) to the new 15% default (`1500`) once. Any other stored value, or a
/// row that omits the field (and already follows the built-in default), is
/// left untouched. Existing probe-window progress in
/// `metadata['bedrock_concurrency']` is untouched.
pub(crate) fn migrate_bedrock_step_up_max_throttled_bps(conn: &Connection) -> Result<()> {
    let raw: Option<String> = conn
        .query_row("SELECT value FROM metadata WHERE key=?1", [BEDROCK_CONFIG_KEY], |r| {
            r.get(0)
        })
        .optional()?;
    let Some(raw) = raw else {
        return Ok(());
    };
    let Ok(mut stored) = serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&raw) else {
        return Ok(());
    };
    if stored.get("step_up_max_throttled_bps").and_then(|v| v.as_u64()) == Some(500) {
        stored.insert(
            "step_up_max_throttled_bps".to_owned(),
            DEFAULT_BEDROCK_STEP_UP_MAX_THROTTLED_BPS.into(),
        );
        conn.execute(
            "UPDATE metadata SET value=?1 WHERE key=?2",
            params![serde_json::Value::Object(stored).to_string(), BEDROCK_CONFIG_KEY],
        )?;
    }
    Ok(())
}

/// Set `max_limit` in the stored config and nothing else, so thresholds nobody
/// chose keep following the built-in defaults. An unreadable row is replaced.
fn store_bedrock_max_limit(conn: &Connection, max_limit: u32) -> Result<()> {
    let raw: Option<String> = conn
        .query_row("SELECT value FROM metadata WHERE key=?1", [BEDROCK_CONFIG_KEY], |r| {
            r.get(0)
        })
        .optional()?;
    let mut stored = raw
        .filter(|raw| serde_json::from_str::<BedrockConcurrencyConfig>(raw).is_ok())
        .and_then(|raw| serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&raw).ok())
        .unwrap_or_default();
    stored.insert("max_limit".to_owned(), max_limit.into());
    conn.execute(
        "INSERT INTO metadata(key,value) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        params![BEDROCK_CONFIG_KEY, serde_json::Value::Object(stored).to_string()],
    )?;
    Ok(())
}

/// Pull a stored adaptive limit back inside the configured bounds. Raising the
/// maximum leaves it where it was, so a higher maximum still has to be earned
/// through step-up probing.
fn reclamp_stored_bedrock_state(conn: &Connection, config: &BedrockConcurrencyConfig) -> Result<()> {
    let raw: Option<String> = conn
        .query_row("SELECT value FROM metadata WHERE key=?1", [BEDROCK_STATE_KEY], |r| {
            r.get(0)
        })
        .optional()?;
    if let Some(raw) = raw
        && let Ok(mut state) = serde_json::from_str::<StoredBedrockLimit>(&raw)
    {
        let before = state.clone();
        let discarded = state.repair(config, bedrock_request_confirmed_crediting_enabled(conn)?);
        if state != before {
            store_bedrock_state(conn, &state)?;
        }
        if let Some(discarded) = discarded {
            discarded.log();
        }
    }
    Ok(())
}

/// The stored state as readers should see it. A repair is neither stored nor
/// logged here; see [`load_repaired_bedrock_state`].
fn load_bedrock_state(conn: &Connection, config: &BedrockConcurrencyConfig) -> Result<StoredBedrockLimit> {
    Ok(load_repaired_bedrock_state(conn, config)?.0)
}

/// The stored state for a caller that changes it, with any progress the repair
/// dropped: that caller stores the result and logs the loss.
fn load_repaired_bedrock_state(
    conn: &Connection,
    config: &BedrockConcurrencyConfig,
) -> Result<(StoredBedrockLimit, Option<DiscardedWindow>)> {
    let initial = || StoredBedrockLimit {
        limit: config.initial_limit,
        ..StoredBedrockLimit::default()
    };
    let raw: Option<String> = conn
        .query_row("SELECT value FROM metadata WHERE key=?1", [BEDROCK_STATE_KEY], |r| {
            r.get(0)
        })
        .optional()?;
    let Some(raw) = raw else {
        return Ok((initial(), None));
    };
    match serde_json::from_str::<StoredBedrockLimit>(&raw) {
        Ok(mut state) => {
            let discarded = state.repair(config, bedrock_request_confirmed_crediting_enabled(conn)?);
            Ok((state, discarded))
        }
        Err(error) => {
            tracing::warn!(%error, "discarding unreadable Bedrock concurrency state");
            conn.execute("DELETE FROM metadata WHERE key=?1", [BEDROCK_STATE_KEY])?;
            Ok((initial(), None))
        }
    }
}

fn store_bedrock_state(conn: &Connection, state: &StoredBedrockLimit) -> Result<()> {
    conn.execute(
        "INSERT INTO metadata(key,value) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        params![BEDROCK_STATE_KEY, serde_json::to_string(state)?],
    )?;
    Ok(())
}

fn bedrock_snapshot(
    state: &StoredBedrockLimit,
    config: &BedrockConcurrencyConfig,
    occupancy: u32,
    adaptive_enabled: bool,
) -> BedrockConcurrencyStatus {
    let effective_limit = if adaptive_enabled {
        state.limit.clamp(config.min_limit, config.max_limit)
    } else {
        DEFAULT_BEDROCK_STATIC_LIMIT
    };
    BedrockConcurrencyStatus::builder()
        .limit(effective_limit)
        .min_limit(config.min_limit)
        .max_limit(config.max_limit)
        .occupancy(occupancy)
        .adaptive_enabled(adaptive_enabled)
        .probe_active_secs(state.probe.probe_active_ms / 1000)
        .probe_admitted_requests(state.probe.probe_admitted_requests)
        .probe_throttled_attempts(state.probe.probe_throttled_attempts)
        .maybe_last_signal_epoch_s(state.last_signal_epoch_s)
        .maybe_last_signal(state.last_signal.clone())
        .build()
}

fn bedrock_throttled_rate_qualifies(admitted: u64, throttled: u64, max_throttled_bps: u32) -> bool {
    let total = admitted.saturating_add(throttled);
    if total == 0 {
        return false;
    }
    u128::from(throttled) * 10_000 < u128::from(total) * u128::from(max_throttled_bps)
}

fn next_bedrock_limit(limit: u32, config: &BedrockConcurrencyConfig) -> u32 {
    limit.saturating_add(config.increase_step).min(config.max_limit)
}

fn apply_bedrock_step_down(
    state: &mut StoredBedrockLimit,
    config: &BedrockConcurrencyConfig,
    occupancy: u32,
    evidence: &str,
    now: i64,
) -> bool {
    let before = state.limit;
    let next = decrease_limit(Some(state.limit), occupancy.max(1), config.decrease_step)
        .clamp(config.min_limit, config.max_limit);
    state.reset_probe("a throttling signal arrived");
    state.limit = next;
    state.last_signal_epoch_s = Some(now);
    state.last_signal = Some(clip_signal(evidence));
    next != before
}

/// Fold one sample into `state`. Returns whether anything has to be stored,
/// whether the limit changed, and whether probe progress was recorded. The
/// resume point is stored even for a sample that earns no progress, so a later
/// engine does not count it either.
fn apply_bedrock_activity(
    state: &mut StoredBedrockLimit,
    config: &BedrockConcurrencyConfig,
    sample: &BedrockActivitySample,
    db_occupancy: u32,
    now: i64,
    request_confirmed: bool,
) -> (bool, bool, bool) {
    let before = state.clone();
    if sample.counted_through_ms.is_some() {
        state.counted_through_ms = sample.counted_through_ms;
    }
    if let Some(evidence) = sample.storm_evidence.as_deref() {
        let occupancy = db_occupancy.max(sample.active_occupancy).max(1);
        let limit_changed = apply_bedrock_step_down(state, config, occupancy, evidence, now);
        return (true, limit_changed, false);
    }
    if sample.storm_active {
        state.reset_probe("a throttling storm is active");
        return (*state != before, false, false);
    }
    // Activity-gated invariant: idle wall-clock time or under-saturated
    // execution (occupancy != limit) never advances step-up probing.
    if sample.active_occupancy != state.limit {
        return (*state != before, false, false);
    }
    state.probe.probe_active_ms = state.probe.probe_active_ms.saturating_add(sample.active_ms);
    state.probe.probe_admitted_requests = state
        .probe
        .probe_admitted_requests
        .saturating_add(sample.admitted_requests);
    state.probe.probe_throttled_attempts = state
        .probe
        .probe_throttled_attempts
        .saturating_add(sample.throttled_attempts);

    if request_confirmed && state.probe.is_time_without_requests() {
        state.reset_probe("the window had active time but no requests");
        return (*state != before, false, false);
    }

    let progress_recorded = sample.active_ms > 0 || sample.admitted_requests > 0 || sample.throttled_attempts > 0;
    let min_active_ms = config.step_up_min_active_secs.saturating_mul(1000);
    let mut limit_changed = false;
    if state.probe.probe_active_ms >= min_active_ms
        && state.probe.probe_admitted_requests >= config.step_up_min_admitted_requests
    {
        let qualifies = bedrock_throttled_rate_qualifies(
            state.probe.probe_admitted_requests,
            state.probe.probe_throttled_attempts,
            config.step_up_max_throttled_bps,
        );
        let next = if qualifies {
            next_bedrock_limit(state.limit, config)
        } else {
            state.limit
        };
        limit_changed = next != state.limit;
        // Reset after every completed window so a later clean period after AWS
        // loosens account limits is not poisoned by an older noisy window.
        log_completed_window(state, config, next, qualifies);
        state.probe = BedrockProbeWindow::default();
        state.limit = next;
    }
    (*state != before, limit_changed, progress_recorded)
}

/// Log one completed probe window with its counts and step-up decision.
fn log_completed_window(
    state: &StoredBedrockLimit,
    config: &BedrockConcurrencyConfig,
    next_limit: u32,
    qualifies: bool,
) {
    let admitted = state.probe.probe_admitted_requests;
    let throttled = state.probe.probe_throttled_attempts;
    let share = throttled as f64 * 100.0 / admitted.saturating_add(throttled).max(1) as f64;
    let decision = if next_limit != state.limit {
        "raised the limit"
    } else if qualifies {
        "already at the maximum"
    } else {
        "too many requests throttled"
    };
    tracing::info!(
        previous_limit = state.limit,
        limit = next_limit,
        max_limit = config.max_limit,
        active_secs = state.probe.probe_active_ms / 1000,
        admitted_requests = admitted,
        throttled_attempts = throttled,
        throttled_percent = %format_args!("{share:.1}"),
        required_below_percent = %format_args!("{:.1}", f64::from(config.step_up_max_throttled_bps) / 100.0),
        decision,
        "Bedrock step-up window completed"
    );
}

pub(crate) fn bedrock_status(conn: &Connection) -> Result<BedrockConcurrencyStatus> {
    let config = load_bedrock_config(conn)?;
    let adaptive = bedrock_adaptive_concurrency_enabled(conn)?;
    let state = load_bedrock_state(conn, &config)?;
    let occupancy = bedrock_occupancy(conn, None)?;
    Ok(bedrock_snapshot(&state, &config, occupancy, adaptive))
}

/// Bedrock cap for the routing snapshot. `None` when the
/// `bedrock_concurrency_cap` kill switch is off and nothing is enforced.
pub(crate) fn bedrock_limit_status(conn: &Connection) -> Result<Option<BedrockConcurrencyLimit>> {
    if !bedrock_concurrency_cap_enabled(conn)? {
        return Ok(None);
    }
    let status = bedrock_status(conn)?;
    let config = load_bedrock_config(conn)?;
    let telemetry_enabled = bedrock_throttle_telemetry_enabled(conn)?;
    let mut cap = BedrockConcurrencyLimit::builder()
        .limit(status.limit)
        .max_limit(status.max_limit)
        .occupancy(status.occupancy)
        .adaptive_enabled(status.adaptive_enabled)
        .probe_active_secs(status.probe_active_secs)
        .probe_admitted_requests(status.probe_admitted_requests)
        .probe_throttled_attempts(status.probe_throttled_attempts)
        .step_up_min_active_secs(config.step_up_min_active_secs)
        .step_up_min_admitted_requests(config.step_up_min_admitted_requests)
        .step_up_max_throttled_bps(config.step_up_max_throttled_bps)
        .next_limit(next_bedrock_limit(status.limit, &config))
        .maybe_last_signal_epoch_s(status.last_signal_epoch_s)
        .maybe_last_signal(status.last_signal)
        .build();
    cap.progress_line = progress::progress_line(&cap, telemetry_enabled);
    Ok(Some(cap))
}

fn effective_bedrock_limit(conn: &Connection) -> Result<u32> {
    if !bedrock_adaptive_concurrency_enabled(conn)? {
        return Ok(DEFAULT_BEDROCK_STATIC_LIMIT);
    }
    let config = load_bedrock_config(conn)?;
    let state = load_bedrock_state(conn, &config)?;
    Ok(state.limit.clamp(config.min_limit, config.max_limit))
}

fn clip_signal(evidence: &str) -> String {
    boss_engine_utils::string_clip::clip_to_bytes(evidence.trim(), LAST_SIGNAL_MAX_BYTES)
}

fn snapshot(state: &StoredLimit, occupancy: u32) -> KiroConcurrencyLimit {
    KiroConcurrencyLimit {
        limit: state.limit,
        occupancy,
        last_signal_epoch_s: state.last_signal_epoch_s,
        next_increase_epoch_s: state.next_increase_epoch_s,
        last_signal: state.last_signal.clone(),
    }
}

fn apply_signal_state(
    current: Option<&StoredLimit>,
    occupancy: u32,
    now: i64,
    evidence: &str,
    config: &KiroConcurrencyConfig,
) -> StoredLimit {
    let occupancy = occupancy.max(1);
    StoredLimit {
        limit: decrease_limit(current.map(|state| state.limit), occupancy, config.decrease_step),
        occupancy_at_signal: occupancy,
        last_signal_epoch_s: now,
        next_increase_epoch_s: now.saturating_add(config.quiet_interval_secs.max(1)),
        last_signal: clip_signal(evidence),
    }
}

/// Persist recovered step-ups. Returns the live cap, or `None` when unlimited.
/// Reads never invent a cap from an exhaustion row: only `observe_in` writes
/// one, so a lifted cap stays lifted even while a credit-rate hold is still
/// on the row.
fn load_recovered(conn: &Connection, now: i64) -> Result<Option<StoredLimit>> {
    let config = load_config(conn)?;
    let recovered = match load_state(conn)? {
        Some(state) => recover(state, now, &config),
        None => None,
    };
    let stored = load_state(conn)?;
    if stored.as_ref() != recovered.as_ref() {
        store_state(conn, recovered.as_ref())?;
    }
    Ok(recovered)
}

/// Whether the *active until hold* is a Kiro credit-rate hold rather than
/// balance/quota exhaustion. Allocation must not fully exclude Kiro for
/// those holds, but a still-active quota/balance `provider_message` still
/// blocks. Refusal text alone does not flip the row.
pub(crate) fn is_kiro_credit_rate_entry(driver: &str, entry: &super::driver_exhaustion::DriverExhaustion) -> bool {
    is_kiro_concurrency_hold_text(driver, &entry.provider_message)
}

pub(crate) fn is_kiro_credit_rate_text(driver: &str, text: &str) -> bool {
    driver == DRIVER_SLUG_KIRO && boss_engine_driver::kiro::credit_rate_limit::is_credit_rate_limit(text)
}

pub(crate) fn is_kiro_concurrency_hold_text(driver: &str, text: &str) -> bool {
    if driver != DRIVER_SLUG_KIRO {
        return false;
    }
    if boss_engine_driver::kiro::credit_rate_limit::is_credit_rate_limit(text) {
        return true;
    }
    matches!(
        boss_engine_driver::KiroDriver::default().extract_provider_limit(text, 0),
        Some(signal) if signal.kind == boss_engine_driver::ProviderLimitKind::RateLimit
    )
}

/// Mid-session credit-rate text, a Kiro `RateLimit` signal, or
/// `CREDIT_CONSUMPTION_RATE_EXCEEDED`. A `QuotaExhausted` signal that is
/// not a credit-rate message is a quota hold even when it mentions 429.
pub(crate) fn signals_kiro_concurrency_cap(driver: &str, signal: &boss_engine_driver::ProviderLimitSignal) -> bool {
    is_kiro_concurrency_hold_text(driver, &signal.provider_message)
        || (driver == DRIVER_SLUG_KIRO && signal.kind == boss_engine_driver::ProviderLimitKind::RateLimit)
}

/// Terminal retry-exhausted Bedrock HTTP 429 rate-limit signal.
pub(crate) fn signals_bedrock_concurrency_cap(driver: &str, signal: &boss_engine_driver::ProviderLimitSignal) -> bool {
    driver == DRIVER_SLUG_BEDROCK && signal.kind == boss_engine_driver::ProviderLimitKind::RateLimit
}

/// Whether `signal` for `driver` feeds a per-driver concurrency cap rather
/// than an engine-wide quota exhaustion hold.
pub(crate) fn signals_driver_concurrency_cap(driver: &str, signal: &boss_engine_driver::ProviderLimitSignal) -> bool {
    signals_kiro_concurrency_cap(driver, signal) || signals_bedrock_concurrency_cap(driver, signal)
}

/// Successor launch time for a throttled Kiro attempt: provider retry/reset,
/// or a default backoff when the provider omitted one. New admissions of
/// *other* work still follow the cap rather than this per-attempt hold.
pub(crate) fn successor_not_before(signal: &boss_engine_driver::ProviderLimitSignal, now: i64) -> i64 {
    let default = if signal.worker_error_class(now) == boss_engine_driver::WorkerErrorClass::QuotaExhausted {
        super::driver_exhaustion::DRIVER_REPROBE_SECS
    } else {
        60
    };
    now.saturating_add(
        signal
            .wait_secs(now)
            .and_then(|secs| i64::try_from(secs).ok())
            .filter(|secs| *secs > 0)
            .unwrap_or(default),
    )
}

/// Driver-aware per-attempt cooldown for a rate-limited successor. Bedrock
/// defaults to 90s (full token-bucket refill); Kiro keeps its 60s / reprobe
/// defaults unchanged.
pub(crate) fn successor_not_before_for(
    driver: &str,
    signal: &boss_engine_driver::ProviderLimitSignal,
    now: i64,
) -> i64 {
    if driver == DRIVER_SLUG_BEDROCK {
        return now.saturating_add(
            signal
                .wait_secs(now)
                .and_then(|secs| i64::try_from(secs).ok())
                .filter(|secs| *secs > 0)
                .unwrap_or(DEFAULT_BEDROCK_RATE_LIMIT_COOLDOWN_SECS),
        );
    }
    successor_not_before(signal, now)
}

/// Current Kiro cap for traffic-split and conditions. Recovers elapsed
/// quiet intervals. `None` when unlimited.
pub(crate) fn status(conn: &Connection, now: i64) -> Result<Option<KiroConcurrencyLimit>> {
    let Some(state) = load_recovered(conn, now)? else {
        return Ok(None);
    };
    let occupancy = kiro_occupancy(conn, None)?;
    Ok(Some(snapshot(&state, occupancy)))
}

/// Recover the cap in memory for observational snapshots, without writing metadata.
pub(crate) fn projected_status(conn: &Connection, now: i64) -> Result<Option<KiroConcurrencyLimit>> {
    let config = load_config(conn)?;
    let Some(state) = load_state(conn)?.and_then(|state| recover(state, now, &config)) else {
        return Ok(None);
    };
    Ok(Some(snapshot(&state, kiro_occupancy(conn, None)?)))
}

/// True when `execution_id` must not newly start as Kiro.
pub(crate) fn at_limit(
    conn: &Connection,
    execution_id: Option<&str>,
    now: i64,
) -> Result<Option<KiroConcurrencyLimit>> {
    let Some(state) = load_recovered(conn, now)? else {
        return Ok(None);
    };
    let occupancy = kiro_occupancy(conn, execution_id)?;
    (occupancy >= state.limit)
        .then(|| snapshot(&state, occupancy))
        .map(Ok)
        .transpose()
}

/// True when `execution_id` must not newly start on `driver` because that
/// driver's per-driver concurrency cap is full.
pub(crate) fn at_limit_for_driver(
    conn: &Connection,
    driver: &str,
    execution_id: Option<&str>,
    now: i64,
) -> Result<bool> {
    match driver {
        boss_protocol::DRIVER_SLUG_OPENROUTER => crate::openrouter_concurrency::at_limit(conn, execution_id),
        boss_protocol::DRIVER_SLUG_OPENROUTER_ERGO => crate::openrouter_concurrency::ergo_at_limit(conn, execution_id),
        DRIVER_SLUG_KIRO => Ok(at_limit(conn, execution_id, now)?.is_some()),
        DRIVER_SLUG_BEDROCK => {
            if !bedrock_concurrency_cap_enabled(conn)? {
                return Ok(false);
            }
            let limit = effective_bedrock_limit(conn)?;
            let occupancy = bedrock_occupancy(conn, execution_id)?;
            Ok(occupancy >= limit)
        }
        _ => Ok(false),
    }
}

pub(crate) fn observe_in(
    conn: &Connection,
    execution_id: &str,
    evidence: &str,
    now: i64,
) -> Result<KiroConcurrencyLimit> {
    let config = load_config(conn)?;
    let current = load_recovered(conn, now)?;
    // Count the signalling execution even if it has already left the live set
    // (a terminal 429 finishes the row before this write).
    let mut occupancy = kiro_occupancy(conn, None)?;
    let still_live: i64 = conn.query_row(
        &format!(
            "SELECT COUNT(*) FROM work_executions
              WHERE id = ?1 AND driver = ?2 AND status IN ({LIVE_DRIVER_STATUSES})"
        ),
        params![execution_id, DRIVER_SLUG_KIRO],
        |r| r.get(0),
    )?;
    if still_live == 0 {
        occupancy = occupancy.saturating_add(1);
    }
    let state = apply_signal_state(current.as_ref(), occupancy, now, evidence, &config);
    store_state(conn, Some(&state))?;
    tracing::info!(
        execution_id,
        limit = state.limit,
        occupancy,
        "Kiro credit-rate signal: adaptive concurrency cap applied"
    );
    Ok(snapshot(&state, occupancy))
}

pub(crate) fn observe_bedrock_terminal_429_in(
    conn: &Connection,
    execution_id: &str,
    evidence: &str,
    now: i64,
) -> Result<BedrockConcurrencyStatus> {
    let config = load_bedrock_config(conn)?;
    let adaptive = bedrock_adaptive_concurrency_enabled(conn)?;
    let (mut state, discarded) = load_repaired_bedrock_state(conn, &config)?;
    // Count the signalling execution even if it already left the live set.
    let mut occupancy = bedrock_occupancy(conn, None)?;
    let still_live: i64 = conn.query_row(
        &format!(
            "SELECT COUNT(*) FROM work_executions
              WHERE id = ?1 AND driver = ?2 AND status IN ({LIVE_DRIVER_STATUSES})"
        ),
        params![execution_id, DRIVER_SLUG_BEDROCK],
        |r| r.get(0),
    )?;
    if still_live == 0 {
        occupancy = occupancy.saturating_add(1);
    }
    if adaptive {
        if let Some(discarded) = discarded {
            discarded.log();
        }
        apply_bedrock_step_down(&mut state, &config, occupancy, evidence, now);
        store_bedrock_state(conn, &state)?;
        tracing::info!(
            execution_id,
            limit = state.limit,
            occupancy,
            "Bedrock terminal 429: adaptive concurrency cap stepped down"
        );
    }
    Ok(bedrock_snapshot(&state, &config, occupancy, adaptive))
}

pub(crate) fn observe_driver_in(
    conn: &Connection,
    driver: &str,
    execution_id: &str,
    evidence: &str,
    now: i64,
) -> Result<()> {
    match driver {
        DRIVER_SLUG_KIRO => {
            observe_in(conn, execution_id, evidence, now)?;
        }
        DRIVER_SLUG_BEDROCK => {
            observe_bedrock_terminal_429_in(conn, execution_id, evidence, now)?;
        }
        _ => {}
    }
    Ok(())
}

impl DriverAllocationWait {
    pub fn kiro_concurrency(split: Option<DriverTrafficSplit>, now: i64) -> Self {
        Self::builder()
            .drivers(vec![DRIVER_SLUG_KIRO.to_owned()])
            .until_epoch_s(now.saturating_add(CONCURRENCY_RECHECK_SECS))
            .maybe_split(split)
            .kiro_concurrency(true)
            .build()
    }

    pub fn bedrock_concurrency(split: Option<DriverTrafficSplit>, now: i64) -> Self {
        Self::builder()
            .drivers(vec![DRIVER_SLUG_BEDROCK.to_owned()])
            .until_epoch_s(now.saturating_add(CONCURRENCY_RECHECK_SECS))
            .maybe_split(split)
            .bedrock_concurrency(true)
            .build()
    }
}

pub(crate) fn wait_for_headroom(split: Option<DriverTrafficSplit>, now: i64) -> DriverAllocationWait {
    DriverAllocationWait::kiro_concurrency(split, now)
}

pub(crate) fn wait_for_headroom_for(driver: &str, split: Option<DriverTrafficSplit>, now: i64) -> DriverAllocationWait {
    match driver {
        boss_protocol::DRIVER_SLUG_OPENROUTER => DriverAllocationWait::openrouter_concurrency(split, now),
        boss_protocol::DRIVER_SLUG_OPENROUTER_ERGO => DriverAllocationWait::openrouter_ergo_concurrency(split, now),
        DRIVER_SLUG_BEDROCK => DriverAllocationWait::bedrock_concurrency(split, now),
        _ => wait_for_headroom(split, now),
    }
}

#[work_db_boundary::instrument]
impl WorkDb {
    pub fn kiro_concurrency_status(&self) -> Result<Option<KiroConcurrencyLimit>> {
        let conn = self.connect()?;
        status(&conn, boss_engine_utils::epoch_time::now_epoch_secs())
    }

    pub fn set_kiro_concurrency_config(&self, config: KiroConcurrencyConfig) -> Result<KiroConcurrencyConfig> {
        let conn = self.connect()?;
        let config = config.clamped();
        store_config(&conn, &config)?;
        Ok(config)
    }

    /// Current Bedrock concurrency cap, live occupancy, and probe state.
    /// Always present (Bedrock's live limit starts at 1 worker, never unlimited).
    pub fn bedrock_concurrency_status(&self) -> Result<BedrockConcurrencyStatus> {
        let conn = self.connect()?;
        bedrock_status(&conn)
    }

    /// Epoch milliseconds up to which Bedrock responses have been counted, or
    /// `None` before the first persisted sample.
    pub fn bedrock_counted_through_ms(&self) -> Result<Option<i64>> {
        let conn = self.connect()?;
        let config = load_bedrock_config(&conn)?;
        Ok(load_bedrock_state(&conn, &config)?.counted_through_ms)
    }

    /// Persist Bedrock concurrency bounds and probing thresholds, clamping any
    /// stored adaptive limit into the new `[min_limit, max_limit]` range and
    /// refreshing parked Bedrock concurrency waiters.
    pub fn set_bedrock_concurrency_config(&self, config: BedrockConcurrencyConfig) -> Result<BedrockConcurrencyConfig> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let config = config.clamped();
        store_bedrock_config(&tx, &config)?;
        reclamp_stored_bedrock_state(&tx, &config)?;
        let mut pending = PendingEvents::new();
        crate::driver_exhaustion::refresh_quota_waiters(&tx, &mut pending)?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(config)
    }

    /// Set the largest number of concurrent Bedrock workers the adaptive limit
    /// may reach, returning the previous maximum. A value outside
    /// `1..=`[`BEDROCK_MAX_WORKERS_UPPER_BOUND`] is refused. Lowering it stops no
    /// running worker: it only holds new admissions.
    pub fn set_bedrock_max_workers(&self, max_workers: u32) -> Result<u32> {
        anyhow::ensure!(
            (1..=BEDROCK_MAX_WORKERS_UPPER_BOUND).contains(&max_workers),
            "Bedrock maximum workers must be between 1 and {BEDROCK_MAX_WORKERS_UPPER_BOUND}, got {max_workers}"
        );
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let previous = load_bedrock_config(&tx)?.max_limit;
        store_bedrock_max_limit(&tx, max_workers)?;
        reclamp_stored_bedrock_state(&tx, &load_bedrock_config(&tx)?)?;
        let mut pending = PendingEvents::new();
        crate::driver_exhaustion::refresh_quota_waiters(&tx, &mut pending)?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(previous)
    }

    /// Mirror the `bedrock_adaptive_concurrency` kill switch into metadata and
    /// refresh parked Bedrock concurrency waiters. When disabled, Bedrock
    /// enforces a static 1-worker cap and adaptive transitions are skipped.
    pub fn set_bedrock_adaptive_concurrency(&self, enabled: bool) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO metadata(key,value) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![BEDROCK_ADAPTIVE_CONCURRENCY_FLAG, enabled.to_string()],
        )?;
        let mut pending = PendingEvents::new();
        crate::driver_exhaustion::refresh_quota_waiters(&tx, &mut pending)?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(())
    }

    /// Mirror the `bedrock_concurrency_cap` kill switch into metadata and
    /// refresh parked Bedrock concurrency waiters. When disabled, Bedrock is
    /// uncapped and its rate limits are not treated as provider limits.
    pub fn set_bedrock_concurrency_cap(&self, enabled: bool) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO metadata(key,value) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![BEDROCK_CONCURRENCY_CAP_FLAG, enabled.to_string()],
        )?;
        let mut pending = PendingEvents::new();
        crate::driver_exhaustion::refresh_quota_waiters(&tx, &mut pending)?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(())
    }

    pub fn bedrock_concurrency_cap_enabled(&self) -> Result<bool> {
        bedrock_concurrency_cap_enabled(&*self.connect()?)
    }

    /// True when a provider-limit signal must be ignored because
    /// `bedrock_concurrency_cap` is off: the failure then takes the ordinary
    /// worker-error path instead of a provider-limit requeue.
    pub fn provider_limit_suppressed(
        &self,
        driver: &str,
        signal: &boss_engine_driver::ProviderLimitSignal,
    ) -> Result<bool> {
        Ok(signals_bedrock_concurrency_cap(driver, signal) && !self.bedrock_concurrency_cap_enabled()?)
    }

    /// Fold one throttle/activity observation from `BedrockThrottleMonitor`
    /// into Bedrock's adaptive concurrency limiter. No-ops without writing when
    /// `bedrock_adaptive_concurrency` is disabled or state is unchanged.
    pub fn observe_bedrock_throttle(&self, sample: &BedrockActivitySample, now: i64) -> Result<BedrockThrottleUpdate> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let config = load_bedrock_config(&tx)?;
        let adaptive = bedrock_adaptive_concurrency_enabled(&tx)?;
        let (mut state, discarded) = load_repaired_bedrock_state(&tx, &config)?;
        let occupancy = bedrock_occupancy(&tx, None)?;
        if !adaptive {
            return Ok(BedrockThrottleUpdate {
                status: bedrock_snapshot(&state, &config, occupancy, false),
                limit_changed: false,
                progress_recorded: false,
            });
        }
        if let Some(discarded) = &discarded {
            discarded.log();
        }
        let before_limit = state.limit;
        let (changed, limit_changed, progress_recorded) = apply_bedrock_activity(
            &mut state,
            &config,
            sample,
            occupancy,
            now,
            bedrock_request_confirmed_crediting_enabled(&tx)?,
        );
        let mut pending = PendingEvents::new();
        if changed || discarded.is_some() {
            store_bedrock_state(&tx, &state)?;
            if limit_changed {
                tracing::info!(
                    previous_limit = before_limit,
                    limit = state.limit,
                    max_limit = config.max_limit,
                    occupancy,
                    storm = sample.storm_evidence.is_some(),
                    "Bedrock adaptive concurrency cap changed"
                );
                if state.limit > before_limit {
                    crate::driver_exhaustion::refresh_quota_waiters(&tx, &mut pending)?;
                }
            }
            commit_and_publish(tx, pending, self.event_bus())?;
        }
        Ok(BedrockThrottleUpdate {
            status: bedrock_snapshot(&state, &config, occupancy, true),
            limit_changed,
            progress_recorded,
        })
    }
}

mod progress;

#[cfg(test)]
mod aimd_tests {
    use super::*;

    #[test]
    fn no_prior_cap_sits_just_below_occupancy() {
        assert_eq!(decrease_limit(None, 8, 1), 7);
        assert_eq!(decrease_limit(None, 1, 1), 1);
        assert_eq!(decrease_limit(None, 0, 1), 1);
        assert_eq!(decrease_limit(None, 8, 2), 6);
    }

    #[test]
    fn further_signals_lower_the_cap_and_never_go_below_one() {
        assert_eq!(decrease_limit(Some(7), 8, 1), 6);
        assert_eq!(decrease_limit(Some(2), 8, 1), 1);
        assert_eq!(decrease_limit(Some(1), 8, 1), 1);
        assert_eq!(decrease_limit(Some(7), 3, 1), 2);
        assert_eq!(decrease_limit(Some(7), 8, 2), 5);
    }

    #[test]
    fn quiet_steps_raise_then_lift_past_occupancy_at_signal() {
        let config = KiroConcurrencyConfig {
            quiet_interval_secs: 60,
            increase_step: 1,
            decrease_step: 1,
        };
        let start = StoredLimit {
            limit: 3,
            occupancy_at_signal: 8,
            last_signal_epoch_s: 1000,
            next_increase_epoch_s: 1060,
            last_signal: "rate".into(),
        };
        let stepped = recover(start.clone(), 1060, &config).unwrap();
        assert_eq!(stepped.limit, 4);
        assert_eq!(stepped.next_increase_epoch_s, 1120);
        let lifted = recover(start, 1000 + 60 * 6, &config);
        assert!(lifted.is_none());
    }

    #[test]
    fn partial_config_json_uses_defaults_for_omitted_fields() {
        let quiet: KiroConcurrencyConfig = serde_json::from_str(r#"{"quiet_interval_secs":1800}"#).unwrap();
        assert_eq!(
            quiet,
            KiroConcurrencyConfig {
                quiet_interval_secs: 1800,
                increase_step: DEFAULT_INCREASE_STEP,
                decrease_step: DEFAULT_DECREASE_STEP,
            }
        );
        let step: KiroConcurrencyConfig = serde_json::from_str(r#"{"decrease_step":2}"#).unwrap();
        assert_eq!(step.decrease_step, 2);
        assert_eq!(step.quiet_interval_secs, DEFAULT_QUIET_INTERVAL_SECS);
        assert_eq!(step.increase_step, DEFAULT_INCREASE_STEP);
    }
}

#[cfg(test)]
#[path = "kiro_concurrency_tests.rs"]
mod tests;

#[cfg(test)]
mod progress_tests;
