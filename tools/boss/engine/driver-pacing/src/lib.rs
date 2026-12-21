//! Adaptive short-window quota concurrency pacing per driver and model group.
//!
//! # Model
//!
//! Provider quota windows reported in [`boss_protocol::DriverQuotaLimit`] express
//! usage in percentage points (`used_percent`) and reset instants (`resets_at_epoch_s`).
//! Weekly (`10_080` min) and unsized/monthly windows enforce hard exhaustion at `100%`;
//! positive sub-day windows (`1..=1440` min, such as the `300`-minute five-hour windows
//! on Antigravity, Claude, and Codex) pace concurrent workers so the short-window
//! allowance lasts until reset instead of swinging between unthrottled bursts and `429`
//! exhaustion.
//!
//! Concurrency for an applicable short window at wall-clock `now` is:
//!
//! ```text
//! estimated_used_bps = base_used_bps + burn_bps_per_worker_hour * worker_hours_since_anchor
//! usable_bps         = max(0, 9500 - estimated_used_bps)     (95% ceiling, 5% in-flight reserve)
//! available_wh       = usable_bps / burn_bps_per_worker_hour
//! horizon_hours      = max(remaining_secs, min_horizon_secs) / 3600
//! cap                = min(floor(available_wh / horizon_hours), max(1, full_window_sustainable_cap))
//! ```
//!
//! All percentages use integer basis points (`100 bps = 1.00%`, `10_000 bps = 100.00%`).

use boss_protocol::{
    DRIVER_SLUG_AGY, DRIVER_SLUG_AGY_3P, DRIVER_SLUG_CLAUDE, DRIVER_SLUG_CODEX, DRIVER_SLUG_GROK,
    DriverModelGroupPacing, DriverPacingOverride, DriverPacingRateSource, DriverPacingStatus, DriverQuotaLimit,
    DriverQuotaWindow,
};
use serde::{Deserialize, Serialize};

/// Maximum duration (24 hours) classified as a short rolling quota window.
/// Weekly (`10_080` min) and monthly/unsized (`0` or `> 1440` min) windows are
/// gated at `100%` exhaustion rather than concurrency-paced across the window.
pub const SHORT_WINDOW_MAX_MINUTES: u32 = 24 * 60;

/// Target ceiling (`95.00%` = `9500` bps), reserving `5%` for already-running
/// workers to finish their in-flight turns without hitting `429` exhaustion.
pub const PACING_TARGET_USED_BPS: u32 = 9_500;

/// Full-window basis points (`100.00%`).
pub const FULL_WINDOW_BPS: u32 = 10_000;

/// Cold-start burn prior (`8.15%` = `815` bps per worker-hour) for an
/// uncalibrated `300`-minute window.
///
/// Grounded in the 2026-12-01 five-hour exhaustion observation where `16`
/// concurrent workers exhausted `100%` of a `300`-minute allowance in `46`
/// minutes (`16 * 46 / 60 = 12.27` worker-hours -> `100% / 12.27 = 8.15%/worker-h`,
/// giving a sustainable initial 5h concurrency cap of `floor((95 / 8.15) / 5) = 2`
/// workers until in-window usage calibrates the driver's actual rate).
pub const PRIOR_FIVE_HOUR_BURN_BPS_PER_WORKER_HOUR: u32 = 815;

/// Minimum remaining-time denominator (`30` minutes) to avoid abrupt admission
/// changes near reset; the full-window sustainable cap bounds carryover separately.
pub const MIN_HORIZON_SECS: i64 = 30 * 60;

// Six worker-minutes provide a minimum interval for calibrating quantized readings.
const MIN_CALIBRATION_WORKER_SECONDS: u64 = 360;
// Keep 40% of the previous estimate while adapting 60% to measured consumption.
const EWMA_PREVIOUS_WEIGHT: u64 = 4;
const EWMA_SAMPLE_WEIGHT: u64 = 6;
const EWMA_TOTAL_WEIGHT: u64 = EWMA_PREVIOUS_WEIGHT + EWMA_SAMPLE_WEIGHT;

const MIN_CALIBRATED_BURN_BPS: u32 = 5;
const MAX_CALIBRATED_BURN_BPS: u32 = 10_000;

/// Convert a provider `used_percent` (`0.0..=100.0+`) into clamped basis points.
pub fn percent_to_bps(percent: f64) -> u32 {
    if !percent.is_finite() || percent <= 0.0 {
        return 0;
    }
    (percent * 100.0).round().clamp(0.0, f64::from(FULL_WINDOW_BPS)) as u32
}

/// Short-window duration in minutes when `limit` is dispatchable and sub-day.
pub fn short_window_minutes(limit: &DriverQuotaLimit) -> Option<u32> {
    if !limit.applies_to_dispatch {
        return None;
    }
    match limit.window {
        DriverQuotaWindow::Weekly => None,
        DriverQuotaWindow::Other { minutes } if (1..=SHORT_WINDOW_MAX_MINUTES).contains(&minutes) => Some(minutes),
        DriverQuotaWindow::Other { .. } => None,
    }
}

/// Cold-start burn prior scaled inversely from the `300`-minute reference window.
pub fn prior_burn_bps_for_window(window_minutes: u32) -> u32 {
    let mins = u64::from(window_minutes.max(1));
    let numerator = u64::from(PRIOR_FIVE_HOUR_BURN_BPS_PER_WORKER_HOUR) * 300 + mins / 2;
    u32::try_from(numerator / mins)
        .unwrap_or(MAX_CALIBRATED_BURN_BPS)
        .clamp(MIN_CALIBRATED_BURN_BPS, MAX_CALIBRATED_BURN_BPS)
}

/// Recorded run-history intensity for a driver or `(driver, model_group)` slice.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunHistoryIntensity {
    pub worker_seconds: u64,
    pub measured_runs: usize,
    pub tokens_per_worker_hour: Option<u64>,
    pub requests_per_worker_hour_tenths: Option<u64>,
}

/// Observed Boss worker activity over a specific `[start_epoch_s, end_epoch_s]` bracket.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IntervalWorkSample {
    pub worker_seconds: u64,
    pub tokens: Option<u64>,
    pub complete_tokens: bool,
}

/// Durable short-window observation and calibrated consumption parameters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct StoredShortWindow {
    pub id: String,
    pub label: String,
    pub observed_at_epoch_s: i64,
    pub used_bps: u32,
    pub window_minutes: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calibrated_bps_per_million_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calibrated_burn_bps_per_wh: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_group: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at_epoch_s: Option<i64>,
}

/// Dynamic runtime inputs needed to evaluate one [`StoredShortWindow`] at `now`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WindowRuntimeObservation {
    /// Active (`claimed` + `running`) workers matching this window's group.
    pub active_workers: usize,
    /// Worker-seconds accrued on this window's group since its current anchor
    /// (`resets_at_epoch_s` after a reset, otherwise `observed_at_epoch_s`).
    pub worker_seconds_since_anchor: u64,
    /// Recent run-history token/request intensity for this driver/group.
    pub history: RunHistoryIntensity,
}

/// Whether two observations of the same window id describe the same provider reset cycle.
pub fn observations_in_same_window(
    prev: &StoredShortWindow,
    new_obs_at: i64,
    new_used_bps: u32,
    new_reset: Option<i64>,
) -> bool {
    if new_obs_at <= prev.observed_at_epoch_s {
        return false;
    }
    let window_secs = i64::from(prev.window_minutes) * 60;
    match (prev.resets_at_epoch_s, new_reset) {
        (Some(r0), Some(r1)) => (r0 - r1).abs() <= 120 && new_obs_at < r1,
        (Some(r0), None) => new_obs_at < r0 && new_used_bps >= prev.used_bps,
        (None, Some(r1)) => {
            new_obs_at - prev.observed_at_epoch_s < window_secs && new_obs_at < r1 && new_used_bps >= prev.used_bps
        }
        (None, None) => new_obs_at - prev.observed_at_epoch_s < window_secs && new_used_bps >= prev.used_bps,
    }
}

fn smooth_bps(previous: Option<u32>, sample: u32) -> u32 {
    let clamped = sample.clamp(MIN_CALIBRATED_BURN_BPS, MAX_CALIBRATED_BURN_BPS);
    match previous {
        Some(old) => {
            ((u64::from(old) * EWMA_PREVIOUS_WEIGHT + u64::from(clamped) * EWMA_SAMPLE_WEIGHT + EWMA_TOTAL_WEIGHT / 2)
                / EWMA_TOTAL_WEIGHT)
                .clamp(u64::from(MIN_CALIBRATED_BURN_BPS), u64::from(MAX_CALIBRATED_BURN_BPS)) as u32
        }
        None => clamped,
    }
}

/// Fold a fresh provider [`DriverQuotaLimit`] reading into durable state,
/// updating calibrated consumption rates from recorded interval work.
///
/// `delta_sample` covers `[prev.observed_at_epoch_s, observed_at_epoch_s]` when
/// `previous` exists; `window_sample` covers `[window_start, observed_at_epoch_s]`
/// when `resets_at_epoch_s` is known.
pub fn update_stored_short_window(
    previous: Option<&StoredShortWindow>,
    limit: &DriverQuotaLimit,
    observed_at_epoch_s: i64,
    delta_sample: IntervalWorkSample,
    window_sample: IntervalWorkSample,
) -> Option<StoredShortWindow> {
    let window_minutes = short_window_minutes(limit)?;
    if let Some(prev) = previous
        && observed_at_epoch_s <= prev.observed_at_epoch_s
    {
        return Some(prev.clone());
    }
    let new_used_bps = percent_to_bps(limit.used_percent);
    let mut burn_bps_per_wh = previous.and_then(|p| p.calibrated_burn_bps_per_wh);
    let mut bps_per_mtok = previous.and_then(|p| p.calibrated_bps_per_million_tokens);

    if let Some(prev) = previous
        && observations_in_same_window(prev, observed_at_epoch_s, new_used_bps, limit.resets_at_epoch_s)
    {
        if new_used_bps == prev.used_bps {
            // Quantized readings must accumulate work until usage actually moves.
            return Some(prev.clone());
        }
        let delta_bps = new_used_bps.saturating_sub(prev.used_bps);
        // Require at least 6 worker-minutes (0.1 worker-hours) to avoid noisy spikes.
        if delta_sample.worker_seconds >= MIN_CALIBRATION_WORKER_SECONDS {
            let wh = delta_sample.worker_seconds as f64 / 3600.0;
            if delta_bps > 0 {
                let sample = ((f64::from(delta_bps)) / wh).round() as u32;
                burn_bps_per_wh = Some(smooth_bps(burn_bps_per_wh, sample));
                if delta_sample.complete_tokens
                    && let Some(tokens) = delta_sample.tokens.filter(|t| *t >= 100_000)
                {
                    let mtok = tokens as f64 / 1_000_000.0;
                    let tok_sample = ((f64::from(delta_bps) / mtok).round() as u32).clamp(1, MAX_CALIBRATED_BURN_BPS);
                    bps_per_mtok = Some(match bps_per_mtok {
                        Some(old) => {
                            ((u64::from(old) * EWMA_PREVIOUS_WEIGHT
                                + u64::from(tok_sample) * EWMA_SAMPLE_WEIGHT
                                + EWMA_TOTAL_WEIGHT / 2)
                                / EWMA_TOTAL_WEIGHT) as u32
                        }
                        None => tok_sample,
                    });
                }
            }
            // Flat percentages can be stale even when the probe timestamp advances.
            // Retain the estimate until positive measured spend can calibrate it.
        }
    } else if burn_bps_per_wh.is_none()
        && new_used_bps > 0
        && window_sample.worker_seconds >= MIN_CALIBRATION_WORKER_SECONDS
    {
        let wh = window_sample.worker_seconds as f64 / 3600.0;
        let sample = ((f64::from(new_used_bps)) / wh).round() as u32;
        burn_bps_per_wh = Some(sample.clamp(MIN_CALIBRATED_BURN_BPS, MAX_CALIBRATED_BURN_BPS));
        if window_sample.complete_tokens
            && let Some(tokens) = window_sample.tokens.filter(|t| *t >= 100_000)
        {
            let mtok = tokens as f64 / 1_000_000.0;
            bps_per_mtok = Some(((f64::from(new_used_bps) / mtok).round() as u32).clamp(1, MAX_CALIBRATED_BURN_BPS));
        }
    }

    Some(
        StoredShortWindow::builder()
            .id(limit.id.clone())
            .label(limit.label.clone())
            .maybe_model_group(limit.model_group.clone())
            .window_minutes(window_minutes)
            .observed_at_epoch_s(observed_at_epoch_s)
            .used_bps(new_used_bps)
            .maybe_resets_at_epoch_s(limit.resets_at_epoch_s)
            .maybe_calibrated_burn_bps_per_wh(burn_bps_per_wh)
            .maybe_calibrated_bps_per_million_tokens(bps_per_mtok)
            .build(),
    )
}

/// Epoch timestamp from which in-window worker-hours should be projected forward.
/// Once `resets_at_epoch_s` has elapsed, only work inside the current rolled-over
/// window cycle counts against the fresh budget.
pub fn projection_anchor_epoch_s(window: &StoredShortWindow, now: i64) -> i64 {
    let window_secs = i64::from(window.window_minutes.max(1)) * 60;
    if let Some(reset) = window.resets_at_epoch_s {
        if now >= reset {
            let cycles = (now - reset) / window_secs;
            return reset + cycles * window_secs;
        }
        return window.observed_at_epoch_s;
    }
    let age = (now - window.observed_at_epoch_s).max(0);
    if age >= window_secs {
        let cycles = age / window_secs;
        window.observed_at_epoch_s + cycles * window_secs
    } else {
        window.observed_at_epoch_s
    }
}

const FAMILY_TOKENS: &[&str] = &[
    "sonnet", "opus", "haiku", "fable", "helium", "neon", "carbon", "hydrogen", "argon", "flash", "sol", "astra",
    "grok",
];
fn model_tokens(label: &str) -> impl Iterator<Item = &str> {
    label
        .split(|c: char| c == '-' || c.is_whitespace() || c == '/' || c == ',')
        .filter(|part| !part.is_empty())
}

fn has_model_token(label: &str, token: &str) -> bool {
    model_tokens(label).any(|part| part == token)
}

fn is_driver_wide_group(group: &str) -> bool {
    matches!(
        group,
        "all models" | "codex" | "codex plan" | "gemini models" | "claude and gpt models"
    )
}

fn group_has_known_family(group: &str) -> bool {
    let group = group.to_ascii_lowercase();
    is_driver_wide_group(&group) || FAMILY_TOKENS.iter().any(|token| has_model_token(&group, token))
}

/// Whether an execution/run model matches a quota window's `model_group`.
///
/// When `model` is `None` (an execution whose model has not yet been resolved at
/// claim time), matches driver-wide groups and the driver's default model family.
pub fn model_matches_group(driver: &str, model: Option<&str>, model_group: Option<&str>) -> bool {
    let Some(group_raw) = model_group.map(str::trim).filter(|g| !g.is_empty()) else {
        return true;
    };
    let group = group_raw.to_ascii_lowercase();
    // Driver-wide umbrella labels used by Claude, Codex, and Antigravity.
    // "Claude and GPT models" is the vendor quota-group name on `agy-3p`
    // (`3p-5h` / `3p-weekly`); it is not a model-family token list.
    if is_driver_wide_group(&group) {
        return match (driver, model) {
            (DRIVER_SLUG_AGY, Some(m)) if group == "gemini models" => {
                let m_low = m.to_ascii_lowercase();
                has_model_token(&m_low, "gemini")
                    || has_model_token(&m_low, "helium")
                    || has_model_token(&m_low, "neon")
                    || has_model_token(&m_low, "carbon")
                    || has_model_token(&m_low, "hydrogen")
            }
            (DRIVER_SLUG_AGY, _) if group == "claude and gpt models" => false,
            (DRIVER_SLUG_AGY_3P, _) if group == "claude and gpt models" => true,
            (DRIVER_SLUG_AGY_3P, _) if group == "gemini models" => false,
            _ => true,
        };
    }

    let group_families: Vec<&str> = FAMILY_TOKENS
        .iter()
        .copied()
        .filter(|tok| has_model_token(&group, tok))
        .collect();

    match model.map(str::trim).filter(|m| !m.is_empty()) {
        Some(m) => {
            let m_low = m.to_ascii_lowercase();
            if !group_families.is_empty() {
                group_families.iter().any(|tok| has_model_token(&m_low, tok))
            } else {
                model_tokens(&group).all(|token| has_model_token(&m_low, token))
            }
        }
        None => {
            if group_families.is_empty() {
                return true;
            }
            let default_family = match driver {
                DRIVER_SLUG_CLAUDE => "opus",
                DRIVER_SLUG_AGY => "helium",
                DRIVER_SLUG_CODEX => "sol",
                DRIVER_SLUG_GROK => "grok",
                _ => return true,
            };
            group_families.contains(&default_family)
                || (driver == DRIVER_SLUG_CLAUDE && group_families.contains(&"sonnet"))
                || (driver == DRIVER_SLUG_AGY
                    && (group_families.contains(&"neon") || group_families.contains(&"hydrogen")))
        }
    }
}

/// Evaluate adaptive concurrency pacing for a single [`StoredShortWindow`].
pub fn evaluate_short_window(
    window: &StoredShortWindow,
    obs: WindowRuntimeObservation,
    now: i64,
) -> DriverModelGroupPacing {
    let window_secs = i64::from(window.window_minutes.max(1)) * 60;
    let (base_used_bps, remaining_secs, effective_reset) = match window.resets_at_epoch_s {
        Some(reset) if now >= reset => {
            let elapsed = (now - reset) % window_secs;
            let rem = window_secs - elapsed;
            (0_u32, rem, Some(now + rem))
        }
        Some(reset) => (window.used_bps, (reset - now).max(1), Some(reset)),
        None => {
            let age = (now - window.observed_at_epoch_s).max(0);
            if age >= window_secs {
                let elapsed = age % window_secs;
                (0_u32, window_secs - elapsed, None)
            } else {
                (window.used_bps, (window_secs - age).max(1), None)
            }
        }
    };

    let (burn_bps_per_wh, rate_source) = match window.calibrated_burn_bps_per_wh {
        Some(direct) => {
            let token_scaled = match (
                window.calibrated_bps_per_million_tokens,
                obs.history.tokens_per_worker_hour,
            ) {
                (Some(bps_per_mtok), Some(tok_per_wh)) if tok_per_wh > 0 => {
                    let scaled = (u128::from(bps_per_mtok) * u128::from(tok_per_wh) / 1_000_000) as u32;
                    Some(scaled.min(direct.saturating_mul(2)).max(MIN_CALIBRATED_BURN_BPS))
                }
                _ => None,
            };
            let effective = token_scaled.map_or(direct, |scaled| direct.max(scaled));
            (
                effective.clamp(MIN_CALIBRATED_BURN_BPS, MAX_CALIBRATED_BURN_BPS),
                DriverPacingRateSource::Measured,
            )
        }
        None => (
            prior_burn_bps_for_window(window.window_minutes),
            DriverPacingRateSource::Prior,
        ),
    };

    let projected_delta_bps =
        u32::try_from((u128::from(burn_bps_per_wh) * u128::from(obs.worker_seconds_since_anchor)) / 3600)
            .unwrap_or(FULL_WINDOW_BPS);
    let estimated_used_bps = base_used_bps.saturating_add(projected_delta_bps).min(FULL_WINDOW_BPS);

    let (remaining_bps, cap, resume_at_epoch_s) = if base_used_bps >= FULL_WINDOW_BPS {
        (0_u32, 0_usize, effective_reset)
    } else {
        let rem_bps = FULL_WINDOW_BPS.saturating_sub(estimated_used_bps);
        let usable_bps = PACING_TARGET_USED_BPS.saturating_sub(estimated_used_bps);
        let available_wh = f64::from(usable_bps) / f64::from(burn_bps_per_wh.max(1));
        let min_horizon = MIN_HORIZON_SECS.min(window_secs).max(60);
        let horizon_hours = (remaining_secs.max(min_horizon) as f64) / 3600.0;
        // Worker lifetime is unbounded: every admitted worker may span the reset.
        // Bound carryover bursts, but permit one budget-reserved worker late
        // in the window even when a full window cannot sustain one worker.
        let sustainable_cap = (f64::from(PACING_TARGET_USED_BPS) * 3600.0
            / (f64::from(burn_bps_per_wh.max(1)) * window_secs as f64))
            .floor() as usize;
        let computed = ((available_wh / horizon_hours).floor().max(0.0) as usize).min(sustainable_cap.max(1));
        let resume_at = if computed == 0 {
            let secs_for_one = (available_wh * 3600.0).floor() as i64;
            effective_reset.map(|reset| {
                if secs_for_one >= min_horizon {
                    (reset - secs_for_one).max(now + 1)
                } else {
                    reset
                }
            })
        } else {
            None
        };
        (rem_bps, computed, resume_at)
    };

    let scope_label = match window.model_group.as_deref() {
        Some(group) if !group.is_empty() => format!("{} ({})", group, format_window_short(window.window_minutes)),
        _ => format!("{} ({})", window.label, format_window_short(window.window_minutes)),
    };
    let rate_tag = match rate_source {
        DriverPacingRateSource::Measured => "measured",
        DriverPacingRateSource::Prior => "prior",
        DriverPacingRateSource::NoShortWindow => "unmeasured",
    };
    let rate_detail = format_history_clause(burn_bps_per_wh, rate_tag, &obs.history);
    let mut reason = if base_used_bps >= FULL_WINDOW_BPS {
        format!(
            "{scope_label} exhausted; resets in {}",
            format_duration_compact(remaining_secs)
        )
    } else if cap == 0 {
        format!(
            "0 workers: {:.1}% of {scope_label} left over {} at {rate_detail} (holding budget)",
            f64::from(remaining_bps) / 100.0,
            format_duration_compact(remaining_secs),
        )
    } else {
        format!(
            "{cap} max ({} active): {:.1}% of {scope_label} left over {} at {rate_detail}",
            obs.active_workers,
            f64::from(remaining_bps) / 100.0,
            format_duration_compact(remaining_secs),
        )
    };

    if let Some(group) = window.model_group.as_deref()
        && !group_has_known_family(group)
    {
        reason.push_str("; unrecognized model group label");
    }

    DriverModelGroupPacing::builder()
        .id(window.id.clone())
        .label(window.label.clone())
        .maybe_model_group(window.model_group.clone())
        .window_minutes(window.window_minutes)
        .remaining_bps(remaining_bps)
        .remaining_secs(remaining_secs)
        .burn_bps_per_worker_hour(burn_bps_per_wh)
        .rate_source(rate_source)
        .active_workers(obs.active_workers)
        .cap(cap)
        .maybe_resets_at_epoch_s(effective_reset)
        .maybe_resume_at_epoch_s(resume_at_epoch_s)
        .reason(reason)
        .build()
}

/// Combine per-window evaluations, driver run-history measurements, and manual
/// override policy into one [`DriverPacingStatus`].
pub fn build_driver_pacing_status(
    driver: &str,
    active_workers: usize,
    override_mode: DriverPacingOverride,
    driver_history: RunHistoryIntensity,
    groups: Vec<DriverModelGroupPacing>,
) -> DriverPacingStatus {
    let history_suffix = format_run_history_only(&driver_history);
    match override_mode {
        DriverPacingOverride::Disabled => {
            let reason = match history_suffix {
                Some(h) => format!("pacing disabled by override ({active_workers} active; {h})"),
                None => format!("pacing disabled by override ({active_workers} active)"),
            };
            let primary = groups.first();
            return DriverPacingStatus::builder()
                .driver(driver)
                .active_workers(active_workers)
                .override_mode(override_mode)
                .rate_source(primary.map_or(DriverPacingRateSource::NoShortWindow, |g| g.rate_source))
                .measured_runs(driver_history.measured_runs)
                .maybe_burn_bps_per_worker_hour(primary.map(|g| g.burn_bps_per_worker_hour))
                .maybe_remaining_bps(primary.map(|g| g.remaining_bps))
                .maybe_remaining_secs(primary.map(|g| g.remaining_secs))
                .maybe_window_minutes(primary.map(|g| g.window_minutes))
                .maybe_resets_at_epoch_s(primary.and_then(|g| g.resets_at_epoch_s))
                .maybe_tokens_per_worker_hour(driver_history.tokens_per_worker_hour)
                .maybe_requests_per_worker_hour_tenths(driver_history.requests_per_worker_hour_tenths)
                .groups(groups)
                .reason(reason)
                .build();
        }
        DriverPacingOverride::Cap { max_workers } => {
            let auto_note = groups
                .iter()
                .min_by_key(|g| g.cap)
                .map(|g| format!("; auto cap would be {}", g.cap))
                .unwrap_or_default();
            let hist_note = history_suffix.map(|h| format!("; {h}")).unwrap_or_default();
            let reason = format!("override cap {max_workers} ({active_workers} active{auto_note}{hist_note})");
            let primary = groups.iter().min_by_key(|g| g.cap);
            return DriverPacingStatus::builder()
                .driver(driver)
                .active_workers(active_workers)
                .cap(max_workers)
                .override_mode(override_mode)
                .rate_source(primary.map_or(DriverPacingRateSource::NoShortWindow, |g| g.rate_source))
                .measured_runs(driver_history.measured_runs)
                .maybe_burn_bps_per_worker_hour(primary.map(|g| g.burn_bps_per_worker_hour))
                .maybe_remaining_bps(primary.map(|g| g.remaining_bps))
                .maybe_remaining_secs(primary.map(|g| g.remaining_secs))
                .maybe_window_minutes(primary.map(|g| g.window_minutes))
                .maybe_resets_at_epoch_s(primary.and_then(|g| g.resets_at_epoch_s))
                .maybe_tokens_per_worker_hour(driver_history.tokens_per_worker_hour)
                .maybe_requests_per_worker_hour_tenths(driver_history.requests_per_worker_hour_tenths)
                .groups(groups)
                .reason(reason)
                .build();
        }
        DriverPacingOverride::Auto => {}
    }

    // Automatic mode: pick the binding (lowest-cap) window that applies to default dispatch,
    // or across all groups if none matches default.
    let binding = groups
        .iter()
        .filter(|g| model_matches_group(driver, None, g.model_group.as_deref()))
        .min_by_key(|g| (g.cap, g.remaining_bps))
        .or_else(|| groups.iter().min_by_key(|g| (g.cap, g.remaining_bps)))
        .cloned();

    let Some(binding) = binding else {
        let reason = match history_suffix {
            Some(h) => format!("uncapped: no short-window quota limit reported ({active_workers} active; {h})"),
            None => format!("uncapped: no short-window quota limit reported ({active_workers} active)"),
        };
        return DriverPacingStatus::builder()
            .driver(driver)
            .active_workers(active_workers)
            .override_mode(override_mode)
            .rate_source(DriverPacingRateSource::NoShortWindow)
            .measured_runs(driver_history.measured_runs)
            .maybe_tokens_per_worker_hour(driver_history.tokens_per_worker_hour)
            .maybe_requests_per_worker_hour_tenths(driver_history.requests_per_worker_hour_tenths)
            .reason(reason)
            .build();
    };

    DriverPacingStatus::builder()
        .driver(driver)
        .active_workers(active_workers)
        .cap(binding.cap)
        .override_mode(override_mode)
        .rate_source(binding.rate_source)
        .measured_runs(driver_history.measured_runs)
        .burn_bps_per_worker_hour(binding.burn_bps_per_worker_hour)
        .remaining_bps(binding.remaining_bps)
        .remaining_secs(binding.remaining_secs)
        .window_minutes(binding.window_minutes)
        .maybe_resets_at_epoch_s(binding.resets_at_epoch_s)
        .maybe_resume_at_epoch_s(binding.resume_at_epoch_s)
        .maybe_tokens_per_worker_hour(driver_history.tokens_per_worker_hour)
        .maybe_requests_per_worker_hour_tenths(driver_history.requests_per_worker_hour_tenths)
        .groups(groups)
        .reason(binding.reason)
        .build()
}

/// Decision when checking whether one more worker of `(driver, model)` fits under `status`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PacingAdmission {
    Allowed,
    /// `cap >= 1` and `other_active >= cap`: wait for a running worker on this driver/group to finish.
    SlotCapped {
        active: usize,
        cap: usize,
        reason: String,
    },
    /// `cap == 0`: wait until `until_epoch_s` (when time left shrinks enough for 1 worker, or reset).
    TimeHeld {
        until_epoch_s: i64,
        reason: String,
    },
}

/// Check whether an execution on `(driver, model)` may launch given `status` and
/// the counts of *other* (`!= execution_id`) active workers.
pub fn check_pacing_admission(
    status: &DriverPacingStatus,
    model: Option<&str>,
    other_driver_active: usize,
    other_group_active: &[(String, usize)],
    fallback_hold_epoch_s: i64,
) -> PacingAdmission {
    match status.override_mode {
        DriverPacingOverride::Disabled => return PacingAdmission::Allowed,
        DriverPacingOverride::Cap { max_workers } => {
            if other_driver_active >= max_workers {
                return PacingAdmission::SlotCapped {
                    active: other_driver_active,
                    cap: max_workers,
                    reason: status.reason.clone(),
                };
            }
            return PacingAdmission::Allowed;
        }
        DriverPacingOverride::Auto => {}
    }

    // Enforce every matching short-window group cap first.
    let matching_groups: Vec<&DriverModelGroupPacing> = status
        .groups
        .iter()
        .filter(|g| model_matches_group(&status.driver, model, g.model_group.as_deref()))
        .collect();

    if matching_groups.is_empty() {
        return PacingAdmission::Allowed;
    }

    for group in matching_groups {
        let active_in_group = other_group_active
            .iter()
            .find(|(id, _)| id == &group.id)
            .map_or(other_driver_active, |(_, count)| *count);
        if group.cap == 0 {
            let until = group
                .resume_at_epoch_s
                .or(group.resets_at_epoch_s)
                .unwrap_or(fallback_hold_epoch_s);
            return PacingAdmission::TimeHeld {
                until_epoch_s: until,
                reason: group.reason.clone(),
            };
        }
        if active_in_group >= group.cap {
            return PacingAdmission::SlotCapped {
                active: active_in_group,
                cap: group.cap,
                reason: group.reason.clone(),
            };
        }
    }

    PacingAdmission::Allowed
}

fn format_window_short(minutes: u32) -> String {
    if minutes.is_multiple_of(60) {
        format!("{}h", minutes / 60)
    } else {
        format!("{minutes}m")
    }
}

pub fn format_duration_compact(secs: i64) -> String {
    let secs = secs.max(0);
    let hours = secs / 3600;
    let mins = (secs % 3600) / 60;
    if hours > 0 && mins > 0 {
        format!("{hours}h{mins:02}m")
    } else if hours > 0 {
        format!("{hours}h")
    } else if mins > 0 {
        format!("{mins}m")
    } else {
        format!("{secs}s")
    }
}

fn format_tokens_compact(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}M tok/worker-h", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{:.0}k tok/worker-h", tokens as f64 / 1_000.0)
    } else {
        format!("{tokens} tok/worker-h")
    }
}

fn format_run_history_only(history: &RunHistoryIntensity) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(tok) = history.tokens_per_worker_hour {
        parts.push(format_tokens_compact(tok));
    }
    if let Some(req_tenths) = history.requests_per_worker_hour_tenths {
        parts.push(format!("{:.1} req/worker-h", req_tenths as f64 / 10.0));
    }
    if parts.is_empty() { None } else { Some(parts.join(", ")) }
}

fn format_history_clause(burn_bps: u32, rate_tag: &str, history: &RunHistoryIntensity) -> String {
    let pct = format!("{:.1}%/worker-h ({rate_tag})", f64::from(burn_bps) / 100.0);
    match format_run_history_only(history) {
        Some(h) => format!("{pct}, {h}"),
        None => pct,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn five_hour_limit(id: &str, group: Option<&str>, used_percent: f64, reset_epoch_s: i64) -> DriverQuotaLimit {
        DriverQuotaLimit::builder()
            .id(id)
            .label("5h")
            .maybe_model_group(group.map(str::to_owned))
            .applies_to_dispatch(true)
            .used_percent(used_percent)
            .window(DriverQuotaWindow::from_minutes(300))
            .resets_at_epoch_s(reset_epoch_s)
            .source("fixture")
            .build()
    }

    #[test]
    fn simulated_five_hour_burst_stays_under_budget_and_cap_rises_on_reset() {
        simulate_burst(0, 40, 1800);
    }

    #[test]
    fn late_burst_of_ninety_minute_workers_preserves_both_windows() {
        simulate_burst(270, 16, 5400);
    }

    #[test]
    fn heavy_burn_recovers_without_override_across_reset() {
        for burn in [2000, 3000] {
            let start = 1_796_000_000;
            let mut window = update_stored_short_window(
                None,
                &five_hour_limit("session", None, 0.0, start + 18000),
                start,
                IntervalWorkSample::default(),
                IntervalWorkSample::default(),
            )
            .unwrap();
            // A finished six-minute worker provides the first positive sample.
            window = update_stored_short_window(
                Some(&window),
                &five_hour_limit("session", None, f64::from(burn) / 1000.0, start + 18000),
                start + 360,
                IntervalWorkSample {
                    worker_seconds: 360,
                    ..Default::default()
                },
                IntervalWorkSample::default(),
            )
            .unwrap();
            assert_eq!(window.calibrated_burn_bps_per_wh, Some(burn));
            for now in [start + 360, start + 18000] {
                let held = evaluate_short_window(&window, WindowRuntimeObservation::default(), now);
                assert_eq!(held.cap, 0);
                let resume = held.resume_at_epoch_s.unwrap();
                assert!(resume > now + 1);
                let admitted = evaluate_short_window(&window, WindowRuntimeObservation::default(), resume);
                assert_eq!(admitted.cap, 1);
                let status = build_driver_pacing_status(
                    DRIVER_SLUG_CODEX,
                    0,
                    DriverPacingOverride::Auto,
                    RunHistoryIntensity::default(),
                    vec![admitted],
                );
                assert_eq!(
                    check_pacing_admission(&status, None, 0, &[], resume),
                    PacingAdmission::Allowed
                );
            }
            simulate_burst_with_burn(0, 16, 5400, f64::from(burn) / 100.0, Some(burn));
        }
    }

    #[test]
    fn integer_readings_accumulate_work_across_flat_probes() {
        let start = 1_796_000_000;
        let mut window = update_stored_short_window(
            None,
            &five_hour_limit("session", None, 0.0, start + 18000),
            start,
            IntervalWorkSample::default(),
            IntervalWorkSample::default(),
        )
        .unwrap();
        // Two workers at 100 bps/worker-hour produce one integer percent per half hour.
        for elapsed in [300, 600, 900, 1200, 1500, 1800] {
            window = update_stored_short_window(
                Some(&window),
                &five_hour_limit("session", None, if elapsed == 1800 { 1.0 } else { 0.0 }, start + 18000),
                start + elapsed,
                IntervalWorkSample {
                    worker_seconds: ((start + elapsed - window.observed_at_epoch_s) * 2) as u64,
                    ..Default::default()
                },
                IntervalWorkSample::default(),
            )
            .unwrap();
            if elapsed < 1800 {
                assert_eq!(window.observed_at_epoch_s, start);
            }
        }
        assert_eq!(window.calibrated_burn_bps_per_wh, Some(100));
    }

    fn simulate_burst(arrival_minute: i64, jobs: usize, job_duration_secs: i64) {
        simulate_burst_with_burn(arrival_minute, jobs, job_duration_secs, 8.15, None);
    }

    fn simulate_burst_with_burn(
        arrival_minute: i64,
        jobs: usize,
        job_duration_secs: i64,
        true_burn_pct_per_wh: f64,
        initial_burn: Option<u32>,
    ) {
        // Simulate the 2026-12-01 incident parameters:
        // - 5h (18_000s) rolling window
        // - True provider burn rate: 8.15% per worker-hour (16 workers would exhaust 100% in 46m)
        // - A burst arrives at the configured minute, with the configured worker duration
        // - Provider quota probes run every 15 minutes (900s)
        let window_secs: i64 = 5 * 3600;
        let step_secs: i64 = 60; // 1-minute discrete event steps across 10 hours (2 full windows)
        let probe_interval_secs: i64 = 15 * 60;

        let t0: i64 = 1_796_000_000;
        let mut window_reset = t0 + window_secs;
        let mut true_used_percent: f64 = 0.0;
        let mut max_used_in_first_window: f64 = 0.0;
        let mut max_used_in_second_window: f64 = 0.0;

        let mut stored = update_stored_short_window(
            None,
            &five_hour_limit("gemini-5h", Some("Gemini Models"), 0.0, window_reset),
            t0,
            IntervalWorkSample::default(),
            IntervalWorkSample::default(),
        )
        .unwrap();

        stored.calibrated_burn_bps_per_wh = initial_burn;

        let mut queued_jobs: usize = 0;
        let mut running_finish_times: Vec<i64> = Vec::new();
        // Track completed + running worker-seconds dynamically by minute.
        let mut work_intervals: Vec<(i64, i64)> = Vec::new();

        let worker_secs_between = |intervals: &[(i64, i64)], a: i64, b: i64| -> u64 {
            intervals
                .iter()
                .map(|(s, e)| ((*e).min(b) - (*s).max(a)).max(0) as u64)
                .sum()
        };

        let mut completed_first_window = 0_usize;

        for step in 0..=(10 * 60) {
            let now = t0 + step * step_secs;
            if step == arrival_minute {
                queued_jobs += jobs;
            }

            // Provider resets the rolling 5-hour window at `window_reset`.
            if now == window_reset {
                true_used_percent = 0.0;
                window_reset += window_secs;
                if completed_first_window == 0 {
                    completed_first_window = jobs - queued_jobs - running_finish_times.len();
                }
            }

            // Reap finished workers at `now`.
            running_finish_times.retain(|&fin| fin > now);

            // Periodic 15-minute provider quota probe.
            if step > 0 && (now - t0) % probe_interval_secs == 0 {
                let delta_ws = worker_secs_between(&work_intervals, stored.observed_at_epoch_s, now);
                let win_ws = worker_secs_between(&work_intervals, window_reset - window_secs, now);
                stored = update_stored_short_window(
                    Some(&stored),
                    &five_hour_limit("gemini-5h", Some("Gemini Models"), true_used_percent, window_reset),
                    now,
                    IntervalWorkSample {
                        worker_seconds: delta_ws,
                        tokens: Some(delta_ws * 1_280), // ~4.6M tok/worker-h
                        complete_tokens: true,
                    },
                    IntervalWorkSample {
                        worker_seconds: win_ws,
                        tokens: Some(win_ws * 1_280),
                        complete_tokens: true,
                    },
                )
                .unwrap();
            }

            // Evaluate pacing cap and admit queued work up to the cap.
            loop {
                if queued_jobs == 0 {
                    break;
                }
                let anchor = projection_anchor_epoch_s(&stored, now);
                let ws_since_anchor = worker_secs_between(&work_intervals, anchor, now);
                let group_eval = evaluate_short_window(
                    &stored,
                    WindowRuntimeObservation {
                        active_workers: running_finish_times.len(),
                        worker_seconds_since_anchor: ws_since_anchor,
                        history: RunHistoryIntensity {
                            worker_seconds: 3600,
                            measured_runs: 4,
                            tokens_per_worker_hour: Some(4_608_000),
                            requests_per_worker_hour_tenths: Some(280),
                        },
                    },
                    now,
                );
                let status = build_driver_pacing_status(
                    DRIVER_SLUG_AGY,
                    running_finish_times.len(),
                    DriverPacingOverride::Auto,
                    RunHistoryIntensity::default(),
                    vec![group_eval.clone()],
                );
                let admission = check_pacing_admission(
                    &status,
                    Some("gemini-4-neon-medium"),
                    running_finish_times.len(),
                    &[(group_eval.id.clone(), running_finish_times.len())],
                    window_reset,
                );
                if admission == PacingAdmission::Allowed {
                    queued_jobs -= 1;
                    running_finish_times.push(now + job_duration_secs);
                } else {
                    break;
                }
            }

            // Advance 1 minute of real consumption from all currently running workers.
            if step < 10 * 60 {
                let active = running_finish_times.len();
                if active > 0 {
                    for _ in 0..active {
                        work_intervals.push((now, now + step_secs));
                    }
                    let wh_this_step = (active as f64) * (step_secs as f64 / 3600.0);
                    true_used_percent += wh_this_step * true_burn_pct_per_wh;
                    if now + step_secs <= t0 + window_secs {
                        max_used_in_first_window = max_used_in_first_window.max(true_used_percent);
                    } else {
                        max_used_in_second_window = max_used_in_second_window.max(true_used_percent);
                    }
                }
            }
        }

        // 1. Across both 5-hour windows, consumption never reaches 100% (no 429 exhaustion, no end-of-window spillover).
        assert!(
            max_used_in_first_window < 100.0,
            "expected first 5h window consumption to stay strictly below 100%, got {max_used_in_first_window:.2}%"
        );
        assert!(
            max_used_in_second_window < 100.0,
            "expected second 5h window consumption to stay strictly below 100%, got {max_used_in_second_window:.2}%"
        );
        if initial_burn.is_some() {
            assert!(max_used_in_first_window > 0.0);
            assert!(max_used_in_second_window > 0.0);
            assert!(queued_jobs < jobs);
        } else if arrival_minute == 0 {
            assert!(
                completed_first_window >= 18,
                "expected steady paced throughput, completed {completed_first_window}"
            );
            assert_eq!(queued_jobs, 0, "all 40 half-hour jobs should start within two windows");
        } else {
            assert!(max_used_in_first_window > 0.0, "late work must start before reset");
            assert!(
                max_used_in_second_window > 40.0,
                "long jobs must make steady progress after reset"
            );
            assert!(queued_jobs < jobs, "some late work must be admitted");
        }

        // 4. Verify directly that a drawn-down / exhausted window's cap rises as the window resets
        // (both immediately at `now >= resets_at_epoch_s` and upon receiving the post-reset reading).
        let reset_at = t0 + window_secs;
        let depleted = update_stored_short_window(
            None,
            &five_hour_limit("gemini-5h", Some("Gemini Models"), 88.0, reset_at),
            reset_at - 3 * 3600,
            IntervalWorkSample::default(),
            IntervalWorkSample::default(),
        )
        .unwrap();
        let before_reset = evaluate_short_window(&depleted, WindowRuntimeObservation::default(), reset_at - 3 * 3600);
        assert_eq!(before_reset.cap, 0, "88% used with 3h left holds at cap 0");
        let mid_recovery = evaluate_short_window(&depleted, WindowRuntimeObservation::default(), reset_at - 1800);
        assert_eq!(mid_recovery.cap, 1, "as reset approaches with 12% left, cap rises to 1");
        let after_reset_rollover = evaluate_short_window(&depleted, WindowRuntimeObservation::default(), reset_at);
        assert!(
            after_reset_rollover.cap > mid_recovery.cap && after_reset_rollover.cap >= 2,
            "expected cap to rise to full-window rate at reset, got {}",
            after_reset_rollover.cap
        );
        let fresh_reading = update_stored_short_window(
            Some(&depleted),
            &five_hour_limit("gemini-5h", Some("Gemini Models"), 0.0, reset_at + window_secs),
            reset_at + 60,
            IntervalWorkSample::default(),
            IntervalWorkSample::default(),
        )
        .unwrap();
        let after_fresh_probe =
            evaluate_short_window(&fresh_reading, WindowRuntimeObservation::default(), reset_at + 60);
        assert_eq!(after_fresh_probe.cap, after_reset_rollover.cap);
    }

    #[test]
    fn model_group_pacing_isolates_independent_groups_on_one_driver() {
        let now = 1_796_000_000;
        let reset = now + 4 * 3600;
        // Sonnet short window at 96% used (cap 0), Opus short window at 10% used (cap >= 2).
        let sonnet_win = update_stored_short_window(
            None,
            &five_hour_limit("sonnet-5h", Some("Sonnet"), 96.0, reset),
            now,
            IntervalWorkSample::default(),
            IntervalWorkSample::default(),
        )
        .unwrap();
        let opus_win = update_stored_short_window(
            None,
            &five_hour_limit("opus-5h", Some("Opus"), 10.0, reset),
            now,
            IntervalWorkSample::default(),
            IntervalWorkSample::default(),
        )
        .unwrap();

        let sonnet_eval = evaluate_short_window(&sonnet_win, WindowRuntimeObservation::default(), now);
        let opus_eval = evaluate_short_window(&opus_win, WindowRuntimeObservation::default(), now);
        assert_eq!(sonnet_eval.cap, 0);
        assert!(opus_eval.cap >= 2);

        let status = build_driver_pacing_status(
            DRIVER_SLUG_CLAUDE,
            0,
            DriverPacingOverride::Auto,
            RunHistoryIntensity::default(),
            vec![sonnet_eval, opus_eval],
        );

        assert!(matches!(
            check_pacing_admission(&status, Some("claude-sonnet-4-6"), 0, &[], reset),
            PacingAdmission::TimeHeld { .. }
        ));
        assert_eq!(
            check_pacing_admission(&status, Some("claude-opus-4-6"), 0, &[], reset),
            PacingAdmission::Allowed
        );
    }

    #[test]
    fn manual_override_raises_or_disables_cap() {
        let now = 1_796_000_000;
        let reset = now + 4 * 3600;
        let win = update_stored_short_window(
            None,
            &five_hour_limit("gemini-5h", Some("Gemini Models"), 85.0, reset),
            now,
            IntervalWorkSample::default(),
            IntervalWorkSample::default(),
        )
        .unwrap();
        let eval = evaluate_short_window(&win, WindowRuntimeObservation::default(), now);
        assert_eq!(eval.cap, 0, "85% used with 4h left holds automatically");

        let raised = build_driver_pacing_status(
            DRIVER_SLUG_AGY,
            3,
            DriverPacingOverride::Cap { max_workers: 5 },
            RunHistoryIntensity::default(),
            vec![eval.clone()],
        );
        assert_eq!(raised.cap, Some(5));
        assert!(raised.reason.contains("override cap 5"));
        assert_eq!(
            check_pacing_admission(
                &raised,
                Some("gemini-4-neon-medium"),
                3,
                &[("gemini-5h".into(), 3)],
                reset
            ),
            PacingAdmission::Allowed
        );
        assert!(matches!(
            check_pacing_admission(
                &raised,
                Some("gemini-4-neon-medium"),
                5,
                &[("gemini-5h".into(), 5)],
                reset
            ),
            PacingAdmission::SlotCapped { cap: 5, .. }
        ));

        let disabled = build_driver_pacing_status(
            DRIVER_SLUG_AGY,
            12,
            DriverPacingOverride::Disabled,
            RunHistoryIntensity::default(),
            vec![eval],
        );
        assert_eq!(disabled.cap, None);
        assert_eq!(
            check_pacing_admission(
                &disabled,
                Some("gemini-4-neon-medium"),
                12,
                &[("gemini-5h".into(), 12)],
                reset
            ),
            PacingAdmission::Allowed
        );
    }

    #[test]
    fn model_groups_match_whole_family_tokens_and_surface_unknown_labels() {
        assert!(model_matches_group(
            DRIVER_SLUG_AGY,
            Some("gemini-3.1-pro-high"),
            Some("gemini-pro")
        ));
        assert!(model_matches_group(
            DRIVER_SLUG_AGY,
            Some("claude-sonnet-4-6"),
            Some("Claude")
        ));
        assert!(!model_matches_group(DRIVER_SLUG_CODEX, Some("console-1"), Some("sol")));
        assert!(!model_matches_group(
            DRIVER_SLUG_CODEX,
            Some("gpt-sol-1"),
            Some("console")
        ));
        assert!(model_matches_group(
            DRIVER_SLUG_CODEX,
            Some("gpt-6-sol"),
            Some("Sol / Astra")
        ));
        // Antigravity's real `3p-*` provider label, not a family-token list.
        const CLAUDE_AND_GPT: &str = "Claude and GPT models";
        assert!(model_matches_group(
            DRIVER_SLUG_AGY_3P,
            Some("claude-sonnet-5-5-medium"),
            Some(CLAUDE_AND_GPT)
        ));
        assert!(model_matches_group(
            DRIVER_SLUG_AGY_3P,
            Some("claude-opus-5-5-high"),
            Some(CLAUDE_AND_GPT)
        ));
        assert!(model_matches_group(DRIVER_SLUG_AGY_3P, None, Some(CLAUDE_AND_GPT)));
        assert!(!model_matches_group(
            DRIVER_SLUG_AGY,
            Some("gemini-4-neon-medium"),
            Some(CLAUDE_AND_GPT)
        ));
        assert!(!model_matches_group(
            DRIVER_SLUG_AGY,
            Some("gemini-helium-high"),
            Some(CLAUDE_AND_GPT)
        ));
        assert!(model_matches_group(
            DRIVER_SLUG_AGY,
            Some("gemini-helium-high"),
            Some("Gemini Models")
        ));
        assert!(model_matches_group(
            DRIVER_SLUG_AGY,
            Some("gemini-helium-high"),
            Some("Helium")
        ));
        assert!(model_matches_group(DRIVER_SLUG_AGY, None, Some("Helium")));
        assert!(model_matches_group(DRIVER_SLUG_AGY, None, Some("Neon")));
        assert!(model_matches_group(DRIVER_SLUG_AGY, None, Some("Hydrogen")));
        assert!(!model_matches_group(
            DRIVER_SLUG_AGY,
            Some("gemini-helium-high"),
            Some("Carbon")
        ));
        assert!(!model_matches_group(
            DRIVER_SLUG_AGY_3P,
            Some("claude-sonnet-5-5-medium"),
            Some("Gemini Models")
        ));
        let claude_gpt_window = update_stored_short_window(
            None,
            &five_hour_limit("3p-5h", Some(CLAUDE_AND_GPT), 0.0, 18000),
            0,
            IntervalWorkSample::default(),
            IntervalWorkSample::default(),
        )
        .unwrap();
        let claude_gpt_eval = evaluate_short_window(&claude_gpt_window, WindowRuntimeObservation::default(), 0);
        assert!(!claude_gpt_eval.reason.contains("unrecognized model group label"));
        let agy_3p_status = build_driver_pacing_status(
            DRIVER_SLUG_AGY_3P,
            1,
            DriverPacingOverride::Auto,
            RunHistoryIntensity::default(),
            vec![
                DriverModelGroupPacing::builder()
                    .id("3p-5h")
                    .label("Five Hour Limit Remaining")
                    .model_group(CLAUDE_AND_GPT)
                    .window_minutes(300)
                    .remaining_bps(0)
                    .remaining_secs(1800)
                    .burn_bps_per_worker_hour(815)
                    .rate_source(DriverPacingRateSource::Prior)
                    .active_workers(1)
                    .cap(0)
                    .reason("held")
                    .build(),
            ],
        );
        assert!(matches!(
            check_pacing_admission(
                &agy_3p_status,
                Some("claude-sonnet-5-5-medium"),
                1,
                &[("3p-5h".into(), 1)],
                1800
            ),
            PacingAdmission::TimeHeld { .. }
        ));
        let window = update_stored_short_window(
            None,
            &five_hour_limit("future", Some("Future Family"), 0.0, 18000),
            0,
            IntervalWorkSample::default(),
            IntervalWorkSample::default(),
        )
        .unwrap();
        let evaluated = evaluate_short_window(&window, WindowRuntimeObservation::default(), 0);
        assert!(evaluated.reason.contains("unrecognized model group label"));
    }

    #[test]
    fn flat_readings_retain_burn_estimate() {
        let t0 = 1_796_000_000;
        let reset = t0 + 5 * 3600;
        let initial = update_stored_short_window(
            None,
            &five_hour_limit("session", None, 2.0, reset),
            t0,
            IntervalWorkSample::default(),
            IntervalWorkSample::default(),
        )
        .unwrap();
        let before = evaluate_short_window(&initial, WindowRuntimeObservation::default(), t0);
        assert_eq!(before.cap, 2);
        assert_eq!(before.rate_source, DriverPacingRateSource::Prior);

        // Flat readings cannot distinguish low consumption from a stale provider value.
        let updated = update_stored_short_window(
            Some(&initial),
            &five_hour_limit("session", None, 2.0, reset),
            t0 + 1800,
            IntervalWorkSample {
                worker_seconds: 7200,
                tokens: Some(9_000_000),
                complete_tokens: true,
            },
            IntervalWorkSample {
                worker_seconds: 7200,
                tokens: Some(9_000_000),
                complete_tokens: true,
            },
        )
        .unwrap();
        let repeated = update_stored_short_window(
            Some(&initial),
            &five_hour_limit("session", None, 2.0, reset),
            t0,
            IntervalWorkSample {
                worker_seconds: 7200,
                ..Default::default()
            },
            IntervalWorkSample::default(),
        )
        .unwrap();
        assert_eq!(repeated.calibrated_burn_bps_per_wh, None);
        let after = evaluate_short_window(&updated, WindowRuntimeObservation::default(), t0 + 1800);
        assert_eq!(after.rate_source, DriverPacingRateSource::Prior);
        assert!(
            after.cap == before.cap,
            "expected a flat reading to preserve the prior cap, got {}",
            after.cap
        );
    }
}
