//! Durable provider availability, independent of the configured traffic split.
use super::*;
use std::collections::BTreeMap;

use boss_engine_storage_values::dispatch_wait::{
    DISPATCH_WAIT_REASON_DRIVER_CLI_ADMISSION, DISPATCH_WAIT_REASON_DRIVER_QUOTA,
};

/// Unknown resets are retried after fifteen minutes, never disabled indefinitely.
pub const DRIVER_REPROBE_SECS: i64 = 15 * 60;
/// Serialize the first post-reset dispatch while it tests the entitlement.
pub const DRIVER_PROBE_HOLD_SECS: i64 = 120;
const KEY: &str = "driver_exhaustion";
const AUTH_FAILURE_KEY: &str = "driver_auth_failures";

/// Durable active authentication failure for one driver.
///
/// Unlike quota exhaustion, auth failures never auto-expire on a timer: they
/// stay active until explicitly cleared after a passing credential check.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct DriverAuthFailureState {
    pub driver: String,
    /// Epoch seconds when this uninterrupted auth failure began. Preserved
    /// across repeated auth failures until explicitly cleared.
    pub failed_since_epoch_s: i64,
    /// Epoch seconds of the most recent auth failure observation or check.
    pub last_checked_epoch_s: i64,
    /// Bounded, credential-free reason reported by the driver's detector.
    pub reason: String,
}

impl DriverAuthFailureState {
    pub(crate) fn allocation_reason(&self) -> String {
        format!("{}: {}", self.driver, self.allocation_detail())
    }

    pub(crate) fn allocation_detail(&self) -> String {
        format!(
            "authentication failed, sign in required: {}",
            boss_engine_driver::sanitize_auth_reason(&self.reason)
        )
    }
}

pub(crate) fn matching_auth_failure(
    entries: &BTreeMap<String, DriverAuthFailureState>,
    driver: &str,
) -> Option<DriverAuthFailureState> {
    entries
        .get(auth_credential_key(driver))
        .map(|failure| DriverAuthFailureState {
            driver: driver.to_owned(),
            ..failure.clone()
        })
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub enum DriverExhaustionSource {
    FailedRun { execution_id: String },
    QuotaRead,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct DriverExhaustion {
    pub provider_message: String,
    pub until_epoch_s: i64,
    pub source: DriverExhaustionSource,
    pub window_label: Option<String>,
    pub probe_execution_id: Option<String>,
    /// The provider reported when the quota resets, so `until_epoch_s` is a
    /// real reset time rather than a fallback re-probe time. Rows written
    /// before this field existed read as unreported.
    #[serde(default)]
    pub reset_reported: bool,
    /// Independent hold for actual spawn/run-time hard driver refusals (hard
    /// rate limit, auth failure, or credits exhausted). With the reviewer
    /// quota hold disabled, reviews gate only on this hold (or legacy
    /// `FailedRun` rows written before this field existed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal_until_epoch_s: Option<i64>,
    /// Whether the independent refusal deadline is a provider reset. Legacy
    /// rows infer it only when it matches the known quota reset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal_reset_reported: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal_message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal_probe_execution_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_seen_epoch_s: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen_epoch_s: Option<i64>,
}

impl DriverExhaustion {
    /// Deadline of an active spawn/run-time hard refusal, or `None` when this
    /// entry came only from a weekly-plan `QuotaRead` notice.
    pub(crate) fn active_refusal_until(&self) -> Option<i64> {
        self.refusal_until_epoch_s
            .or_else(|| matches!(self.source, DriverExhaustionSource::FailedRun { .. }).then_some(self.until_epoch_s))
    }

    fn refusal_reset_is_reported(&self) -> bool {
        self.refusal_reset_reported
            .unwrap_or_else(|| self.reset_reported && self.active_refusal_until() == Some(self.until_epoch_s))
    }

    pub(crate) fn effective_refusal_message(&self) -> &str {
        self.refusal_message
            .as_deref()
            .filter(|msg| !msg.trim().is_empty())
            .unwrap_or(self.provider_message.as_str())
    }

    pub(crate) fn effective_refusal_probe(&self) -> Option<&str> {
        self.refusal_probe_execution_id.as_deref().or_else(|| {
            (self.refusal_until_epoch_s.is_none() && matches!(self.source, DriverExhaustionSource::FailedRun { .. }))
                .then_some(self.probe_execution_id.as_deref())
                .flatten()
        })
    }
}

/// One driver currently withheld from allocated work, matching
/// [`available_drivers`] with no probe owner.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct ActiveDriverBlock {
    pub driver: String,
    pub provider_message: String,
    pub until_epoch_s: i64,
    pub probing: bool,
    pub credentials: bool,
    /// `until_epoch_s` is the provider's reported reset, not a fallback
    /// re-probe time.
    pub reset_reported: bool,
}

/// Configured split plus the routing that allocation actually uses after
/// active exhaustion and probe holds. Expired diagnostic rows from
/// [`WorkDb::list_driver_exhaustion`] are not treated as blocked.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct DriverAvailability {
    pub configured: boss_protocol::DriverTrafficSplit,
    pub effective: Option<boss_protocol::DriverTrafficSplit>,
    #[builder(default)]
    pub all_unavailable: bool,
    #[builder(default)]
    pub exclusions: Vec<String>,
    #[builder(default)]
    pub blocked: Vec<ActiveDriverBlock>,
    #[builder(default)]
    pub auth_failures: Vec<DriverAuthFailureState>,
}

impl DriverAvailability {
    pub fn routing(&self) -> boss_protocol::DriverEffectiveRouting {
        boss_protocol::DriverEffectiveRouting {
            effective: self.effective,
            exclusions: self.exclusions.clone(),
            all_unavailable: self.all_unavailable,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct DriverAllocationWait {
    pub drivers: Vec<String>,
    pub until_epoch_s: i64,
    pub split: Option<boss_protocol::DriverTrafficSplit>,
    /// Authentication holds have no reset time; the deadline is only for rechecking.
    #[builder(default)]
    pub auth_failures: Vec<DriverAuthFailureState>,
    #[builder(default)]
    pub credentials: bool,
    /// Drivers whose CLI refused admission, with the cause. Independent of
    /// provider quota: `None` is a pure quota wait; when it covers every driver
    /// the wait is admission-only; otherwise it is mixed.
    pub admission: Option<CliAdmissionHold>,
}

/// Drivers held because their CLI refused admission, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliAdmissionHold {
    pub drivers: Vec<String>,
    pub refusal: String,
}

/// How long an admission-only wait is parked before dispatch rechecks it.
pub const CLI_ADMISSION_RETRY_SECS: i64 = 60;

/// The admission hold for the refused subset of `drivers`, if any.
fn admission_hold(drivers: &[&str], refusals: &std::collections::BTreeMap<String, String>) -> Option<CliAdmissionHold> {
    let refused: Vec<String> = drivers
        .iter()
        .filter(|d| refusals.contains_key(**d))
        .map(|d| (*d).to_owned())
        .collect();
    let refusal = refused
        .iter()
        .filter_map(|d| refusals.get(d))
        .cloned()
        .collect::<Vec<_>>()
        .join("; ");
    (!refused.is_empty()).then_some(CliAdmissionHold {
        drivers: refused,
        refusal,
    })
}

impl DriverAllocationWait {
    /// A wait where every driver is held by CLI admission and none by quota.
    /// `until_epoch_s` is a recheck time, not a provider reset.
    pub fn cli_admission(drivers: Vec<String>, refusal: impl Into<String>, now: i64) -> Self {
        Self::builder()
            .admission(CliAdmissionHold {
                drivers: drivers.clone(),
                refusal: refusal.into(),
            })
            .drivers(drivers)
            .until_epoch_s(now.saturating_add(CLI_ADMISSION_RETRY_SECS))
            .build()
    }

    fn is_admission_driver(&self, driver: &str) -> bool {
        self.admission
            .as_ref()
            .is_some_and(|hold| hold.drivers.iter().any(|d| d == driver))
    }

    /// Drivers of this wait that are held by quota (not by CLI admission).
    pub fn quota_drivers(&self) -> Vec<&str> {
        self.drivers
            .iter()
            .map(String::as_str)
            .filter(|d| !self.is_admission_driver(d) && !self.auth_failures.iter().any(|failure| failure.driver == *d))
            .collect()
    }

    /// The reason a parked execution carries for this wait.
    pub fn wait_source(&self) -> &'static str {
        if self.admission.is_some() {
            DISPATCH_WAIT_REASON_DRIVER_CLI_ADMISSION
        } else {
            DISPATCH_WAIT_REASON_DRIVER_QUOTA
        }
    }

    /// An admission-only deadline is a recheck time recomputed on every
    /// evaluation, so persisting it must not follow the clock.
    pub fn deadline_rolls(&self) -> bool {
        self.admission.is_some() && self.quota_drivers().is_empty()
    }
}
impl std::fmt::Display for DriverAllocationWait {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if !self.auth_failures.is_empty() {
            let mut parts: Vec<_> = self
                .auth_failures
                .iter()
                .map(DriverAuthFailureState::allocation_reason)
                .collect();
            if self.credentials {
                parts.push(
                    "Waiting for credentials; sign in on the host. Authentication is checked automatically.".to_owned(),
                );
            }
            let quota = self.quota_drivers();
            if !quota.is_empty() {
                parts.push(format!(
                    "Waiting for {} quota reset at {}",
                    quota.join(", "),
                    boss_engine_utils::iso8601::format_epoch_iso8601(self.until_epoch_s)
                ));
            }
            if let Some(hold) = &self.admission {
                parts.push(format!(
                    "Waiting for {} CLI admission: {}",
                    hold.drivers.join(", "),
                    hold.refusal
                ));
            }
            return write!(f, "{}", parts.join("; "));
        }
        if self.credentials {
            return write!(
                f,
                "Waiting for {} credentials; sign in on the host. Authentication is checked automatically.",
                self.drivers.join(", ")
            );
        }
        let quota = self.quota_drivers();
        let reset = boss_engine_utils::iso8601::format_epoch_iso8601(self.until_epoch_s);
        match &self.admission {
            None => write!(f, "Waiting for {} quota reset at {reset}", self.drivers.join(", ")),
            Some(hold) if quota.is_empty() => {
                write!(
                    f,
                    "Waiting for {} CLI admission: {}",
                    hold.drivers.join(", "),
                    hold.refusal
                )
            }
            Some(hold) => write!(
                f,
                "Waiting for {} quota reset at {reset} and {} CLI admission: {}",
                quota.join(", "),
                hold.drivers.join(", "),
                hold.refusal
            ),
        }
    }
}
impl std::error::Error for DriverAllocationWait {}

pub(crate) fn load_exhaustion(conn: &Connection) -> Result<BTreeMap<String, DriverExhaustion>> {
    let raw: Option<String> = conn
        .query_row("SELECT value FROM metadata WHERE key=?1", [KEY], |r| r.get(0))
        .optional()?;
    raw.map(|raw| serde_json::from_str(&raw).map_err(Into::into))
        .unwrap_or_else(|| Ok(BTreeMap::new()))
}
fn store(conn: &Connection, entries: &BTreeMap<String, DriverExhaustion>) -> Result<()> {
    conn.execute(
        "INSERT INTO metadata(key,value) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        params![KEY, serde_json::to_string(entries)?],
    )?;
    Ok(())
}

/// Both Agy routes authenticate with the same Google credential.
fn auth_credential_key(driver: &str) -> &str {
    if driver == "agy-3p" { "agy" } else { driver }
}

pub(crate) fn load_auth_failures(conn: &Connection) -> Result<BTreeMap<String, DriverAuthFailureState>> {
    let raw: Option<String> = conn
        .query_row("SELECT value FROM metadata WHERE key=?1", [AUTH_FAILURE_KEY], |r| {
            r.get(0)
        })
        .optional()?;
    let mut entries: BTreeMap<String, DriverAuthFailureState> = raw
        .map(|raw| serde_json::from_str(&raw))
        .transpose()?
        .unwrap_or_default();
    if let Some(mut alias) = entries.remove("agy-3p") {
        alias.driver = "agy".to_owned();
        if let Some(existing) = entries.get_mut("agy") {
            let since = existing.failed_since_epoch_s.min(alias.failed_since_epoch_s);
            if alias.last_checked_epoch_s > existing.last_checked_epoch_s {
                *existing = alias;
            }
            existing.failed_since_epoch_s = since;
        } else {
            entries.insert("agy".to_owned(), alias);
        }
    }
    Ok(entries)
}

fn store_auth_failures(conn: &Connection, entries: &BTreeMap<String, DriverAuthFailureState>) -> Result<()> {
    conn.execute(
        "INSERT INTO metadata(key,value) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        params![AUTH_FAILURE_KEY, serde_json::to_string(entries)?],
    )?;
    Ok(())
}

pub(crate) fn record_auth_failure_in(
    conn: &Connection,
    failure: &boss_engine_driver::DriverAuthFailure,
    now: i64,
) -> Result<DriverAuthFailureState> {
    let driver = auth_credential_key(&failure.driver);
    let mut entries = load_auth_failures(conn)?;
    let failed_since_epoch_s = entries
        .get(driver)
        .map_or(now, |existing| existing.failed_since_epoch_s);
    let state = DriverAuthFailureState {
        driver: driver.to_owned(),
        failed_since_epoch_s,
        last_checked_epoch_s: now,
        reason: boss_engine_driver::sanitize_auth_reason(&failure.reason),
    };
    entries.insert(driver.to_owned(), state.clone());
    store_auth_failures(conn, &entries)?;
    Ok(state)
}

fn clear_auth_failure_in(conn: &Connection, driver: &str) -> Result<bool> {
    let mut entries = load_auth_failures(conn)?;
    let removed = entries.remove(auth_credential_key(driver)).is_some();
    if removed {
        store_auth_failures(conn, &entries)?;
    }
    Ok(removed)
}
pub(crate) fn record_exhaustion(
    conn: &Connection,
    driver: &str,
    execution_id: &str,
    signal: &boss_engine_driver::ProviderLimitSignal,
    now: i64,
) -> Result<()> {
    if signal.worker_error_class(now) != boss_engine_driver::WorkerErrorClass::QuotaExhausted {
        return clear_own_probe(conn, driver, execution_id);
    }
    let mut entries = load_exhaustion(conn)?;
    // A new real refusal is current evidence even if its reset hint is stale.
    // Treat that hint as unknown rather than making fresh exhaustion inert.
    let reset = signal.reset_epoch_s.filter(|reset| *reset > now);
    let refusal_until = reset.unwrap_or_else(|| now.saturating_add(DRIVER_REPROBE_SECS));
    let active_old = entries.get(driver).filter(|old| old.until_epoch_s > now);
    let first_seen = active_old.and_then(|old| old.first_seen_epoch_s).unwrap_or(now);
    let longer = entries.get(driver).filter(|old| old.until_epoch_s > refusal_until);
    let reset_reported = longer.map_or(reset.is_some(), |old| old.reset_reported);
    let window_label = longer.and_then(|old| old.window_label.clone());
    let until = longer.map_or(refusal_until, |old| old.until_epoch_s);
    entries.insert(
        driver.to_owned(),
        DriverExhaustion::builder()
            .provider_message(signal.provider_message.clone())
            .until_epoch_s(until)
            .source(DriverExhaustionSource::FailedRun {
                execution_id: execution_id.to_owned(),
            })
            .reset_reported(reset_reported)
            .maybe_window_label(window_label)
            .refusal_until_epoch_s(refusal_until)
            .refusal_reset_reported(reset.is_some())
            .refusal_message(signal.provider_message.clone())
            .first_seen_epoch_s(first_seen)
            .last_seen_epoch_s(now)
            .build(),
    );
    store(conn, &entries)
}

/// Record a hard spawn/run-time driver refusal (hard rate limit, auth failure,
/// or credits exhausted) reported directly by `driver`. Preserves any longer
/// `QuotaRead` weekly window for general allocation while bounding review-pool
/// re-probing to the refusal's own reset or [`DRIVER_REPROBE_SECS`].
pub(crate) fn record_hard_driver_refusal_in(
    conn: &Connection,
    driver: &str,
    execution_id: &str,
    refusal: &boss_engine_driver::HardDriverRefusal,
    now: i64,
) -> Result<i64> {
    let mut entries = load_exhaustion(conn)?;
    let reset = refusal.reset_epoch_s.filter(|reset| *reset > now);
    let refusal_until = reset.unwrap_or_else(|| now.saturating_add(DRIVER_REPROBE_SECS));
    let active_old = entries.get(driver).filter(|old| old.until_epoch_s > now);
    let first_seen = active_old.and_then(|old| old.first_seen_epoch_s).unwrap_or(now);
    let longer = entries.get(driver).filter(|old| old.until_epoch_s > refusal_until);
    let reset_reported = longer.map_or(reset.is_some(), |old| old.reset_reported);
    let window_label = longer.and_then(|old| old.window_label.clone());
    let until = longer.map_or(refusal_until, |old| old.until_epoch_s);
    entries.insert(
        driver.to_owned(),
        DriverExhaustion::builder()
            .provider_message(refusal.reason.clone())
            .until_epoch_s(until)
            .source(DriverExhaustionSource::FailedRun {
                execution_id: execution_id.to_owned(),
            })
            .reset_reported(reset_reported)
            .maybe_window_label(window_label)
            .refusal_until_epoch_s(refusal_until)
            .refusal_reset_reported(reset.is_some())
            .refusal_message(refusal.reason.clone())
            .first_seen_epoch_s(first_seen)
            .last_seen_epoch_s(now)
            .build(),
    );
    store(conn, &entries)?;
    Ok(refusal_until)
}
enum ProbeOwnerState {
    Preparing,
    Launched,
    Abandoned,
}

fn probe_owner_state(conn: &Connection, execution_id: &str) -> Result<ProbeOwnerState> {
    let Some(execution) = query_execution(conn, execution_id)? else {
        return Ok(ProbeOwnerState::Abandoned);
    };
    if execution.started_at.is_some()
        || matches!(
            execution.status,
            ExecutionStatus::Running | ExecutionStatus::WaitingHuman
        )
    {
        return Ok(ProbeOwnerState::Launched);
    }
    Ok(match execution.status {
        ExecutionStatus::Claimed => ProbeOwnerState::Preparing,
        _ => ProbeOwnerState::Abandoned,
    })
}

/// Pure projection of the stored exhaustion map after applying probe-owner
/// reconciliation; the flag says whether the projection differs from storage.
/// It never writes, so presentation reads cannot race transactional writers.
fn reconcile_view(conn: &Connection) -> Result<(BTreeMap<String, DriverExhaustion>, bool)> {
    let mut entries = load_exhaustion(conn)?;
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let mut changed = false;
    let mut clear = Vec::new();
    for (driver, entry) in entries.iter_mut() {
        if let Some(refusal_until) = entry.refusal_until_epoch_s
            && !entry.refusal_reset_is_reported()
            && refusal_until <= now
            && let Some(probe_id) = entry.refusal_probe_execution_id.clone()
        {
            match probe_owner_state(conn, &probe_id)? {
                ProbeOwnerState::Preparing => {
                    entry.refusal_until_epoch_s = Some(now.saturating_add(DRIVER_PROBE_HOLD_SECS));
                    changed = true;
                }
                ProbeOwnerState::Launched => {
                    entry.refusal_until_epoch_s = None;
                    entry.refusal_message = None;
                    entry.refusal_probe_execution_id = None;
                    if entry.until_epoch_s > now && entry.window_label.is_some() {
                        entry.source = DriverExhaustionSource::QuotaRead;
                    } else if entry.until_epoch_s <= now {
                        clear.push(driver.clone());
                    }
                    changed = true;
                }
                ProbeOwnerState::Abandoned => {
                    entry.refusal_probe_execution_id = None;
                    changed = true;
                }
            }
        }
        // A known reset is authoritative; preparing a run cannot renew it.
        if entry.reset_reported || entry.until_epoch_s > now {
            continue;
        }
        let Some(probe_id) = entry.probe_execution_id.as_deref() else {
            continue;
        };
        match probe_owner_state(conn, probe_id)? {
            ProbeOwnerState::Preparing => {
                entry.until_epoch_s = now.saturating_add(DRIVER_PROBE_HOLD_SECS);
                changed = true;
            }
            ProbeOwnerState::Launched => {
                clear.push(driver.clone());
                changed = true;
            }
            ProbeOwnerState::Abandoned => {
                entry.probe_execution_id = None;
                changed = true;
            }
        }
    }
    for driver in clear {
        entries.remove(&driver);
    }
    Ok((entries, changed))
}

/// Dispatch-path reconcile: persists the projection. Callers must hold a
/// write transaction.
fn load_and_reconcile_exhaustion(conn: &Connection) -> Result<BTreeMap<String, DriverExhaustion>> {
    let (entries, changed) = reconcile_view(conn)?;
    if changed {
        store(conn, &entries)?;
    }
    Ok(entries)
}

/// Drivers still usable for this probe, plus the subset of `drivers` that
/// are excluded by an unexpired exhaustion entry. The probe owner stays available.
#[derive(Debug)]
pub(crate) struct AvailableDrivers<'a> {
    pub available: Vec<&'a str>,
    pub exhausted: Vec<String>,
}

/// The active hold on `driver`'s own quota allowance, unless `probe` owns it.
///
/// Every driver slug is its own allowance, and holds never cross slugs. The
/// two Antigravity slugs draw on separate provider buckets: `agy` runs only
/// Gemini models and `agy-3p` only Claude/GPT models, and `/usage` fan-out
/// writes each bucket's windows on its own slug. A failed-run quota error
/// does not name its bucket ("Individual quota reached"), so it is recorded
/// on the slug whose run hit it, which is the bucket of the model that run
/// used. Exhausting one bucket therefore never withholds the other slug.
fn active_hold<'a>(
    entries: &'a BTreeMap<String, DriverExhaustion>,
    driver: &str,
    probe: Option<&str>,
    now: i64,
) -> Option<&'a DriverExhaustion> {
    entries.get(driver).filter(|entry| {
        let allowed_by_probe = probe.is_some_and(|id| entry.probe_execution_id.as_deref() == Some(id));
        !allowed_by_probe && entry.until_epoch_s > now
    })
}

pub(crate) fn driver_blocking_until(
    entries: &BTreeMap<String, DriverExhaustion>,
    driver: &str,
    probe: Option<&str>,
    now: i64,
) -> Option<i64> {
    active_hold(entries, driver, probe, now).map(|entry| entry.until_epoch_s)
}

fn driver_refusal_blocking_until(
    entries: &BTreeMap<String, DriverExhaustion>,
    driver: &str,
    probe: Option<&str>,
    now: i64,
) -> Option<i64> {
    let entry = entries.get(driver)?;
    let refusal_until = entry.active_refusal_until()?;
    let allowed_by_probe = probe.is_some_and(|id| entry.effective_refusal_probe() == Some(id));
    (!allowed_by_probe && refusal_until > now).then_some(refusal_until)
}

pub(crate) fn available_drivers<'a>(
    conn: &Connection,
    drivers: &[&'a str],
    probe: Option<&str>,
) -> Result<AvailableDrivers<'a>> {
    let entries = load_and_reconcile_exhaustion(conn)?;
    let refusals = super::driver_cli_admission::refusals(conn)?;
    let auth_failures = load_auth_failures(conn)?;
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let credentials = super::driver_credentials::active(conn)?;
    let (available, exhausted): (Vec<_>, Vec<_>) = drivers.iter().copied().partition(|driver| {
        !auth_failures.contains_key(auth_credential_key(driver))
            && !credentials.contains_key(super::driver_credentials::credential_owner(driver))
            && !refusals.contains_key(*driver)
            && driver_blocking_until(&entries, driver, probe, now).is_none()
    });
    let exhausted = exhausted.into_iter().map(str::to_owned).collect();
    if available.is_empty() && !drivers.is_empty() {
        // Auth failures stay excluded until an explicit sign-in check. When
        // every driver is auth-failed, use the normal reprobe cadence rather
        // than treating the empty set as an admission-only recheck.
        let non_auth_drivers: Vec<&str> = drivers
            .iter()
            .copied()
            .filter(|driver| !auth_failures.contains_key(auth_credential_key(driver)))
            .collect();
        let until_epoch_s = if non_auth_drivers.is_empty() {
            now.saturating_add(DRIVER_REPROBE_SECS)
        } else {
            non_auth_drivers
                .iter()
                .filter_map(|d| {
                    if credentials.contains_key(super::driver_credentials::credential_owner(d)) {
                        Some(now.saturating_add(CLI_ADMISSION_RETRY_SECS))
                    } else {
                        driver_blocking_until(&entries, d, probe, now)
                    }
                })
                .min()
                .unwrap_or(now.saturating_add(CLI_ADMISSION_RETRY_SECS))
        };
        return Err(DriverAllocationWait::builder()
            .drivers(drivers.iter().map(|s| (*s).to_owned()).collect())
            .credentials(
                drivers
                    .iter()
                    .any(|driver| credentials.contains_key(super::driver_credentials::credential_owner(driver))),
            )
            .auth_failures(
                drivers
                    .iter()
                    .filter_map(|driver| matching_auth_failure(&auth_failures, driver))
                    .collect(),
            )
            .maybe_admission(admission_hold(drivers, &refusals))
            .until_epoch_s(until_epoch_s)
            .build()
            .into());
    }
    Ok(AvailableDrivers { available, exhausted })
}
/// Review-pool availability uses mainline quota state unless the runtime
/// kill switch is off. Authentication failures and hard driver refusals always apply.
pub(crate) fn available_drivers_for_review_pool<'a>(
    conn: &Connection,
    drivers: &[&'a str],
    probe: Option<&str>,
) -> Result<AvailableDrivers<'a>> {
    if super::review_quota_policy::enabled(conn)? {
        return available_drivers(conn, drivers, probe);
    }
    let entries = load_and_reconcile_exhaustion(conn)?;
    let refusals = super::driver_cli_admission::refusals(conn)?;
    let auth_failures = load_auth_failures(conn)?;
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let credentials = super::driver_credentials::active(conn)?;
    let (available, exhausted): (Vec<_>, Vec<_>) = drivers.iter().copied().partition(|driver| {
        !auth_failures.contains_key(auth_credential_key(driver))
            && !credentials.contains_key(super::driver_credentials::credential_owner(driver))
            && !refusals.contains_key(*driver)
            && driver_refusal_blocking_until(&entries, driver, probe, now).is_none()
    });
    let exhausted = exhausted.into_iter().map(str::to_owned).collect();
    if available.is_empty() && !drivers.is_empty() {
        // Auth failures stay excluded until an explicit sign-in check. When
        // every driver is auth-failed, use the normal reprobe cadence rather
        // than treating the empty set as an admission-only recheck.
        let non_auth_drivers: Vec<&str> = drivers
            .iter()
            .copied()
            .filter(|driver| !auth_failures.contains_key(auth_credential_key(driver)))
            .collect();
        let until_epoch_s = if non_auth_drivers.is_empty() {
            now.saturating_add(DRIVER_REPROBE_SECS)
        } else {
            non_auth_drivers
                .iter()
                .filter_map(|d| {
                    if credentials.contains_key(super::driver_credentials::credential_owner(d)) {
                        Some(now.saturating_add(CLI_ADMISSION_RETRY_SECS))
                    } else {
                        driver_refusal_blocking_until(&entries, d, probe, now)
                    }
                })
                .min()
                .unwrap_or(now.saturating_add(CLI_ADMISSION_RETRY_SECS))
        };
        return Err(DriverAllocationWait::builder()
            .drivers(drivers.iter().map(|s| (*s).to_owned()).collect())
            .credentials(
                drivers
                    .iter()
                    .any(|driver| credentials.contains_key(super::driver_credentials::credential_owner(driver))),
            )
            .auth_failures(
                drivers
                    .iter()
                    .filter_map(|driver| matching_auth_failure(&auth_failures, driver))
                    .collect(),
            )
            .maybe_admission(admission_hold(drivers, &refusals))
            .until_epoch_s(until_epoch_s)
            .build()
            .into());
    }
    Ok(AvailableDrivers { available, exhausted })
}

/// Serialize the first post-refusal review-pool probe while it tests whether
/// the refused driver accepts work again. Only `driver`'s own allowance is
/// probed.
pub(crate) fn reserve_review_probe(conn: &Connection, execution_id: &str, driver: &str) -> Result<bool> {
    if load_auth_failures(conn)?.contains_key(auth_credential_key(driver)) {
        return Ok(false);
    }
    if super::review_quota_policy::enabled(conn)? {
        return reserve_probe(conn, execution_id, driver);
    }
    let mut entries = load_and_reconcile_exhaustion(conn)?;
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let Some(entry) = entries.get_mut(driver) else {
        return Ok(false);
    };
    let Some(refusal_until) = entry.active_refusal_until() else {
        return Ok(false);
    };
    if entry.refusal_reset_is_reported() || refusal_until > now {
        return Ok(false);
    }
    let owner = entry.effective_refusal_probe().map(str::to_owned);
    match owner.as_deref() {
        Some(owner) if owner == execution_id => match probe_owner_state(conn, execution_id)? {
            ProbeOwnerState::Launched => {
                clear_entry_refusal(&mut entries, driver, now);
            }
            _ => {
                entry.refusal_until_epoch_s = Some(now.saturating_add(DRIVER_PROBE_HOLD_SECS));
                entry.refusal_probe_execution_id = Some(execution_id.to_owned());
            }
        },
        Some(owner) => match probe_owner_state(conn, owner)? {
            ProbeOwnerState::Preparing => {
                entry.refusal_until_epoch_s = Some(now.saturating_add(DRIVER_PROBE_HOLD_SECS));
            }
            ProbeOwnerState::Launched => {
                clear_entry_refusal(&mut entries, driver, now);
            }
            ProbeOwnerState::Abandoned => {
                entry.refusal_until_epoch_s = Some(now.saturating_add(DRIVER_PROBE_HOLD_SECS));
                entry.refusal_probe_execution_id = Some(execution_id.to_owned());
            }
        },
        None => {
            entry.refusal_until_epoch_s = Some(now.saturating_add(DRIVER_PROBE_HOLD_SECS));
            entry.refusal_probe_execution_id = Some(execution_id.to_owned());
        }
    }
    store(conn, &entries)?;
    Ok(true)
}

fn clear_entry_refusal(entries: &mut BTreeMap<String, DriverExhaustion>, driver: &str, now: i64) -> bool {
    let Some(entry) = entries.get_mut(driver) else {
        return false;
    };
    if entry.active_refusal_until().is_none() {
        return false;
    }
    entry.refusal_until_epoch_s = None;
    entry.refusal_message = None;
    entry.refusal_probe_execution_id = None;
    if entry.until_epoch_s > now && entry.window_label.is_some() {
        entry.source = DriverExhaustionSource::QuotaRead;
    } else {
        entries.remove(driver);
    }
    true
}

/// Returns whether the stored availability changed (a probe was reserved or
/// extended), so callers can notify availability subscribers after commit.
/// Only `driver`'s own allowance is probed.
pub(crate) fn reserve_probe(conn: &Connection, execution_id: &str, driver: &str) -> Result<bool> {
    if load_auth_failures(conn)?.contains_key(auth_credential_key(driver)) {
        return Ok(false);
    }
    let mut entries = load_and_reconcile_exhaustion(conn)?;
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let Some(entry) = entries.get_mut(driver) else {
        return Ok(false);
    };
    if entry.reset_reported || entry.until_epoch_s > now {
        return Ok(false);
    }
    match entry.probe_execution_id.as_deref() {
        Some(owner) if owner == execution_id => match probe_owner_state(conn, execution_id)? {
            ProbeOwnerState::Launched => {
                entries.remove(driver);
            }
            _ => {
                entry.until_epoch_s = now.saturating_add(DRIVER_PROBE_HOLD_SECS);
            }
        },
        Some(owner) => match probe_owner_state(conn, owner)? {
            ProbeOwnerState::Preparing => {
                entry.until_epoch_s = now.saturating_add(DRIVER_PROBE_HOLD_SECS);
            }
            ProbeOwnerState::Launched => {
                entries.remove(driver);
            }
            ProbeOwnerState::Abandoned => {
                entry.until_epoch_s = now.saturating_add(DRIVER_PROBE_HOLD_SECS);
                entry.probe_execution_id = Some(execution_id.to_owned());
            }
        },
        None => {
            entry.until_epoch_s = now.saturating_add(DRIVER_PROBE_HOLD_SECS);
            entry.probe_execution_id = Some(execution_id.to_owned());
        }
    }
    store(conn, &entries)?;
    Ok(true)
}
pub(crate) fn clear_own_probe(conn: &Connection, driver: &str, execution_id: &str) -> Result<()> {
    let mut entries = load_exhaustion(conn)?;
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    if entries
        .get(driver)
        .is_some_and(|e| e.probe_execution_id.as_deref() == Some(execution_id))
    {
        entries.remove(driver);
        store(conn, &entries)?;
    } else if entries
        .get(driver)
        .is_some_and(|e| e.refusal_probe_execution_id.as_deref() == Some(execution_id))
        && clear_entry_refusal(&mut entries, driver, now)
    {
        store(conn, &entries)?;
    }
    Ok(())
}

/// Bind provider resumes atomically, including synthetic work whose tracking
/// record belongs to an attempt rather than to the task itself.
pub(crate) fn link_provider_resume(
    conn: &Connection,
    dead: &WorkExecution,
    id: &str,
    source: &str,
    deadline: i64,
    driver: &str,
) -> Result<()> {
    let label = if source == DISPATCH_WAIT_REASON_DRIVER_QUOTA {
        format!("Rerouted after {driver} quota exhaustion")
    } else {
        format!(
            "Waiting for {driver} rate limit until {}",
            boss_engine_utils::iso8601::format_epoch_iso8601(deadline)
        )
    };
    conn.execute(
        "UPDATE work_executions SET transient_failure_count=?2, pre_start_failure_count=?3,
        dispatch_not_before=?4, dispatch_not_before_source=?5, dispatch_wait_reason=?6 WHERE id=?1 AND status='ready'",
        params![
            id,
            dead.transient_failure_count,
            dead.pre_start_failure_count,
            deadline.to_string(),
            source,
            label
        ],
    )?;
    conn.execute(
        "UPDATE work_executions SET provider_resume_id=?2 WHERE id=?1",
        params![dead.id, id],
    )?;
    conn.execute(
        "UPDATE pr_review_batch_members SET execution_id=?2 WHERE execution_id=?1",
        params![dead.id, id],
    )?;
    conn.execute(
        "UPDATE pr_review_guide_attempts SET execution_id=?2 WHERE execution_id=?1",
        params![dead.id, id],
    )?;
    conn.execute(
        "UPDATE answer_agent_runs SET execution_id=?2 WHERE execution_id=?1",
        params![dead.id, id],
    )?;
    conn.execute(
        "UPDATE automation_runs SET triage_execution_id=?2 WHERE triage_execution_id=?1",
        params![dead.id, id],
    )?;
    if query_execution(conn, id)?.is_some_and(|e| e.status == ExecutionStatus::Ready) {
        match super::driver_allocation::dispatch::refresh_execution_driver_decision_conn(conn, id) {
            Ok(_) => {}
            Err(err) if err.is::<DriverAllocationWait>() || err.is::<DriverAllocationRefused>() => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// Presentation read model: the same availability gate dispatch uses, plus
/// the configured split renormalised over still-routable drivers.
pub(crate) fn driver_availability(conn: &Connection) -> Result<DriverAvailability> {
    let configured = super::driver_allocation::load_driver_traffic_split_conn(conn)?;
    let (entries, _) = reconcile_view(conn)?;
    let auth_map = load_auth_failures(conn)?;
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let refusals = super::driver_cli_admission::refusals(conn)?;
    let mut blocked = Vec::new();
    let mut exclusions = configured.zero_share_exclusions();
    let mut available = Vec::new();
    for driver in boss_protocol::DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER {
        if let Some(auth) = auth_map.get(auth_credential_key(driver)) {
            exclusions.push(format!("{driver} excluded: authentication failed ({})", auth.reason));
            continue;
        }
        if let Some(entry) = entries.get(driver)
            && entry.until_epoch_s > now
        {
            blocked.push(
                ActiveDriverBlock::builder()
                    .driver(driver)
                    .provider_message(entry.provider_message.clone())
                    .until_epoch_s(entry.until_epoch_s)
                    .probing(entry.probe_execution_id.is_some())
                    .credentials(false)
                    .reset_reported(entry.reset_reported)
                    .build(),
            );
        }
        if let Some(reason) = refusals.get(driver) {
            exclusions.push(format!("{driver} excluded: CLI admission refused: {reason}"));
            continue;
        }
        let Some(entry) = active_hold(&entries, driver, None, now) else {
            available.push(driver);
            continue;
        };
        let until = boss_engine_utils::iso8601::format_epoch_iso8601(entry.until_epoch_s);
        exclusions.push(if entry.probe_execution_id.is_some() {
            format!("{driver} excluded: quota probe until {until}")
        } else {
            format!("{driver} excluded: quota exhausted until {until}")
        });
    }
    let credentials = super::driver_credentials::active(conn)?;
    for driver in boss_protocol::DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER {
        let Some(failure) = credentials.get(super::driver_credentials::credential_owner(driver)) else {
            continue;
        };
        available.retain(|candidate| *candidate != driver);
        blocked.retain(|block| block.driver != driver);
        exclusions.push(format!("{driver} excluded: credentials missing; sign in on the host"));
        blocked.push(
            ActiveDriverBlock::builder()
                .driver(driver)
                .provider_message(failure.reason.clone())
                .until_epoch_s(now.saturating_add(CLI_ADMISSION_RETRY_SECS))
                .probing(false)
                .credentials(true)
                .reset_reported(false)
                .build(),
        );
    }

    let (effective, all_unavailable) = match configured.renormalised_over(&available) {
        Ok(split) => (Some(split), false),
        Err(_) => (None, true),
    };
    super::driver_quota_failures::annotate(conn, &mut exclusions)?;
    Ok(DriverAvailability::builder()
        .configured(configured)
        .maybe_effective(effective)
        .all_unavailable(all_unavailable)
        .exclusions(exclusions)
        .blocked(blocked)
        .auth_failures(auth_map.into_values().collect())
        .build())
}

/// Park `id` on `wait`. Returns whether the row changed: re-parking the same
/// wait is a no-op, and an admission-only recheck deadline already in the
/// future is kept rather than rolled forward, so a repeated evaluation neither
/// writes nor needs an event.
pub(crate) fn park_allocation(conn: &Connection, id: &str, wait: &DriverAllocationWait) -> Result<bool> {
    let source = wait.wait_source();
    let label = wait.to_string();
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let (status, current_source, current_until, current_label): (
        String,
        Option<String>,
        Option<String>,
        Option<String>,
    ) = conn.query_row(
        "SELECT status, dispatch_not_before_source, dispatch_not_before, dispatch_wait_reason
             FROM work_executions WHERE id=?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    let mut until = wait.until_epoch_s.to_string();
    if wait.deadline_rolls()
        && current_source.as_deref() == Some(source)
        && let Some(existing) = current_until.as_deref()
        && existing
            .parse::<i64>()
            .is_ok_and(|e| e > now && e <= wait.until_epoch_s)
    {
        until = existing.to_owned();
    }
    if status != "claimed"
        && current_source.as_deref() == Some(source)
        && current_until.as_deref() == Some(until.as_str())
        && current_label.as_deref() == Some(label.as_str())
    {
        return Ok(false);
    }
    conn.execute(
        "UPDATE work_executions SET status=CASE WHEN status='claimed' THEN 'ready' ELSE status END,
        dispatch_not_before=?2, dispatch_not_before_source=?4, dispatch_wait_reason=?3 WHERE id=?1",
        params![id, until, label, source],
    )?;
    Ok(true)
}
fn apply_quota_windows<'a>(
    entries: &mut BTreeMap<String, DriverExhaustion>,
    driver: &str,
    observed_at_epoch_s: i64,
    now: i64,
    windows: impl Iterator<Item = &'a boss_protocol::DriverQuotaLimit> + Clone,
) {
    let binding = windows
        .clone()
        .filter(|w| w.exhausted_at(now))
        .map(|w| {
            (
                w,
                w.resets_at_epoch_s
                    .unwrap_or(observed_at_epoch_s.saturating_add(DRIVER_REPROBE_SECS)),
            )
        })
        .filter(|(_, until)| *until > now)
        .max_by_key(|(_, until)| *until);
    let old = entries.get(driver);
    if let Some((window, until)) = binding {
        let first_seen = old
            .filter(|old| old.until_epoch_s > now)
            .and_then(|old| old.first_seen_epoch_s)
            .unwrap_or(observed_at_epoch_s);
        let label = window
            .model_group
            .as_ref()
            .map_or_else(|| window.label.clone(), |group| format!("{group}: {}", window.label));
        let message = format!("{label} quota exhausted ({}% used)", window.used_percent);
        if let Some(old) = old.filter(|old| {
            (matches!(old.source, DriverExhaustionSource::FailedRun { .. }) && old.until_epoch_s > now)
                || old.probe_execution_id.is_some()
        }) {
            let mut preserved = old.clone();
            // A fresh exhausted reading revokes the old reservation.
            // Its worker must not bypass or clear this new evidence.
            preserved.probe_execution_id = None;
            preserved.first_seen_epoch_s = Some(first_seen);
            preserved.last_seen_epoch_s = Some(observed_at_epoch_s);
            if until > preserved.until_epoch_s {
                preserved.until_epoch_s = until;
                preserved.window_label = Some(label.clone());
                preserved.provider_message = message.clone();
                preserved.reset_reported = window.resets_at_epoch_s.is_some();
            }
            entries.insert(driver.to_owned(), preserved);
            return;
        }
        entries.insert(
            driver.to_owned(),
            DriverExhaustion::builder()
                .provider_message(message)
                .until_epoch_s(until)
                .source(DriverExhaustionSource::QuotaRead)
                .window_label(label)
                .reset_reported(window.resets_at_epoch_s.is_some())
                .first_seen_epoch_s(first_seen)
                .last_seen_epoch_s(observed_at_epoch_s)
                .build(),
        );
    } else if windows.clone().next().is_some()
        && windows
            .clone()
            .all(|w| w.used_percent.is_finite() && w.used_percent < 100.0)
        && old.is_some_and(|old| {
            matches!(old.source, DriverExhaustionSource::QuotaRead) && old.probe_execution_id.is_none()
        })
    {
        entries.remove(driver);
    }
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Apply each fresh, completed provider sample once. A cached response is
    /// never allowed to renew an unknown reset or overwrite a newer failure.
    pub fn record_quota_snapshot(&self, snapshot: &boss_protocol::DriverQuotaSnapshot, now: i64) -> Result<bool> {
        const OBSERVATIONS: &str = "driver_quota_observations";
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut entries = load_exhaustion(&tx)?;
        let before = entries.clone();
        let raw: Option<String> = tx
            .query_row("SELECT value FROM metadata WHERE key=?1", [OBSERVATIONS], |r| r.get(0))
            .optional()?;
        let mut failures = super::driver_quota_failures::load(&tx)?;
        let mut observed: BTreeMap<String, i64> = raw
            .as_deref()
            .map(serde_json::from_str)
            .transpose()?
            .unwrap_or_default();
        for entry in &snapshot.entries {
            if !boss_protocol::DRIVER_QUOTA_ORDER.contains(&entry.driver.as_str())
                || snapshot.pending_drivers.contains(&entry.driver)
                || entry.observed_at_epoch_s > now
                || now.saturating_sub(entry.observed_at_epoch_s) > DRIVER_REPROBE_SECS
                || observed
                    .get(&entry.driver)
                    .is_some_and(|old| *old >= entry.observed_at_epoch_s)
            {
                continue;
            }
            observed.insert(entry.driver.clone(), entry.observed_at_epoch_s);
            if matches!(entry.outcome, boss_protocol::DriverQuotaOutcome::Unavailable { .. }) {
                failures.insert(entry.driver.clone(), entry.clone());
            } else {
                failures.remove(&entry.driver);
            }
            let boss_protocol::DriverQuotaOutcome::Reading(reading) = &entry.outcome else {
                continue;
            };
            // Old wire payloads have no complete list and cannot establish
            // that every applicable window is healthy.
            if reading.windows.is_empty() || reading.display_only_reason.is_some() {
                continue;
            }
            apply_quota_windows(
                &mut entries,
                &entry.driver,
                entry.observed_at_epoch_s,
                now,
                reading.windows.iter().filter(|w| w.applies_to_dispatch),
            );
        }
        super::driver_quota_failures::store(&tx, &failures)?;
        let changed = before != entries;
        let mut pending = PendingEvents::new();
        if changed {
            store(&tx, &entries)?;
            refresh_quota_waiters(&tx, &mut pending)?;
            super::review_batch_quota::reconcile_review_batches_for_quota_in_tx(
                &tx,
                self.review_pool_size,
                &mut pending,
            )?;
        }
        tx.execute(
            "INSERT INTO metadata(key,value) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![OBSERVATIONS, serde_json::to_string(&observed)?],
        )?;
        tx.commit()?;
        for event in pending.into_events() {
            self.event_bus().publish(event);
        }
        Ok(changed)
    }

    /// Includes expired entries for diagnostics; expiry is applied lazily by allocation.
    pub fn list_driver_exhaustion(&self) -> Result<BTreeMap<String, DriverExhaustion>> {
        let conn = self.connect()?;
        load_exhaustion(&conn)
    }

    /// Active per-driver authentication failures. These never auto-expire on a
    /// timer and remain until explicitly cleared after a passing credential check.
    pub fn list_driver_auth_failures(&self) -> Result<BTreeMap<String, DriverAuthFailureState>> {
        let conn = self.connect()?;
        load_auth_failures(&conn)
    }

    /// Persist an active authentication failure for `failure.driver`.
    /// Preserves `failed_since_epoch_s` across repeated failures while updating
    /// `last_checked_epoch_s` and the sanitized reason.
    pub fn record_driver_auth_failure(
        &self,
        failure: &boss_engine_driver::DriverAuthFailure,
        now: i64,
    ) -> Result<DriverAuthFailureState> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let state = record_auth_failure_in(&tx, failure, now)?;
        let mut pending = PendingEvents::new();
        super::review_batch_quota::reconcile_review_batches_for_quota_in_tx(&tx, self.review_pool_size, &mut pending)?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(state)
    }

    /// Classify `raw_output` using the single driver auth detector and, when an
    /// auth failure is detected, persist it as an active auth failure.
    pub fn record_driver_auth_failure_if_detected(
        &self,
        driver: &str,
        raw_output: &str,
        now: i64,
    ) -> Result<Option<DriverAuthFailureState>> {
        let Some(failure) = boss_engine_driver::classify_driver_auth_failure(driver, raw_output) else {
            return Ok(None);
        };
        self.record_driver_auth_failure(&failure, now).map(Some)
    }

    /// Classify `raw_output`, persist any detected auth failure, and emit a
    /// uniform warning log tagged with `execution_id` and `context`.
    pub fn record_and_log_driver_auth_failure(
        &self,
        execution_id: &str,
        driver: &str,
        raw_output: &str,
        now: i64,
        context: &str,
    ) -> Option<DriverAuthFailureState> {
        match self.record_driver_auth_failure_if_detected(driver, raw_output, now) {
            Ok(Some(state)) => {
                tracing::warn!(
                    execution_id,
                    driver = %state.driver,
                    reason = %state.reason,
                    context,
                    "detected driver authentication failure; marked driver unavailable",
                );
                Some(state)
            }
            Ok(None) => None,
            Err(err) => {
                tracing::warn!(
                    execution_id,
                    driver,
                    context,
                    ?err,
                    "could not record driver authentication failure",
                );
                None
            }
        }
    }

    /// Explicitly clear an active authentication failure for `driver`, ONLY
    /// when `outcome` is [`boss_engine_driver::DriverAuthCheckOutcome::Authenticated`].
    ///
    /// - `Authenticated`: removes the active auth failure and refreshes waiters.
    /// - `Unauthenticated(failure)`: updates an *existing* active auth failure
    ///   (preserving `failed_since_epoch_s`, refreshing `last_checked_epoch_s`
    ///   and `reason`); does NOT create a new entry if `driver` had no active
    ///   auth failure; returns `Ok(false)`.
    /// - `Inconclusive(_)`: keeps any existing auth failure active (updating
    ///   `last_checked_epoch_s`); never clears; returns `Ok(false)`.
    pub fn clear_driver_auth_failure_after_check(
        &self,
        driver: &str,
        outcome: &boss_engine_driver::DriverAuthCheckOutcome,
        now: i64,
    ) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut pending = PendingEvents::new();
        let driver = auth_credential_key(driver);
        let cleared = match outcome {
            boss_engine_driver::DriverAuthCheckOutcome::Authenticated => {
                let cleared = clear_auth_failure_in(&tx, driver)?;
                if cleared {
                    refresh_quota_waiters(&tx, &mut pending)?;
                    super::review_batch_quota::reconcile_review_batches_for_quota_in_tx(
                        &tx,
                        self.review_pool_size,
                        &mut pending,
                    )?;
                }
                cleared
            }
            boss_engine_driver::DriverAuthCheckOutcome::Unauthenticated(failure) => {
                let entries = load_auth_failures(&tx)?;
                if entries.contains_key(driver) {
                    let mut normalized = failure.clone();
                    normalized.driver = driver.to_owned();
                    record_auth_failure_in(&tx, &normalized, now)?;
                    super::review_batch_quota::reconcile_review_batches_for_quota_in_tx(
                        &tx,
                        self.review_pool_size,
                        &mut pending,
                    )?;
                }
                false
            }
            boss_engine_driver::DriverAuthCheckOutcome::Inconclusive(_) => {
                let mut entries = load_auth_failures(&tx)?;
                if let Some(existing) = entries.get_mut(driver) {
                    existing.last_checked_epoch_s = now;
                    store_auth_failures(&tx, &entries)?;
                }
                false
            }
        };
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(cleared)
    }

    /// Active exhaustion, probe holds, and effective routing. Expired
    /// diagnostic rows are not blocked.
    pub fn driver_availability(&self) -> Result<DriverAvailability> {
        let conn = self.connect()?;
        driver_availability(&conn)
    }
    /// Final resolved driver gate, including synthetic work without a task row.
    /// Review-pool executions honor quota snapshots unless the reviewer quota
    /// hold kill switch is off; actual spawn/run-time refusals always apply.
    pub fn check_provider_before_launch(&self, execution_id: &str, driver: &str) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let is_review_pool = query_execution(&tx, execution_id)?
            .is_some_and(|e| matches!(e.kind, ExecutionKind::PrReview | ExecutionKind::PrReviewGuide));
        let availability = if is_review_pool {
            available_drivers_for_review_pool(&tx, &[driver], Some(execution_id))
        } else {
            available_drivers(&tx, &[driver], Some(execution_id))
        };
        match availability {
            Ok(_) => {
                let reserved = if is_review_pool {
                    reserve_review_probe(&tx, execution_id, driver)?
                } else {
                    reserve_probe(&tx, execution_id, driver)?
                };
                let execution = if reserved {
                    query_execution(&tx, execution_id)?
                } else {
                    None
                };
                tx.commit()?;
                // A probe hold changes what subscribers should display, and
                // nothing else announces it before the worker starts.
                if let Some(execution) = execution {
                    let mut pending = PendingEvents::new();
                    stage_execution_status_changed(&mut pending, &execution);
                    for event in pending.into_events() {
                        self.event_bus().publish(event);
                    }
                }
                Ok(())
            }
            Err(err) => {
                if let Some(wait) = err.downcast_ref::<DriverAllocationWait>() {
                    park_allocation(&tx, execution_id, wait)?;
                    tx.commit()?;
                }
                Err(err)
            }
        }
    }

    /// Clear an active spawn/run-time hard refusal on `driver` (for example
    /// once a probe or healthy run proves the driver accepts work again) while
    /// preserving any active weekly-plan `QuotaRead` notice for general
    /// allocation, then re-admit any parked review batches that can now run.
    pub fn clear_driver_refusal(&self, driver: &str) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut entries = load_exhaustion(&tx)?;
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let cleared = clear_entry_refusal(&mut entries, driver, now);
        let mut pending = PendingEvents::new();
        if cleared {
            store(&tx, &entries)?;
            refresh_quota_waiters(&tx, &mut pending)?;
            super::review_batch_quota::reconcile_review_batches_for_quota_in_tx(
                &tx,
                self.review_pool_size,
                &mut pending,
            )?;
        }
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(cleared)
    }

    /// Hold dispatch after a live provider refusal without ending its worker.
    /// Unlike balance exhaustion, this also admits short credit-rate limits.
    pub fn record_live_provider_refusal(
        &self,
        driver: &str,
        execution_id: &str,
        evidence: &str,
        retry_at: i64,
        now: i64,
    ) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let quota_message = load_exhaustion(&tx)?
            .get(driver)
            .filter(|entry| entry.window_label.is_some() && entry.until_epoch_s > retry_at)
            .map(|entry| entry.provider_message.clone());
        record_hard_driver_refusal_in(
            &tx,
            driver,
            execution_id,
            &boss_engine_driver::HardDriverRefusal {
                reason: evidence.to_owned(),
                reset_epoch_s: Some(retry_at),
            },
            now,
        )?;
        if let Some(message) = quota_message {
            // The independent refusal_message carries the live diagnostic;
            // retain the quota diagnostic for when this worker recovers.
            let mut entries = load_exhaustion(&tx)?;
            if let Some(entry) = entries.get_mut(driver) {
                entry.provider_message = message;
            }
            store(&tx, &entries)?;
        }
        let mut pending = PendingEvents::new();
        super::review_batch_quota::reconcile_review_batches_for_quota_in_tx(&tx, self.review_pool_size, &mut pending)?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(())
    }

    /// Drop a live refusal recorded for `execution_id` after that worker recovered in place.
    pub fn clear_live_provider_refusal(&self, driver: &str, execution_id: &str) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut entries = load_exhaustion(&tx)?;
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let owned = entries.get(driver).is_some_and(|entry| {
            matches!(
                &entry.source,
                DriverExhaustionSource::FailedRun { execution_id: owner } if owner == execution_id
            ) || entry.refusal_probe_execution_id.as_deref() == Some(execution_id)
        });
        if owned && clear_entry_refusal(&mut entries, driver, now) {
            store(&tx, &entries)?;
        }
        let mut pending = PendingEvents::new();
        refresh_quota_waiters(&tx, &mut pending)?;
        super::review_batch_quota::reconcile_review_batches_for_quota_in_tx(&tx, self.review_pool_size, &mut pending)?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(())
    }

    /// Record that `driver` is quota-exhausted without creating a successor.
    /// Short rate limits are not exhaustion: they clear this execution's
    /// probe hold, if any, and leave the engine-wide record unchanged.
    pub fn record_driver_exhaustion(
        &self,
        driver: &str,
        execution_id: &str,
        signal: &boss_engine_driver::ProviderLimitSignal,
        now: i64,
    ) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        record_exhaustion(&tx, driver, execution_id, signal, now)?;
        let mut pending = PendingEvents::new();
        super::review_batch_quota::reconcile_review_batches_for_quota_in_tx(&tx, self.review_pool_size, &mut pending)?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(())
    }

    /// A launch-time availability change happened before worker spawn. Keep
    /// the same execution ready and close only its unstarted run.
    pub fn defer_provider_launch(&self, execution_id: &str, wait: &DriverAllocationWait) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut pending = PendingEvents::new();
        tx.execute("UPDATE work_runs SET status='cancelled', finished_at=?2, error_text=?3 WHERE execution_id=?1 AND finished_at IS NULL",
            params![execution_id, now_string(), wait.to_string()])?;
        tx.execute(
            "UPDATE work_executions SET status='ready', started_at=NULL,
             cube_lease_id=NULL, cube_workspace_id=NULL, workspace_path=NULL
             WHERE id=?1 AND status='running'",
            [execution_id],
        )?;
        park_allocation(&tx, execution_id, wait)?;
        if let Some(execution) = query_execution(&tx, execution_id)? {
            stage_execution_status_changed(&mut pending, &execution);
        }
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(())
    }
    pub fn park_driver_allocation(&self, execution_id: &str, wait: &DriverAllocationWait) -> Result<()> {
        let conn = self.connect()?;
        park_allocation(&conn, execution_id, wait).map(|_| ())
    }
}

/// Only quota- or admission-owned ready rows may lose their deadline. A mixed
/// wait is released as soon as either cause clears and allocation succeeds. Reuse allocation so
/// explicit pins, pool drivers, capability gates and the split remain authoritative.
pub(crate) fn refresh_quota_waiters(conn: &Connection, pending: &mut PendingEvents) -> Result<()> {
    let ids = {
        let mut stmt = conn.prepare(
            "SELECT id FROM work_executions
             WHERE status='ready'
               AND dispatch_not_before_source IN (?1, ?2)
               AND NOT EXISTS (
                   SELECT 1 FROM pr_review_batch_members m
                   JOIN pr_review_batches b ON b.id = m.batch_id
                   WHERE m.execution_id = work_executions.id
                     AND b.quota_parked_reason IS NOT NULL
               )",
        )?;
        stmt.query_map(
            [
                DISPATCH_WAIT_REASON_DRIVER_QUOTA,
                DISPATCH_WAIT_REASON_DRIVER_CLI_ADMISSION,
            ],
            |r| r.get::<_, String>(0),
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for id in ids {
        match super::driver_allocation::dispatch::refresh_execution_driver_decision_conn(conn, &id) {
            Ok(_) => {}
            Err(err) if err.is::<DriverAllocationWait>() || err.is::<DriverAllocationRefused>() => {}
            Err(err) => return Err(err),
        }
        if let Some(updated) = query_execution(conn, &id)? {
            stage_execution_status_changed(pending, &updated);
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "quota_recovery_tests.rs"]
mod quota_recovery_tests;
