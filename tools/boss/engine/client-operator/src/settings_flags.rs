//! Feature-flag list and mutation over the typed operator API.

use std::sync::Arc;

use boss_client_grpc::MethodPolicy;
use boss_protocol::{FrontendEvent, FrontendRequest};
use boss_protocol_client_convert::feature_flags_list_to_proto;
use boss_protocol_client_operator::v1 as proto;
use tonic::{Request, Response, Status};

use crate::OperatorRuntime;
use crate::read::{caller_peer_pid, engine_error, gated_policy, unexpected_event};

const FLAG_CHANGE_SOURCE: &str = "bossctl";

pub const POLICIES: &[MethodPolicy] = &[
    gated_policy("/boss.client.v1.SettingsService/ListFeatureFlags", true),
    gated_policy("/boss.client.v1.SettingsService/SetFeatureFlag", false),
    gated_policy("/boss.client.v1.SettingsService/UnsetFeatureFlag", false),
];

pub(crate) async fn list_feature_flags(
    runtime: &Arc<dyn OperatorRuntime>,
    request: Request<proto::ListFeatureFlagsRequest>,
) -> Result<Response<proto::ListFeatureFlagsResponse>, Box<Status>> {
    let event = runtime
        .dispatch_local_request(caller_peer_pid(&request), FrontendRequest::ListFeatureFlags)
        .await?;
    match engine_error("listing feature flags failed", "listing feature flags failed", event)? {
        FrontendEvent::FeatureFlagsList { flags, experiments } => {
            Ok(Response::new(feature_flags_list_to_proto(&flags, &experiments)))
        }
        other => Err(unexpected_event("feature flags list", &other)),
    }
}

pub(crate) async fn set_feature_flag(
    runtime: &Arc<dyn OperatorRuntime>,
    request: Request<proto::SetFeatureFlagRequest>,
) -> Result<Response<proto::SetFeatureFlagResponse>, Box<Status>> {
    let peer_pid = caller_peer_pid(&request);
    let body = request.into_inner();
    let event = runtime
        .dispatch_local_request(
            peer_pid,
            FrontendRequest::SetFeatureFlag {
                name: body.name,
                enabled: body.enabled,
                source: Some(FLAG_CHANGE_SOURCE.to_owned()),
            },
        )
        .await?;
    flag_set_response(event)
}

pub(crate) async fn unset_feature_flag(
    runtime: &Arc<dyn OperatorRuntime>,
    request: Request<proto::UnsetFeatureFlagRequest>,
) -> Result<Response<proto::SetFeatureFlagResponse>, Box<Status>> {
    let peer_pid = caller_peer_pid(&request);
    let body = request.into_inner();
    let event = runtime
        .dispatch_local_request(
            peer_pid,
            FrontendRequest::UnsetFeatureFlag {
                name: body.name,
                source: Some(FLAG_CHANGE_SOURCE.to_owned()),
            },
        )
        .await?;
    flag_set_response(event)
}

fn flag_set_response(event: FrontendEvent) -> Result<Response<proto::SetFeatureFlagResponse>, Box<Status>> {
    match engine_error("feature flag change refused", "feature flag change failed", event)? {
        FrontendEvent::FeatureFlagSet { name, enabled } => {
            Ok(Response::new(proto::SetFeatureFlagResponse { name, enabled }))
        }
        FrontendEvent::FeatureFlagsList { flags, .. } => {
            let Some(flag) = flags.last() else {
                return Err(Box::new(Status::internal(
                    "feature flag change returned an empty flags list",
                )));
            };
            Ok(Response::new(proto::SetFeatureFlagResponse {
                name: flag.name.clone(),
                enabled: flag.enabled,
            }))
        }
        other => Err(unexpected_event("feature flag change", &other)),
    }
}
