use super::*;
use boss_feature_flags::OPERATOR_APP_UPDATE_FLAG;
use boss_protocol::{AppUpdateInput, AppUpdateOp};
use boss_protocol_client_operator::v1::*;

fn installing_result(attempt: &str) -> EngineToAppResponse {
    EngineToAppResponse::AppUpdate {
        result: Ok(AppUpdateResult {
            status: AppUpdatePhase::Installing,
            from: Some("1.0.1690".into()),
            to: Some("1.0.1711".into()),
            attempt: Some(attempt.into()),
            reason: None,
            app_version: "1.0.1690".into(),
        }),
    }
}

#[tokio::test]
async fn start_is_idempotent_and_status_includes_engine_version() {
    let (fixture, clients) = Fixture::start(LocalPeerClass::Operator, None).await;
    {
        let mut script = clients.hooks.app_update.lock().unwrap();
        script.next = Box::new(|request| match request {
            EngineToAppRequest::AppUpdate(AppUpdateInput { op: AppUpdateOp::Start }) => {
                Ok(installing_result("att_join"))
            }
            EngineToAppRequest::AppUpdate(AppUpdateInput {
                op: AppUpdateOp::Status,
            }) => Ok(installing_result("att_join")),
            other => panic!("unexpected request {other:?}"),
        });
    }
    let mut client = clients.hosts;
    let first = client
        .start_app_update(req(StartAppUpdateRequest { check_only: false }, None))
        .await
        .unwrap()
        .into_inner();
    let second = client
        .start_app_update(req(StartAppUpdateRequest { check_only: false }, None))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(first.status, AppUpdateStatus::Installing as i32);
    assert_eq!(second.status, AppUpdateStatus::Installing as i32);
    assert_eq!(first.attempt.as_deref(), Some("att_join"));
    assert_eq!(second.attempt.as_deref(), Some("att_join"));
    assert_eq!(first.engine_version, "1.0.0");
    assert_eq!(second.from.as_deref(), Some("1.0.1690"));
    assert_eq!(second.to.as_deref(), Some("1.0.1711"));
    let status = client
        .get_app_update_status(req(GetAppUpdateStatusRequest {}, None))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(status.status, AppUpdateStatus::Installing as i32);
    assert_eq!(status.engine_version, "1.0.0");
    let calls = clients.hooks.app_update.lock().unwrap().calls.clone();
    assert_eq!(
        calls
            .iter()
            .filter(|call| matches!(
                call,
                EngineToAppRequest::AppUpdate(AppUpdateInput { op: AppUpdateOp::Start })
            ))
            .count(),
        2
    );
    fixture.server.shutdown().await;
}

#[tokio::test]
async fn check_only_does_not_start_an_install() {
    let (fixture, clients) = Fixture::start(LocalPeerClass::Operator, None).await;
    {
        let mut script = clients.hooks.app_update.lock().unwrap();
        script.next = Box::new(|request| match request {
            EngineToAppRequest::AppUpdate(AppUpdateInput { op: AppUpdateOp::Check }) => {
                Ok(EngineToAppResponse::AppUpdate {
                    result: Ok(AppUpdateResult {
                        status: AppUpdatePhase::Available,
                        from: Some("1.0.0".into()),
                        to: Some("1.0.1".into()),
                        attempt: None,
                        reason: None,
                        app_version: "1.0.0".into(),
                    }),
                })
            }
            other => panic!("check_only must not send {other:?}"),
        });
    }
    let mut client = clients.hosts;
    let reply = client
        .start_app_update(req(StartAppUpdateRequest { check_only: true }, None))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(reply.status, AppUpdateStatus::Available as i32);
    assert_eq!(reply.to.as_deref(), Some("1.0.1"));
    fixture.server.shutdown().await;
}

#[tokio::test]
async fn rollback_is_reported_as_rolled_back() {
    let (fixture, clients) = Fixture::start(LocalPeerClass::Operator, None).await;
    {
        let mut script = clients.hooks.app_update.lock().unwrap();
        script.next = Box::new(|_| {
            Ok(EngineToAppResponse::AppUpdate {
                result: Ok(AppUpdateResult {
                    status: AppUpdatePhase::RolledBack,
                    from: Some("1.0.1711".into()),
                    to: Some("1.0.1690".into()),
                    attempt: Some("att_rb".into()),
                    reason: Some("first launch failed".into()),
                    app_version: "1.0.1690".into(),
                }),
            })
        });
    }
    let mut client = clients.hosts;
    let reply = client
        .start_app_update(req(StartAppUpdateRequest { check_only: false }, None))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(reply.status, AppUpdateStatus::RolledBack as i32);
    assert_eq!(reply.reason.as_deref(), Some("first launch failed"));
    fixture.server.shutdown().await;
}

#[tokio::test]
async fn workers_and_devices_are_refused() {
    let (worker, mut worker_clients) = Fixture::start(LocalPeerClass::Worker, None).await;
    let worker_err = worker_clients
        .hosts
        .start_app_update(req(StartAppUpdateRequest { check_only: false }, None))
        .await
        .unwrap_err();
    assert_eq!(worker_err.code(), Code::PermissionDenied);
    worker.server.shutdown().await;

    let (device, mut device_clients) = Fixture::start(LocalPeerClass::Operator, None).await;
    let token = device.paired_token();
    let remote_err = device_clients
        .hosts_remote
        .start_app_update(req(StartAppUpdateRequest { check_only: false }, Some(&token)))
        .await
        .unwrap_err();
    assert_eq!(remote_err.code(), Code::PermissionDenied);
    assert!(remote_err.message().contains("paired devices"));
    device.server.shutdown().await;
}

#[tokio::test]
async fn kill_switch_refuses_with_flag_trailer() {
    let (fixture, clients) = Fixture::start(LocalPeerClass::Operator, None).await;
    fixture.flags.set(OPERATOR_APP_UPDATE_FLAG, false).unwrap();
    let mut client = clients.hosts;
    let err = client
        .start_app_update(req(StartAppUpdateRequest { check_only: false }, None))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition);
    assert_eq!(
        err.metadata().get(DISABLED_FLAG_TRAILER).unwrap(),
        OPERATOR_APP_UPDATE_FLAG
    );
    fixture.server.shutdown().await;
}

#[tokio::test]
async fn app_not_registered_is_failed_precondition() {
    let (fixture, clients) = Fixture::start(LocalPeerClass::Operator, None).await;
    {
        let mut script = clients.hooks.app_update.lock().unwrap();
        script.next = Box::new(|_| {
            Err(Box::new(Status::failed_precondition(format!(
                "{} — launch (or relaunch) the Boss app (`open -a Boss`) and try again",
                boss_protocol::NO_APP_SESSION_MESSAGE
            ))))
        });
    }
    let mut client = clients.hosts;
    let err = client
        .start_app_update(req(StartAppUpdateRequest { check_only: false }, None))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition);
    assert!(err.message().contains("open -a Boss"));
    fixture.server.shutdown().await;
}
