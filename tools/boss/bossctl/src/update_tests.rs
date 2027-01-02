use std::sync::Mutex;

use boss_protocol_client_operator::v1::settings_service_server::{SettingsService, SettingsServiceServer};
use boss_protocol_client_operator::v1::{
    AddHostRequest, AddHostResponse, AutomationPauseState, DispatchFocusState, DispatchPauseState,
    DriverTrafficResponse, GetConditionsRequest, GetConditionsResponse, GetDispatchStateRequest,
    GetDispatchStateResponse, GetDriverTrafficRequest, GetGithubApiUsageRequest, GetGithubApiUsageResponse,
    GetHostLoadRequest, GetHostLoadResponse, GetHostRequest, GetHostResponse, GetStuckReportRequest,
    GetStuckReportResponse, ListFeatureFlagsRequest, ListFeatureFlagsResponse, ListHostsRequest, ListHostsResponse,
    ListMetricsRequest, ListMetricsResponse, ProbeHostRequest, ProbeHostResponse, RemoveHostRequest,
    RemoveHostResponse, ResetMetricsRequest, ResetMetricsResponse, RunRetentionPassRequest, RunRetentionPassResponse,
    SetAutomationPausedRequest, SetBedrockMaxWorkersRequest, SetBedrockMonthlyBudgetRequest,
    SetDispatchConcurrencyRequest, SetDispatchConcurrencyResponse, SetDispatchPausedRequest,
    SetDriverPacingOverrideRequest, SetDriverTrafficLevelRequest, SetDriverTrafficSplitRequest, SetFeatureFlagRequest,
    SetFeatureFlagResponse, SetHostEnabledRequest, SetHostEnabledResponse, SetOpenRouterMaxWorkersRequest,
    SetOpenRouterWeeklyBudgetRequest, SetSettingRequest, SetSettingResponse, UnsetFeatureFlagRequest,
    UpdateDispatchFocusRequest, UpdateHostTagsRequest, UpdateHostTagsResponse,
};
use tokio::net::UnixListener;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio_stream::wrappers::UnixListenerStream;
use tonic::{Request, Response, Status};

use super::*;

fn snap(status: AppUpdateStatus, app: &str, engine: &str) -> AppUpdateResponse {
    AppUpdateResponse {
        status: status.into(),
        app_version: app.into(),
        engine_version: engine.into(),
        ..Default::default()
    }
}

/// The old app's view of the install it is about to restart into.
fn restarting() -> AppUpdateResponse {
    AppUpdateResponse {
        from: Some("1.0.0".into()),
        to: Some("1.0.99".into()),
        attempt: Some("att_1".into()),
        ..snap(AppUpdateStatus::Restarting, "1.0.0", "1.0.0")
    }
}

/// Answers status calls from `statuses` in order, repeating the last one. With
/// none, a status call never returns.
#[derive(Default)]
struct FakeSettings {
    statuses: Mutex<Vec<AppUpdateResponse>>,
    polled: std::sync::Arc<Notify>,
}

#[tonic::async_trait]
impl SettingsService for FakeSettings {
    async fn start_app_update(&self, _: Request<StartAppUpdateRequest>) -> Result<Response<AppUpdateResponse>, Status> {
        Ok(Response::new(snap(AppUpdateStatus::Checking, "1.0.0", "1.0.0")))
    }

    async fn get_app_update_status(
        &self,
        _: Request<GetAppUpdateStatusRequest>,
    ) -> Result<Response<AppUpdateResponse>, Status> {
        let next = {
            let mut statuses = self.statuses.lock().unwrap();
            match statuses.len() {
                0 => None,
                1 => Some(statuses[0].clone()),
                _ => Some(statuses.remove(0)),
            }
        };
        self.polled.notify_one();
        match next {
            Some(status) => Ok(Response::new(status)),
            None => std::future::pending().await,
        }
    }

    async fn list_hosts(&self, _: Request<ListHostsRequest>) -> Result<Response<ListHostsResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn get_host(&self, _: Request<GetHostRequest>) -> Result<Response<GetHostResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn add_host(&self, _: Request<AddHostRequest>) -> Result<Response<AddHostResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn probe_host(&self, _: Request<ProbeHostRequest>) -> Result<Response<ProbeHostResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn remove_host(&self, _: Request<RemoveHostRequest>) -> Result<Response<RemoveHostResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn set_host_enabled(
        &self,
        _: Request<SetHostEnabledRequest>,
    ) -> Result<Response<SetHostEnabledResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn update_host_tags(
        &self,
        _: Request<UpdateHostTagsRequest>,
    ) -> Result<Response<UpdateHostTagsResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn list_metrics(&self, _: Request<ListMetricsRequest>) -> Result<Response<ListMetricsResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn reset_metrics(&self, _: Request<ResetMetricsRequest>) -> Result<Response<ResetMetricsResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn get_github_api_usage(
        &self,
        _: Request<GetGithubApiUsageRequest>,
    ) -> Result<Response<GetGithubApiUsageResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn get_host_load(&self, _: Request<GetHostLoadRequest>) -> Result<Response<GetHostLoadResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn run_retention_pass(
        &self,
        _: Request<RunRetentionPassRequest>,
    ) -> Result<Response<RunRetentionPassResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }
    async fn get_dispatch_state(
        &self,
        _: Request<GetDispatchStateRequest>,
    ) -> Result<Response<GetDispatchStateResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn set_dispatch_paused(
        &self,
        _: Request<SetDispatchPausedRequest>,
    ) -> Result<Response<DispatchPauseState>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn set_automation_paused(
        &self,
        _: Request<SetAutomationPausedRequest>,
    ) -> Result<Response<AutomationPauseState>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn update_dispatch_focus(
        &self,
        _: Request<UpdateDispatchFocusRequest>,
    ) -> Result<Response<DispatchFocusState>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn set_dispatch_concurrency(
        &self,
        _: Request<SetDispatchConcurrencyRequest>,
    ) -> Result<Response<SetDispatchConcurrencyResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn get_conditions(
        &self,
        _: Request<GetConditionsRequest>,
    ) -> Result<Response<GetConditionsResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn get_stuck_report(
        &self,
        _: Request<GetStuckReportRequest>,
    ) -> Result<Response<GetStuckReportResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn set_setting(&self, _: Request<SetSettingRequest>) -> Result<Response<SetSettingResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn list_feature_flags(
        &self,
        _: Request<ListFeatureFlagsRequest>,
    ) -> Result<Response<ListFeatureFlagsResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn set_feature_flag(
        &self,
        _: Request<SetFeatureFlagRequest>,
    ) -> Result<Response<SetFeatureFlagResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn unset_feature_flag(
        &self,
        _: Request<UnsetFeatureFlagRequest>,
    ) -> Result<Response<SetFeatureFlagResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn get_driver_traffic(
        &self,
        _: Request<GetDriverTrafficRequest>,
    ) -> Result<Response<DriverTrafficResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn set_driver_traffic_level(
        &self,
        _: Request<SetDriverTrafficLevelRequest>,
    ) -> Result<Response<DriverTrafficResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn set_driver_traffic_split(
        &self,
        _: Request<SetDriverTrafficSplitRequest>,
    ) -> Result<Response<DriverTrafficResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn set_driver_pacing_override(
        &self,
        _: Request<SetDriverPacingOverrideRequest>,
    ) -> Result<Response<DriverTrafficResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn set_bedrock_max_workers(
        &self,
        _: Request<SetBedrockMaxWorkersRequest>,
    ) -> Result<Response<DriverTrafficResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn set_open_router_weekly_budget(
        &self,
        _: Request<SetOpenRouterWeeklyBudgetRequest>,
    ) -> Result<Response<DriverTrafficResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn set_bedrock_monthly_budget(
        &self,
        _: Request<SetBedrockMonthlyBudgetRequest>,
    ) -> Result<Response<DriverTrafficResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn set_open_router_max_workers(
        &self,
        _: Request<SetOpenRouterMaxWorkersRequest>,
    ) -> Result<Response<DriverTrafficResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }
}

/// One engine instance: a frontend socket and the gRPC socket beside it.
struct Engine {
    _frontend: UnixListener,
    server: JoinHandle<Result<(), tonic::transport::Error>>,
}

impl Engine {
    fn serve(dir: &std::path::Path, statuses: Vec<AppUpdateResponse>) -> (Self, std::sync::Arc<Notify>) {
        let fake = FakeSettings {
            statuses: Mutex::new(statuses),
            ..FakeSettings::default()
        };
        let polled = fake.polled.clone();
        let frontend = UnixListener::bind(dir.join("e.sock")).unwrap();
        let grpc = UnixListener::bind(dir.join("e.grpc.sock")).unwrap();
        let server = tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(SettingsServiceServer::new(fake))
                .serve_with_incoming(UnixListenerStream::new(grpc)),
        );
        let engine = Self {
            _frontend: frontend,
            server,
        };
        (engine, polled)
    }

    async fn stop(self, dir: &std::path::Path) {
        self.server.abort();
        let _ = self.server.await;
        std::fs::remove_file(dir.join("e.sock")).unwrap();
        std::fs::remove_file(dir.join("e.grpc.sock")).unwrap();
    }
}

fn socket(dir: &tempfile::TempDir) -> Option<String> {
    Some(dir.path().join("e.sock").to_str().unwrap().to_owned())
}

/// Run the wait while the engine is replaced by one serving `after`.
async fn replace_engine_during_wait(after: Vec<AppUpdateResponse>) -> Report {
    let dir = tempfile::tempdir().unwrap();
    let path = socket(&dir);
    let (old, polled) = Engine::serve(dir.path(), vec![restarting()]);
    let replace = async {
        polled.notified().await;
        // Let the reply reach the client, then stay down for a poll or two.
        sleep(POLL_INTERVAL / 2).await;
        old.stop(dir.path()).await;
        sleep(POLL_INTERVAL * 2).await;
        Engine::serve(dir.path(), after).0
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    let (report, _new) = tokio::join!(drive(&path, false, deadline), replace);
    report
}

#[tokio::test]
async fn engine_replaced_during_wait_succeeds_on_the_new_version() {
    let report = replace_engine_during_wait(vec![
        // The new app registers before the old engine is replaced.
        snap(AppUpdateStatus::Idle, "1.0.99", "1.0.0"),
        snap(AppUpdateStatus::Idle, "1.0.99", "1.0.99-abc"),
    ])
    .await;

    assert_eq!(report.error, None);
    assert_eq!(report.snapshot.status, "up_to_date");
    assert_eq!(report.snapshot.from.as_deref(), Some("1.0.0"));
    assert_eq!(report.snapshot.to.as_deref(), Some("1.0.99"));
    assert_eq!(report.snapshot.attempt.as_deref(), Some("att_1"));
    assert_eq!(report.snapshot.engine_version, "1.0.99-abc");
}

#[tokio::test]
async fn old_version_relaunching_with_a_rollback_fails_with_its_reason() {
    let report = replace_engine_during_wait(vec![AppUpdateResponse {
        reason: Some("first launch failed".into()),
        from: Some("1.0.0".into()),
        to: Some("1.0.99".into()),
        attempt: Some("att_1".into()),
        ..snap(AppUpdateStatus::RolledBack, "1.0.0", "1.0.0")
    }])
    .await;

    assert_eq!(report.error.as_deref(), Some("first launch failed"));
    assert_eq!(report.snapshot.status, "rolled_back");
    assert_eq!(report.snapshot.to.as_deref(), Some("1.0.99"));
}

#[tokio::test]
async fn pending_status_call_ends_at_the_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let (_engine, _polled) = Engine::serve(dir.path(), Vec::new());
    let deadline = Instant::now() + Duration::from_secs(2);

    let report = timeout_at(
        deadline + Duration::from_secs(10),
        drive(&socket(&dir), false, deadline),
    )
    .await
    .expect("the wait must not outlive its deadline");

    assert!(report.error.unwrap().contains("timed out"));
    assert_eq!(report.snapshot.status, "failed");
    assert_eq!(report.snapshot.from, None);
    assert_eq!(report.snapshot.app_version, "1.0.0");
}

#[test]
fn a_failure_keeps_what_the_last_snapshot_said() {
    let last = UpdateSnapshot::from_proto(restarting());
    let report = fail(Some(last), "boom".into());

    assert_eq!(report.snapshot.status, "failed");
    assert_eq!(report.snapshot.from.as_deref(), Some("1.0.0"));
    assert_eq!(report.snapshot.to.as_deref(), Some("1.0.99"));
    assert_eq!(report.snapshot.attempt.as_deref(), Some("att_1"));
}

#[test]
fn check_treats_available_as_terminal_success() {
    let snapshot = UpdateSnapshot::from_proto(snap(AppUpdateStatus::Available, "1.0.0", "1.0.0"));
    assert!(is_settled(&snapshot, true, false));
    assert!(!is_settled(&snapshot, false, false));
}

#[test]
fn install_success_requires_matching_app_and_engine_versions() {
    let succeeded = |status, app, engine| {
        let mut snapshot = UpdateSnapshot::from_proto(snap(status, app, engine));
        snapshot.to = Some("1.0.99".into());
        install_succeeded(&snapshot)
    };
    assert!(succeeded(AppUpdateStatus::UpToDate, "1.0.99", "1.0.99-dev-abc"));
    assert!(!succeeded(AppUpdateStatus::UpToDate, "1.0.99", "unknown"));
    assert!(!succeeded(AppUpdateStatus::UpToDate, "1.0.0", "1.0.99"));
    assert!(!succeeded(AppUpdateStatus::RolledBack, "1.0.0", "1.0.0"));
}

#[test]
fn up_to_date_app_with_a_stale_engine_names_both_versions() {
    let snapshot = UpdateSnapshot::from_proto(snap(AppUpdateStatus::UpToDate, "1.0.99", "1.0.98"));
    let report = finish(false, snapshot);
    let error = report.error.expect("a stale engine is a failure");
    assert!(error.contains("1.0.99") && error.contains("1.0.98"), "{error}");
    assert_eq!(report.snapshot.status, "failed");
    assert_eq!(report.snapshot.reason, Some(error));
}

#[test]
fn poll_classifies_restart_and_too_old() {
    assert_eq!(
        classify_poll(
            Code::FailedPrecondition,
            &format!("{} — launch the Boss app", boss_protocol::NO_APP_SESSION_MESSAGE)
        ),
        PollClass::Restarting
    );
    assert_eq!(
        classify_poll(Code::Unavailable, "connection refused"),
        PollClass::Restarting
    );
    assert_eq!(
        classify_poll(Code::DeadlineExceeded, "app did not reply"),
        PollClass::Restarting
    );
    assert_eq!(classify_poll(Code::Unimplemented, "unknown method"), PollClass::TooOld);
    assert_eq!(classify_poll(Code::Internal, "boom"), PollClass::Failed);
}
