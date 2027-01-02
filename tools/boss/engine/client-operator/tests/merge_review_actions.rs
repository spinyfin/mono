//! CI job log and retry handlers.

use std::sync::Arc;

use boss_client_operator::MergeReviewServiceImpl;
use boss_client_operator_test_support::{RuntimeExtension, TestRuntime};
use boss_protocol::{
    CiJobFailureClassification, CiJobLogExcerpt, CiJobRetryReceipt, FrontendEvent, FrontendRequest, GatekeeperRefusal,
};
use boss_protocol_client_convert::{ci_job_log_from_proto, ci_retry_receipt_from_proto};
use boss_protocol_client_operator::v1 as proto;
use boss_protocol_client_operator::v1::merge_review_service_server::MergeReviewService;
use boss_work_db::WorkDb;
use tonic::{Code, Request, Status};

struct FixtureCi;

fn sample_log() -> CiJobLogExcerpt {
    CiJobLogExcerpt::builder()
        .classification(
            CiJobFailureClassification::builder()
                .verdict("infra")
                .source("live")
                .build(),
        )
        .conclusion("FAILURE")
        .job_name("bazel-build-test")
        .pr_url("https://github.com/spinyfin/mono/pull/1")
        .provider("buildkite")
        .url("https://buildkite.com/spinyfin/mono/builds/1")
        .build()
}

fn sample_receipt(reason: String) -> CiJobRetryReceipt {
    CiJobRetryReceipt::builder()
        .classification_verdict("infra")
        .evidence("disk full")
        .job_id("job-1")
        .job_name("bazel-build-test")
        .pr_url("https://github.com/spinyfin/mono/pull/1")
        .provider_output("retried")
        .reason(reason)
        .build()
}

#[async_trait::async_trait]
impl RuntimeExtension for FixtureCi {
    fn live_metrics(&self) -> Vec<boss_protocol::MetricLiveEntry> {
        Vec::new()
    }
    fn reset_live_metrics(&self, _name: Option<&str>) -> (u64, u64) {
        (0, 0)
    }
    async fn run_retention_pass(
        &self,
        _target: boss_client_operator::RetentionPassTarget,
        _policy: Option<boss_client_operator::RetentionPassPolicy>,
        _dry_run: bool,
    ) -> Result<boss_client_operator::RetentionPassReport, Box<Status>> {
        Err(Box::new(Status::unimplemented("unused")))
    }
    async fn dispatch_local_request(
        &self,
        _peer_pid: Option<i32>,
        request: FrontendRequest,
    ) -> Result<FrontendEvent, Box<Status>> {
        Ok(match request {
            FrontendRequest::ReadCiJobLog { .. } => FrontendEvent::CiJobLog { log: sample_log() },
            FrontendRequest::RetryCiJob { reason, .. } => FrontendEvent::CiJobRetried {
                receipt: sample_receipt(reason),
            },
            other => {
                return Err(Box::new(Status::unimplemented(format!("unexpected {other:?}"))));
            }
        })
    }
}

struct ErrorCi;

#[async_trait::async_trait]
impl RuntimeExtension for ErrorCi {
    fn live_metrics(&self) -> Vec<boss_protocol::MetricLiveEntry> {
        Vec::new()
    }
    fn reset_live_metrics(&self, _name: Option<&str>) -> (u64, u64) {
        (0, 0)
    }
    async fn run_retention_pass(
        &self,
        _target: boss_client_operator::RetentionPassTarget,
        _policy: Option<boss_client_operator::RetentionPassPolicy>,
        _dry_run: bool,
    ) -> Result<boss_client_operator::RetentionPassReport, Box<Status>> {
        Err(Box::new(Status::unimplemented("unused")))
    }
    async fn dispatch_local_request(
        &self,
        _peer_pid: Option<i32>,
        request: FrontendRequest,
    ) -> Result<FrontendEvent, Box<Status>> {
        Ok(match request {
            FrontendRequest::ReadCiJobLog { .. } => FrontendEvent::WorkError {
                message: "no log".into(),
            },
            FrontendRequest::RetryCiJob { .. } => FrontendEvent::GatekeeperRejected {
                event_id: Some("gke_1".into()),
                reason: GatekeeperRefusal::HumanOnly,
                message: "human only".into(),
            },
            other => FixtureCi.dispatch_local_request(None, other).await?,
        })
    }
}

fn service(extension: Arc<dyn RuntimeExtension>) -> (tempfile::TempDir, MergeReviewServiceImpl) {
    let dir = tempfile::tempdir().unwrap();
    let db = WorkDb::open(dir.path().join("state.db")).unwrap();
    let runtime = Arc::new(TestRuntime::new(db).with_extension(extension));
    (dir, MergeReviewServiceImpl::new(runtime))
}

#[tokio::test]
async fn read_ci_job_log_returns_excerpt() {
    let (_dir, service) = service(Arc::new(FixtureCi));
    let log = ci_job_log_from_proto(
        service
            .read_ci_job_log(Request::new(proto::ReadCiJobLogRequest {
                run_id: None,
                pr: "https://github.com/spinyfin/mono/pull/1".into(),
                job: None,
            }))
            .await
            .unwrap()
            .into_inner()
            .log
            .unwrap(),
    )
    .unwrap();
    assert_eq!(log.job_name, "bazel-build-test");
    assert_eq!(log.classification.verdict, "infra");
}

#[tokio::test]
async fn retry_ci_job_echoes_reason() {
    let (_dir, service) = service(Arc::new(FixtureCi));
    let receipt = ci_retry_receipt_from_proto(
        service
            .retry_ci_job(Request::new(proto::RetryCiJobRequest {
                pr: "https://github.com/spinyfin/mono/pull/1".into(),
                job: "job-1".into(),
                reason: "disk".into(),
            }))
            .await
            .unwrap()
            .into_inner()
            .receipt
            .unwrap(),
    )
    .unwrap();
    assert_eq!(receipt.reason, "disk");
    assert_eq!(receipt.job_id, "job-1");
}

#[tokio::test]
async fn read_ci_job_log_maps_work_error() {
    let (_dir, service) = service(Arc::new(ErrorCi));
    let error = service
        .read_ci_job_log(Request::new(proto::ReadCiJobLogRequest {
            run_id: None,
            pr: "https://github.com/spinyfin/mono/pull/1".into(),
            job: None,
        }))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::FailedPrecondition);
    assert_eq!(error.message(), "no log");
}

#[tokio::test]
async fn retry_ci_job_maps_gatekeeper_rejected() {
    let (_dir, service) = service(Arc::new(ErrorCi));
    let error = service
        .retry_ci_job(Request::new(proto::RetryCiJobRequest {
            pr: "https://github.com/spinyfin/mono/pull/1".into(),
            job: String::new(),
            reason: "disk".into(),
        }))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::FailedPrecondition);
    assert_eq!(error.message(), "refused (HumanOnly): human only");
}
