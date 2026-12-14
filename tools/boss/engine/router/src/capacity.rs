//! Allowances, sustainable workers, bands, and free-capacity weights.

use crate::{
    AllowanceId, Band, BoundedAdmissionLedger, CapacityBand, CapacityParams, FULL_WINDOW_BPS, FleetSnapshot, Policy,
    QuotaWindow, Rejection, RouteRequest, SampleStatus, estimate_burn, prior_burn_bps_for_window,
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

#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
struct AllowanceView {
    band: CapacityBand,
    unknown: bool,
    budget_stop: bool,
    spendable_bps: u32,
    sustainable_milli: Option<u32>,
    occupancy: u32,
    next_eligible_at: Option<i64>,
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
            weight: 1,
            spendable_bps: 0,
            unknown: true,
            bounded_admission: true,
            next_eligible_at: None,
            refusal: None,
            reason: Some("capacity unknown".into()),
        };
    }
    let views: Vec<AllowanceView> = bindings.iter().map(|id| assess_allowance(*id, fleet, policy)).collect();
    combine(driver, &views, request, fleet, policy)
}

pub(crate) fn occupancy(fleet: &FleetSnapshot, id: AllowanceId) -> u32 {
    id.consumers()
        .iter()
        .map(|driver| fleet.drivers.get(*driver).map(|state| state.running).unwrap_or(0))
        .sum()
}

pub(crate) fn observe_all(fleet: &FleetSnapshot, policy: &CapacityParams) -> BoundedAdmissionLedger {
    let mut ledger = fleet.admission.clone();
    for id in AllowanceId::ALL {
        ledger = ledger.observe(*id, representative_window(fleet, *id), policy);
    }
    ledger
}

pub(crate) fn representative_window(fleet: &FleetSnapshot, id: AllowanceId) -> Option<&QuotaWindow> {
    windows(fleet, id).max_by_key(|window| window.observed_at_epoch_s)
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

fn assess_allowance(id: AllowanceId, fleet: &FleetSnapshot, policy: &Policy) -> AllowanceView {
    let occupancy = occupancy(fleet, id);
    let collected: Vec<&QuotaWindow> = unique_windows(fleet, id);
    if collected.is_empty()
        || collected.iter().any(|window| {
            matches!(
                window.status,
                SampleStatus::Pending | SampleStatus::Unavailable | SampleStatus::ResetSentinel
            )
        })
    {
        return unknown_view(occupancy);
    }
    let mut worst = AllowanceView {
        band: CapacityBand::Open,
        unknown: false,
        budget_stop: false,
        spendable_bps: FULL_WINDOW_BPS,
        sustainable_milli: None,
        occupancy,
        next_eligible_at: None,
        reason: None,
    };
    for window in collected {
        match window_view(id, window, occupancy, fleet, policy) {
            None => return unknown_view(occupancy),
            Some(view) => worst = worse(worst, view),
        }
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

fn unknown_view(occupancy: u32) -> AllowanceView {
    AllowanceView {
        band: CapacityBand::Open,
        unknown: true,
        budget_stop: false,
        spendable_bps: 0,
        sustainable_milli: None,
        occupancy,
        next_eligible_at: None,
        reason: Some("capacity unknown".into()),
    }
}

fn window_view(
    id: AllowanceId,
    window: &QuotaWindow,
    occupancy: u32,
    fleet: &FleetSnapshot,
    policy: &Policy,
) -> Option<AllowanceView> {
    let now = fleet.now_epoch_s;
    let (used_bps, used_milli, total_milli) = projected_usage(id, window, fleet, policy);
    let extra = measured_extra(window, now);
    let total_milli = total_milli.map(|total| total.saturating_add(extra));
    let reserve_bps = policy.capacity.reserve_bps().min(FULL_WINDOW_BPS);
    let spendable_bps = if let (Some(used), Some(total)) = (used_milli, total_milli) {
        if total == 0 {
            return None;
        }
        let reserve = u64::from(reserve_bps) * total / u64::from(FULL_WINDOW_BPS);
        let spendable = total.saturating_sub(used).saturating_sub(reserve);
        u32::try_from(spendable.saturating_mul(u64::from(FULL_WINDOW_BPS)) / total).unwrap_or(0)
    } else {
        FULL_WINDOW_BPS
            .saturating_sub(used_bps.min(FULL_WINDOW_BPS))
            .saturating_sub(reserve_bps)
    };
    let reset = reset_horizon(window);
    let remaining_secs = reset.map(|epoch| epoch.saturating_sub(now)).filter(|secs| *secs > 0);
    let burn_bps = percentage_burn(id, window, fleet, policy);
    let credit_burn = credit_burn(id, window, fleet, policy);
    let sustainable_milli = match (id, credit_burn, remaining_secs, total_milli, used_milli) {
        (AllowanceId::KiroPlan, Some(burn), Some(secs), Some(total), Some(used)) => {
            let reserve = u64::from(reserve_bps) * total / u64::from(FULL_WINDOW_BPS);
            let spendable = total.saturating_sub(used).saturating_sub(reserve);
            Some(credit_sustainable_milli(spendable, burn, secs))
        }
        (_, _, Some(secs), _, _) => burn_bps.map(|burn| percent_sustainable_milli(spendable_bps, burn, secs)),
        _ => None,
    };
    let depleted =
        total_milli.is_some_and(|total| used_milli.is_some_and(|used| used >= total)) || used_bps >= FULL_WINDOW_BPS;
    let reserved_only = spendable_bps == 0 && !depleted;
    if sustainable_milli.is_none() && !depleted && !reserved_only {
        return None;
    }
    let stale_cap = window.status == SampleStatus::Stale && occupancy >= 1;
    let below_one = sustainable_milli.is_none_or(|milli| milli < 1_000);
    let open = !stale_cap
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
        spendable_bps,
        sustainable_milli,
        occupancy,
        next_eligible_at: reset,
        reason,
    })
}

fn projected_usage(
    id: AllowanceId,
    window: &QuotaWindow,
    fleet: &FleetSnapshot,
    policy: &Policy,
) -> (u32, Option<u64>, Option<u64>) {
    let mut used_milli = window.credits_used_milli;
    let total_milli = window.credits_total_milli;
    let mut used_bps = window.used_bps;
    if window.status == SampleStatus::Stale {
        let seconds = consumers_worker_seconds(fleet, id);
        if id == AllowanceId::KiroPlan {
            if let Some(burn) = credit_burn(id, window, fleet, policy) {
                let extra = u64::from(burn).saturating_mul(seconds) / 3_600;
                used_milli = Some(used_milli.unwrap_or(0).saturating_add(extra));
                if let (Some(used), Some(total)) = (used_milli, total_milli)
                    && total > 0
                {
                    used_milli = Some(used.min(total));
                    used_bps = u32::try_from(used.min(total).saturating_mul(u64::from(FULL_WINDOW_BPS)) / total)
                        .unwrap_or(FULL_WINDOW_BPS);
                }
            }
        } else if let Some(burn) = percentage_burn(id, window, fleet, policy) {
            let extra = u64::from(burn).saturating_mul(seconds) / 3_600;
            used_bps = used_bps
                .saturating_add(u32::try_from(extra).unwrap_or(u32::MAX))
                .min(FULL_WINDOW_BPS);
        }
    }
    (used_bps, used_milli, total_milli)
}

fn consumers_worker_seconds(fleet: &FleetSnapshot, id: AllowanceId) -> u64 {
    id.consumers()
        .iter()
        .map(|driver| {
            fleet
                .drivers
                .get(*driver)
                .map(|state| state.worker_seconds_since_reading)
                .unwrap_or(0)
        })
        .sum()
}

fn measured_extra(window: &QuotaWindow, now: i64) -> u64 {
    if !window.extra_credits_measured || window.extra_credits_milli == 0 {
        return 0;
    }
    if window.extra_credits_expiry_epoch_s.is_some_and(|expiry| expiry <= now) {
        return 0;
    }
    window.extra_credits_milli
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
    if next.band > acc.band {
        acc.band = next.band;
    }
    acc.unknown |= next.unknown;
    acc.budget_stop |= next.budget_stop;
    acc.spendable_bps = acc.spendable_bps.min(next.spendable_bps);
    acc.sustainable_milli = match (acc.sustainable_milli, next.sustainable_milli) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    acc.next_eligible_at = match (acc.next_eligible_at, next.next_eligible_at) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (other, None) | (None, other) => other,
    };
    if acc.reason.is_none() {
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
    let band = views.iter().map(|view| view.band).max().unwrap_or(CapacityBand::Open);
    let spendable_bps = views.iter().map(|view| view.spendable_bps).min().unwrap_or(0);
    let next_eligible_at = views.iter().filter_map(|view| view.next_eligible_at).min();
    let reason = views.iter().find_map(|view| view.reason.clone());
    let pin = request.pins_driver(driver);
    if unknown {
        return unknown_driver(driver, views, fleet);
    }
    let metered = policy.capacity.metered_for(driver);
    if budget_stop && !metered && !pin {
        return DriverCapacity {
            band: CapacityBand::Held,
            weight: 0,
            spendable_bps: 0,
            unknown: false,
            bounded_admission: false,
            next_eligible_at,
            refusal: Some((
                Rejection::BudgetStop,
                reason.clone().unwrap_or_else(|| "included budget depleted".into()),
            )),
            reason,
        };
    }
    let band = if budget_stop && metered {
        CapacityBand::Metered
    } else if budget_stop && pin {
        CapacityBand::Held
    } else {
        band
    };
    let weight = free_milli(driver, views);
    let reason = if pin && budget_stop {
        Some("owner pin on depleted included budget".into())
    } else {
        reason
    };
    DriverCapacity {
        band,
        weight,
        spendable_bps,
        unknown: false,
        bounded_admission: false,
        next_eligible_at,
        refusal: None,
        reason,
    }
}

fn unknown_driver(driver: &str, views: &[AllowanceView], fleet: &FleetSnapshot) -> DriverCapacity {
    let mut available = true;
    for (id, view) in AllowanceId::bindings(driver).iter().zip(views) {
        if view.unknown && !fleet.admission.available(*id, view.occupancy) {
            available = false;
        }
    }
    if !available {
        return DriverCapacity {
            band: CapacityBand::Open,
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
        band: CapacityBand::Open,
        weight: 1,
        spendable_bps: 0,
        unknown: true,
        bounded_admission: true,
        next_eligible_at: None,
        refusal: None,
        reason: Some("capacity unknown".into()),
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

pub(crate) fn apply_weight_fallback(candidates: &mut [crate::Candidate], eligible: &[usize]) {
    if eligible.is_empty() {
        return;
    }
    let free: u64 = eligible.iter().map(|&index| u64::from(candidates[index].weight)).sum();
    if free > 0 {
        return;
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
