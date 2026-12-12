//! Adaptive Kiro-only credit-rate concurrency cap.
//!
//! Kiro enforces an account-wide credit consumption rate that varies over
//! time. While no rate-limit signal has been seen, allocation is unchanged.
//! A signal (mid-session credit-rate message or a run ending on a Kiro 429 /
//! `CREDIT_CONSUMPTION_RATE_EXCEEDED`) sets a cap just below the number of
//! live Kiro executions, then lowers it further on later signals, never
//! below 1. After a configurable quiet interval with no signal, the cap
//! steps up additively and is lifted once it passes the occupancy observed
//! at the last signal. Decrease, increase, and quiet interval are stored
//! together in `kiro_concurrency_config`.
//!
//! Caps are applied only from real signal events, each once. Reads never
//! invent a cap from an exhaustion row.
//!
//! This is Kiro-only. Other drivers are not capped, and the configured
//! traffic share is not rewritten: work that hashes to Kiro while the cap
//! is full overflows onto the remaining eligible drivers. A credit-rate
//! signal does not exclude Kiro engine-wide; the throttled attempt itself
//! still waits until the provider retry/reset (or a default backoff)
//! before that successor may launch.

use boss_protocol::{DRIVER_SLUG_KIRO, DriverTrafficSplit, KiroConcurrencyLimit};
use rusqlite::{Connection, OptionalExtension, params};

use super::*;

const STATE_KEY: &str = "kiro_concurrency";
const CONFIG_KEY: &str = "kiro_concurrency_config";
/// Quiet interval after the last signal before the first additive step-up.
/// Longer than the five-minute in-place Kiro resume backoff so a recovering
/// session is not immediately joined by a new admission.
pub const DEFAULT_QUIET_INTERVAL_SECS: i64 = 10 * 60;
/// Additive increase applied after each quiet interval.
pub const DEFAULT_INCREASE_STEP: u32 = 1;
/// Subtracted from occupancy (first signal) or the current cap (later
/// signals). Floor is still 1.
pub const DEFAULT_DECREASE_STEP: u32 = 1;
/// Recheck parked overflow-holds so occupancy dropping can admit work
/// before the next step-up.
pub const RECHECK_SECS: i64 = 60;
const LAST_SIGNAL_MAX_BYTES: usize = 512;

fn default_decrease_step() -> u32 {
    DEFAULT_DECREASE_STEP
}

const LIVE_KIRO_STATUSES: &str = "'claimed','running','waiting_human'";

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct KiroConcurrencyConfig {
    pub quiet_interval_secs: i64,
    pub increase_step: u32,
    #[serde(default = "default_decrease_step")]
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

/// Live Kiro sessions that consume the credit-rate budget. `exclude` is the
/// execution currently being allocated or signalling, so a claimed row can
/// still fill a slot it already holds.
pub(crate) fn kiro_occupancy(conn: &Connection, exclude: Option<&str>) -> Result<u32> {
    let count: i64 = match exclude {
        Some(id) => conn.query_row(
            &format!(
                "SELECT COUNT(*) FROM work_executions
                  WHERE driver = ?1 AND status IN ({LIVE_KIRO_STATUSES}) AND id != ?2"
            ),
            params![DRIVER_SLUG_KIRO, id],
            |r| r.get(0),
        )?,
        None => conn.query_row(
            &format!(
                "SELECT COUNT(*) FROM work_executions
                  WHERE driver = ?1 AND status IN ({LIVE_KIRO_STATUSES})"
            ),
            params![DRIVER_SLUG_KIRO],
            |r| r.get(0),
        )?,
    };
    Ok(u32::try_from(count.max(0)).unwrap_or(u32::MAX))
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

/// Whether the *active until hold* is a Kiro credit-rate / 429 hold rather
/// than balance/quota exhaustion. Allocation must not fully exclude Kiro
/// for those holds, but a longer quota/balance `provider_message` still
/// blocks. Refusal text alone does not flip the row.
pub(crate) fn is_kiro_credit_rate_entry(driver: &str, entry: &super::driver_exhaustion::DriverExhaustion) -> bool {
    is_kiro_concurrency_hold_text(driver, &entry.provider_message)
}

pub(crate) fn is_kiro_credit_rate_text(driver: &str, text: &str) -> bool {
    driver == DRIVER_SLUG_KIRO && boss_engine_driver::kiro::credit_rate_limit::is_credit_rate_limit(text)
}

fn is_kiro_http_429(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("http 429") || lower.contains("code 429") || lower.contains("status 429")
}

pub(crate) fn is_kiro_concurrency_hold_text(driver: &str, text: &str) -> bool {
    is_kiro_credit_rate_text(driver, text) || (driver == DRIVER_SLUG_KIRO && is_kiro_http_429(text))
}

/// Mid-session credit-rate text, a Kiro HTTP 429, or `CREDIT_CONSUMPTION_RATE_EXCEEDED`.
pub(crate) fn signals_kiro_concurrency_cap(driver: &str, signal: &boss_engine_driver::ProviderLimitSignal) -> bool {
    driver == DRIVER_SLUG_KIRO
        && (boss_engine_driver::kiro::credit_rate_limit::is_credit_rate_limit(&signal.provider_message)
            || signal.kind == boss_engine_driver::ProviderLimitKind::RateLimit
            || is_kiro_http_429(&signal.provider_message))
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

/// Current Kiro cap for traffic-split and conditions. Recovers elapsed
/// quiet intervals. `None` when unlimited.
pub(crate) fn status(conn: &Connection, now: i64) -> Result<Option<KiroConcurrencyLimit>> {
    let Some(state) = load_recovered(conn, now)? else {
        return Ok(None);
    };
    let occupancy = kiro_occupancy(conn, None)?;
    Ok(Some(snapshot(&state, occupancy)))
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
              WHERE id = ?1 AND driver = ?2 AND status IN ({LIVE_KIRO_STATUSES})"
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

impl DriverAllocationWait {
    pub fn kiro_concurrency(split: Option<DriverTrafficSplit>, now: i64) -> Self {
        Self::builder()
            .drivers(vec![DRIVER_SLUG_KIRO.to_owned()])
            .until_epoch_s(now.saturating_add(RECHECK_SECS))
            .maybe_split(split)
            .kiro_concurrency(true)
            .build()
    }
}

pub(crate) fn wait_for_headroom(split: Option<DriverTrafficSplit>, now: i64) -> DriverAllocationWait {
    DriverAllocationWait::kiro_concurrency(split, now)
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Standalone wrapper around [`observe_in`]. Production paths call
    /// `observe_in` inside the transaction that already holds the signal
    /// (live refusal, exhaustion, or provider-limit requeue).
    pub fn observe_kiro_credit_rate_limit(
        &self,
        execution_id: &str,
        evidence: &str,
        now: i64,
    ) -> Result<KiroConcurrencyLimit> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let status = observe_in(&tx, execution_id, evidence, now)?;
        let mut pending = PendingEvents::new();
        super::driver_exhaustion::refresh_quota_waiters(&tx, &mut pending)?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(status)
    }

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
}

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
}

#[cfg(test)]
#[path = "kiro_concurrency_tests.rs"]
mod tests;
