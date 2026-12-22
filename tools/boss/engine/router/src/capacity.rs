//! Allowances, sustainable workers, bands, and free-capacity weights.
//!
//! Pay-per-token allowances (`AllowanceId::BedrockPayPerToken`) have no quota
//! window; they are admitted as `Open` up to their projected concurrency cap
//! (`engine/router-fleet`) and held on cap saturation or throttle signals
//! (429 escalation delivered as `DriverState::holds`).
//!
//! Plan windows covered by funded Claude usage credits, Codex credits, or
//! Antigravity AI credits (`DriverState::credit_coverage`) are not budget-stop
//! holds, matching `work-db`'s `available()` credit-aware projection.
//!
//! See `burn.rs` for how worker-hour burn estimation relates to
//! `engine/driver-pacing` and `engine/quota-calibration`.

use crate::{
    AllowanceId, BOUNDED_ADMISSION_WEIGHT_MILLI, Band, BoundedAdmissionLedger, CapacityBand, CapacityParams,
    DriverCreditCoverage, FULL_WINDOW_BPS, FleetSnapshot, HOURS_PER_WEEK, Policy, QuotaWindow, Rejection, RouteRequest,
    SampleStatus, estimate_burn, prior_burn_bps_for_window,
};

#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub(crate) struct DriverCapacity {
    pub band: CapacityBand,
    pub weight: u32,
    pub spendable_bps: u32,
    pub unknown: bool,
    pub bounded_admission: bool,
    pub next_eligible_at: Option<i64>,
    pub refusal: Option<(Rejection, String)>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockingReset {
    NotBlocked,
    At(i64),
    Unknown,
}

impl BlockingReset {
    fn from_reset(reset: Option<i64>) -> Self {
        match reset {
            Some(epoch) => Self::At(epoch),
            None => Self::Unknown,
        }
    }

    /// All blocking constraints of one candidate must clear: take the latest
    /// known reset, or Unknown if any blocking constraint has no known reset.
    fn and_all(self, other: Self) -> Self {
        match (self, other) {
            (Self::NotBlocked, next) | (next, Self::NotBlocked) => next,
            (Self::Unknown, _) | (_, Self::Unknown) => Self::Unknown,
            (Self::At(a), Self::At(b)) => Self::At(a.max(b)),
        }
    }

    fn into_option(self) -> Option<i64> {
        match self {
            Self::At(epoch) => Some(epoch),
            Self::NotBlocked | Self::Unknown => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
struct AllowanceView {
    band: CapacityBand,
    unknown: bool,
    budget_stop: bool,
    stale_capped: bool,
    background_blocked: bool,
    spendable_bps: u32,
    sustainable_milli: Option<u32>,
    occupancy: u32,
    blocking_reset: BlockingReset,
    reason: Option<String>,
}

pub(crate) fn driver_capacity(
    driver: &str,
    request: &RouteRequest,
    fleet: &FleetSnapshot,
    policy: &Policy,
) -> DriverCapacity {
    let bindings = AllowanceId::bindings(driver);
    if bindings.is_empty() {
        return DriverCapacity {
            band: CapacityBand::Open,
            weight: BOUNDED_ADMISSION_WEIGHT_MILLI,
            spendable_bps: 0,
            unknown: true,
            bounded_admission: true,
            next_eligible_at: None,
            refusal: None,
            reason: Some("capacity unknown".into()),
        };
    }
    let views: Vec<AllowanceView> = bindings
        .iter()
        .map(|id| assess_allowance(*id, request.work.band(), fleet, policy))
        .collect();
    combine(driver, &views, request, fleet, policy)
}

pub(crate) fn occupancy(fleet: &FleetSnapshot, id: AllowanceId) -> u32 {
    id.consumers()
        .iter()
        .map(|driver| fleet.drivers.get(*driver).map(|state| state.running).unwrap_or(0))
        .sum()
}

pub(crate) fn queued_higher_priority(fleet: &FleetSnapshot, id: AllowanceId) -> u32 {
    id.consumers()
        .iter()
        .map(|driver| {
            fleet
                .drivers
                .get(*driver)
                .map(|state| state.queued_finish.saturating_add(state.queued_start))
                .unwrap_or(0)
        })
        .sum()
}

pub(crate) fn observe_all(fleet: &FleetSnapshot, policy: &CapacityParams) -> BoundedAdmissionLedger {
    let mut ledger = fleet.admission.clone();
    for id in AllowanceId::ALL {
        if id.is_pay_per_token() {
            continue;
        }
        let allowance_windows = unique_windows(fleet, *id);
        ledger = ledger.observe(*id, &allowance_windows, policy);
    }
    ledger
}

pub(crate) fn consume_bounded(
    driver: &str,
    work_band: Band,
    fleet: &FleetSnapshot,
    policy: &Policy,
) -> BoundedAdmissionLedger {
    let mut ledger = fleet.admission.clone();
    for id in AllowanceId::bindings(driver) {
        let view = assess_allowance(*id, work_band, fleet, policy);
        if view.unknown {
            let allowance_windows = unique_windows(fleet, *id);
            ledger = ledger.consume(*id, &allowance_windows, fleet.now_epoch_s);
        }
    }
    ledger
}

/// Activity-weighted remaining seconds in `[now_epoch_s, reset_epoch_s)` using
/// a 168-hour hour-of-week profile in basis points (`0` = Mon 00:00 UTC).
pub fn active_seconds_until(now_epoch_s: i64, reset_epoch_s: i64, profile_bps: &[u32]) -> i64 {
    if reset_epoch_s <= now_epoch_s {
        return 0;
    }
    if profile_bps.len() != HOURS_PER_WEEK {
        return reset_epoch_s.saturating_sub(now_epoch_s);
    }
    let total_secs = (reset_epoch_s - now_epoch_s) as u128;
    let week_secs = (HOURS_PER_WEEK as u128) * 3_600;
    let full_weeks = total_secs / week_secs;
    let week_weight_sum: u128 = profile_bps
        .iter()
        .map(|&weight| u128::from(weight.min(FULL_WINDOW_BPS)))
        .sum();
    let mut weighted: u128 = full_weeks.saturating_mul(week_weight_sum).saturating_mul(3_600);
    let mut cursor = now_epoch_s.saturating_add((full_weeks * week_secs) as i64);
    while cursor < reset_epoch_s {
        let hour_index = cursor.div_euclid(3_600);
        let next_hour_epoch = (hour_index + 1).saturating_mul(3_600);
        let seg_end = next_hour_epoch.min(reset_epoch_s);
        let dt = (seg_end - cursor) as u128;
        // Unix epoch 1970-01-01 00:00:00 UTC was Thursday (+72h from Monday 00:00 UTC).
        let hour_of_week = (hour_index + 72).rem_euclid(HOURS_PER_WEEK as i64) as usize;
        let weight = u128::from(profile_bps[hour_of_week].min(FULL_WINDOW_BPS));
        weighted = weighted.saturating_add(dt.saturating_mul(weight));
        cursor = seg_end;
    }
    i64::try_from(weighted / u128::from(FULL_WINDOW_BPS)).unwrap_or(i64::MAX)
}

pub fn conservative_date_reset_epoch(date: &str) -> Option<i64> {
    let mut parts = date.split('-');
    let year = parts.next()?.parse().ok()?;
    let month = parts.next()?.parse().ok()?;
    let day = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    let days = days_from_civil(year, month, day)?;
    Some((days + 1) * 86_400 + 12 * 3_600)
}

fn windows(fleet: &FleetSnapshot, id: AllowanceId) -> impl Iterator<Item = &QuotaWindow> {
    fleet
        .drivers
        .values()
        .flat_map(|state| state.windows.iter())
        .filter(move |window| window.allowance == id)
}

fn assess_allowance(id: AllowanceId, work_band: Band, fleet: &FleetSnapshot, policy: &Policy) -> AllowanceView {
    if id.is_pay_per_token() {
        return pay_per_token_view(id, fleet);
    }
    let occupancy = occupancy(fleet, id);
    let queued_higher = queued_higher_priority(fleet, id);
    let collected: Vec<&QuotaWindow> = unique_windows(fleet, id);
    if collected.is_empty() {
        return unknown_view(occupancy);
    }
    let mut worst = AllowanceView {
        band: CapacityBand::Open,
        unknown: false,
        budget_stop: false,
        stale_capped: false,
        background_blocked: false,
        spendable_bps: FULL_WINDOW_BPS,
        sustainable_milli: None,
        occupancy,
        blocking_reset: BlockingReset::NotBlocked,
        reason: None,
    };
    for window in collected {
        let view = if matches!(
            window.status,
            SampleStatus::Pending | SampleStatus::Unavailable | SampleStatus::ResetSentinel
        ) {
            unknown_view(occupancy)
        } else {
            window_view(id, window, occupancy, queued_higher, work_band, fleet, policy)
                .unwrap_or_else(|| unknown_view(occupancy))
        };
        worst = worse(worst, view);
    }
    worst
}

fn unique_windows(fleet: &FleetSnapshot, id: AllowanceId) -> Vec<&QuotaWindow> {
    let mut seen = Vec::new();
    let mut out = Vec::new();
    for window in windows(fleet, id) {
        if seen.contains(&window.id.as_str()) {
            continue;
        }
        seen.push(window.id.as_str());
        out.push(window);
    }
    out
}

fn pay_per_token_view(id: AllowanceId, fleet: &FleetSnapshot) -> AllowanceView {
    let cap = id
        .consumers()
        .first()
        .and_then(|driver| fleet.drivers.get(*driver))
        .and_then(|state| state.concurrency.as_ref());
    match cap {
        Some(cap) => {
            let remaining = cap.limit.saturating_sub(cap.occupancy);
            let spendable_bps = if cap.limit > 0 {
                u32::try_from(u64::from(remaining).saturating_mul(u64::from(FULL_WINDOW_BPS)) / u64::from(cap.limit))
                    .unwrap_or(0)
            } else {
                0
            };
            AllowanceView {
                band: if cap.at_limit() {
                    CapacityBand::Held
                } else {
                    CapacityBand::Open
                },
                unknown: false,
                budget_stop: false,
                stale_capped: false,
                background_blocked: false,
                spendable_bps,
                sustainable_milli: Some(cap.limit.saturating_mul(1_000)),
                occupancy: cap.occupancy,
                blocking_reset: BlockingReset::NotBlocked,
                reason: Some("pay-per-token; bounded by concurrency cap".into()),
            }
        }
        None => {
            let occupancy = occupancy(fleet, id);
            AllowanceView {
                band: CapacityBand::Open,
                unknown: false,
                budget_stop: false,
                stale_capped: false,
                background_blocked: false,
                spendable_bps: FULL_WINDOW_BPS,
                sustainable_milli: Some(
                    occupancy
                        .saturating_add(1)
                        .saturating_mul(BOUNDED_ADMISSION_WEIGHT_MILLI),
                ),
                occupancy,
                blocking_reset: BlockingReset::NotBlocked,
                reason: Some("pay-per-token; no quota window".into()),
            }
        }
    }
}

fn unknown_view(occupancy: u32) -> AllowanceView {
    AllowanceView {
        band: CapacityBand::Open,
        unknown: true,
        budget_stop: false,
        stale_capped: false,
        background_blocked: false,
        spendable_bps: 0,
        sustainable_milli: None,
        occupancy,
        blocking_reset: BlockingReset::NotBlocked,
        reason: Some("capacity unknown".into()),
    }
}

fn window_view(
    id: AllowanceId,
    window: &QuotaWindow,
    occupancy: u32,
    queued_higher: u32,
    work_band: Band,
    fleet: &FleetSnapshot,
    policy: &Policy,
) -> Option<AllowanceView> {
    let now = fleet.now_epoch_s;
    if id == AllowanceId::KiroPlan && (window.credits_used_milli.is_none() || window.credits_total_milli.is_none()) {
        return None;
    }
    let extra = measured_extra(window, now);
    let (used_bps, used_milli, effective_total_milli) = projected_usage(id, window, extra, fleet, policy);
    let reset = reset_horizon(window);
    let remaining_secs = reset.map(|epoch| epoch.saturating_sub(now)).filter(|secs| *secs > 0);
    let active_secs = reset.and_then(|epoch| {
        (epoch > now).then(|| active_seconds_until(now, epoch, &policy.capacity.activity_profile_bps))
    });
    let burn_bps = percentage_burn(id, window, fleet, policy);
    let credit_burn_val = credit_burn(id, window, fleet, policy);

    let depleted = match (used_milli, effective_total_milli) {
        (Some(used), Some(total)) => used >= total,
        _ => used_bps >= FULL_WINDOW_BPS,
    };

    if window.funded_credit_coverage
        && (depleted
            || matches!(
                window.included_budget,
                crate::IncludedBudget::UsedUp | crate::IncludedBudget::InferredUsedUp
            ))
    {
        return Some(AllowanceView {
            band: CapacityBand::Open,
            unknown: false,
            budget_stop: false,
            stale_capped: false,
            background_blocked: false,
            spendable_bps: 0,
            sustainable_milli: None,
            occupancy,
            blocking_reset: BlockingReset::NotBlocked,
            reason: Some("funded credits cover included budget".into()),
        });
    }

    let (spendable_bps, mut sustainable_milli) = match (id, used_milli, effective_total_milli) {
        (AllowanceId::KiroPlan, Some(used), Some(total)) => {
            if total == 0 {
                return None;
            }
            let reserve_milli = match (credit_burn_val, active_secs) {
                (Some(burn), Some(secs)) => policy.capacity.reserve_credits_milli(id, burn, secs),
                _ => 0,
            };
            let spendable_milli = total.saturating_sub(used).saturating_sub(reserve_milli);
            let spendable_bps =
                u32::try_from(spendable_milli.saturating_mul(u64::from(FULL_WINDOW_BPS)) / total).unwrap_or(0);
            let sustainable = match (credit_burn_val, remaining_secs, active_secs) {
                (Some(burn), Some(_), Some(secs)) => Some(credit_sustainable_milli(
                    spendable_milli,
                    burn,
                    sustainable_horizon_secs(secs, &policy.capacity),
                )),
                _ => None,
            };
            (spendable_bps, sustainable)
        }
        _ => {
            let reserve_bps = match (burn_bps, active_secs) {
                (Some(burn), Some(secs)) => policy.capacity.reserve_bps(id, burn, secs),
                _ => 0,
            };
            let spendable_bps = FULL_WINDOW_BPS
                .saturating_sub(used_bps.min(FULL_WINDOW_BPS))
                .saturating_sub(reserve_bps);
            let sustainable = match (burn_bps, remaining_secs, active_secs) {
                (Some(burn), Some(_), Some(secs)) => Some(percent_sustainable_milli(
                    spendable_bps,
                    burn,
                    sustainable_horizon_secs(secs, &policy.capacity),
                )),
                _ => None,
            };
            (spendable_bps, sustainable)
        }
    };

    if window.status == SampleStatus::Stale {
        let burn = if id == AllowanceId::KiroPlan {
            credit_burn_val.map(StaleBurn::Credit)
        } else {
            burn_bps.map(StaleBurn::Percent)
        };
        if let Some(ceiling) = stale_sustainable_ceiling(id, window, effective_total_milli, reset, burn, policy) {
            sustainable_milli = sustainable_milli.map(|milli| milli.min(ceiling));
        }
        if let Some(last) = window.last_sustainable_milli {
            sustainable_milli = sustainable_milli.map(|milli| milli.min(last));
        }
    }

    let reserved_only = spendable_bps == 0 && !depleted;
    if sustainable_milli.is_none() && !depleted && !reserved_only {
        return None;
    }
    let stale_capped = window.status == SampleStatus::Stale && occupancy >= 1;
    let below_one = sustainable_milli.is_none_or(|milli| milli < 1_000);
    let open = !stale_capped
        && !below_one
        && sustainable_milli.is_some_and(|milli| milli >= occupancy.saturating_add(1).saturating_mul(1_000));
    let band = if depleted {
        CapacityBand::Held
    } else if reserved_only {
        CapacityBand::Reserved
    } else if !open {
        CapacityBand::Paced
    } else {
        CapacityBand::Open
    };
    let free = sustainable_milli
        .unwrap_or(0)
        .saturating_sub(occupancy.saturating_mul(1_000));
    let background_blocked = band == CapacityBand::Open
        && policy.capacity.pacing
        && work_band == Band::Background
        && free <= queued_higher.saturating_mul(1_000);
    let blocking_reset = if depleted
        || (matches!(band, CapacityBand::Paced | CapacityBand::Reserved)
            && policy.capacity.pacing
            && work_band != Band::Finish)
        || background_blocked
    {
        BlockingReset::from_reset(reset)
    } else if stale_capped {
        BlockingReset::Unknown
    } else {
        BlockingReset::NotBlocked
    };
    let reason = if depleted {
        Some(if id == AllowanceId::KiroPlan {
            "credit budget depleted".into()
        } else {
            "included budget depleted".into()
        })
    } else if reserved_only && id == AllowanceId::KiroPlan {
        Some("credit budget reserved".into())
    } else if window.status == SampleStatus::Stale {
        Some("stale quota projection".into())
    } else {
        None
    };
    Some(AllowanceView {
        band,
        unknown: false,
        budget_stop: depleted,
        stale_capped,
        background_blocked,
        spendable_bps,
        sustainable_milli,
        occupancy,
        blocking_reset,
        reason,
    })
}

#[derive(Debug, Clone, Copy)]
enum StaleBurn {
    Percent(u32),
    Credit(u32),
}

fn stale_sustainable_ceiling(
    id: AllowanceId,
    window: &QuotaWindow,
    effective_total_milli: Option<u64>,
    reset: Option<i64>,
    burn: Option<StaleBurn>,
    policy: &Policy,
) -> Option<u32> {
    let observed_at = window.observed_at_epoch_s;
    let reset_epoch = reset?;
    if observed_at <= 0 || reset_epoch <= observed_at {
        return None;
    }
    let obs_active_secs = sustainable_horizon_secs(
        active_seconds_until(observed_at, reset_epoch, &policy.capacity.activity_profile_bps),
        &policy.capacity,
    );
    match (burn?, window.credits_used_milli, effective_total_milli) {
        (StaleBurn::Credit(burn), Some(raw_used), Some(total)) if total > 0 => {
            let reserve = policy.capacity.reserve_credits_milli(id, burn, obs_active_secs);
            let spendable = total.saturating_sub(raw_used).saturating_sub(reserve);
            Some(credit_sustainable_milli(spendable, burn, obs_active_secs))
        }
        (StaleBurn::Percent(burn), _, _) => {
            let reserve = policy.capacity.reserve_bps(id, burn, obs_active_secs);
            let spendable = FULL_WINDOW_BPS
                .saturating_sub(window.used_bps.min(FULL_WINDOW_BPS))
                .saturating_sub(reserve);
            Some(percent_sustainable_milli(spendable, burn, obs_active_secs))
        }
        _ => None,
    }
}

fn projected_usage(
    id: AllowanceId,
    window: &QuotaWindow,
    extra_milli: u64,
    fleet: &FleetSnapshot,
    policy: &Policy,
) -> (u32, Option<u64>, Option<u64>) {
    let mut used_milli = window.credits_used_milli;
    let effective_total = window
        .credits_total_milli
        .map(|total| total.saturating_add(extra_milli));
    let mut used_bps = window.used_bps;
    if window.status == SampleStatus::Stale {
        let seconds = consumers_worker_seconds(fleet, id, window, policy);
        if id == AllowanceId::KiroPlan {
            if let (Some(used), Some(burn)) = (used_milli, credit_burn(id, window, fleet, policy)) {
                let added = u64::from(burn).saturating_mul(seconds) / 3_600;
                let projected = used.saturating_add(added);
                if let Some(total) = effective_total
                    && total > 0
                {
                    let clamped = projected.min(total);
                    used_milli = Some(clamped);
                    used_bps = u32::try_from(clamped.saturating_mul(u64::from(FULL_WINDOW_BPS)) / total)
                        .unwrap_or(FULL_WINDOW_BPS);
                } else {
                    used_milli = Some(projected);
                }
            }
        } else if let Some(burn) = percentage_burn(id, window, fleet, policy) {
            let added = u64::from(burn).saturating_mul(seconds) / 3_600;
            used_bps = used_bps
                .saturating_add(u32::try_from(added).unwrap_or(u32::MAX))
                .min(FULL_WINDOW_BPS);
        }
    }
    (used_bps, used_milli, effective_total)
}

fn consumers_worker_seconds(fleet: &FleetSnapshot, id: AllowanceId, window: &QuotaWindow, policy: &Policy) -> u64 {
    id.consumers()
        .iter()
        .filter(|driver| {
            !(id == AllowanceId::Gemini && **driver == "agy-3p" && !policy.capacity.auxiliary_gemini_unmeasured)
        })
        .map(|driver| {
            window
                .worker_seconds_by_consumer
                .as_ref()
                .map(|seconds| seconds.get(*driver).copied().unwrap_or(0))
                .unwrap_or_else(|| {
                    fleet
                        .drivers
                        .get(*driver)
                        .map(|state| state.worker_seconds_since_reading)
                        .unwrap_or(0)
                })
        })
        .sum()
}

fn measured_extra(window: &QuotaWindow, now: i64) -> u64 {
    if !window.extra_credits_measured || window.extra_credits_milli == 0 {
        return 0;
    }
    match window.extra_credits_expiry_epoch_s {
        Some(expiry) if expiry > now => window.extra_credits_milli,
        _ => 0,
    }
}

fn reset_horizon(window: &QuotaWindow) -> Option<i64> {
    if window.reset_is_bound || window.resets_at_epoch_s.is_none() {
        return window.resets_at_date.as_deref().and_then(conservative_date_reset_epoch);
    }
    window.resets_at_epoch_s.filter(|epoch| *epoch > 0)
}

fn percentage_burn(id: AllowanceId, window: &QuotaWindow, fleet: &FleetSnapshot, policy: &Policy) -> Option<u32> {
    if let Some(measured) = window.burn_bps_per_worker_hour.filter(|bps| *bps > 0) {
        return Some(measured);
    }
    let estimated = estimate_burn(&fleet.burn_intervals, id, &window.id, &policy.capacity);
    if let Some(measured) = estimated.bps_per_worker_hour {
        return Some(measured);
    }
    prior_burn_bps_for_window(policy.capacity.prior_five_hour_burn_bps, window.window_minutes)
}

fn credit_burn(id: AllowanceId, window: &QuotaWindow, fleet: &FleetSnapshot, policy: &Policy) -> Option<u32> {
    if let Some(measured) = window.credit_burn_milli_per_worker_hour.filter(|burn| *burn > 0) {
        return Some(measured);
    }
    if let Some(estimated) =
        estimate_burn(&fleet.burn_intervals, id, &window.id, &policy.capacity).credit_milli_per_worker_hour
    {
        return Some(estimated);
    }
    if id == AllowanceId::KiroPlan && policy.capacity.kiro_upper_burn_milli_per_wh > 0 {
        return Some(policy.capacity.kiro_upper_burn_milli_per_wh);
    }
    None
}

fn percent_sustainable_milli(spendable_bps: u32, burn_bps: u32, remaining_secs: i64) -> u32 {
    if burn_bps == 0 || remaining_secs <= 0 {
        return 0;
    }
    let num = u128::from(spendable_bps) * 1_000 * 3_600;
    let den = u128::from(burn_bps) * remaining_secs as u128;
    u32::try_from(num / den).unwrap_or(u32::MAX)
}

fn credit_sustainable_milli(spendable_milli: u64, burn_milli: u32, remaining_secs: i64) -> u32 {
    if burn_milli == 0 || remaining_secs <= 0 {
        return 0;
    }
    let num = u128::from(spendable_milli) * 1_000 * 3_600;
    let den = u128::from(burn_milli) * remaining_secs as u128;
    u32::try_from(num / den).unwrap_or(u32::MAX)
}

fn worse(mut acc: AllowanceView, next: AllowanceView) -> AllowanceView {
    let take_next_reason = (next.budget_stop && !acc.budget_stop)
        || (!acc.budget_stop && next.band > acc.band && next.reason.is_some())
        || (acc.reason.is_none() && next.reason.is_some());
    if next.band > acc.band {
        acc.band = next.band;
    }
    acc.unknown |= next.unknown;
    acc.budget_stop |= next.budget_stop;
    acc.stale_capped |= next.stale_capped;
    acc.background_blocked |= next.background_blocked;
    acc.spendable_bps = acc.spendable_bps.min(next.spendable_bps);
    acc.sustainable_milli = match (acc.sustainable_milli, next.sustainable_milli) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    acc.blocking_reset = acc.blocking_reset.and_all(next.blocking_reset);
    if take_next_reason {
        acc.reason = next.reason;
    }
    acc
}

fn combine(
    driver: &str,
    views: &[AllowanceView],
    request: &RouteRequest,
    fleet: &FleetSnapshot,
    policy: &Policy,
) -> DriverCapacity {
    let unknown = views.iter().any(|view| view.unknown);
    let budget_stop = views.iter().any(|view| view.budget_stop);
    let stale_capped = views.iter().any(|view| view.stale_capped);
    let background_blocked = views.iter().any(|view| view.background_blocked);
    let band = views.iter().map(|view| view.band).max().unwrap_or(CapacityBand::Open);
    let spendable_bps = views.iter().map(|view| view.spendable_bps).min().unwrap_or(0);
    let blocking_reset = views
        .iter()
        .fold(BlockingReset::NotBlocked, |acc, view| acc.and_all(view.blocking_reset));
    let next_eligible_at = blocking_reset.into_option();
    let reason = strongest_reason(views);
    let pin = request.pins_driver(driver);
    let metered = policy.capacity.metered_for(driver);
    let credit_covered = fleet
        .drivers
        .get(driver)
        .and_then(|state| state.credit_coverage.as_ref())
        .is_some_and(DriverCreditCoverage::covers_plan_window);

    if budget_stop && !metered && !pin && !credit_covered {
        return DriverCapacity {
            band: CapacityBand::Held,
            weight: 0,
            spendable_bps: 0,
            unknown,
            bounded_admission: false,
            next_eligible_at,
            refusal: Some((
                Rejection::BudgetStop,
                reason.clone().unwrap_or_else(|| "included budget depleted".into()),
            )),
            reason,
        };
    }

    if budget_stop && credit_covered && !metered {
        let weight = free_milli(driver, views).max(BOUNDED_ADMISSION_WEIGHT_MILLI);
        return DriverCapacity {
            band: CapacityBand::Open,
            weight,
            spendable_bps,
            unknown: false,
            bounded_admission: false,
            next_eligible_at: None,
            refusal: None,
            reason: Some("plan window covered by funded credits".into()),
        };
    }

    let effective_band = if budget_stop && metered {
        CapacityBand::Metered
    } else if budget_stop && pin {
        CapacityBand::Held
    } else {
        band
    };

    if stale_capped && !pin {
        return DriverCapacity {
            band: effective_band,
            weight: 0,
            spendable_bps,
            unknown,
            bounded_admission: false,
            next_eligible_at: None,
            refusal: Some((
                Rejection::StaleCap,
                "stale quota reading; capped at one concurrent worker".into(),
            )),
            reason: Some("stale quota reading; capped at one concurrent worker".into()),
        };
    }

    if background_blocked && !pin && effective_band == CapacityBand::Open {
        return DriverCapacity {
            band: CapacityBand::Open,
            weight: 0,
            spendable_bps,
            unknown,
            bounded_admission: false,
            next_eligible_at,
            refusal: Some((
                Rejection::Paced,
                "free capacity does not exceed queued finish and start work".into(),
            )),
            reason: Some("free capacity does not exceed queued finish and start work".into()),
        };
    }

    if unknown {
        return unknown_driver(driver, views, effective_band, next_eligible_at, reason, fleet);
    }

    let weight = free_milli(driver, views);
    let reason = if pin && budget_stop {
        Some("owner pin on depleted included budget".into())
    } else {
        reason
    };
    DriverCapacity {
        band: effective_band,
        weight,
        spendable_bps,
        unknown: false,
        bounded_admission: false,
        next_eligible_at,
        refusal: None,
        reason,
    }
}

fn strongest_reason(views: &[AllowanceView]) -> Option<String> {
    if let Some(reason) = views
        .iter()
        .filter(|view| view.budget_stop)
        .find_map(|view| view.reason.clone())
    {
        return Some(reason);
    }
    if let Some(reason) = views
        .iter()
        .filter(|view| !view.unknown && view.band > CapacityBand::Open)
        .max_by_key(|view| view.band)
        .and_then(|view| view.reason.clone())
    {
        return Some(reason);
    }
    views.iter().find_map(|view| view.reason.clone())
}

fn unknown_driver(
    driver: &str,
    views: &[AllowanceView],
    band: CapacityBand,
    next_eligible_at: Option<i64>,
    reason: Option<String>,
    fleet: &FleetSnapshot,
) -> DriverCapacity {
    let mut available = true;
    for (id, view) in AllowanceId::bindings(driver).iter().zip(views) {
        if view.unknown && !fleet.admission.available(*id, view.occupancy) {
            available = false;
        }
    }
    if !available {
        return DriverCapacity {
            band,
            weight: 0,
            spendable_bps: 0,
            unknown: true,
            bounded_admission: false,
            next_eligible_at: None,
            refusal: Some((
                Rejection::AdmissionConsumed,
                "quota reading unavailable; bounded admission used".into(),
            )),
            reason: Some("quota reading unavailable; bounded admission used".into()),
        };
    }
    DriverCapacity {
        band,
        weight: BOUNDED_ADMISSION_WEIGHT_MILLI,
        spendable_bps: 0,
        unknown: true,
        bounded_admission: true,
        next_eligible_at,
        refusal: None,
        reason: reason.or_else(|| Some("capacity unknown".into())),
    }
}

fn free_milli(driver: &str, views: &[AllowanceView]) -> u32 {
    let free = |view: &AllowanceView| -> u32 {
        let Some(sustainable) = view.sustainable_milli else {
            return 0;
        };
        sustainable.saturating_sub(view.occupancy.saturating_mul(1_000))
    };
    if driver == "agy-3p" && views.len() == 2 {
        return free(&views[0]).min(free(&views[1]));
    }
    views.iter().map(free).min().unwrap_or(0)
}

pub(crate) fn apply_band_admission(request: &RouteRequest, policy: &Policy, candidates: &mut [crate::Candidate]) {
    let work = request.work.band();
    let has_included = candidates.iter().any(|candidate| {
        candidate.verdict == crate::Verdict::Admissible
            && matches!(
                candidate.band,
                CapacityBand::Open | CapacityBand::Paced | CapacityBand::Reserved
            )
    });
    for candidate in candidates.iter_mut() {
        if candidate.verdict != crate::Verdict::Admissible {
            continue;
        }
        if request.pins_driver(&candidate.driver) {
            continue;
        }
        match candidate.band {
            CapacityBand::Metered => {
                if work != Band::Finish || has_included {
                    candidate.reject(
                        Rejection::Metered,
                        if work != Band::Finish {
                            "deferrable work never draws metered use"
                        } else {
                            "metered use waits while an included-budget candidate remains"
                        },
                    );
                }
            }
            CapacityBand::Paced | CapacityBand::Reserved if policy.capacity.pacing && work != Band::Finish => {
                candidate.reject(Rejection::Paced, "allowance is paced; start and background wait");
            }
            _ => {}
        }
    }
    if policy.capacity.pacing && work == Band::Finish {
        let has_open_or_paced = candidates.iter().any(|candidate| {
            candidate.verdict == crate::Verdict::Admissible
                && matches!(candidate.band, CapacityBand::Open | CapacityBand::Paced)
        });
        if has_open_or_paced {
            for candidate in candidates.iter_mut() {
                if candidate.verdict == crate::Verdict::Admissible && candidate.band == CapacityBand::Reserved {
                    candidate.reject(
                        Rejection::Reserved,
                        "reserve kept for finish work with no other candidate",
                    );
                }
            }
        }
    }
}

pub(crate) fn apply_weight_fallback(candidates: &mut [crate::Candidate], eligible: &[usize], spendable_first: bool) {
    if eligible.is_empty() {
        return;
    }
    if !spendable_first {
        let free: u64 = eligible.iter().map(|&index| u64::from(candidates[index].weight)).sum();
        if free > 0 {
            return;
        }
    }
    let spendable: u64 = eligible
        .iter()
        .map(|&index| u64::from(candidates[index].spendable_bps))
        .sum();
    if spendable > 0 {
        for &index in eligible {
            candidates[index].weight = candidates[index].spendable_bps;
        }
        return;
    }
    for &index in eligible {
        candidates[index].weight = 1;
    }
}

fn sustainable_horizon_secs(active_secs: i64, params: &CapacityParams) -> i64 {
    active_secs.max(params.min_sustainable_horizon_secs).max(1)
}

pub(crate) fn pick_weighted(weights: &[u32], point: f64) -> usize {
    let total: u64 = weights.iter().map(|weight| u64::from(*weight)).sum();
    if total == 0 || weights.is_empty() {
        return 0;
    }
    let target = ((point * total as f64) as u64).min(total - 1);
    let mut acc = 0u64;
    for (index, weight) in weights.iter().enumerate() {
        acc += u64::from(*weight);
        if target < acc {
            return index;
        }
    }
    weights.len() - 1
}

/// Howard Hinnant's civil-to-days, returning Unix days for a valid date.
fn days_from_civil(year: i32, month: u32, day: u32) -> Option<i64> {
    if !(1..=12).contains(&month) || day == 0 || day > days_in_month(year, month)? {
        return None;
    }
    let mut year = i64::from(year);
    let month = i64::from(month);
    let day = i64::from(day);
    if month <= 2 {
        year -= 1;
    }
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let yoe = (year - era * 400) as u64;
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe as i64 * 365 + (yoe as i64) / 4 - (yoe as i64) / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

fn days_in_month(year: i32, month: u32) -> Option<u32> {
    Some(match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if leap(year) {
                29
            } else {
                28
            }
        }
        _ => return None,
    })
}

fn leap(year: i32) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}
