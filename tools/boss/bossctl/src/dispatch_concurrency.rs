//! `bossctl dispatch concurrency`: read or set the interactive-pool
//! concurrency cap.

use anyhow::{Result, anyhow};
use boss_protocol::rpc::{self, replies::DispatchConcurrencyResult};
use boss_protocol_client_convert::dispatch_concurrency_from_proto;
use boss_protocol_client_operator::v1 as proto;

use super::api_client::{ApiClient, PermissionHint, operator_rpc_error, request, take_operator_outcome};
use super::connect;

const SET_DISPATCH_CONCURRENCY_PATH: &str = "/boss.client.v1.SettingsService/SetDispatchConcurrency";

/// Current interactive-pool concurrency cap as returned by
/// [`FrontendRequest::SetDispatchConcurrency`] / [`FrontendRequest::GetDispatchConcurrency`].
struct DispatchConcurrencyState {
    limit: usize,
    max: usize,
    clamped_from: Option<usize>,
}

async fn get_dispatch_concurrency_raw(socket_path: &Option<String>) -> Result<DispatchConcurrencyState> {
    let mut client = connect(socket_path).await?;
    let DispatchConcurrencyResult {
        limit,
        max,
        clamped_from,
    } = super::typed_rpc_reply(
        client.call(rpc::GetDispatchConcurrency).await,
        "sending GetDispatchConcurrency",
        "GetDispatchConcurrency",
    )?;
    Ok(DispatchConcurrencyState {
        limit,
        max,
        clamped_from,
    })
}

async fn set_dispatch_concurrency_raw(socket_path: &Option<String>, limit: usize) -> Result<DispatchConcurrencyState> {
    let mut client = connect(socket_path).await?;
    let DispatchConcurrencyResult {
        limit,
        max,
        clamped_from,
    } = super::typed_rpc_reply(
        client.call(rpc::SetDispatchConcurrency { limit }).await,
        "sending SetDispatchConcurrency",
        "SetDispatchConcurrency",
    )?;
    Ok(DispatchConcurrencyState {
        limit,
        max,
        clamped_from,
    })
}

fn concurrency_state(reply: DispatchConcurrencyResult) -> DispatchConcurrencyState {
    DispatchConcurrencyState {
        limit: reply.limit,
        max: reply.max,
        clamped_from: reply.clamped_from,
    }
}

async fn dispatch_concurrency_via_api(
    socket_path: &Option<String>,
    set: Option<usize>,
) -> Result<Option<DispatchConcurrencyState>> {
    let op = if set.is_some() {
        "SetDispatchConcurrency"
    } else {
        "GetDispatchConcurrency"
    };
    let api = ApiClient::connect(socket_path, PermissionHint::CoordinatorAllowed).await?;
    let client = api.settings_client();
    let body = proto::SetDispatchConcurrencyRequest {
        limit: set.map(|limit| limit as u64),
    };
    take_operator_outcome(
        SET_DISPATCH_CONCURRENCY_PATH,
        api.call_outcome_with_status(SET_DISPATCH_CONCURRENCY_PATH, || {
            let mut client = client.clone();
            async move {
                client
                    .set_dispatch_concurrency(request(body))
                    .await
                    .map(|reply| reply.into_inner())
            }
        })
        .await,
        |status| operator_rpc_error(op, &api, SET_DISPATCH_CONCURRENCY_PATH, status),
    )?
    .map(|response| {
        dispatch_concurrency_from_proto(response)
            .map(concurrency_state)
            .map_err(|error| anyhow!("engine rejected {op}: {error}"))
    })
    .transpose()
}

fn print_dispatch_concurrency(json: bool, state: &DispatchConcurrencyState) {
    if json {
        println!(
            "{}",
            serde_json::json!({
                "limit": state.limit,
                "max": state.max,
                "clamped_from": state.clamped_from,
            })
        );
    } else {
        println!(
            "interactive concurrency cap: {} (worker-pool ceiling: {})",
            state.limit, state.max
        );
        if let Some(requested) = state.clamped_from {
            println!(
                "  requested {requested} exceeded the ceiling — clamped to {}",
                state.limit
            );
        }
    }
}

pub(crate) async fn dispatch_concurrency(socket_path: &Option<String>, json: bool, set: Option<usize>) -> Result<()> {
    let state = match dispatch_concurrency_via_api(socket_path, set).await? {
        Some(state) => state,
        None => match set {
            Some(limit) => set_dispatch_concurrency_raw(socket_path, limit).await?,
            None => get_dispatch_concurrency_raw(socket_path).await?,
        },
    };
    print_dispatch_concurrency(json, &state);
    Ok(())
}
