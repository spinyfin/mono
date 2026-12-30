//! Typed metrics client. Only an explicit disabled-by-flag response selects
//! the command's previous implementation.

use crate::api_client::{ApiCallOutcome, ApiClient, PermissionHint, request};
use anyhow::{Result, bail};
use boss_engine::host_load::HostSample;
use boss_protocol::MetricLiveEntry;
use boss_protocol_client_convert::{host_sample_from_proto, metric_entry_from_proto};
use boss_protocol_client_operator::v1::{self as proto, settings_service_client::SettingsServiceClient};
use std::path::Path;

pub(crate) struct GithubUsageReply {
    pub since_epoch_ms: i64,
    pub observed_span_ms: i64,
    pub buckets: Vec<GithubUsageBucket>,
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
pub(crate) struct GithubUsageBucket {
    pub caller: String,
    pub api: String,
    pub calls: i64,
    pub points: i64,
    pub calls_without_reading: i64,
    pub errors: i64,
    pub rate_limited: i64,
}

pub(crate) struct HostLoadReply {
    pub current: Option<HostSample>,
    pub samples: Vec<HostSample>,
}

fn require_client_api_disabled(flag: &str, message: String) -> Result<()> {
    if flag == "client_operator_api" {
        Ok(())
    } else {
        bail!("{message}")
    }
}

pub(crate) async fn list_metrics(
    socket: &Option<String>,
    state_root: Option<&Path>,
    prefix: Option<String>,
    live: bool,
) -> Result<Option<Vec<MetricLiveEntry>>> {
    let api = if live {
        ApiClient::connect(socket, PermissionHint::CoordinatorAllowed).await?
    } else {
        ApiClient::connect_for_state(socket, state_root, PermissionHint::CoordinatorAllowed).await?
    };
    let client = SettingsServiceClient::new(api.channel());
    match api
        .call_domain_outcome("/boss.client.v1.SettingsService/ListMetrics", || {
            let mut client = client.clone();
            let body = proto::ListMetricsRequest {
                prefix: prefix.clone(),
                live,
            };
            async move { client.list_metrics(request(body)).await }
        })
        .await?
    {
        ApiCallOutcome::Ok(response) => Ok(Some(
            response
                .into_inner()
                .entries
                .into_iter()
                .map(metric_entry_from_proto)
                .collect(),
        )),
        ApiCallOutcome::DisabledByFlag { flag, message } => {
            require_client_api_disabled(&flag, message)?;
            Ok(None)
        }
    }
}

pub(crate) async fn reset_metrics(
    socket: &Option<String>,
    name: Option<String>,
) -> Result<Option<(Option<String>, u64, u64)>> {
    let api = ApiClient::connect(socket, PermissionHint::CoordinatorAllowed).await?;
    let client = SettingsServiceClient::new(api.channel());
    match api
        .call_domain_outcome("/boss.client.v1.SettingsService/ResetMetrics", || {
            let mut client = client.clone();
            let body = proto::ResetMetricsRequest { name: name.clone() };
            async move { client.reset_metrics(request(body)).await }
        })
        .await?
    {
        ApiCallOutcome::Ok(response) => {
            let body = response.into_inner();
            Ok(Some((body.name, body.counters_reset, body.gauges_reset)))
        }
        ApiCallOutcome::DisabledByFlag { flag, message } => {
            require_client_api_disabled(&flag, message)?;
            Ok(None)
        }
    }
}

pub(crate) async fn github_usage(
    socket: &Option<String>,
    state_root: Option<&Path>,
    since_epoch_ms: i64,
) -> Result<Option<GithubUsageReply>> {
    let api = ApiClient::connect_for_state(socket, state_root, PermissionHint::CoordinatorAllowed).await?;
    let client = SettingsServiceClient::new(api.channel());
    match api
        .call_domain_outcome("/boss.client.v1.SettingsService/GetGithubApiUsage", || {
            let mut client = client.clone();
            let body = proto::GetGithubApiUsageRequest { since_epoch_ms };
            async move { client.get_github_api_usage(request(body)).await }
        })
        .await?
    {
        ApiCallOutcome::Ok(response) => {
            let body = response.into_inner();
            Ok(Some(GithubUsageReply {
                since_epoch_ms: body.since_epoch_ms,
                observed_span_ms: body.observed_span_ms,
                buckets: body
                    .usage
                    .into_iter()
                    .map(|bucket| GithubUsageBucket {
                        caller: bucket.caller,
                        api: bucket.api,
                        calls: bucket.calls,
                        points: bucket.points,
                        calls_without_reading: bucket.calls_without_reading,
                        errors: bucket.errors,
                        rate_limited: bucket.rate_limited,
                    })
                    .collect(),
            }))
        }
        ApiCallOutcome::DisabledByFlag { flag, message } => {
            require_client_api_disabled(&flag, message)?;
            Ok(None)
        }
    }
}

pub(crate) async fn host_load(
    socket: &Option<String>,
    state_root: Option<&Path>,
    since_epoch_ms: i64,
    until_epoch_ms: i64,
) -> Result<Option<HostLoadReply>> {
    let api = ApiClient::connect_for_state(socket, state_root, PermissionHint::CoordinatorAllowed).await?;
    let client = SettingsServiceClient::new(api.channel());
    match api
        .call_domain_outcome("/boss.client.v1.SettingsService/GetHostLoad", || {
            let mut client = client.clone();
            let body = proto::GetHostLoadRequest {
                since_epoch_ms,
                until_epoch_ms,
            };
            async move { client.get_host_load(request(body)).await }
        })
        .await?
    {
        ApiCallOutcome::Ok(response) => {
            let body = response.into_inner();
            Ok(Some(HostLoadReply {
                current: body.current.map(host_sample_from_proto).transpose()?,
                samples: body
                    .samples
                    .into_iter()
                    .map(host_sample_from_proto)
                    .collect::<Result<Vec<_>, _>>()?,
            }))
        }
        ApiCallOutcome::DisabledByFlag { flag, message } => {
            require_client_api_disabled(&flag, message)?;
            Ok(None)
        }
    }
}
