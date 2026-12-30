//! Metrics reads and reset over the typed operator API.

use crate::OperatorRuntime;
use boss_client_grpc::{AuthMode, LocalAccess, MethodPolicy};
use boss_feature_flags::CLIENT_OPERATOR_API_FLAG;
use boss_protocol::CoordinatorAccess;
use boss_protocol_client_convert::{host_sample_to_proto, metric_entry_to_proto};
use boss_protocol_client_operator::v1::{self as proto};
use boss_work_db::{GithubApiUsageBucket, MetricsCounterRow, MetricsGaugeRow};
use std::sync::Arc;
use tonic::{Request, Response, Status};

pub const POLICIES: &[MethodPolicy] = &[
    MethodPolicy {
        path: "/boss.client.v1.SettingsService/ListMetrics",
        auth_mode: AuthMode::Standard,
        device_allowed: false,
        local_access: LocalAccess::CoordinatorPolicy {
            access: CoordinatorAccess::Allow,
            is_read: true,
        },
        kill_switch: Some(CLIENT_OPERATOR_API_FLAG),
    },
    MethodPolicy {
        path: "/boss.client.v1.SettingsService/ResetMetrics",
        auth_mode: AuthMode::Standard,
        device_allowed: false,
        local_access: LocalAccess::CoordinatorPolicy {
            access: CoordinatorAccess::Allow,
            is_read: false,
        },
        kill_switch: Some(CLIENT_OPERATOR_API_FLAG),
    },
    MethodPolicy {
        path: "/boss.client.v1.SettingsService/GetGithubApiUsage",
        auth_mode: AuthMode::Standard,
        device_allowed: false,
        local_access: LocalAccess::CoordinatorPolicy {
            access: CoordinatorAccess::Allow,
            is_read: true,
        },
        kill_switch: Some(CLIENT_OPERATOR_API_FLAG),
    },
    MethodPolicy {
        path: "/boss.client.v1.SettingsService/GetHostLoad",
        auth_mode: AuthMode::Standard,
        device_allowed: false,
        local_access: LocalAccess::CoordinatorPolicy {
            access: CoordinatorAccess::Allow,
            is_read: true,
        },
        kill_switch: Some(CLIENT_OPERATOR_API_FLAG),
    },
];

fn stored_entries(counters: Vec<MetricsCounterRow>, gauges: Vec<MetricsGaugeRow>) -> Vec<proto::MetricEntry> {
    counters
        .into_iter()
        .map(|counter| proto::MetricEntry {
            name: counter.name,
            description: counter.description,
            kind: "counter".into(),
            value: counter.value as i64,
            timestamp_ms: counter.updated_at_ms,
            stale: false,
        })
        .chain(gauges.into_iter().map(|gauge| proto::MetricEntry {
            name: gauge.name,
            description: gauge.description,
            kind: "gauge".into(),
            value: gauge.value,
            timestamp_ms: gauge.observed_at_ms,
            stale: false,
        }))
        .collect()
}

fn internal(error: impl std::fmt::Display) -> Box<Status> {
    Box::new(Status::internal(error.to_string()))
}

pub(crate) async fn list_metrics(
    runtime: &Arc<dyn OperatorRuntime>,
    request: Request<proto::ListMetricsRequest>,
) -> Result<Response<proto::ListMetricsResponse>, Box<Status>> {
    let body = request.get_ref();
    let prefix = body.prefix.clone();
    let mut entries = if body.live {
        runtime
            .live_metrics()
            .iter()
            .map(metric_entry_to_proto)
            .collect::<Vec<_>>()
    } else {
        let db = runtime.read_db()?;
        let (counters, gauges) = db.metrics_load_all().map_err(internal)?;
        stored_entries(counters, gauges)
    };
    if let Some(prefix) = prefix.as_deref() {
        entries.retain(|entry| entry.name.starts_with(prefix));
    }
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(Response::new(proto::ListMetricsResponse { entries }))
}

pub(crate) async fn reset_metrics(
    runtime: &Arc<dyn OperatorRuntime>,
    request: Request<proto::ResetMetricsRequest>,
) -> Result<Response<proto::ResetMetricsResponse>, Box<Status>> {
    let name = request.into_inner().name;
    let (counters_reset, gauges_reset) = runtime.reset_live_metrics(name.as_deref());
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0);
    let db = runtime.host_db();
    match &name {
        Some(name) => {
            if let Err(error) = db.metrics_reset_one(name, now_ms) {
                tracing::warn!(?error, metric = %name, "metrics reset: db update failed");
            }
        }
        None => {
            if let Err(error) = db.metrics_reset_all(now_ms) {
                tracing::warn!(?error, "metrics reset --all: db update failed");
            }
        }
    }
    Ok(Response::new(proto::ResetMetricsResponse {
        name,
        counters_reset,
        gauges_reset,
    }))
}

fn bucket_to_proto(bucket: GithubApiUsageBucket) -> proto::GithubApiUsageBucket {
    proto::GithubApiUsageBucket {
        caller: bucket.caller,
        api: bucket.api,
        calls: bucket.calls,
        points: bucket.points,
        calls_without_reading: bucket.calls_without_reading,
        errors: bucket.errors,
        rate_limited: bucket.rate_limited,
    }
}

pub(crate) async fn get_github_api_usage(
    runtime: &Arc<dyn OperatorRuntime>,
    request: Request<proto::GetGithubApiUsageRequest>,
) -> Result<Response<proto::GetGithubApiUsageResponse>, Box<Status>> {
    let since_epoch_ms = request.into_inner().since_epoch_ms;
    let db = runtime.read_db()?;
    let usage = db
        .github_api_usage_by_caller(since_epoch_ms)
        .map_err(internal)?
        .into_iter()
        .map(bucket_to_proto)
        .collect();
    let observed_span_ms = db
        .github_api_usage_window(since_epoch_ms)
        .map_err(internal)?
        .map(|(min, max)| max - min)
        .unwrap_or(0);
    Ok(Response::new(proto::GetGithubApiUsageResponse {
        since_epoch_ms,
        observed_span_ms,
        usage,
    }))
}

pub(crate) async fn get_host_load(
    runtime: &Arc<dyn OperatorRuntime>,
    request: Request<proto::GetHostLoadRequest>,
) -> Result<Response<proto::GetHostLoadResponse>, Box<Status>> {
    let body = request.into_inner();
    let db = runtime.read_db()?;
    let current = db
        .host_load_latest()
        .map_err(internal)?
        .as_ref()
        .map(host_sample_to_proto);
    let samples = db
        .host_load_samples_between(body.since_epoch_ms, body.until_epoch_ms)
        .map_err(internal)?
        .iter()
        .map(host_sample_to_proto)
        .collect();
    Ok(Response::new(proto::GetHostLoadResponse { current, samples }))
}
