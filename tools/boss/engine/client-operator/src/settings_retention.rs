//! On-demand retention over the typed operator API.
//!
//! The engine runs the same pass implementations as its hourly sweep, under
//! the same lock. The `operator_retention_pass` switch returns a
//! disabled-by-flag response so `bossctl` can run its previous in-process
//! path while that path still exists.

use crate::{OperatorRuntime, RetentionPassPolicy, RetentionPassReport, RetentionPassTarget};
use boss_client_grpc::{AuthMode, LocalAccess, MethodPolicy, disabled_by_flag_status};
use boss_feature_flags::{CLIENT_OPERATOR_API_FLAG, OPERATOR_RETENTION_PASS_FLAG};
use boss_protocol::CoordinatorAccess;
use boss_protocol_client_operator::v1::{self as proto};
use std::sync::Arc;
use tonic::{Request, Response, Status};

pub const POLICIES: &[MethodPolicy] = &[MethodPolicy {
    path: "/boss.client.v1.SettingsService/RunRetentionPass",
    auth_mode: AuthMode::Standard,
    device_allowed: false,
    local_access: LocalAccess::CoordinatorPolicy {
        access: CoordinatorAccess::Allow,
        is_read: false,
    },
    kill_switch: Some(CLIENT_OPERATOR_API_FLAG),
}];

fn target_from_proto(target: i32) -> Result<RetentionPassTarget, Box<Status>> {
    match proto::RetentionTarget::try_from(target) {
        Ok(proto::RetentionTarget::Executions) => Ok(RetentionPassTarget::Executions),
        Ok(proto::RetentionTarget::Attachments) => Ok(RetentionPassTarget::Attachments),
        Ok(proto::RetentionTarget::CodexHomes) => Ok(RetentionPassTarget::CodexHomes),
        Ok(proto::RetentionTarget::GrokHomes) => Ok(RetentionPassTarget::GrokHomes),
        Ok(proto::RetentionTarget::AgyHomes) => Ok(RetentionPassTarget::AgyHomes),
        Ok(proto::RetentionTarget::Unspecified) | Err(_) => {
            Err(Box::new(Status::invalid_argument("retention target is required")))
        }
    }
}

fn report_to_proto(report: RetentionPassReport) -> proto::RetentionReport {
    proto::RetentionReport {
        scanned: report.scanned,
        deleted: report.deleted,
        deleted_bytes: report.deleted_bytes,
        skipped_live: report.skipped_live,
        kept_in_policy: report.kept_in_policy,
        errors: report.errors,
        already_absent: report.already_absent,
        kept_for_transcripts: report.kept_for_transcripts,
        kept_for_transcripts_bytes: report.kept_for_transcripts_bytes,
        reclaimed_rows: report.reclaimed_rows,
        deleted_blobs: report.deleted_blobs,
        reclaimed_bytes: report.reclaimed_bytes,
        orphans_deleted: report.orphans_deleted,
        driver_homes_reclaimed: report.driver_homes_reclaimed,
    }
}

pub(crate) async fn run_retention_pass(
    runtime: &Arc<dyn OperatorRuntime>,
    request: Request<proto::RunRetentionPassRequest>,
) -> Result<Response<proto::RunRetentionPassResponse>, Box<Status>> {
    if !runtime.retention_pass_enabled() {
        return Err(Box::new(disabled_by_flag_status(OPERATOR_RETENTION_PASS_FLAG)));
    }
    let body = request.into_inner();
    let target = target_from_proto(body.target)?;
    let policy = body.policy.map(|policy| RetentionPassPolicy {
        max_age_secs: policy.max_age_secs,
        max_total_bytes: policy.max_total_bytes,
        keep_per_work_item: policy.keep_per_work_item,
    });
    let report = runtime.run_retention_pass(target, policy, body.dry_run).await?;
    Ok(Response::new(proto::RunRetentionPassResponse {
        report: Some(report_to_proto(report)),
    }))
}
