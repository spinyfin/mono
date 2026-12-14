//! Burn from worker-hours. Whole-percent steps, downward readings, and
//! period crossings are handled conservatively so a quantized, reset, or
//! auxiliary-heavy interval cannot look like unlimited capacity.

use crate::{AllowanceId, BurnInterval, CapacityParams, FULL_WINDOW_BPS};

const MAX_PERCENT_BURN_BPS_PER_WH: u32 = FULL_WINDOW_BPS * 100;
const MAX_CREDIT_BURN_MILLI_PER_WH: u32 = 100_000_000;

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

/// Accumulates comparable intervals (including flat intervals with running
/// workers; excluding downward readings and reset/billing-period crossings) and
/// applies `min_burn_rise_bps` and `min_burn_worker_seconds` to the summed
/// totals.
///
/// For `AllowanceId::Gemini` while `auxiliary_gemini_unmeasured` is true, the
/// native upper burn rate is calibrated from native worker-seconds whenever
/// enough native hours exist so extra third-party hours cannot dilute the
/// denominator and overstate Gemini capacity; when native hours are below
/// `min_burn_worker_seconds`, auxiliary hours serve as a fallback.
pub fn estimate_burn(
    intervals: &[BurnInterval],
    allowance: AllowanceId,
    window_id: &str,
    policy: &CapacityParams,
) -> BurnEstimate {
    let mut native_rise_bps: u128 = 0;
    let mut native_bps_seconds: u128 = 0;
    let mut combined_rise_bps: u128 = 0;
    let mut combined_bps_seconds: u128 = 0;
    let mut rise_credits: u128 = 0;
    let mut credit_seconds: u128 = 0;

    let min_seconds = u128::from(policy.min_burn_worker_seconds);
    let min_rise_bps = u128::from(policy.min_burn_rise_bps);
    let gemini_aux_unmeasured = policy.auxiliary_gemini_unmeasured && allowance == AllowanceId::Gemini;

    for interval in intervals
        .iter()
        .filter(|interval| interval.allowance == allowance && interval.window_id == window_id)
    {
        if interval.crossed_reset || interval.crossed_billing_period {
            continue;
        }
        let native = u128::from(interval.native_worker_seconds);
        let aux = if gemini_aux_unmeasured {
            u128::from(interval.auxiliary_worker_seconds)
        } else {
            0
        };
        if let (Some(start), Some(end)) = (interval.start_credits_milli, interval.end_credits_milli) {
            if end < start {
                continue;
            }
            let seconds = native + aux;
            if seconds == 0 {
                continue;
            }
            rise_credits += u128::from(end - start);
            credit_seconds += seconds;
            continue;
        }
        if interval.end_used_bps < interval.start_used_bps {
            continue;
        }
        let rise = u128::from(interval.end_used_bps - interval.start_used_bps);
        if native > 0 {
            native_rise_bps += rise;
            native_bps_seconds += native;
        }
        let combined = native + aux;
        if combined > 0 {
            combined_rise_bps += rise;
            combined_bps_seconds += combined;
        }
    }

    let bps_per_worker_hour = if native_bps_seconds >= min_seconds {
        if native_rise_bps >= min_rise_bps {
            per_worker_hour(native_rise_bps, native_bps_seconds, MAX_PERCENT_BURN_BPS_PER_WH)
        } else {
            None
        }
    } else if gemini_aux_unmeasured && combined_bps_seconds >= min_seconds && combined_rise_bps >= min_rise_bps {
        per_worker_hour(combined_rise_bps, combined_bps_seconds, MAX_PERCENT_BURN_BPS_PER_WH)
    } else {
        None
    };

    let credit_milli_per_worker_hour = if credit_seconds >= min_seconds {
        per_worker_hour(rise_credits, credit_seconds, MAX_CREDIT_BURN_MILLI_PER_WH)
    } else {
        None
    };

    BurnEstimate {
        bps_per_worker_hour,
        credit_milli_per_worker_hour,
    }
}

fn per_worker_hour(rise: u128, seconds: u128, max_bound: u32) -> Option<u32> {
    if rise == 0 || seconds == 0 {
        return None;
    }
    let burn = rise.saturating_mul(3_600) / seconds;
    u32::try_from(burn)
        .ok()
        .filter(|value| *value > 0 && *value <= max_bound)
}
