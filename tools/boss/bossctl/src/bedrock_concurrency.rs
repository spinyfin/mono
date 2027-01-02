//! `bossctl dispatch bedrock-concurrency`: read or set the largest number of
//! concurrent Bedrock workers, beside the live limit the engine enforces.

use anyhow::{Context, Result};
use boss_protocol::{BedrockConcurrencyLimit, BedrockMaxWorkersSetting, rpc};
use boss_protocol_client_convert::driver_traffic_response_from_proto;
use boss_protocol_client_operator::v1 as proto;
use boss_protocol_client_operator::v1::settings_service_client::SettingsServiceClient;

use super::traffic_split;
use crate::api_client::{ApiClient, PermissionHint, request};

const GET_PATH: &str = "/boss.client.v1.SettingsService/GetDriverTraffic";
const SET_PATH: &str = "/boss.client.v1.SettingsService/SetBedrockMaxWorkers";

fn step_rule(live: &BedrockConcurrencyLimit) -> String {
    let requirements = match (
        live.step_up_min_active_secs,
        live.step_up_min_admitted_requests,
        live.step_up_max_throttled_bps,
    ) {
        (Some(secs), Some(requests), Some(bps)) => {
            let minutes = secs.div_ceil(60);
            let minute_label = if minutes == 1 { "minute" } else { "minutes" };
            let request_label = if requests == 1 { "request" } else { "requests" };
            let pct = f64::from(bps) / 100.0;
            format!(
                "after {minutes} active {minute_label} at the limit with at least {requests} admitted {request_label} and under {pct}% throttled"
            )
        }
        _ => "after sustained active use at the limit with a low throttled share".to_owned(),
    };
    format!(
        "The current limit starts at 1 and steps up toward the maximum only {requirements}; a throttling storm or terminal 429 steps it down."
    )
}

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
        lines.push(step_rule(live));
        if let Some(progress) = &live.progress_line {
            lines.push(progress.clone());
        }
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
    match try_api(socket_path, json, set).await? {
        Some(()) => Ok(()),
        None => run_legacy(socket_path, json, set).await,
    }
}

async fn try_api(socket_path: &Option<String>, json: bool, set: Option<u32>) -> Result<Option<()>> {
    let api = ApiClient::connect(socket_path, PermissionHint::CoordinatorAllowed).await?;
    let client = SettingsServiceClient::new(api.channel());
    let reply = match set {
        Some(max_workers) => {
            api.try_operator_call(SET_PATH, || {
                let mut client = client.clone();
                async move {
                    client
                        .set_bedrock_max_workers(request(proto::SetBedrockMaxWorkersRequest { max_workers }))
                        .await
                }
            })
            .await?
        }
        None => {
            api.try_operator_call(GET_PATH, || {
                let mut client = client.clone();
                async move {
                    client
                        .get_driver_traffic(request(proto::GetDriverTrafficRequest {}))
                        .await
                }
            })
            .await?
        }
    };
    let Some(reply) = reply else {
        return Ok(None);
    };
    let (_split, routing, _levels) = driver_traffic_response_from_proto(reply.into_inner())?;
    let setting = routing
        .bedrock_max_workers
        .context("the running engine does not report a Bedrock maximum; update the engine")?;
    println!("{}", render(&setting, routing.bedrock_concurrency.as_ref(), json)?);
    Ok(Some(()))
}

async fn run_legacy(socket_path: &Option<String>, json: bool, set: Option<u32>) -> Result<()> {
    // The engine owns the bounds, so an out-of-range value is sent and refused there.
    let view = match set {
        Some(max_workers) => traffic_split::request(socket_path, rpc::SetBedrockMaxWorkers { max_workers }).await?,
        None => traffic_split::request(socket_path, rpc::GetDriverTrafficSplit).await?,
    };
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
        let mut cap = live(1, 2, true);
        cap.step_up_min_active_secs = Some(1800);
        cap.step_up_min_admitted_requests = Some(100);
        cap.step_up_max_throttled_bps = Some(1500);
        let text = render(&SETTING, Some(&cap), false).unwrap();
        assert!(text.contains("maximum workers: 2 (settable 1-8)"), "{text}");
        assert!(text.contains("Active: 2; current limit: 1"), "{text}");
        assert!(text.contains(&step_rule(&cap)), "{text}");
        assert!(text.contains("under 15% throttled"), "{text}");
        assert!(text.contains("keep running"), "{text}");
        let json: serde_json::Value = serde_json::from_str(&render(&SETTING, Some(&cap), true).unwrap()).unwrap();
        assert_eq!(json["max_workers"], 2);
        assert_eq!(json["upper_bound"], 8);
        assert_eq!(json["limit"], 1);
        assert_eq!(json["occupancy"], 2);
        assert!(json.get("last_signal").is_none(), "{json}");
    }

    #[test]
    fn plain_text_renders_engine_worded_progress_until_limit_reaches_maximum() {
        let mut cap = live(1, 1, true);
        cap.progress_line = Some(
            "Next increase, to 2: 22 more active minutes and 63 more requests. Throttled so far: 7.5% (must stay under 15%)."
                .into(),
        );
        let text = render(&SETTING, Some(&cap), false).unwrap();
        assert!(
            text.contains(
                "Next increase, to 2: 22 more active minutes and 63 more requests. Throttled so far: 7.5% (must stay under 15%)."
            ),
            "{text}"
        );

        let mut at_max = cap;
        at_max.limit = 2;
        let max_text = render(&SETTING, Some(&at_max), false).unwrap();
        assert!(!max_text.contains("Next increase"), "{max_text}");
    }

    #[test]
    fn uses_configured_threshold_or_falls_back_for_older_engines() {
        let mut custom = live(1, 0, true);
        custom.step_up_min_active_secs = Some(600);
        custom.step_up_min_admitted_requests = Some(50);
        custom.step_up_max_throttled_bps = Some(850);
        let text = render(&SETTING, Some(&custom), false).unwrap();
        assert!(text.contains("10 active minutes"), "{text}");
        assert!(text.contains("50 admitted requests"), "{text}");
        assert!(text.contains("under 8.5% throttled"), "{text}");

        let older = render(&SETTING, Some(&live(1, 0, true)), false).unwrap();
        assert!(older.contains("sustained active use at the limit"), "{older}");
        assert!(!older.contains('%'), "{older}");
    }

    #[test]
    fn names_each_kill_switch_that_overrides_the_maximum() {
        let pinned = render(&SETTING, Some(&live(1, 0, false)), false).unwrap();
        assert!(pinned.contains("pinned at 1"), "{pinned}");
        assert!(!pinned.contains("steps up toward the maximum"), "{pinned}");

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
