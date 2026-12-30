//! Typed on-demand retention client. Either kill switch selects the
//! command's previous in-process implementation.

use crate::api_client::{ApiCallOutcome, ApiClient, PermissionHint, request};
use anyhow::{Result, bail};
use boss_protocol_client_operator::v1::{self as proto, settings_service_client::SettingsServiceClient};
use std::path::Path;
use std::time::Duration;

/// Per-attempt limit for `RunRetentionPass`, independent of `--no-retry`.
///
/// The engine serializes operator passes with hourly sweeps behind one lock,
/// and removing large home trees can take well over the generic 10s limit.
const RETENTION_PASS_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(10 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RetentionTarget {
    Executions,
    Attachments,
    CodexHomes,
    GrokHomes,
    AgyHomes,
}

impl RetentionTarget {
    fn to_proto(self) -> proto::RetentionTarget {
        match self {
            Self::Executions => proto::RetentionTarget::Executions,
            Self::Attachments => proto::RetentionTarget::Attachments,
            Self::CodexHomes => proto::RetentionTarget::CodexHomes,
            Self::GrokHomes => proto::RetentionTarget::GrokHomes,
            Self::AgyHomes => proto::RetentionTarget::AgyHomes,
        }
    }
}

pub(crate) struct RetentionPolicy {
    pub max_age_secs: i64,
    pub max_total_bytes: u64,
    pub keep_per_work_item: u32,
}

pub(crate) async fn run_retention_pass(
    socket: &Option<String>,
    state_root: Option<&Path>,
    target: RetentionTarget,
    policy: RetentionPolicy,
    dry_run: bool,
) -> Result<Option<proto::RetentionReport>> {
    let api = ApiClient::connect_for_state(socket, state_root, PermissionHint::CoordinatorAllowed).await?;
    let client = SettingsServiceClient::new(api.channel());
    match api
        .call_domain_outcome_with_attempt_timeout(
            "/boss.client.v1.SettingsService/RunRetentionPass",
            RETENTION_PASS_ATTEMPT_TIMEOUT,
            || {
                let mut client = client.clone();
                let body = proto::RunRetentionPassRequest {
                    target: target.to_proto() as i32,
                    policy: Some(proto::RetentionPolicy {
                        max_age_secs: policy.max_age_secs,
                        max_total_bytes: policy.max_total_bytes,
                        keep_per_work_item: policy.keep_per_work_item,
                    }),
                    dry_run,
                };
                async move { client.run_retention_pass(request(body)).await }
            },
        )
        .await?
    {
        ApiCallOutcome::Ok(response) => Ok(Some(response.into_inner().report.unwrap_or_default())),
        ApiCallOutcome::DisabledByFlag { flag, message } => {
            if flag == "client_operator_api" || flag == "operator_retention_pass" {
                Ok(None)
            } else {
                bail!("{message}")
            }
        }
    }
}
