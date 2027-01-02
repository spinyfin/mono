//! CI job log/retry and review start, drivers, and merge-click handlers over
//! a dispatching runtime.

use std::sync::{Arc, Mutex};

use boss_client_operator::MergeReviewServiceImpl;
use boss_client_operator_test_support::{RuntimeExtension, TestRuntime};
use boss_protocol::{
    BranchNaming, CiJobFailureClassification, CiJobLogExcerpt, CiJobRetryReceipt, ExecutionKind, ExecutionStatus,
    FrontendEvent, FrontendRequest, GatekeeperRefusal, MergeClickHistoryReport, ReviewDrivers, WorkExecution,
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

struct ReviewExt {
    drivers: Mutex<ReviewDrivers>,
}

fn sample_execution() -> WorkExecution {
    WorkExecution::builder()
        .id("exec-one")
        .work_item_id("chore-example")
        .repo_remote_url("https://github.com/example/repo")
        .kind(ExecutionKind::PrReview)
        .status(ExecutionStatus::Ready)
        .created_at("1700000000")
        .branch_naming(BranchNaming::BossExecPrefix)
        .build()
}

#[async_trait::async_trait]
impl RuntimeExtension for ReviewExt {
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
            FrontendRequest::TriggerPrReview { pr_number: 1, .. } => FrontendEvent::WorkError {
                message: "review-pool reservation capacity exhausted".into(),
            },
            FrontendRequest::TriggerPrReview { .. } => FrontendEvent::PrReviewTriggered {
                execution: sample_execution(),
                work_item_id: "chore-example".into(),
                pr_url: "https://github.com/example/repo/pull/42".into(),
                batch_id: Some("batch-example".into()),
                batch_generation: Some(2),
                batch_execution_ids: vec!["exec-one".into(), "exec-two".into(), "exec-three".into()],
                already_active: false,
            },
            FrontendRequest::GetReviewDrivers => FrontendEvent::ReviewDriversResult {
                current: self.drivers.lock().unwrap().clone(),
                eligible: vec!["agy".into(), "claude".into(), "codex".into()],
            },
            FrontendRequest::SetReviewDrivers { drivers } => {
                *self.drivers.lock().unwrap() = drivers.clone();
                FrontendEvent::ReviewDriversResult {
                    current: drivers,
                    eligible: vec!["agy".into(), "claude".into(), "codex".into()],
                }
            }
            FrontendRequest::GetMergeClickHistory { filter } => FrontendEvent::MergeClickHistory {
                report: MergeClickHistoryReport {
                    filter,
                    ..MergeClickHistoryReport::default()
                },
            },
            other => FrontendEvent::Error {
                message: format!("unexpected {other:?}"),
            },
        })
    }
}

fn service(extension: Arc<dyn RuntimeExtension>) -> (tempfile::TempDir, MergeReviewServiceImpl) {
    let dir = tempfile::tempdir().unwrap();
    let db = WorkDb::open(dir.path().join("state.db")).unwrap();
    let runtime = Arc::new(TestRuntime::new(db).with_extension(extension));
    (dir, MergeReviewServiceImpl::new(runtime))
}

fn review_service() -> (tempfile::TempDir, MergeReviewServiceImpl) {
    service(Arc::new(ReviewExt {
        drivers: Mutex::new(ReviewDrivers::default()),
    }))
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

#[tokio::test]
async fn trigger_pr_review_maps_an_admitted_batch_and_a_capacity_error() {
    let (_dir, service) = review_service();
    let admitted = service
        .trigger_pr_review(Request::new(proto::TriggerPrReviewRequest {
            pr_number: 42,
            repo: Some("example/repo".into()),
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(admitted.work_item_id, "chore-example");
    assert_eq!(admitted.batch_id.as_deref(), Some("batch-example"));
    assert_eq!(admitted.batch_execution_ids.len(), 3);

    let error = service
        .trigger_pr_review(Request::new(proto::TriggerPrReviewRequest {
            pr_number: 1,
            repo: None,
        }))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::FailedPrecondition);
    assert!(
        error.message().starts_with("engine rejected review start:"),
        "{}",
        error.message()
    );
}

#[tokio::test]
async fn get_and_set_review_drivers_round_trip() {
    let (_dir, service) = review_service();
    let got = service
        .get_review_drivers(Request::new(proto::GetReviewDriversRequest {}))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(got.current.as_ref().unwrap().first, "claude");
    assert_eq!(got.eligible, ["agy", "claude", "codex"]);

    let set = service
        .set_review_drivers(Request::new(proto::SetReviewDriversRequest {
            drivers: Some(proto::ReviewDrivers {
                first: "codex".into(),
                second: "agy".into(),
            }),
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(set.current.unwrap().second, "agy");
}

#[tokio::test]
async fn missing_review_drivers_is_invalid_argument() {
    let (_dir, service) = review_service();
    let error = service
        .set_review_drivers(Request::new(proto::SetReviewDriversRequest { drivers: None }))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::InvalidArgument);
}

#[tokio::test]
async fn list_merge_clicks_echoes_the_filter() {
    let (_dir, service) = review_service();
    let listed = service
        .list_merge_clicks(Request::new(proto::ListMergeClicksRequest {
            filter: Some(proto::MergeClickHistoryFilter {
                work_item_id: Some("task_1".into()),
                pr: None,
                since_epoch_ms: None,
                until_epoch_ms: None,
                limit: Some(10),
            }),
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        listed.report.unwrap().filter.unwrap().work_item_id.as_deref(),
        Some("task_1")
    );
}
