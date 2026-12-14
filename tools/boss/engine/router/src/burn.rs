//! Burn from worker-hours. Whole-percent steps, downward readings, and
//! period crossings are skipped so a quantized or reset interval cannot
//! look like unlimited capacity.

use crate::{AllowanceId, BurnInterval, CapacityParams, FULL_WINDOW_BPS};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BurnEstimate {
    pub bps_per_worker_hour: Option<u32>,
    pub credit_milli_per_worker_hour: Option<u32>,
}

/// Percentage-window prior scaled inversely from the five-hour reference.
pub fn prior_burn_bps_for_window(prior_five_hour: u32, window_minutes: u32) -> Option<u32> {
    if window_minutes == 0 {
        return None;
    }
    let mins = u64::from(window_minutes);
    let numerator = u64::from(prior_five_hour) * 300 + mins / 2;
    u32::try_from(numerator / mins).ok().filter(|bps| *bps > 0)
}

pub fn estimate_burn(
    intervals: &[BurnInterval],
    allowance: AllowanceId,
    window_id: &str,
    policy: &CapacityParams,
) -> BurnEstimate {
    let mut rise_bps: u128 = 0;
    let mut rise_credits: u128 = 0;
    let mut bps_seconds: u128 = 0;
    let mut credit_seconds: u128 = 0;
    for interval in intervals
        .iter()
        .filter(|interval| interval.allowance == allowance && interval.window_id == window_id)
    {
        if interval.crossed_reset || interval.crossed_billing_period {
            continue;
        }
        let seconds = worker_seconds(interval, policy);
        if seconds < u128::from(policy.min_burn_worker_seconds) {
            continue;
        }
        if let (Some(start), Some(end)) = (interval.start_credits_milli, interval.end_credits_milli) {
            if end > start {
                rise_credits += u128::from(end - start);
                credit_seconds += seconds;
            }
            continue;
        }
        if interval.end_used_bps <= interval.start_used_bps {
            continue;
        }
        let rise = u128::from(interval.end_used_bps - interval.start_used_bps);
        if rise < u128::from(policy.min_burn_rise_bps) {
            continue;
        }
        rise_bps += rise;
        bps_seconds += seconds;
    }
    BurnEstimate {
        bps_per_worker_hour: per_worker_hour(rise_bps, bps_seconds),
        credit_milli_per_worker_hour: per_worker_hour(rise_credits, credit_seconds),
    }
}

fn worker_seconds(interval: &BurnInterval, policy: &CapacityParams) -> u128 {
    let auxiliary = if policy.auxiliary_gemini_unmeasured && interval.allowance == AllowanceId::Gemini {
        u128::from(interval.auxiliary_worker_seconds)
    } else {
        0
    };
    u128::from(interval.native_worker_seconds) + auxiliary
}

fn per_worker_hour(rise: u128, seconds: u128) -> Option<u32> {
    if rise == 0 || seconds == 0 {
        return None;
    }
    let burn = rise.saturating_mul(3_600) / seconds;
    u32::try_from(burn)
        .ok()
        .filter(|value| *value > 0 && *value <= FULL_WINDOW_BPS * 100)
}
