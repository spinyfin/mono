//! Typed host operations; the engine owns registry writes and provisioning.

use crate::OperatorRuntime;
use crate::host_lifecycle::{
    apply_provision_outcome, get_host, host_error, remove_host, require_host, set_host_enabled, update_host_tags,
};
use boss_client_grpc::auth_interceptor::CallerIdentity;
use boss_client_grpc::{AuthMode, LocalAccess, MethodPolicy};
use boss_protocol::{CoordinatorAccess, FrontendRequest, WrapperPushOutcome};
use boss_protocol_client_convert::{host_to_proto, wrapper_push_to_proto};
use boss_protocol_client_operator::v1::{self as proto, settings_service_server::SettingsService};
use std::sync::Arc;
use tonic::{Request, Response, Status};

pub const POLICIES: &[MethodPolicy] = &[
    MethodPolicy {
        path: "/boss.client.v1.SettingsService/ListHosts",
        auth_mode: AuthMode::Standard,
        device_allowed: false,
        local_access: LocalAccess::CoordinatorPolicy {
            access: CoordinatorAccess::Allow,
            is_read: true,
        },
        kill_switch: None,
    },
    MethodPolicy {
        path: "/boss.client.v1.SettingsService/GetHost",
        auth_mode: AuthMode::Standard,
        device_allowed: false,
        local_access: LocalAccess::CoordinatorPolicy {
            access: CoordinatorAccess::Allow,
            is_read: true,
        },
        kill_switch: None,
    },
    MethodPolicy {
        path: "/boss.client.v1.SettingsService/AddHost",
        auth_mode: AuthMode::Standard,
        device_allowed: false,
        local_access: LocalAccess::CoordinatorPolicy {
            access: CoordinatorAccess::Allow,
            is_read: false,
        },
        kill_switch: None,
    },
    MethodPolicy {
        path: "/boss.client.v1.SettingsService/ProbeHost",
        auth_mode: AuthMode::Standard,
        device_allowed: false,
        local_access: LocalAccess::CoordinatorPolicy {
            access: CoordinatorAccess::Allow,
            is_read: false,
        },
        kill_switch: None,
    },
    MethodPolicy {
        path: "/boss.client.v1.SettingsService/RemoveHost",
        auth_mode: AuthMode::Standard,
        device_allowed: false,
        local_access: LocalAccess::CoordinatorPolicy {
            access: CoordinatorAccess::Allow,
            is_read: false,
        },
        kill_switch: None,
    },
    MethodPolicy {
        path: "/boss.client.v1.SettingsService/SetHostEnabled",
        auth_mode: AuthMode::Standard,
        device_allowed: false,
        local_access: LocalAccess::CoordinatorPolicy {
            access: CoordinatorAccess::Allow,
            is_read: false,
        },
        kill_switch: None,
    },
    MethodPolicy {
        path: "/boss.client.v1.SettingsService/UpdateHostTags",
        auth_mode: AuthMode::Standard,
        device_allowed: false,
        local_access: LocalAccess::CoordinatorPolicy {
            access: CoordinatorAccess::Allow,
            is_read: false,
        },
        kill_switch: None,
    },
];

#[derive(Clone)]
pub struct SettingsServiceImpl {
    pub(crate) runtime: Arc<dyn OperatorRuntime>,
}

impl SettingsServiceImpl {
    pub fn new(runtime: Arc<dyn OperatorRuntime>) -> Self {
        Self { runtime }
    }

    fn admit<T>(&self, request: &Request<T>, legacy: FrontendRequest) -> Result<(), Box<Status>> {
        let pid = match request.extensions().get::<CallerIdentity>() {
            Some(CallerIdentity::LocalUnix { credentials, .. }) => credentials.pid,
            _ => {
                return Err(Box::new(Status::permission_denied(
                    "local operator connection required",
                )));
            }
        };
        self.runtime.admit_local_request(pid, &legacy)
    }
}

#[tonic::async_trait]
impl SettingsService for SettingsServiceImpl {
    async fn list_hosts(
        &self,
        request: Request<proto::ListHostsRequest>,
    ) -> Result<Response<proto::ListHostsResponse>, Status> {
        self.admit(&request, FrontendRequest::ListHosts)
            .map_err(|error| *error)?;
        let db = self.runtime.read_db().map_err(|e| *e)?;
        let hosts = crate::host_lifecycle::list_hosts(&db, request.get_ref().only_enabled)
            .map_err(|e| *e)?
            .iter()
            .map(host_to_proto)
            .collect();
        Ok(Response::new(proto::ListHostsResponse { hosts }))
    }

    async fn get_host(
        &self,
        request: Request<proto::GetHostRequest>,
    ) -> Result<Response<proto::GetHostResponse>, Status> {
        self.admit(
            &request,
            FrontendRequest::GetHost {
                id: request.get_ref().id.clone(),
            },
        )
        .map_err(|error| *error)?;
        let db = self.runtime.read_db().map_err(|e| *e)?;
        let host = get_host(&db, &request.get_ref().id).map_err(|e| *e)?;
        Ok(Response::new(proto::GetHostResponse {
            host: host.as_ref().map(host_to_proto),
        }))
    }

    async fn add_host(
        &self,
        request: Request<proto::AddHostRequest>,
    ) -> Result<Response<proto::AddHostResponse>, Status> {
        let body = request.get_ref();
        self.admit(
            &request,
            FrontendRequest::AddHost {
                id: body.id.clone(),
                ssh_target: body.ssh_target.clone(),
                pool_size: body.pool_size,
                tags: body.tags.clone(),
            },
        )
        .map_err(|error| *error)?;
        let body = request.into_inner();
        let runtime = self.runtime.clone();
        // Once accepted, finish recording the provisioning result even if the caller disconnects.
        let result = tokio::spawn(async move {
            let db = runtime.host_db();
            let provisioning = if body.skip_wrapper_push {
                None
            } else {
                Some(runtime.provision_host(&body.id, &body.ssh_target))
            };
            let (host, outcome) = crate::host_lifecycle::add_host(
                &db,
                &body.id,
                &body.ssh_target,
                body.pool_size,
                &body.tags,
                provisioning,
            )
            .await?;
            let wrapper_push = outcome.as_ref().map(wrapper_push_to_proto);
            Ok::<_, Box<Status>>(proto::AddHostResponse {
                host: Some(host_to_proto(&host)),
                wrapper_push,
            })
        })
        .await
        .map_err(|e| Status::internal(e.to_string()))?
        .map_err(|e| *e)?;
        Ok(Response::new(result))
    }

    async fn probe_host(
        &self,
        request: Request<proto::ProbeHostRequest>,
    ) -> Result<Response<proto::ProbeHostResponse>, Status> {
        let id = request.into_inner().id;
        let runtime = self.runtime.clone();
        let result = tokio::spawn(async move {
            let db = runtime.host_db();
            let host = get_host(&db, &id)?.ok_or_else(|| Box::new(Status::not_found("host not found")))?;
            let target = host.ssh_target.ok_or_else(|| {
                Box::new(Status::failed_precondition(
                    "the built-in local host does not need remote probing",
                ))
            })?;
            let outcome = runtime.provision_host(&id, &target).await;
            apply_provision_outcome(&db, &id, &outcome);
            if matches!(outcome, WrapperPushOutcome::Ok { .. }) {
                db.set_host_enabled(&id, true).map_err(host_error)?;
            }
            let host = require_host(&db, &id)?;
            Ok::<_, Box<Status>>(proto::ProbeHostResponse {
                host: Some(host_to_proto(&host)),
                wrapper_push: Some(wrapper_push_to_proto(&outcome)),
            })
        })
        .await
        .map_err(|e| Status::internal(e.to_string()))?
        .map_err(|e| *e)?;
        Ok(Response::new(result))
    }

    async fn remove_host(
        &self,
        request: Request<proto::RemoveHostRequest>,
    ) -> Result<Response<proto::RemoveHostResponse>, Status> {
        self.admit(
            &request,
            FrontendRequest::RemoveHost {
                id: request.get_ref().id.clone(),
            },
        )
        .map_err(|error| *error)?;
        let id = request.into_inner().id;
        remove_host(&self.runtime.host_db(), &id).map_err(|e| *e)?;
        Ok(Response::new(proto::RemoveHostResponse { id }))
    }

    async fn set_host_enabled(
        &self,
        request: Request<proto::SetHostEnabledRequest>,
    ) -> Result<Response<proto::SetHostEnabledResponse>, Status> {
        let body = request.get_ref();
        self.admit(
            &request,
            FrontendRequest::SetHostEnabled {
                id: body.id.clone(),
                enabled: body.enabled,
            },
        )
        .map_err(|error| *error)?;
        let db = self.runtime.host_db();
        let host = set_host_enabled(&db, &body.id, body.enabled).map_err(|e| *e)?;
        Ok(Response::new(proto::SetHostEnabledResponse {
            host: Some(host_to_proto(&host)),
        }))
    }

    async fn update_host_tags(
        &self,
        request: Request<proto::UpdateHostTagsRequest>,
    ) -> Result<Response<proto::UpdateHostTagsResponse>, Status> {
        let body = request.get_ref();
        // Admit every carried request before performing any writes.
        for tag in &body.add {
            self.admit(
                &request,
                FrontendRequest::AddHostTag {
                    host_id: body.id.clone(),
                    tag: tag.clone(),
                },
            )
            .map_err(|error| *error)?;
        }
        for tag in &body.remove {
            self.admit(
                &request,
                FrontendRequest::RemoveHostTag {
                    host_id: body.id.clone(),
                    tag: tag.clone(),
                },
            )
            .map_err(|error| *error)?;
        }
        let db = self.runtime.host_db();
        let host = update_host_tags(&db, &body.id, &body.add, &body.remove).map_err(|e| *e)?;
        Ok(Response::new(proto::UpdateHostTagsResponse {
            host: Some(host_to_proto(&host)),
        }))
    }

    async fn start_app_update(
        &self,
        request: Request<proto::StartAppUpdateRequest>,
    ) -> Result<Response<proto::AppUpdateResponse>, Status> {
        crate::settings_app_update::start(self.runtime.as_ref(), request)
            .await
            .map_err(|error| *error)
    }

    async fn get_app_update_status(
        &self,
        request: Request<proto::GetAppUpdateStatusRequest>,
    ) -> Result<Response<proto::AppUpdateResponse>, Status> {
        crate::settings_app_update::status(self.runtime.as_ref(), request)
            .await
            .map_err(|error| *error)
    }

    async fn list_metrics(
        &self,
        request: Request<proto::ListMetricsRequest>,
    ) -> Result<Response<proto::ListMetricsResponse>, Status> {
        if request.get_ref().live {
            self.admit(
                &request,
                FrontendRequest::MetricsShowLive {
                    name: request.get_ref().prefix.clone().unwrap_or_default(),
                },
            )
            .map_err(|error| *error)?;
        }
        crate::settings_metrics::list_metrics(&self.runtime, request)
            .await
            .map_err(|error| *error)
    }

    async fn reset_metrics(
        &self,
        request: Request<proto::ResetMetricsRequest>,
    ) -> Result<Response<proto::ResetMetricsResponse>, Status> {
        self.admit(
            &request,
            FrontendRequest::MetricsReset {
                name: request.get_ref().name.clone(),
            },
        )
        .map_err(|error| *error)?;
        crate::settings_metrics::reset_metrics(&self.runtime, request)
            .await
            .map_err(|error| *error)
    }

    async fn get_github_api_usage(
        &self,
        request: Request<proto::GetGithubApiUsageRequest>,
    ) -> Result<Response<proto::GetGithubApiUsageResponse>, Status> {
        crate::settings_metrics::get_github_api_usage(&self.runtime, request)
            .await
            .map_err(|error| *error)
    }

    async fn get_host_load(
        &self,
        request: Request<proto::GetHostLoadRequest>,
    ) -> Result<Response<proto::GetHostLoadResponse>, Status> {
        crate::settings_metrics::get_host_load(&self.runtime, request)
            .await
            .map_err(|error| *error)
    }

    async fn run_retention_pass(
        &self,
        request: Request<proto::RunRetentionPassRequest>,
    ) -> Result<Response<proto::RunRetentionPassResponse>, Status> {
        crate::settings_retention::run_retention_pass(&self.runtime, request)
            .await
            .map_err(|error| *error)
    }
    async fn get_dispatch_state(
        &self,
        request: Request<proto::GetDispatchStateRequest>,
    ) -> Result<Response<proto::GetDispatchStateResponse>, Status> {
        crate::settings_dispatch::get_dispatch_state(&self.runtime, request)
            .await
            .map_err(|error| *error)
    }

    async fn set_dispatch_paused(
        &self,
        request: Request<proto::SetDispatchPausedRequest>,
    ) -> Result<Response<proto::DispatchPauseState>, Status> {
        crate::settings_dispatch::set_dispatch_paused(&self.runtime, request)
            .await
            .map_err(|error| *error)
    }

    async fn set_automation_paused(
        &self,
        request: Request<proto::SetAutomationPausedRequest>,
    ) -> Result<Response<proto::AutomationPauseState>, Status> {
        crate::settings_dispatch::set_automation_paused(&self.runtime, request)
            .await
            .map_err(|error| *error)
    }

    async fn update_dispatch_focus(
        &self,
        request: Request<proto::UpdateDispatchFocusRequest>,
    ) -> Result<Response<proto::DispatchFocusState>, Status> {
        crate::settings_dispatch::update_dispatch_focus(&self.runtime, request)
            .await
            .map_err(|error| *error)
    }

    async fn set_dispatch_concurrency(
        &self,
        request: Request<proto::SetDispatchConcurrencyRequest>,
    ) -> Result<Response<proto::SetDispatchConcurrencyResponse>, Status> {
        crate::settings_dispatch::set_dispatch_concurrency(&self.runtime, request)
            .await
            .map_err(|error| *error)
    }

    async fn get_conditions(
        &self,
        request: Request<proto::GetConditionsRequest>,
    ) -> Result<Response<proto::GetConditionsResponse>, Status> {
        crate::settings_dispatch::get_conditions(&self.runtime, request)
            .await
            .map_err(|error| *error)
    }

    async fn get_stuck_report(
        &self,
        request: Request<proto::GetStuckReportRequest>,
    ) -> Result<Response<proto::GetStuckReportResponse>, Status> {
        crate::settings_dispatch::get_stuck_report(&self.runtime, request)
            .await
            .map_err(|error| *error)
    }

    async fn set_setting(
        &self,
        request: Request<proto::SetSettingRequest>,
    ) -> Result<Response<proto::SetSettingResponse>, Status> {
        crate::settings_dispatch::set_setting(&self.runtime, request)
            .await
            .map_err(|error| *error)
    }

    async fn list_feature_flags(
        &self,
        request: Request<proto::ListFeatureFlagsRequest>,
    ) -> Result<Response<proto::ListFeatureFlagsResponse>, Status> {
        crate::settings_flags::list_feature_flags(&self.runtime, request)
            .await
            .map_err(|error| *error)
    }

    async fn set_feature_flag(
        &self,
        request: Request<proto::SetFeatureFlagRequest>,
    ) -> Result<Response<proto::SetFeatureFlagResponse>, Status> {
        crate::settings_flags::set_feature_flag(&self.runtime, request)
            .await
            .map_err(|error| *error)
    }

    async fn unset_feature_flag(
        &self,
        request: Request<proto::UnsetFeatureFlagRequest>,
    ) -> Result<Response<proto::SetFeatureFlagResponse>, Status> {
        crate::settings_flags::unset_feature_flag(&self.runtime, request)
            .await
            .map_err(|error| *error)
    }

    async fn get_driver_traffic(
        &self,
        request: Request<proto::GetDriverTrafficRequest>,
    ) -> Result<Response<proto::DriverTrafficResponse>, Status> {
        crate::settings_traffic::get_driver_traffic(&self.runtime, request)
            .await
            .map_err(|error| *error)
    }

    async fn set_driver_traffic_level(
        &self,
        request: Request<proto::SetDriverTrafficLevelRequest>,
    ) -> Result<Response<proto::DriverTrafficResponse>, Status> {
        crate::settings_traffic::set_driver_traffic_level(&self.runtime, request)
            .await
            .map_err(|error| *error)
    }

    async fn set_driver_traffic_split(
        &self,
        request: Request<proto::SetDriverTrafficSplitRequest>,
    ) -> Result<Response<proto::DriverTrafficResponse>, Status> {
        crate::settings_traffic::set_driver_traffic_split(&self.runtime, request)
            .await
            .map_err(|error| *error)
    }

    async fn set_driver_pacing_override(
        &self,
        request: Request<proto::SetDriverPacingOverrideRequest>,
    ) -> Result<Response<proto::DriverTrafficResponse>, Status> {
        crate::settings_traffic::set_driver_pacing_override(&self.runtime, request)
            .await
            .map_err(|error| *error)
    }

    async fn set_bedrock_max_workers(
        &self,
        request: Request<proto::SetBedrockMaxWorkersRequest>,
    ) -> Result<Response<proto::DriverTrafficResponse>, Status> {
        crate::settings_traffic::set_bedrock_max_workers(&self.runtime, request)
            .await
            .map_err(|error| *error)
    }

    async fn set_open_router_weekly_budget(
        &self,
        request: Request<proto::SetOpenRouterWeeklyBudgetRequest>,
    ) -> Result<Response<proto::DriverTrafficResponse>, Status> {
        crate::settings_traffic::set_open_router_weekly_budget(&self.runtime, request)
            .await
            .map_err(|error| *error)
    }

    async fn set_bedrock_monthly_budget(
        &self,
        request: Request<proto::SetBedrockMonthlyBudgetRequest>,
    ) -> Result<Response<proto::DriverTrafficResponse>, Status> {
        crate::settings_traffic::set_bedrock_monthly_budget(&self.runtime, request)
            .await
            .map_err(|error| *error)
    }

    async fn set_open_router_max_workers(
        &self,
        request: Request<proto::SetOpenRouterMaxWorkersRequest>,
    ) -> Result<Response<proto::DriverTrafficResponse>, Status> {
        crate::settings_traffic::set_open_router_max_workers(&self.runtime, request)
            .await
            .map_err(|error| *error)
    }
}
