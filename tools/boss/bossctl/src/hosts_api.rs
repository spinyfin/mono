//! Typed host client over the engine's `SettingsService` API.

use crate::api_client::{ApiClient, PermissionHint, request};
use anyhow::{Context, Result};
use boss_protocol::{HostSnapshot, WrapperPushOutcome};
use boss_protocol_client_convert::{host_from_proto, wrapper_push_from_proto};
use boss_protocol_client_operator::v1::{self as proto, settings_service_client::SettingsServiceClient};
use std::path::Path;
use std::time::Duration;

/// Response budget for `AddHost` and `ProbeHost`, independent of `--no-retry`
/// and `--engine-max-wait`. Covers sequential SSH provisioning steps (480s
/// worst case) with headroom for additional drivers: control master (10s),
/// mkdir (30s), scp (20s), chmod+mv (30s), wrapper version (30s), `cube --help`
/// (30s), `uname -s` (30s), `uname -m` (30s), `gh auth status` (30s), and 8
/// registered-driver probes in `DriverRegistry::default()` (8 × 30s = 240s).
/// Also preserves the previous 600s default `max_wait`.
const HOST_PROVISIONING_TIMEOUT: Duration = Duration::from_secs(600);

pub(crate) enum HostCommand {
    List(bool),
    Get(String),
    Add(proto::AddHostRequest),
    Probe(String),
    Remove(String),
    SetEnabled(String, bool),
    Tags(String, Vec<String>, Vec<String>),
}

pub(crate) struct HostReply {
    pub hosts: Vec<HostSnapshot>,
    pub wrapper_push: Option<WrapperPushOutcome>,
}

impl HostReply {
    fn one(host: Option<proto::Host>, wrapper_push: Option<proto::WrapperPushOutcome>) -> Result<Self> {
        Ok(Self {
            hosts: host.into_iter().map(host_from_proto).collect(),
            wrapper_push: wrapper_push.map(wrapper_push_from_proto).transpose()?,
        })
    }

    pub fn required_host(mut self) -> Result<(HostSnapshot, Option<WrapperPushOutcome>)> {
        Ok((
            self.hosts.pop().context("engine response is missing host")?,
            self.wrapper_push,
        ))
    }
}

pub(crate) async fn call(
    socket: &Option<String>,
    state_root: Option<&Path>,
    command: HostCommand,
) -> Result<HostReply> {
    let api = ApiClient::connect_for_state(socket, state_root, PermissionHint::CoordinatorAllowed).await?;
    call_with_client(&api, command, HOST_PROVISIONING_TIMEOUT).await
}

async fn call_with_client(api: &ApiClient, command: HostCommand, provisioning_timeout: Duration) -> Result<HostReply> {
    let client = SettingsServiceClient::new(api.channel());
    let provisioning = matches!(command, HostCommand::Add(_) | HostCommand::Probe(_));
    macro_rules! rpc {
        ($name:literal, $method:ident, $body:expr, $convert:expr) => {{
            let body = $body;
            let method_path = concat!("/boss.client.v1.SettingsService/", $name);
            let response = if provisioning {
                api.call_domain_with_timeout(method_path, provisioning_timeout, || {
                    let mut client = client.clone();
                    let body = body.clone();
                    async move { client.$method(request(body)).await }
                })
                .await?
            } else {
                api.call_domain(method_path, || {
                    let mut client = client.clone();
                    let body = body.clone();
                    async move { client.$method(request(body)).await }
                })
                .await?
            };
            ($convert)(response.into_inner())
        }};
    }
    match command {
        HostCommand::List(only_enabled) => rpc!(
            "ListHosts",
            list_hosts,
            proto::ListHostsRequest { only_enabled },
            |reply: proto::ListHostsResponse| Ok(HostReply {
                hosts: reply.hosts.into_iter().map(host_from_proto).collect(),
                wrapper_push: None
            })
        ),
        HostCommand::Get(id) => rpc!(
            "GetHost",
            get_host,
            proto::GetHostRequest { id },
            |reply: proto::GetHostResponse| HostReply::one(reply.host, None)
        ),
        HostCommand::Add(body) => rpc!("AddHost", add_host, body, |reply: proto::AddHostResponse| {
            HostReply::one(reply.host, reply.wrapper_push)
        }),
        HostCommand::Probe(id) => rpc!(
            "ProbeHost",
            probe_host,
            proto::ProbeHostRequest { id },
            |reply: proto::ProbeHostResponse| {
                let push = reply.wrapper_push.context("engine response is missing wrapper_push")?;
                HostReply::one(reply.host, Some(push))
            }
        ),
        HostCommand::Remove(id) => rpc!(
            "RemoveHost",
            remove_host,
            proto::RemoveHostRequest { id },
            |_reply: proto::RemoveHostResponse| HostReply::one(None, None)
        ),
        HostCommand::SetEnabled(id, enabled) => rpc!(
            "SetHostEnabled",
            set_host_enabled,
            proto::SetHostEnabledRequest { id, enabled },
            |reply: proto::SetHostEnabledResponse| HostReply::one(reply.host, None)
        ),
        HostCommand::Tags(id, add, remove) => rpc!(
            "UpdateHostTags",
            update_host_tags,
            proto::UpdateHostTagsRequest { id, add, remove },
            |reply: proto::UpdateHostTagsResponse| HostReply::one(reply.host, None)
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_client::Discovery;
    use boss_protocol_client_operator::v1::settings_service_server::{SettingsService, SettingsServiceServer};
    use tokio_stream::wrappers::UnixListenerStream;
    use tonic::{Request, Response, Status};

    struct DelayedSettingsService {
        delay: Duration,
    }

    impl DelayedSettingsService {
        fn host(id: String) -> proto::Host {
            proto::Host {
                id,
                ssh_target: Some("user@host".into()),
                pool_size: 2,
                enabled: true,
                ..Default::default()
            }
        }
    }

    #[tonic::async_trait]
    impl SettingsService for DelayedSettingsService {
        async fn list_hosts(
            &self,
            _request: Request<proto::ListHostsRequest>,
        ) -> Result<Response<proto::ListHostsResponse>, Status> {
            tokio::time::sleep(self.delay).await;
            Ok(Response::new(proto::ListHostsResponse { hosts: Vec::new() }))
        }

        async fn get_host(
            &self,
            request: Request<proto::GetHostRequest>,
        ) -> Result<Response<proto::GetHostResponse>, Status> {
            Ok(Response::new(proto::GetHostResponse {
                host: Some(Self::host(request.into_inner().id)),
            }))
        }

        async fn add_host(
            &self,
            request: Request<proto::AddHostRequest>,
        ) -> Result<Response<proto::AddHostResponse>, Status> {
            tokio::time::sleep(self.delay).await;
            Ok(Response::new(proto::AddHostResponse {
                host: Some(Self::host(request.into_inner().id)),
                wrapper_push: None,
            }))
        }

        async fn probe_host(
            &self,
            request: Request<proto::ProbeHostRequest>,
        ) -> Result<Response<proto::ProbeHostResponse>, Status> {
            tokio::time::sleep(self.delay).await;
            Ok(Response::new(proto::ProbeHostResponse {
                host: Some(Self::host(request.into_inner().id)),
                wrapper_push: Some(boss_protocol_client_convert::wrapper_push_to_proto(
                    &WrapperPushOutcome::Ok {
                        version: "v1".into(),
                        capabilities: vec!["os=linux".into()],
                    },
                )),
            }))
        }

        async fn remove_host(
            &self,
            request: Request<proto::RemoveHostRequest>,
        ) -> Result<Response<proto::RemoveHostResponse>, Status> {
            Ok(Response::new(proto::RemoveHostResponse {
                id: request.into_inner().id,
            }))
        }

        async fn set_host_enabled(
            &self,
            request: Request<proto::SetHostEnabledRequest>,
        ) -> Result<Response<proto::SetHostEnabledResponse>, Status> {
            Ok(Response::new(proto::SetHostEnabledResponse {
                host: Some(Self::host(request.into_inner().id)),
            }))
        }

        async fn update_host_tags(
            &self,
            request: Request<proto::UpdateHostTagsRequest>,
        ) -> Result<Response<proto::UpdateHostTagsResponse>, Status> {
            Ok(Response::new(proto::UpdateHostTagsResponse {
                host: Some(Self::host(request.into_inner().id)),
            }))
        }

        async fn start_app_update(
            &self,
            _request: Request<proto::StartAppUpdateRequest>,
        ) -> Result<Response<proto::AppUpdateResponse>, Status> {
            Ok(Response::new(proto::AppUpdateResponse {
                status: proto::AppUpdateStatus::UpToDate as i32,
                app_version: "1.0.0".into(),
                engine_version: "1.0.0".into(),
                ..Default::default()
            }))
        }

        async fn get_app_update_status(
            &self,
            _request: Request<proto::GetAppUpdateStatusRequest>,
        ) -> Result<Response<proto::AppUpdateResponse>, Status> {
            Ok(Response::new(proto::AppUpdateResponse {
                status: proto::AppUpdateStatus::UpToDate as i32,
                app_version: "1.0.0".into(),
                engine_version: "1.0.0".into(),
                ..Default::default()
            }))
        }

        async fn list_metrics(
            &self,
            _request: Request<proto::ListMetricsRequest>,
        ) -> Result<Response<proto::ListMetricsResponse>, Status> {
            Err(Status::unimplemented("not used"))
        }

        async fn reset_metrics(
            &self,
            _request: Request<proto::ResetMetricsRequest>,
        ) -> Result<Response<proto::ResetMetricsResponse>, Status> {
            Err(Status::unimplemented("not used"))
        }

        async fn get_github_api_usage(
            &self,
            _request: Request<proto::GetGithubApiUsageRequest>,
        ) -> Result<Response<proto::GetGithubApiUsageResponse>, Status> {
            Err(Status::unimplemented("not used"))
        }

        async fn get_host_load(
            &self,
            _request: Request<proto::GetHostLoadRequest>,
        ) -> Result<Response<proto::GetHostLoadResponse>, Status> {
            Err(Status::unimplemented("not used"))
        }

        async fn run_retention_pass(
            &self,
            _request: Request<proto::RunRetentionPassRequest>,
        ) -> Result<Response<proto::RunRetentionPassResponse>, Status> {
            Err(Status::unimplemented("not used"))
        }
        async fn get_dispatch_state(
            &self,
            _request: Request<proto::GetDispatchStateRequest>,
        ) -> Result<Response<proto::GetDispatchStateResponse>, Status> {
            Err(Status::unimplemented("not used"))
        }

        async fn set_dispatch_paused(
            &self,
            _request: Request<proto::SetDispatchPausedRequest>,
        ) -> Result<Response<proto::DispatchPauseState>, Status> {
            Err(Status::unimplemented("not used"))
        }

        async fn set_automation_paused(
            &self,
            _request: Request<proto::SetAutomationPausedRequest>,
        ) -> Result<Response<proto::AutomationPauseState>, Status> {
            Err(Status::unimplemented("not used"))
        }

        async fn update_dispatch_focus(
            &self,
            _request: Request<proto::UpdateDispatchFocusRequest>,
        ) -> Result<Response<proto::DispatchFocusState>, Status> {
            Err(Status::unimplemented("not used"))
        }

        async fn set_dispatch_concurrency(
            &self,
            _request: Request<proto::SetDispatchConcurrencyRequest>,
        ) -> Result<Response<proto::SetDispatchConcurrencyResponse>, Status> {
            Err(Status::unimplemented("not used"))
        }

        async fn get_conditions(
            &self,
            _request: Request<proto::GetConditionsRequest>,
        ) -> Result<Response<proto::GetConditionsResponse>, Status> {
            Err(Status::unimplemented("not used"))
        }

        async fn get_stuck_report(
            &self,
            _request: Request<proto::GetStuckReportRequest>,
        ) -> Result<Response<proto::GetStuckReportResponse>, Status> {
            Err(Status::unimplemented("not used"))
        }

        async fn set_setting(
            &self,
            _request: Request<proto::SetSettingRequest>,
        ) -> Result<Response<proto::SetSettingResponse>, Status> {
            Err(Status::unimplemented("not used"))
        }

        async fn list_feature_flags(
            &self,
            _request: Request<proto::ListFeatureFlagsRequest>,
        ) -> Result<Response<proto::ListFeatureFlagsResponse>, Status> {
            Err(Status::unimplemented("not used"))
        }

        async fn set_feature_flag(
            &self,
            _request: Request<proto::SetFeatureFlagRequest>,
        ) -> Result<Response<proto::SetFeatureFlagResponse>, Status> {
            Err(Status::unimplemented("not used"))
        }

        async fn unset_feature_flag(
            &self,
            _request: Request<proto::UnsetFeatureFlagRequest>,
        ) -> Result<Response<proto::SetFeatureFlagResponse>, Status> {
            Err(Status::unimplemented("not used"))
        }

        async fn get_driver_traffic(
            &self,
            _request: Request<proto::GetDriverTrafficRequest>,
        ) -> Result<Response<proto::DriverTrafficResponse>, Status> {
            Err(Status::unimplemented("not used"))
        }

        async fn set_driver_traffic_level(
            &self,
            _request: Request<proto::SetDriverTrafficLevelRequest>,
        ) -> Result<Response<proto::DriverTrafficResponse>, Status> {
            Err(Status::unimplemented("not used"))
        }

        async fn set_driver_traffic_split(
            &self,
            _request: Request<proto::SetDriverTrafficSplitRequest>,
        ) -> Result<Response<proto::DriverTrafficResponse>, Status> {
            Err(Status::unimplemented("not used"))
        }

        async fn set_driver_pacing_override(
            &self,
            _request: Request<proto::SetDriverPacingOverrideRequest>,
        ) -> Result<Response<proto::DriverTrafficResponse>, Status> {
            Err(Status::unimplemented("not used"))
        }

        async fn set_bedrock_max_workers(
            &self,
            _request: Request<proto::SetBedrockMaxWorkersRequest>,
        ) -> Result<Response<proto::DriverTrafficResponse>, Status> {
            Err(Status::unimplemented("not used"))
        }

        async fn set_open_router_weekly_budget(
            &self,
            _request: Request<proto::SetOpenRouterWeeklyBudgetRequest>,
        ) -> Result<Response<proto::DriverTrafficResponse>, Status> {
            Err(Status::unimplemented("not used"))
        }

        async fn set_bedrock_monthly_budget(
            &self,
            _request: Request<proto::SetBedrockMonthlyBudgetRequest>,
        ) -> Result<Response<proto::DriverTrafficResponse>, Status> {
            Err(Status::unimplemented("not used"))
        }

        async fn set_open_router_max_workers(
            &self,
            _request: Request<proto::SetOpenRouterMaxWorkersRequest>,
        ) -> Result<Response<proto::DriverTrafficResponse>, Status> {
            Err(Status::unimplemented("not used"))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn add_and_probe_exceed_no_retry_and_short_max_wait_timeouts() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("engine.grpc.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let incoming = UnixListenerStream::new(listener);
        let server = tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(SettingsServiceServer::new(DelayedSettingsService {
                    // Exceeds the previous 300s provisioning budget as well as
                    // the 10s --no-retry timeout and a short --engine-max-wait.
                    delay: Duration::from_secs(360),
                }))
                .serve_with_incoming(incoming),
        );

        let configs = [
            (
                "no-retry",
                Discovery::from_env(socket.to_str())
                    .unwrap()
                    .with_retry_overrides(true, None)
                    .retry
                    .with_notices(boss_client::NoticeSink::silent()),
            ),
            (
                "short-max-wait",
                Discovery::from_env(socket.to_str())
                    .unwrap()
                    .with_retry_overrides(false, Some(1))
                    .retry
                    .with_notices(boss_client::NoticeSink::silent()),
            ),
        ];

        for (label, retry) in configs {
            let api = ApiClient::for_grpc_socket(socket.clone(), retry, PermissionHint::CoordinatorAllowed);

            let add_reply = call_with_client(
                &api,
                HostCommand::Add(proto::AddHostRequest {
                    id: "remote".into(),
                    ssh_target: "user@host".into(),
                    pool_size: 2,
                    tags: Vec::new(),
                    skip_wrapper_push: false,
                }),
                HOST_PROVISIONING_TIMEOUT,
            )
            .await
            .unwrap();
            assert_eq!(add_reply.hosts[0].id, "remote", "{label}");

            let probe_reply = call_with_client(&api, HostCommand::Probe("remote".into()), HOST_PROVISIONING_TIMEOUT)
                .await
                .unwrap();
            assert_eq!(probe_reply.hosts[0].id, "remote", "{label}");

            // Non-provisioning commands still use the generic client budget.
            let list_err = call_with_client(&api, HostCommand::List(false), HOST_PROVISIONING_TIMEOUT)
                .await
                .map(|_| ())
                .unwrap_err()
                .to_string();
            assert!(list_err.contains("did not respond"), "{label}: {list_err}");
        }

        server.abort();
    }
}
