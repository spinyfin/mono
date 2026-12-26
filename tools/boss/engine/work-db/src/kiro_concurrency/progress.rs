//! The sentence every surface shows for step-up progress. Rendered here, beside
//! the limiter, so it cannot disagree with the rule the limiter applies.

use boss_protocol::BedrockConcurrencyLimit;

use super::bedrock_throttled_rate_qualifies;

/// `None` when there is no next step to earn, or a counter is missing.
/// `telemetry_enabled` off means nothing feeds the window.
pub(super) fn progress_line(cap: &BedrockConcurrencyLimit, telemetry_enabled: bool) -> Option<String> {
    if !cap.adaptive_enabled || cap.limit >= cap.max_limit {
        return None;
    }
    if !telemetry_enabled {
        return Some(
            "Progress toward the next increase is paused: Bedrock throttle telemetry \
             (bedrock_throttle_telemetry) is off."
                .to_owned(),
        );
    }
    let admitted = cap.probe_admitted_requests?;
    let throttled = cap.probe_throttled_attempts?;
    let seconds = cap.step_up_min_active_secs?.saturating_sub(cap.probe_active_secs?);
    let requests = cap.step_up_min_admitted_requests?.saturating_sub(admitted);
    let threshold = cap.step_up_max_throttled_bps?;
    let next = cap.next_limit?;

    let minutes = seconds.div_ceil(60);
    let time = format!(
        "{minutes} more active {}",
        if minutes == 1 { "minute" } else { "minutes" }
    );
    let count = format!("{requests} more {}", if requests == 1 { "request" } else { "requests" });
    let remaining = match (seconds > 0, requests > 0) {
        (true, true) => format!("{time} and {count}"),
        (true, false) => format!("{time}; request requirement met"),
        (false, true) => format!("{count}; active time requirement met"),
        (false, false) => "time and request requirements met".to_owned(),
    };
    let total = admitted.saturating_add(throttled);
    let restarts = total > 0 && !bedrock_throttled_rate_qualifies(admitted, throttled, threshold);
    let outcome = if restarts {
        format!(
            "Window progress: {remaining}. At this throttled share, the completed window will restart instead of \
             raising the limit."
        )
    } else {
        format!("Next increase, to {next}: {remaining}.")
    };
    let share = if total == 0 {
        0.0
    } else {
        throttled as f64 * 100.0 / total as f64
    };
    Some(format!(
        "{outcome} Throttled so far: {}% (must stay under {}%). Minutes and requests count only while the \
         limit's worth of Bedrock workers are mid-turn.",
        percent(share),
        percent(f64::from(threshold) / 100.0),
    ))
}

/// Up to two decimals, with trailing zeros dropped.
fn percent(value: f64) -> String {
    let fixed = format!("{value:.2}");
    fixed.trim_end_matches('0').trim_end_matches('.').to_owned()
}
