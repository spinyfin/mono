//! `bossctl dispatch openrouter-concurrency`: read or set the largest number of
//! concurrent OpenRouter workers.

use anyhow::{Context, Result};
use boss_protocol::{OpenRouterMaxWorkersSetting, rpc};
use boss_protocol_client_convert::driver_traffic_response_from_proto;
use boss_protocol_client_operator::v1 as proto;
use boss_protocol_client_operator::v1::settings_service_client::SettingsServiceClient;

use super::traffic_split;
use crate::api_client::{ApiClient, PermissionHint, request};

const GET_PATH: &str = "/boss.client.v1.SettingsService/GetDriverTraffic";
const SET_PATH: &str = "/boss.client.v1.SettingsService/SetOpenRouterMaxWorkers";

pub(crate) fn maximum_line(setting: &OpenRouterMaxWorkersSetting) -> String {
    format!(
        "OpenRouter maximum workers: {} (settable 1-{})",
        setting.max_workers, setting.upper_bound
    )
}

fn render(setting: &OpenRouterMaxWorkersSetting, json: bool) -> Result<String> {
    if json {
        return Ok(serde_json::to_string(setting)?);
    }
    Ok(format!(
        "{}\nUnpinned work over the maximum overflows onto remaining eligible drivers; pinned work waits. Lowering it stops no running worker.",
        maximum_line(setting)
    ))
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
    // The engine owns the bounds, so an out-of-range value is sent and refused there.
    let reply = match set {
        Some(max_workers) => {
            api.try_operator_call(SET_PATH, || {
                let mut client = client.clone();
                async move {
                    client
                        .set_open_router_max_workers(request(proto::SetOpenRouterMaxWorkersRequest { max_workers }))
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
        .openrouter_max_workers
        .context("the running engine does not report an OpenRouter maximum; update the engine")?;
    println!("{}", render(&setting, json)?);
    Ok(Some(()))
}

async fn run_legacy(socket_path: &Option<String>, json: bool, set: Option<u32>) -> Result<()> {
    // The engine owns the bounds, so an out-of-range value is sent and refused there.
    let view = match set {
        Some(max_workers) => traffic_split::request(socket_path, rpc::SetOpenRouterMaxWorkers { max_workers }).await?,
        None => traffic_split::request(socket_path, rpc::GetDriverTrafficSplit).await?,
    };
    let setting = view
        .routing
        .openrouter_max_workers
        .context("the running engine does not report an OpenRouter maximum; update the engine")?;
    println!("{}", render(&setting, json)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_the_maximum_and_its_bounds() {
        let setting = OpenRouterMaxWorkersSetting {
            max_workers: 3,
            upper_bound: 8,
        };
        let text = render(&setting, false).unwrap();
        assert!(text.contains("maximum workers: 3 (settable 1-8)"), "{text}");
        let json: serde_json::Value = serde_json::from_str(&render(&setting, true).unwrap()).unwrap();
        assert_eq!(json["max_workers"], 3);
        assert_eq!(json["upper_bound"], 8);
    }
}
