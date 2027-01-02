//! Durable provider availability, independent of the configured traffic split.
pub(crate) mod credit_refusals;
pub(crate) mod credits;

use crate::*;
use std::collections::BTreeMap;

use boss_engine_storage_values::dispatch_wait::{
    DISPATCH_WAIT_REASON_BEDROCK_BUDGET, DISPATCH_WAIT_REASON_BEDROCK_CONCURRENCY,
    DISPATCH_WAIT_REASON_DRIVER_CLI_ADMISSION, DISPATCH_WAIT_REASON_DRIVER_QUOTA,
    DISPATCH_WAIT_REASON_KIRO_CONCURRENCY, DISPATCH_WAIT_REASON_OPENROUTER_BUDGET,
    DISPATCH_WAIT_REASON_OPENROUTER_CONCURRENCY, DISPATCH_WAIT_REASON_PROVIDER_RATE_LIMIT,
};

/// Unknown resets are retried after fifteen minutes, never disabled indefinitely.
pub const DRIVER_REPROBE_SECS: i64 = 15 * 60;
/// Two sampler intervals plus a full probe timeout, allowing a delayed refresh.
pub const CLAUDE_CREDIT_FRESH_SECS: i64 = 2 * crate::DRIVER_QUOTA_SAMPLE_INTERVAL.as_secs() as i64 + 25;
/// Serialize the first post-reset dispatch while it tests the entitlement.
pub const DRIVER_PROBE_HOLD_SECS: i64 = 120;
const KEY: &str = "driver_exhaustion";

/// `now + `[`DRIVER_PROBE_HOLD_SECS`], the instant a preparing probe hold
/// is renewed to on every dispatch reconcile.
pub(crate) fn rolling_probe_hold_epoch(now_epoch_s: i64) -> i64 {
    now_epoch_s.saturating_add(DRIVER_PROBE_HOLD_SECS)
}

/// True when two `split_at_decision` JSON blobs name the same decision after
/// stripping probe-hold timestamps from `exclusions`.
///
/// A hold is renewed only after its stored timestamp expires, so an expired
/// timestamp and the renewed now+120 timestamp are the same hold. A real
/// reported reset stays outside the rolling window and still counts as a
/// change.
pub(crate) fn split_json_equal_ignoring_rolling_probe_hold(
    left: Option<&str>,
    right: Option<&str>,
    now_epoch_s: i64,
) -> bool {
    match (left, right) {
        (None, None) => true,
        (Some(left), Some(right)) if left == right => true,
        (Some(left), Some(right)) => {
            let Ok(mut left_value) = serde_json::from_str::<serde_json::Value>(left) else {
                return false;
            };
            let Ok(mut right_value) = serde_json::from_str::<serde_json::Value>(right) else {
                return false;
            };
            normalize_probe_hold_in_split_value(&mut left_value, now_epoch_s, true);
            normalize_probe_hold_in_split_value(&mut right_value, now_epoch_s, true);
            left_value == right_value
        }
        _ => false,
    }
}

/// In-place rewrite of `split_at_decision.exclusions` so a renewed now+120
/// probe hold does not look like a new legacy decision. Any `until <iso>`
/// timestamp in `(now, now+PROBE_HOLD]` is the rolling hold from this or a
/// recent retry, not a distinct reset.
pub(crate) fn normalize_rolling_probe_hold_in_split_value(split: &mut serde_json::Value, now_epoch_s: i64) {
    normalize_probe_hold_in_split_value(split, now_epoch_s, false);
}

fn normalize_probe_hold_in_split_value(split: &mut serde_json::Value, now_epoch_s: i64, include_expired: bool) {
    let Some(exclusions) = split.get_mut("exclusions").and_then(|value| value.as_array_mut()) else {
        return;
    };
    for item in exclusions {
        let Some(text) = item.as_str() else {
            continue;
        };
        if let Some(normalized) = replace_rolling_probe_hold_until(text, now_epoch_s, include_expired) {
            *item = serde_json::Value::String(normalized);
        }
    }
}

/// Replace a rolling probe-hold timestamp with a stable marker. A hold is
/// renewed only after its stored timestamp expires, so for the `changed`
/// comparison an expired timestamp is the same hold; the comparison must not
/// treat it as a new reset.
fn replace_rolling_probe_hold_until(text: &str, now_epoch_s: i64, include_expired: bool) -> Option<String> {
    const MARKER: &str = " until ";
    let stamp_at = text.rfind(MARKER)? + MARKER.len();
    let epoch = boss_engine_utils::iso8601::parse_iso8601_to_epoch(text[stamp_at..].trim())?;
    let in_rolling_window = epoch > now_epoch_s && epoch <= rolling_probe_hold_epoch(now_epoch_s);
    // Renewal happens just after the stored now+120 timestamp expires. A real
    // reported reset is hours away and stays a change even after it elapses.
    let recently_expired_probe_hold =
        include_expired && epoch <= now_epoch_s && now_epoch_s.saturating_sub(epoch) <= DRIVER_PROBE_HOLD_SECS;
    if in_rolling_window || recently_expired_probe_hold {
        Some(format!("{}<probe-hold>", &text[..stamp_at]))
    } else {
        None
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub enum DriverExhaustionSource {
    FailedRun { execution_id: String },
    QuotaRead,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct DriverExhaustion {
    /// Transient projection; stored quota remains intact for kill-switch rollback.
    #[serde(skip)]
    #[builder(default)]
    pub credits_available: bool,
    /// A real refusal received while credits were available always retains its hold.
    #[serde(default)]
    #[builder(default)]
    pub refusal_on_credits: bool,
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
    /// OpenRouter throttling and host-policy refusals keyed by canonical model
    /// id. A model hold does not by itself exclude the driver from routing.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[builder(default)]
    pub model_holds: BTreeMap<String, OpenRouterModelHold>,
}

/// One OpenRouter model's 30-minute hold for throttling or a host-policy refusal.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct OpenRouterModelHold {
    pub provider_message: String,
    pub until_epoch_s: i64,
    pub reset_reported: bool,
}

impl DriverExhaustion {
    fn has_active_model_holds(&self, now: i64) -> bool {
        self.model_holds.values().any(|hold| hold.until_epoch_s > now)
    }

    /// True when this entry only holds individual OpenRouter models and has
    /// no active or in-flight driver-wide hold or refusal to probe.
    fn is_model_only(&self, now: i64) -> bool {
        !self.model_holds.is_empty()
            && self.until_epoch_s <= now
            && self.probe_execution_id.is_none()
            && self.refusal_probe_execution_id.is_none()
            && self.refusal_until_epoch_s.is_none_or(|until| until <= now)
    }

    pub(crate) fn covered_by_credits(&self) -> bool {
        self.credits_available
            && !self.refusal_on_credits
            && !boss_engine_driver::provider_limit::is_auth_refusal_text(self.effective_refusal_message())
    }

    /// Deadline of an active spawn/run-time hard refusal, or `None` when this
    /// entry came only from a weekly-plan `QuotaRead` notice.
    pub fn active_refusal_until(&self) -> Option<i64> {
        if self.covered_by_credits() {
            return None;
        }
        self.refusal_until_epoch_s
            .or_else(|| matches!(self.source, DriverExhaustionSource::FailedRun { .. }).then_some(self.until_epoch_s))
    }

    fn refusal_reset_is_reported(&self) -> bool {
        self.refusal_reset_reported
            .unwrap_or_else(|| self.reset_reported && self.active_refusal_until() == Some(self.until_epoch_s))
    }

    pub fn effective_refusal_message(&self) -> &str {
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

    /// The quota deadline is a rolling probe hold: an unreported reset kept
    /// alive by a claimed, unstarted probe owner. `reconcile_view_at` renews
    /// it from `now` on every read, so the exact timestamp is not a routing
    /// input.
    pub(crate) fn is_rolling_probe_hold(&self) -> bool {
        !self.reset_reported && self.probe_execution_id.is_some()
    }

    /// The independent refusal deadline is a rolling probe hold, renewed from
    /// `now` while its probe owner is preparing.
    pub(crate) fn is_rolling_refusal_probe_hold(&self) -> bool {
        !self.refusal_reset_is_reported() && self.effective_refusal_probe().is_some()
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
/// active exhaustion, probe holds, and concurrency pacing. Expired diagnostic
/// rows from [`WorkDb::list_driver_exhaustion`] are not treated as blocked.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
pub struct DriverAvailability {
    pub configured: boss_protocol::DriverTrafficSplit,
    pub effective: Option<boss_protocol::DriverTrafficSplit>,
    #[builder(default)]
    pub all_unavailable: bool,
    #[builder(default)]
    pub exclusions: Vec<String>,
    #[builder(default)]
    pub blocked: Vec<ActiveDriverBlock>,
    pub kiro_concurrency: Option<boss_protocol::KiroConcurrencyLimit>,
    pub bedrock_concurrency: Option<boss_protocol::BedrockConcurrencyLimit>,
    /// Reported even while the Bedrock cap is off, so a change to the stored
    /// maximum is broadcast either way.
    pub bedrock_max_workers: Option<boss_protocol::BedrockMaxWorkersSetting>,
    pub bedrock_budget: Option<boss_protocol::BedrockMonthlyBudgetStatus>,
    pub openrouter_budget: Option<boss_protocol::OpenRouterWeeklyBudgetStatus>,
    pub openrouter_max_workers: Option<boss_protocol::OpenRouterMaxWorkersSetting>,
    #[builder(default)]
    pub pacing: Vec<boss_protocol::DriverPacingStatus>,
}

impl DriverAvailability {
    pub fn routing(&self) -> boss_protocol::DriverEffectiveRouting {
        boss_protocol::DriverEffectiveRouting {
            effective: self.effective,
            exclusions: self.exclusions.clone(),
            all_unavailable: self.all_unavailable,
            kiro_concurrency: self.kiro_concurrency.clone(),
            bedrock_concurrency: self.bedrock_concurrency.clone(),
            bedrock_max_workers: self.bedrock_max_workers,
            bedrock_budget: self.bedrock_budget.clone(),
            openrouter_budget: self.openrouter_budget.clone(),
            openrouter_max_workers: self.openrouter_max_workers,
            pacing: self.pacing.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
pub struct DriverAllocationWait {
    pub drivers: Vec<String>,
    pub until_epoch_s: i64,
    pub split: Option<boss_protocol::DriverTrafficSplit>,
    #[builder(default)]
    pub credentials: bool,
    /// Drivers whose CLI refused admission, with the cause. Independent of
    /// provider quota: `None` is a pure quota wait; when it covers every driver
    /// the wait is admission-only; otherwise it is mixed.
    pub admission: Option<CliAdmissionHold>,
    /// Kiro is at its adaptive credit-rate cap and no other eligible driver
    /// remains. Distinct from a quota hold: Kiro's share is unchanged.
    #[builder(default)]
    pub kiro_concurrency: bool,
    /// Bedrock is at its concurrency cap and no other eligible driver remains
    /// (or the row is explicitly pinned to Bedrock). Distinct from a quota
    /// hold: Bedrock's share is unchanged.
    #[builder(default)]
    pub bedrock_concurrency: bool,
    /// OpenRouter is at its stored worker maximum and no other eligible driver
    /// remains (or the row is explicitly pinned to OpenRouter). Distinct from a
    /// quota hold: OpenRouter's share is unchanged.
    #[builder(default)]
    pub openrouter_concurrency: bool,
    /// Reason Bedrock is held by its monthly dollar limit (or fail-closed when
    /// spend cannot be established). Never bypassed by a probe execution.
    pub bedrock_budget: Option<String>,
    pub openrouter_budget: Option<String>,
    /// Every eligible funded driver is excluded for this work item after a
    /// provider rate-limit stall move. Bounded by `until_epoch_s`.
    #[builder(default)]
    pub provider_rate_limit_exclusion: bool,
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
    pub(crate) fn quota_drivers(&self) -> Vec<&str> {
        self.drivers
            .iter()
            .map(String::as_str)
            .filter(|d| !self.is_admission_driver(d))
            .collect()
    }

    /// The reason a parked execution carries for this wait.
    pub fn wait_source(&self) -> &'static str {
        if self.kiro_concurrency {
            DISPATCH_WAIT_REASON_KIRO_CONCURRENCY
        } else if self.bedrock_budget.is_some() {
            DISPATCH_WAIT_REASON_BEDROCK_BUDGET
        } else if self.openrouter_budget.is_some() {
            DISPATCH_WAIT_REASON_OPENROUTER_BUDGET
        } else if self.openrouter_concurrency {
            DISPATCH_WAIT_REASON_OPENROUTER_CONCURRENCY
        } else if self.bedrock_concurrency {
            DISPATCH_WAIT_REASON_BEDROCK_CONCURRENCY
        } else if self.provider_rate_limit_exclusion {
            DISPATCH_WAIT_REASON_PROVIDER_RATE_LIMIT
        } else if self.admission.is_some() {
            DISPATCH_WAIT_REASON_DRIVER_CLI_ADMISSION
        } else {
            DISPATCH_WAIT_REASON_DRIVER_QUOTA
        }
    }

    /// An admission-only deadline is a recheck time recomputed on every
    /// evaluation, so persisting it must not follow the clock.
    pub(crate) fn deadline_rolls(&self) -> bool {
        self.kiro_concurrency
            || self.bedrock_concurrency
            || self.openrouter_concurrency
            || self.bedrock_budget.is_some()
            || self.openrouter_budget.is_some()
            || (self.admission.is_some() && self.quota_drivers().is_empty())
    }
}
impl std::fmt::Display for DriverAllocationWait {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.kiro_concurrency {
            return write!(f, "Waiting for Kiro concurrency headroom");
        }
        if let Some(reason) = self.bedrock_budget.as_deref() {
            return write!(f, "{reason}");
        }
        if let Some(reason) = self.openrouter_budget.as_deref() {
            return write!(f, "{reason}");
        }
        if self.openrouter_concurrency {
            return write!(f, "Waiting for OpenRouter concurrency headroom");
        }
        if self.bedrock_concurrency {
            return write!(f, "Waiting for Bedrock concurrency headroom");
        }
        if self.provider_rate_limit_exclusion {
            return write!(
                f,
                "Waiting for another eligible provider while {} is excluded after a rate-limit stall",
                self.drivers.join(", ")
            );
        }
        if self.credentials
            && self
                .drivers
                .iter()
                .any(|driver| driver == boss_protocol::DRIVER_SLUG_OPENROUTER)
        {
            return write!(
                f,
                "Waiting for the OpenRouter API key. Add it in Settings; availability is checked automatically."
            );
        }
        if self.credentials {
            return write!(
                f,
                "Waiting for {} credentials; sign in on the host. Authentication is checked automatically.",
                self.drivers.join(", ")
            );
        }
        if self.until_epoch_s <= 0 && self.admission.is_none() {
            return write!(f, "Waiting for {} concurrency cap", self.drivers.join(", "));
        }
        let quota = self.quota_drivers();
        match &self.admission {
            None if self
                .drivers
                .iter()
                .all(|driver| driver == boss_protocol::DRIVER_SLUG_OPENROUTER) =>
            {
                write!(f, "Waiting for the OpenRouter provider hold to expire")
            }
            None => write!(f, "Waiting for {} quota reset", self.drivers.join(", ")),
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
                "Waiting for {} quota reset and {} CLI admission: {}",
                quota.join(", "),
                hold.drivers.join(", "),
                hold.refusal
            ),
        }
    }
}
impl std::error::Error for DriverAllocationWait {}

pub(crate) fn load_exhaustion(conn: &Connection) -> Result<BTreeMap<String, DriverExhaustion>> {
    load_exhaustion_at(conn, boss_engine_utils::epoch_time::now_epoch_secs())
}

pub(crate) fn load_exhaustion_at(conn: &Connection, now: i64) -> Result<BTreeMap<String, DriverExhaustion>> {
    let raw: Option<String> = conn
        .query_row("SELECT value FROM metadata WHERE key=?1", [KEY], |r| r.get(0))
        .optional()?;
    let mut entries: BTreeMap<String, DriverExhaustion> = raw
        .map(|raw| serde_json::from_str(&raw))
        .transpose()?
        .unwrap_or_default();
    let credits = crate::agy_credits::available(conn, now)?;
    for (driver, entry) in &mut entries {
        entry.credits_available = credits.get(driver).copied().unwrap_or(false);
    }
    Ok(entries)
}
pub(crate) fn effective_exhaustion(conn: &Connection) -> Result<BTreeMap<String, DriverExhaustion>> {
    let mut entries = load_exhaustion(conn)?;
    credits::project(conn, &mut entries)?;
    Ok(entries)
}

fn store(conn: &Connection, entries: &BTreeMap<String, DriverExhaustion>) -> Result<()> {
    conn.execute(
        "INSERT INTO metadata(key,value) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        params![KEY, serde_json::to_string(entries)?],
    )?;
    Ok(())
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
    if driver == boss_protocol::DRIVER_SLUG_OPENROUTER
        && crate::driver_allocation::openrouter_model_scoped_holds_enabled(conn)?
        && boss_engine_driver::opencode::openrouter::hold_scope_for_message(&signal.provider_message)
            == boss_engine_driver::opencode::openrouter::OpenRouterHoldScope::Model
    {
        return record_openrouter_model_hold(&mut entries, conn, driver, execution_id, signal, now);
    }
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
    let provider_message = preserved_non_credit_rate_hold(driver, active_old, &signal.provider_message);
    let model_holds = entries
        .get(driver)
        .map(|old| old.model_holds.clone())
        .unwrap_or_default();
    entries.insert(
        driver.to_owned(),
        DriverExhaustion::builder()
            .provider_message(provider_message)
            .until_epoch_s(until)
            .source(DriverExhaustionSource::FailedRun {
                execution_id: execution_id.to_owned(),
            })
            .reset_reported(reset_reported)
            .maybe_window_label(window_label)
            .refusal_on_credits(credit_refusals::execution_had_credits(conn, execution_id, driver)?)
            .refusal_until_epoch_s(refusal_until)
            .refusal_reset_reported(reset.is_some())
            .refusal_message(signal.provider_message.clone())
            .first_seen_epoch_s(first_seen)
            .last_seen_epoch_s(now)
            .model_holds(model_holds)
            .build(),
    );
    store(conn, &entries)
}

/// Canonical OpenRouter model a run is held against. Unpinned work is DeepSeek.
fn canonical_openrouter_model(candidate: Option<&str>) -> &'static str {
    candidate
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .and_then(boss_engine_driver::opencode::openrouter_models::normalize_model)
        .unwrap_or(boss_engine_driver::opencode::openrouter_models::MODEL)
}

fn execution_openrouter_model(conn: &Connection, execution_id: &str) -> Result<String> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT COALESCE(we.model, edd.model, (SELECT t.model_override FROM tasks t WHERE t.id = we.work_item_id))
               FROM work_executions we
               LEFT JOIN execution_driver_decisions edd ON edd.execution_id = we.id
              WHERE we.id = ?1",
            [execution_id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    Ok(canonical_openrouter_model(raw.as_deref()).to_owned())
}

fn record_openrouter_model_hold(
    entries: &mut BTreeMap<String, DriverExhaustion>,
    conn: &Connection,
    driver: &str,
    execution_id: &str,
    signal: &boss_engine_driver::ProviderLimitSignal,
    now: i64,
) -> Result<()> {
    let reset = signal.reset_epoch_s.filter(|reset| *reset > now);
    let until = reset.unwrap_or_else(|| now.saturating_add(DRIVER_REPROBE_SECS));
    let model = execution_openrouter_model(conn, execution_id)?;
    let hold = OpenRouterModelHold {
        provider_message: signal.provider_message.clone(),
        until_epoch_s: until,
        reset_reported: reset.is_some(),
    };
    match entries.get_mut(driver) {
        Some(entry) => {
            entry.model_holds.insert(model, hold);
            entry.last_seen_epoch_s = Some(now);
            if entry.probe_execution_id.as_deref() == Some(execution_id) {
                entry.probe_execution_id = None;
            }
            if entry.refusal_probe_execution_id.as_deref() == Some(execution_id) {
                entry.refusal_probe_execution_id = None;
            }
        }
        None => {
            let mut model_holds = BTreeMap::new();
            model_holds.insert(model, hold);
            entries.insert(
                driver.to_owned(),
                DriverExhaustion::builder()
                    .provider_message(signal.provider_message.clone())
                    .until_epoch_s(now)
                    .source(DriverExhaustionSource::FailedRun {
                        execution_id: execution_id.to_owned(),
                    })
                    .reset_reported(false)
                    .first_seen_epoch_s(now)
                    .last_seen_epoch_s(now)
                    .model_holds(model_holds)
                    .build(),
            );
        }
    }
    store(conn, entries)
}

/// When the kill switch is off, an active per-model hold also withholds the
/// whole OpenRouter driver, restoring the previous driver-wide 30-minute hold.
fn project_openrouter_model_holds_driver_wide(entries: &mut BTreeMap<String, DriverExhaustion>, now: i64) {
    let Some(entry) = entries.get_mut(boss_protocol::DRIVER_SLUG_OPENROUTER) else {
        return;
    };
    let Some(until) = entry
        .model_holds
        .values()
        .filter(|hold| hold.until_epoch_s > now)
        .map(|hold| hold.until_epoch_s)
        .min()
    else {
        return;
    };
    if entry.until_epoch_s > now {
        return;
    }
    if let Some(hold) = entry.model_holds.values().find(|hold| hold.until_epoch_s == until) {
        entry.provider_message = hold.provider_message.clone();
        entry.reset_reported = hold.reset_reported;
    }
    entry.until_epoch_s = until;
}

/// Keep an active balance/quota `provider_message` so a later credit-rate
/// refusal cannot make [`crate::kiro_concurrency::is_kiro_credit_rate_entry`]
/// skip that hold, even when the credit-rate retry is the later deadline.
fn preserved_non_credit_rate_hold(driver: &str, active: Option<&DriverExhaustion>, new_message: &str) -> String {
    match active {
        Some(old)
            if !crate::kiro_concurrency::is_kiro_concurrency_hold_text(driver, &old.provider_message)
                && crate::kiro_concurrency::is_kiro_concurrency_hold_text(driver, new_message) =>
        {
            old.provider_message.clone()
        }
        _ => new_message.to_owned(),
    }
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
    let provider_message = preserved_non_credit_rate_hold(driver, active_old, &refusal.reason);
    let model_holds = entries
        .get(driver)
        .map(|old| old.model_holds.clone())
        .unwrap_or_default();
    entries.insert(
        driver.to_owned(),
        DriverExhaustion::builder()
            .provider_message(provider_message)
            .until_epoch_s(until)
            .source(DriverExhaustionSource::FailedRun {
                execution_id: execution_id.to_owned(),
            })
            .reset_reported(reset_reported)
            .maybe_window_label(window_label)
            .refusal_on_credits(credit_refusals::execution_had_credits(conn, execution_id, driver)?)
            .refusal_until_epoch_s(refusal_until)
            .refusal_reset_reported(reset.is_some())
            .refusal_message(refusal.reason.clone())
            .first_seen_epoch_s(first_seen)
            .last_seen_epoch_s(now)
            .model_holds(model_holds)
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
pub(crate) fn reconcile_view(conn: &Connection) -> Result<(BTreeMap<String, DriverExhaustion>, bool)> {
    reconcile_view_at(conn, boss_engine_utils::epoch_time::now_epoch_secs())
}

pub(crate) fn reconcile_view_at(conn: &Connection, now: i64) -> Result<(BTreeMap<String, DriverExhaustion>, bool)> {
    let mut entries = load_exhaustion_at(conn, now)?;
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
        clear_driver_hold_preserving_models(&mut entries, &driver, now);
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
        !entry.covered_by_credits() && !allowed_by_probe && entry.until_epoch_s > now
    })
}

pub(crate) fn driver_blocking_until(
    entries: &BTreeMap<String, DriverExhaustion>,
    driver: &str,
    probe: Option<&str>,
    now: i64,
) -> Option<i64> {
    let entry = active_hold(entries, driver, probe, now)?;
    if crate::kiro_concurrency::is_kiro_credit_rate_entry(driver, entry) {
        return None;
    }
    Some(entry.until_epoch_s)
}

pub(crate) fn driver_refusal_blocking_until(
    entries: &BTreeMap<String, DriverExhaustion>,
    driver: &str,
    probe: Option<&str>,
    now: i64,
) -> Option<i64> {
    let entry = entries.get(driver)?;
    if crate::kiro_concurrency::is_kiro_credit_rate_entry(driver, entry) {
        return None;
    }
    let refusal_until = entry.active_refusal_until()?;
    let allowed_by_probe = probe.is_some_and(|id| entry.effective_refusal_probe() == Some(id));
    (!allowed_by_probe && refusal_until > now).then_some(refusal_until)
}

pub(crate) fn available_drivers<'a>(
    conn: &Connection,
    drivers: &[&'a str],
    probe: Option<&str>,
) -> Result<AvailableDrivers<'a>> {
    let mut entries = load_and_reconcile_exhaustion(conn)?;
    credits::project(conn, &mut entries)?;
    let refusals = crate::driver_cli_admission::refusals(conn)?;
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    if !crate::driver_allocation::openrouter_model_scoped_holds_enabled(conn)? {
        project_openrouter_model_holds_driver_wide(&mut entries, now);
    }
    let credentials = crate::driver_credentials::load(conn)?;
    let bedrock_budget_wait = drivers
        .contains(&boss_protocol::DRIVER_SLUG_BEDROCK)
        .then(|| crate::bedrock_budget::active_wait(conn, now, None, probe))
        .flatten();
    let openrouter_budget_wait = drivers
        .contains(&boss_protocol::DRIVER_SLUG_OPENROUTER)
        .then(|| crate::openrouter_budget::active_wait(conn, now, None))
        .flatten();
    let (available, exhausted): (Vec<_>, Vec<_>) = drivers.iter().copied().partition(|driver| {
        !(*driver == boss_protocol::DRIVER_SLUG_BEDROCK && bedrock_budget_wait.is_some())
            && !(*driver == boss_protocol::DRIVER_SLUG_OPENROUTER && openrouter_budget_wait.is_some())
            && !credentials.contains_key(crate::driver_credentials::credential_owner(driver))
            && !refusals.contains_key(*driver)
            && driver_blocking_until(&entries, driver, probe, now).is_none()
    });
    let exhausted = exhausted.into_iter().map(str::to_owned).collect();
    if available.is_empty() && !drivers.is_empty() {
        let budget_reason = bedrock_budget_wait.as_ref().and_then(|w| w.bedrock_budget.clone());
        let budget_until = bedrock_budget_wait.as_ref().map(|w| w.until_epoch_s);
        let openrouter_budget_reason = openrouter_budget_wait
            .as_ref()
            .and_then(|w| w.openrouter_budget.clone());
        let openrouter_budget_until = openrouter_budget_wait.as_ref().map(|w| w.until_epoch_s);
        return Err(DriverAllocationWait::builder()
            .drivers(drivers.iter().map(|s| (*s).to_owned()).collect())
            .credentials(
                drivers
                    .iter()
                    .any(|driver| credentials.contains_key(crate::driver_credentials::credential_owner(driver))),
            )
            .maybe_admission(admission_hold(drivers, &refusals))
            .maybe_bedrock_budget(budget_reason)
            .maybe_openrouter_budget(openrouter_budget_reason)
            .until_epoch_s(
                drivers
                    .iter()
                    .filter_map(|d| {
                        if *d == boss_protocol::DRIVER_SLUG_OPENROUTER
                            && let Some(until) = openrouter_budget_until
                        {
                            Some(until)
                        } else if *d == boss_protocol::DRIVER_SLUG_BEDROCK
                            && let Some(until) = budget_until
                        {
                            Some(until)
                        } else if credentials.contains_key(crate::driver_credentials::credential_owner(d)) {
                            Some(now.saturating_add(CLI_ADMISSION_RETRY_SECS))
                        } else {
                            driver_blocking_until(&entries, d, probe, now)
                        }
                    })
                    .min()
                    .unwrap_or(now.saturating_add(CLI_ADMISSION_RETRY_SECS)),
            )
            .build()
            .into());
    }
    Ok(AvailableDrivers { available, exhausted })
}

pub(crate) fn available_drivers_with_model<'a>(
    conn: &Connection,
    drivers: &[&'a str],
    probe: Option<&str>,
    candidate_model: Option<&str>,
) -> Result<AvailableDrivers<'a>> {
    let AvailableDrivers {
        mut available,
        mut exhausted,
    } = available_drivers(conn, drivers, probe)?;
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    if let Some(until) = apply_openrouter_model_hold(conn, &mut available, &mut exhausted, candidate_model, now)?
        && available.is_empty()
        && !drivers.is_empty()
    {
        return Err(DriverAllocationWait::builder()
            .drivers(drivers.iter().map(|s| (*s).to_owned()).collect())
            .until_epoch_s(until)
            .build()
            .into());
    }
    if available.is_empty() {
        return Ok(AvailableDrivers { available, exhausted });
    }
    let mut entries = load_and_reconcile_exhaustion(conn)?;
    credits::project(conn, &mut entries)?;
    let exhaustion_untils: std::collections::BTreeMap<String, i64> = drivers
        .iter()
        .filter_map(|d| {
            entries
                .get(*d)
                .filter(|e| e.until_epoch_s > now)
                .map(|e| ((*d).to_owned(), e.until_epoch_s))
        })
        .collect();
    let enforce_slot_pacing = match probe {
        Some(id) => query_execution(conn, id)?
            .is_some_and(|e| matches!(e.status, ExecutionStatus::Claimed | ExecutionStatus::Running)),
        None => false,
    };
    let available = crate::driver_pacing::filter_drivers_by_pacing(
        conn,
        drivers,
        available,
        &exhaustion_untils,
        crate::driver_pacing::PacingFilterContext {
            probe_execution_id: probe,
            candidate_model,
            enforce_slot_pacing,
            now,
        },
    )?;
    Ok(AvailableDrivers { available, exhausted })
}
/// Review-pool availability uses mainline quota state unless the runtime
/// kill switch is off. Hard driver refusals always apply.
pub(crate) fn available_drivers_for_review_pool<'a>(
    conn: &Connection,
    drivers: &[&'a str],
    probe: Option<&str>,
) -> Result<AvailableDrivers<'a>> {
    if crate::review_quota_policy::enabled(conn)? {
        return available_drivers(conn, drivers, probe);
    }
    let mut entries = load_and_reconcile_exhaustion(conn)?;
    credits::project(conn, &mut entries)?;
    let refusals = crate::driver_cli_admission::refusals(conn)?;
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    if !crate::driver_allocation::openrouter_model_scoped_holds_enabled(conn)? {
        project_openrouter_model_holds_driver_wide(&mut entries, now);
    }
    let credentials = crate::driver_credentials::load(conn)?;
    let bedrock_budget_wait = drivers
        .contains(&boss_protocol::DRIVER_SLUG_BEDROCK)
        .then(|| crate::bedrock_budget::active_wait(conn, now, None, probe))
        .flatten();
    let openrouter_budget_wait = drivers
        .contains(&boss_protocol::DRIVER_SLUG_OPENROUTER)
        .then(|| crate::openrouter_budget::active_wait(conn, now, None))
        .flatten();
    let (available, exhausted): (Vec<_>, Vec<_>) = drivers.iter().copied().partition(|driver| {
        !(*driver == boss_protocol::DRIVER_SLUG_BEDROCK && bedrock_budget_wait.is_some())
            && !(*driver == boss_protocol::DRIVER_SLUG_OPENROUTER && openrouter_budget_wait.is_some())
            && !credentials.contains_key(crate::driver_credentials::credential_owner(driver))
            && !refusals.contains_key(*driver)
            && driver_refusal_blocking_until(&entries, driver, probe, now).is_none()
    });
    let exhausted = exhausted.into_iter().map(str::to_owned).collect();
    if available.is_empty() && !drivers.is_empty() {
        let budget_reason = bedrock_budget_wait.as_ref().and_then(|w| w.bedrock_budget.clone());
        let budget_until = bedrock_budget_wait.as_ref().map(|w| w.until_epoch_s);
        let openrouter_budget_reason = openrouter_budget_wait
            .as_ref()
            .and_then(|w| w.openrouter_budget.clone());
        let openrouter_budget_until = openrouter_budget_wait.as_ref().map(|w| w.until_epoch_s);
        return Err(DriverAllocationWait::builder()
            .drivers(drivers.iter().map(|s| (*s).to_owned()).collect())
            .credentials(
                drivers
                    .iter()
                    .any(|driver| credentials.contains_key(crate::driver_credentials::credential_owner(driver))),
            )
            .maybe_admission(admission_hold(drivers, &refusals))
            .maybe_bedrock_budget(budget_reason)
            .maybe_openrouter_budget(openrouter_budget_reason)
            .until_epoch_s(
                drivers
                    .iter()
                    .filter_map(|d| {
                        if *d == boss_protocol::DRIVER_SLUG_OPENROUTER
                            && let Some(until) = openrouter_budget_until
                        {
                            Some(until)
                        } else if *d == boss_protocol::DRIVER_SLUG_BEDROCK
                            && let Some(until) = budget_until
                        {
                            Some(until)
                        } else if credentials.contains_key(crate::driver_credentials::credential_owner(d)) {
                            Some(now.saturating_add(CLI_ADMISSION_RETRY_SECS))
                        } else {
                            driver_refusal_blocking_until(&entries, d, probe, now)
                        }
                    })
                    .min()
                    .unwrap_or(now.saturating_add(CLI_ADMISSION_RETRY_SECS)),
            )
            .build()
            .into());
    }
    Ok(AvailableDrivers { available, exhausted })
}

/// Serialize the first post-refusal review-pool probe while it tests whether
/// the refused driver accepts work again. Only `driver`'s own allowance is
/// probed.
pub(crate) fn reserve_review_probe(conn: &Connection, execution_id: &str, driver: &str) -> Result<bool> {
    if crate::review_quota_policy::enabled(conn)?
        && !credits::available(conn, driver, boss_engine_utils::epoch_time::now_epoch_secs())?
    {
        return reserve_probe(conn, execution_id, driver);
    }
    reserve_refusal_probe(conn, execution_id, driver)
}

fn reserve_refusal_probe(conn: &Connection, execution_id: &str, driver: &str) -> Result<bool> {
    let mut entries = load_and_reconcile_exhaustion(conn)?;
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let Some(entry) = entries.get_mut(driver) else {
        return Ok(false);
    };
    if entry.is_model_only(now) {
        if !entry.has_active_model_holds(now) {
            entries.remove(driver);
            store(conn, &entries)?;
        }
        return Ok(false);
    }
    credits::project_refusal_coverage(conn, driver, entry, now)?;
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
                clear_entry_refusal(&mut entries, driver, now, false);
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
                clear_entry_refusal(&mut entries, driver, now, false);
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

/// Remove driver-wide hold and probe state while keeping any unexpired
/// per-model OpenRouter holds. Drops the entry once nothing remains.
fn clear_driver_hold_preserving_models(entries: &mut BTreeMap<String, DriverExhaustion>, driver: &str, now: i64) {
    let Some(entry) = entries.get_mut(driver) else {
        return;
    };
    entry.model_holds.retain(|_, hold| hold.until_epoch_s > now);
    if entry.model_holds.is_empty() {
        entries.remove(driver);
        return;
    }
    entry.until_epoch_s = now;
    entry.reset_reported = false;
    entry.window_label = None;
    entry.probe_execution_id = None;
    entry.refusal_until_epoch_s = None;
    entry.refusal_reset_reported = None;
    entry.refusal_message = None;
    entry.refusal_probe_execution_id = None;
}

fn clear_entry_refusal(
    entries: &mut BTreeMap<String, DriverExhaustion>,
    driver: &str,
    now: i64,
    clear_model_holds: bool,
) -> bool {
    let Some(entry) = entries.get_mut(driver) else {
        return false;
    };
    let had_model_holds = if clear_model_holds {
        let had = !entry.model_holds.is_empty();
        entry.model_holds.clear();
        had
    } else {
        let before = entry.model_holds.len();
        entry.model_holds.retain(|_, hold| hold.until_epoch_s > now);
        before != entry.model_holds.len()
    };
    let had_refusal = entry.active_refusal_until().is_some();
    if !had_refusal && !had_model_holds {
        return false;
    }
    if had_refusal {
        entry.refusal_until_epoch_s = None;
        entry.refusal_message = None;
        entry.refusal_probe_execution_id = None;
    }
    if entry.until_epoch_s > now && entry.window_label.is_some() {
        entry.source = DriverExhaustionSource::QuotaRead;
    } else if !entry.has_active_model_holds(now) && (had_refusal || entry.until_epoch_s <= now) {
        entries.remove(driver);
    } else if had_refusal && entry.until_epoch_s <= now {
        entry.reset_reported = false;
        entry.probe_execution_id = None;
    }
    true
}

/// Hold OpenRouter for `candidate_model` when that model has an unexpired
/// throttle or host-policy refusal. Returns the hold deadline when it moved
/// OpenRouter out of `available`.
fn apply_openrouter_model_hold(
    conn: &Connection,
    available: &mut Vec<&str>,
    exhausted: &mut Vec<String>,
    candidate_model: Option<&str>,
    now: i64,
) -> Result<Option<i64>> {
    if !crate::driver_allocation::openrouter_model_scoped_holds_enabled(conn)? {
        return Ok(None);
    }
    if !available.contains(&boss_protocol::DRIVER_SLUG_OPENROUTER) {
        return Ok(None);
    }
    let entries = load_exhaustion(conn)?;
    let Some(entry) = entries.get(boss_protocol::DRIVER_SLUG_OPENROUTER) else {
        return Ok(None);
    };
    let model = canonical_openrouter_model(candidate_model);
    let Some(hold) = entry.model_holds.get(model).filter(|hold| hold.until_epoch_s > now) else {
        return Ok(None);
    };
    available.retain(|driver| *driver != boss_protocol::DRIVER_SLUG_OPENROUTER);
    if !exhausted
        .iter()
        .any(|driver| driver == boss_protocol::DRIVER_SLUG_OPENROUTER)
    {
        exhausted.push(boss_protocol::DRIVER_SLUG_OPENROUTER.to_owned());
    }
    Ok(Some(hold.until_epoch_s))
}

/// Returns whether the stored availability changed (a probe was reserved or
/// extended), so callers can notify availability subscribers after commit.
/// Only `driver`'s own allowance is probed.
pub(crate) fn reserve_probe(conn: &Connection, execution_id: &str, driver: &str) -> Result<bool> {
    if credits::available(conn, driver, boss_engine_utils::epoch_time::now_epoch_secs())? {
        return reserve_refusal_probe(conn, execution_id, driver);
    }
    let mut entries = load_and_reconcile_exhaustion(conn)?;
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let Some(entry) = entries.get_mut(driver) else {
        return Ok(false);
    };
    if entry.is_model_only(now) {
        if !entry.has_active_model_holds(now) {
            entries.remove(driver);
            store(conn, &entries)?;
        }
        return Ok(false);
    }
    if entry.reset_reported || entry.until_epoch_s > now {
        return Ok(false);
    }
    match entry.probe_execution_id.as_deref() {
        Some(owner) if owner == execution_id => match probe_owner_state(conn, execution_id)? {
            ProbeOwnerState::Launched => {
                clear_driver_hold_preserving_models(&mut entries, driver, now);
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
                clear_driver_hold_preserving_models(&mut entries, driver, now);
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
        clear_driver_hold_preserving_models(&mut entries, driver, now);
        store(conn, &entries)?;
    } else if entries
        .get(driver)
        .is_some_and(|e| e.refusal_probe_execution_id.as_deref() == Some(execution_id))
        && clear_entry_refusal(&mut entries, driver, now, false)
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
        format!("Waiting for {driver} rate limit")
    };
    conn.execute(
        "UPDATE work_executions SET transient_failure_count=CASE WHEN ?7 THEN MAX(transient_failure_count, ?2) ELSE ?2 END, pre_start_failure_count=?3,
        dispatch_not_before=?4, dispatch_not_before_source=?5, dispatch_wait_reason=?6 WHERE id=?1 AND status='ready'",
        params![
            id,
            dead.transient_failure_count,
            dead.pre_start_failure_count,
            deadline.to_string(),
            source,
            label,
            // Quota recovery refunds a generic retry charged before classification.
            // Bedrock rate limits instead consume that budget, including on adoption.
            driver == boss_protocol::DRIVER_SLUG_BEDROCK && source == DISPATCH_WAIT_REASON_PROVIDER_RATE_LIMIT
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
        match crate::driver_allocation::dispatch::refresh_execution_driver_decision_conn(conn, id) {
            Ok(_) => {}
            Err(err)
                if err.is::<DriverAllocationWait>()
                    || err.is::<crate::DriverPacingSlotWait>()
                    || err.is::<DriverAllocationRefused>() => {}
            Err(err) => return Err(err),
        }
        if let Some(decision) = crate::driver_allocation::get_execution_driver_decision_conn(conn, id)?
            && decision.driver.as_deref().is_some_and(|allocated| allocated != driver)
        {
            conn.execute(
                "UPDATE work_executions SET dispatch_not_before=NULL, dispatch_not_before_source=NULL,
                 dispatch_wait_reason=NULL WHERE id=?1 AND dispatch_not_before_source=?2",
                params![id, DISPATCH_WAIT_REASON_PROVIDER_RATE_LIMIT],
            )?;
        }
    }
    Ok(())
}

/// Presentation read model: the same availability gate dispatch uses, plus
/// the configured split renormalised over still-routable drivers.
pub(crate) fn driver_availability(conn: &Connection) -> Result<DriverAvailability> {
    let configured = crate::driver_allocation::load_driver_traffic_split_conn(conn)?;
    let (mut entries, _) = reconcile_view(conn)?;
    credits::project(conn, &mut entries)?;
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let model_scoped_holds = crate::driver_allocation::openrouter_model_scoped_holds_enabled(conn)?;
    if !model_scoped_holds {
        project_openrouter_model_holds_driver_wide(&mut entries, now);
    }
    let refusals = crate::driver_cli_admission::refusals(conn)?;
    let mut blocked = Vec::new();
    let mut exclusions = configured.zero_share_exclusions();
    let mut available = Vec::new();
    for driver in boss_protocol::DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER {
        if model_scoped_holds
            && driver == boss_protocol::DRIVER_SLUG_OPENROUTER
            && let Some(entry) = entries.get(driver)
        {
            for (model, hold) in &entry.model_holds {
                if hold.until_epoch_s > now {
                    let until = boss_engine_utils::iso8601::format_epoch_iso8601(hold.until_epoch_s);
                    exclusions.push(format!(
                        "OpenRouter model {model} excluded: provider hold until {until}: {}",
                        hold.provider_message
                    ));
                }
            }
        }
        if let Some(entry) = active_hold(&entries, driver, None, now)
            && !crate::kiro_concurrency::is_kiro_credit_rate_entry(driver, entry)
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
        if crate::kiro_concurrency::is_kiro_credit_rate_entry(driver, entry) {
            available.push(driver);
            continue;
        }
        let until = boss_engine_utils::iso8601::format_epoch_iso8601(entry.until_epoch_s);
        exclusions.push(if driver == boss_protocol::DRIVER_SLUG_OPENROUTER {
            format!(
                "OpenRouter excluded: provider hold until {until}: {}",
                entry.provider_message
            )
        } else if entry.probe_execution_id.is_some() {
            format!("{driver} excluded: quota probe until {until}")
        } else {
            format!("{driver} excluded: quota exhausted until {until}")
        });
    }
    let credentials = crate::driver_credentials::load(conn)?;
    for driver in boss_protocol::DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER {
        let Some(failure) = credentials.get(crate::driver_credentials::credential_owner(driver)) else {
            continue;
        };
        available.retain(|candidate| *candidate != driver);
        blocked.retain(|block| block.driver != driver);
        exclusions.push(if driver == boss_protocol::DRIVER_SLUG_OPENROUTER {
            "OpenRouter excluded: API key missing; add it in Settings".to_owned()
        } else {
            format!("{driver} excluded: credentials missing; sign in on the host")
        });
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

    if !crate::driver_allocation::bedrock_traffic_allocation_enabled(conn)? {
        available.retain(|driver| *driver != boss_protocol::DRIVER_SLUG_BEDROCK);
        exclusions.push("bedrock excluded: traffic allocation disabled".to_owned());
    }
    if !crate::driver_allocation::openrouter_traffic_allocation_enabled(conn)? {
        available.retain(|driver| *driver != boss_protocol::DRIVER_SLUG_OPENROUTER);
        exclusions.push("openrouter excluded: traffic allocation disabled".to_owned());
    }
    let bedrock_budget = crate::bedrock_budget::evaluate(conn, now);
    if bedrock_budget.held {
        available.retain(|driver| *driver != boss_protocol::DRIVER_SLUG_BEDROCK);
        exclusions.push(format!(
            "bedrock excluded: {}",
            bedrock_budget
                .reason
                .as_deref()
                .unwrap_or("monthly dollar limit reached")
        ));
    }
    let openrouter_budget = crate::openrouter_budget::evaluate(conn, now, crate::openrouter_budget::WeekZone::Local);
    if openrouter_budget.held {
        available.retain(|driver| *driver != boss_protocol::DRIVER_SLUG_OPENROUTER);
        exclusions.push(format!(
            "openrouter excluded: {}",
            openrouter_budget
                .reason
                .as_deref()
                .unwrap_or("weekly dollar limit reached")
        ));
    }
    if let Some(hosted) = crate::host_storage::hosted_drivers_on_enabled_hosts(conn)? {
        for driver in boss_protocol::DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER {
            if configured.share_for(driver).is_some_and(|share| share > 0) && !hosted.contains(driver) {
                available.retain(|candidate| *candidate != driver);
                exclusions.push(crate::driver_allocation::host_capability_exclusion(driver));
            }
        }
    }
    crate::driver_quota_failures::annotate(conn, &mut exclusions)?;
    let pacing = crate::driver_pacing::driver_pacing_statuses_conn(conn, now, false)?;
    for status in &pacing {
        let already_blocked = blocked.iter().any(|b| b.driver == status.driver);
        if !already_blocked
            && configured.share_for(&status.driver).is_some_and(|s| s > 0)
            && let Some(cap) = status.cap
            && (cap == 0 || status.active_workers >= cap)
        {
            exclusions.push(format!("{} paced: {}", status.driver, status.reason));
        }
    }
    // Drop only time-held (`cap == 0`) drivers from effective routing.
    // Slot-full drivers (`active >= cap >= 1`) still have quota: work waits
    // for a free slot rather than treating the pool as unavailable.
    available.retain(|driver| {
        pacing
            .iter()
            .find(|p| p.driver == *driver)
            .and_then(|p| p.cap)
            .is_none_or(|cap| cap > 0)
    });
    let (effective, all_unavailable) = match configured.renormalised_over(&available) {
        Ok(split) => (Some(split), false),
        Err(_) => (None, true),
    };
    let kiro_concurrency = crate::kiro_concurrency::status(conn, now)?;
    let bedrock_concurrency = crate::kiro_concurrency::bedrock_limit_status(conn)?;
    let bedrock_max_workers = crate::kiro_concurrency::bedrock_max_workers_setting(conn)?;
    let openrouter_max_workers = crate::openrouter_concurrency::max_workers_setting(conn)?;
    Ok(DriverAvailability::builder()
        .configured(configured)
        .maybe_effective(effective)
        .all_unavailable(all_unavailable)
        .exclusions(exclusions)
        .blocked(blocked)
        .maybe_kiro_concurrency(kiro_concurrency)
        .maybe_bedrock_concurrency(bedrock_concurrency)
        .bedrock_max_workers(bedrock_max_workers)
        .bedrock_budget(bedrock_budget)
        .openrouter_budget(openrouter_budget)
        .openrouter_max_workers(openrouter_max_workers)
        .pacing(pacing)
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
    if current_source.as_deref() == Some(DISPATCH_WAIT_REASON_PROVIDER_RATE_LIMIT)
        && let Some(existing) = current_until.as_deref().and_then(|value| value.parse::<i64>().ok())
        && existing > now
    {
        if status == "claimed" {
            conn.execute(
                "UPDATE work_executions SET status='ready' WHERE id=?1 AND status='claimed'",
                [id],
            )?;
            return Ok(true);
        }
        return Ok(false);
    }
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
        let mut failures = crate::driver_quota_failures::load(&tx)?;
        let mut observed: BTreeMap<String, i64> = raw
            .as_deref()
            .map(serde_json::from_str)
            .transpose()?
            .unwrap_or_default();
        let mut pacing_changed = false;
        let mut credits_changed = false;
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
            pacing_changed |= crate::agy_credits::record(&tx, entry, now)?;
            credits_changed |= credits::record(&tx, entry, now)?;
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
            if crate::driver_pacing::record_short_windows_in_tx(
                &tx,
                &entry.driver,
                entry.observed_at_epoch_s,
                &reading.windows,
                now,
            )? {
                pacing_changed = true;
            }
            apply_quota_windows(
                &mut entries,
                &entry.driver,
                entry.observed_at_epoch_s,
                now,
                reading.windows.iter().filter(|w| w.applies_to_dispatch),
            );
        }
        crate::driver_quota_failures::store(&tx, &failures)?;
        let exhaustion_changed = before != entries;
        let changed = exhaustion_changed || pacing_changed || credits_changed;
        let mut pending = PendingEvents::new();
        if exhaustion_changed {
            store(&tx, &entries)?;
        }
        if changed {
            crate::driver_pacing::refresh_quota_and_pacing_waiters(&tx, &mut pending)?;
            crate::review_batch_quota::reconcile_review_batches_for_quota_in_tx(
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

    /// Active exhaustion, probe holds, and effective routing. Expired
    /// diagnostic rows are not blocked.
    pub fn driver_availability(&self) -> Result<DriverAvailability> {
        let conn = self.connect()?;
        driver_availability(&conn)
    }

    /// Active quota-exhaustion signal currently holding `driver` (excluding
    /// credit-covered holds, post-reset probe owners, and Kiro credit-rate
    /// pacing entries), or `None` when `driver` still has usable quota.
    pub fn active_driver_quota_exhaustion_signal(
        &self,
        driver: &str,
        execution_id: &str,
        now: i64,
    ) -> Result<Option<boss_engine_driver::ProviderLimitSignal>> {
        let conn = self.connect()?;
        let (mut entries, _) = reconcile_view_at(&conn, now)?;
        credits::project(&conn, &mut entries)?;
        let Some(entry) = active_hold(&entries, driver, Some(execution_id), now) else {
            return Ok(None);
        };
        if crate::kiro_concurrency::is_kiro_credit_rate_entry(driver, entry) {
            return Ok(None);
        }
        // Keep `reset_epoch_s` unset on long `QuotaRead` windows so recording
        // the run's stop preserves the existing `QuotaRead` deadline and window
        // label for general allocation without stamping a multi-hour
        // `refusal_until_epoch_s` that would hold review-pool pins.
        let reset_epoch_s = if entry.active_refusal_until().is_some() {
            entry
                .refusal_reset_is_reported()
                .then(|| entry.active_refusal_until())
                .flatten()
        } else if entry.reset_reported && entry.until_epoch_s <= now.saturating_add(DRIVER_REPROBE_SECS) {
            Some(entry.until_epoch_s)
        } else {
            None
        };
        let signal = boss_engine_driver::ProviderLimitSignal {
            kind: boss_engine_driver::ProviderLimitKind::QuotaExhausted,
            provider_message: entry.provider_message.clone(),
            reset_epoch_s,
            retry_after_secs: None,
        };
        if self.provider_limit_suppressed(driver, &signal)? {
            return Ok(None);
        }
        Ok(Some(signal))
    }
    /// Final resolved driver gate, including synthetic work without a task row.
    /// Review-pool executions honor quota snapshots unless the reviewer quota
    /// hold kill switch is off; actual spawn/run-time refusals always apply.
    pub fn check_provider_before_launch(&self, execution_id: &str, driver: &str) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let is_review_pool = query_execution(&tx, execution_id)?
            .is_some_and(|e| matches!(e.kind, ExecutionKind::PrReview | ExecutionKind::PrReviewGuide));
        let candidate_model: Option<String> = tx
            .query_row(
                "SELECT COALESCE(we.model, edd.model, (SELECT t.model_override FROM tasks t WHERE t.id = we.work_item_id))
                   FROM work_executions we
                   LEFT JOIN execution_driver_decisions edd ON edd.execution_id = we.id
                  WHERE we.id = ?1",
                [execution_id],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        let availability = if is_review_pool {
            available_drivers_for_review_pool(&tx, &[driver], Some(execution_id))
        } else {
            available_drivers_with_model(&tx, &[driver], Some(execution_id), candidate_model.as_deref())
        };
        match availability {
            Ok(_) => {
                credit_refusals::remember_execution(
                    &tx,
                    execution_id,
                    driver,
                    boss_engine_utils::epoch_time::now_epoch_secs(),
                )?;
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
                if let Some(slot_wait) = err.downcast_ref::<crate::DriverPacingSlotWait>() {
                    crate::driver_pacing::park_slot_wait(&tx, execution_id, slot_wait)?;
                    tx.commit()?;
                    // Launchers only recognise DriverAllocationWait. until_epoch_s 0
                    // is the slot-wait form: stay ready with no future deadline.
                    let wait = DriverAllocationWait::builder()
                        .drivers(slot_wait.drivers.clone())
                        .until_epoch_s(0)
                        .maybe_split(slot_wait.split)
                        .build();
                    return Err(anyhow::Error::new(wait));
                }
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
        let cleared = clear_entry_refusal(&mut entries, driver, now, true);
        let mut pending = PendingEvents::new();
        if cleared {
            store(&tx, &entries)?;
            crate::driver_pacing::refresh_quota_and_pacing_waiters(&tx, &mut pending)?;
            crate::review_batch_quota::reconcile_review_batches_for_quota_in_tx(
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
    ///
    /// `observe_kiro_concurrency` applies the adaptive cap for a real signal.
    /// Replays that only refresh the hold (failed in-place resume, then
    /// requeue) must pass `false` so one stall is not counted twice.
    pub fn record_live_provider_refusal(
        &self,
        driver: &str,
        execution_id: &str,
        evidence: &str,
        retry_at: i64,
        now: i64,
        observe_kiro_concurrency: bool,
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
        if observe_kiro_concurrency && crate::kiro_concurrency::is_kiro_credit_rate_text(driver, evidence) {
            crate::kiro_concurrency::observe_in(&tx, execution_id, evidence, now)?;
        }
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
        crate::review_batch_quota::reconcile_review_batches_for_quota_in_tx(&tx, self.review_pool_size, &mut pending)?;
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
            !entry.is_model_only(now)
                && (matches!(
                    &entry.source,
                    DriverExhaustionSource::FailedRun { execution_id: owner } if owner == execution_id
                ) || entry.refusal_probe_execution_id.as_deref() == Some(execution_id))
        });
        if owned && clear_entry_refusal(&mut entries, driver, now, false) {
            store(&tx, &entries)?;
        }
        let mut pending = PendingEvents::new();
        crate::driver_pacing::refresh_quota_and_pacing_waiters(&tx, &mut pending)?;
        crate::review_batch_quota::reconcile_review_batches_for_quota_in_tx(&tx, self.review_pool_size, &mut pending)?;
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
        if crate::kiro_concurrency::signals_kiro_concurrency_cap(driver, signal) {
            crate::kiro_concurrency::observe_in(&tx, execution_id, &signal.provider_message, now)?;
        }
        record_exhaustion(&tx, driver, execution_id, signal, now)?;
        let mut pending = PendingEvents::new();
        crate::review_batch_quota::reconcile_review_batches_for_quota_in_tx(&tx, self.review_pool_size, &mut pending)?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(())
    }

    /// A launch-time availability change happened before worker spawn. Keep
    /// the same execution ready and close only its unstarted run.
    pub fn defer_provider_launch(&self, execution_id: &str, wait: &DriverAllocationWait) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut pending = PendingEvents::new();
        crate::explicit_start_requester::take_back_from_unfinished_run(&tx, execution_id)?;
        tx.execute("UPDATE work_runs SET status='cancelled', finished_at=?2, error_text=?3 WHERE execution_id=?1 AND finished_at IS NULL",
            params![execution_id, now_string(), wait.to_string()])?;
        tx.execute(
            "UPDATE work_executions SET status='ready', started_at=NULL,
             cube_lease_id=NULL, cube_workspace_id=NULL, workspace_path=NULL
             WHERE id=?1 AND status='running'",
            [execution_id],
        )?;
        if wait.until_epoch_s <= 0 {
            tx.execute(
                "UPDATE work_executions
                    SET dispatch_not_before = CASE WHEN dispatch_not_before_source = ?2 THEN NULL ELSE dispatch_not_before END,
                        dispatch_not_before_source = CASE WHEN dispatch_not_before_source = ?2 THEN NULL ELSE dispatch_not_before_source END,
                        dispatch_wait_reason = COALESCE(dispatch_wait_reason, ?3),
                        dispatch_wait_since = COALESCE(dispatch_wait_since, ?4)
                  WHERE id = ?1",
                params![
                    execution_id,
                    DISPATCH_WAIT_REASON_DRIVER_QUOTA,
                    wait.to_string(),
                    now_string(),
                ],
            )?;
        } else {
            park_allocation(&tx, execution_id, wait)?;
        }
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
               AND dispatch_not_before_source IN (?1, ?2, ?3, ?4, ?5, ?6, ?7)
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
                DISPATCH_WAIT_REASON_KIRO_CONCURRENCY,
                DISPATCH_WAIT_REASON_BEDROCK_CONCURRENCY,
                DISPATCH_WAIT_REASON_OPENROUTER_CONCURRENCY,
                DISPATCH_WAIT_REASON_BEDROCK_BUDGET,
                DISPATCH_WAIT_REASON_OPENROUTER_BUDGET,
            ],
            |r| r.get::<_, String>(0),
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for id in ids {
        match crate::driver_allocation::dispatch::refresh_execution_driver_decision_conn(conn, &id) {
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

#[cfg(test)]
mod rolling_probe_hold_split_tests {
    use super::*;

    #[test]
    fn renewed_probe_hold_iso_is_stripped_from_exclusions() {
        let now = 1_700_000_000_i64;
        let at = |epoch| boss_engine_utils::iso8601::format_epoch_iso8601(epoch);
        let split = |until: i64| format!(r#"{{"exclusions":["agy: quota exhausted until {}"]}}"#, at(until));
        let placeholder = r#"{"exclusions":["agy: quota exhausted until <probe-hold>"]}"#;
        // Renewal happens only after the stored hold expired. At `renewed_at`
        // the previous row holds `now + 120`, which is already in the past.
        let renewed_at = rolling_probe_hold_epoch(now) + 1;
        assert!(
            split_json_equal_ignoring_rolling_probe_hold(
                Some(&split(rolling_probe_hold_epoch(now))),
                Some(&split(rolling_probe_hold_epoch(renewed_at))),
                renewed_at,
            ),
            "a hold renewed after the previous timestamp expired must compare as the same hold"
        );
        assert!(
            split_json_equal_ignoring_rolling_probe_hold(
                Some(&split(rolling_probe_hold_epoch(now))),
                Some(placeholder),
                renewed_at,
            ),
            "the expired timestamp must also match the rendered probe-hold marker"
        );
        assert!(
            !split_json_equal_ignoring_rolling_probe_hold(
                Some(&split(rolling_probe_hold_epoch(renewed_at))),
                Some(&split(renewed_at + 3_600)),
                renewed_at,
            ),
            "a real later reset must still compare as a change"
        );
        assert!(
            !split_json_equal_ignoring_rolling_probe_hold(
                Some(&split(now + 60)),
                Some(&split(renewed_at + 3_600)),
                renewed_at,
            ),
            "a real reported reset must not be swallowed by probe-hold normalisation"
        );
        assert!(
            !split_json_equal_ignoring_rolling_probe_hold(
                Some(&split(renewed_at - 3_600)),
                Some(&split(rolling_probe_hold_epoch(renewed_at))),
                renewed_at,
            ),
            "an expired reported reset must still compare as a change against a new probe hold"
        );
    }
}
