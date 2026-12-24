//! `bossctl dispatch bedrock-concurrency`: read or set the largest number of
//! concurrent Bedrock workers, beside the live limit the engine enforces.

use anyhow::{Context, Result};
use boss_protocol::{BedrockConcurrencyLimit, BedrockMaxWorkersSetting, FrontendRequest};

use super::traffic_split;

const STEP_RULE: &str = "The current limit starts at 1 and steps up toward the maximum only after 30 active minutes at the limit \
     with at least 100 admitted requests and under 5% throttled; a throttling storm or terminal 429 steps it down.";

/// `live` is absent while the Bedrock cap is off and nothing is enforced.
fn render(setting: &BedrockMaxWorkersSetting, live: Option<&BedrockConcurrencyLimit>, json: bool) -> Result<String> {
    if json {
        let mut result = serde_json::to_value(setting)?;
        if let Some(live) = live {
            result["limit"] = live.limit.into();
            result["occupancy"] = live.occupancy.into();
            result["adaptive_enabled"] = live.adaptive_enabled.into();
            for (key, value) in [
                ("probe_active_secs", live.probe_active_secs),
                ("probe_admitted_requests", live.probe_admitted_requests),
                ("probe_throttled_attempts", live.probe_throttled_attempts),
            ] {
                if let Some(value) = value {
                    result[key] = value.into();
                }
            }
            if let Some(epoch) = live.last_signal_epoch_s {
                result["last_signal_epoch_s"] = epoch.into();
            }
            if let Some(signal) = &live.last_signal {
                result["last_signal"] = signal.as_str().into();
            }
        }
        return Ok(serde_json::to_string(&result)?);
    }
    let mut lines = vec![format!(
        "Bedrock maximum workers: {} (settable 1-{})",
        setting.max_workers, setting.upper_bound
    )];
    let Some(live) = live else {
        lines
            .push("The Bedrock concurrency cap is off: no maximum is enforced until it is turned on again.".to_owned());
        return Ok(lines.join("\n"));
    };
    lines.push(format!("Active: {}; current limit: {}", live.occupancy, live.limit));
    if !live.adaptive_enabled {
        lines.push("Adaptive concurrency is off: the current limit is pinned at 1.".to_owned());
    } else if live.limit < setting.max_workers {
        lines.push(STEP_RULE.to_owned());
    }
    if live.occupancy > live.limit {
        lines.push("Workers above the limit keep running; new Bedrock admissions are held.".to_owned());
    }
    match &live.last_signal {
        Some(signal) => {
            let at = live
                .last_signal_epoch_s
                .map(|epoch| format!(" at {}", boss_engine_utils::iso8601::format_epoch_iso8601(epoch)))
                .unwrap_or_default();
            lines.push(format!("Last throttle signal{at}: {signal}"));
        }
        None => lines.push("Last throttle signal: none".to_owned()),
    }
    Ok(lines.join("\n"))
}

pub(crate) async fn run(socket_path: &Option<String>, json: bool, set: Option<u32>) -> Result<()> {
    // The engine owns the bounds, so an out-of-range value is sent and refused there.
    let request = match set {
        Some(max_workers) => FrontendRequest::SetBedrockMaxWorkers { max_workers },
        None => FrontendRequest::GetDriverTrafficSplit,
    };
    let view = traffic_split::request(socket_path, request).await?;
    let setting = view
        .routing
        .bedrock_max_workers
        .context("the running engine does not report a Bedrock maximum; update the engine")?;
    println!("{}", render(&setting, view.routing.bedrock_concurrency.as_ref(), json)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SETTING: BedrockMaxWorkersSetting = BedrockMaxWorkersSetting {
        max_workers: 2,
        upper_bound: 8,
        cap_enabled: true,
    };

    fn live(limit: u32, occupancy: u32, adaptive_enabled: bool) -> BedrockConcurrencyLimit {
        BedrockConcurrencyLimit::builder()
            .limit(limit)
            .max_limit(2)
            .occupancy(occupancy)
            .adaptive_enabled(adaptive_enabled)
            .build()
    }

    #[test]
    fn json_reports_the_step_up_window() {
        let mut live = live(1, 0, true);
        live.probe_active_secs = Some(1_830);
        live.probe_admitted_requests = Some(0);
        live.probe_throttled_attempts = Some(3);
        let json: serde_json::Value = serde_json::from_str(&render(&SETTING, Some(&live), true).unwrap()).unwrap();
        assert_eq!(json["probe_active_secs"], 1_830);
        assert_eq!(json["probe_admitted_requests"], 0);
        assert_eq!(json["probe_throttled_attempts"], 3);
    }

    #[test]
    fn explains_a_current_limit_below_the_maximum() {
        let text = render(&SETTING, Some(&live(1, 2, true)), false).unwrap();
        assert!(text.contains("maximum workers: 2 (settable 1-8)"), "{text}");
        assert!(text.contains("Active: 2; current limit: 1"), "{text}");
        assert!(text.contains(STEP_RULE), "{text}");
        assert!(text.contains("keep running"), "{text}");
        let json: serde_json::Value =
            serde_json::from_str(&render(&SETTING, Some(&live(1, 2, true)), true).unwrap()).unwrap();
        assert_eq!(json["max_workers"], 2);
        assert_eq!(json["upper_bound"], 8);
        assert_eq!(json["limit"], 1);
        assert_eq!(json["occupancy"], 2);
        assert!(json.get("last_signal").is_none(), "{json}");
    }

    #[test]
    fn names_each_kill_switch_that_overrides_the_maximum() {
        let pinned = render(&SETTING, Some(&live(1, 0, false)), false).unwrap();
        assert!(pinned.contains("pinned at 1"), "{pinned}");
        assert!(!pinned.contains(STEP_RULE), "{pinned}");

        let uncapped = BedrockMaxWorkersSetting {
            cap_enabled: false,
            ..SETTING
        };
        let text = render(&uncapped, None, false).unwrap();
        assert!(text.contains("cap is off"), "{text}");
        let json: serde_json::Value = serde_json::from_str(&render(&uncapped, None, true).unwrap()).unwrap();
        assert_eq!(json["cap_enabled"], false);
        assert!(json.get("limit").is_none(), "{json}");
    }
}
