//! Request-backed RPCs must reach the runtime's event-aware admission.
use super::*;
use boss_feature_flags::CLIENT_OPERATOR_API_FLAG;
use boss_protocol_client_operator::v1::{RetryCiJobRequest, SetDispatchConcurrencyRequest};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[tokio::test]
async fn background_retry_and_concurrency_defer_to_request_admission_or_flag_fallback() {
    let (fixture, mut clients) = Fixture::start(LocalPeerClass::Coordinator, Some(std::process::id() as i32)).await;
    let active_event = Arc::new(AtomicBool::new(true));
    let calls = Arc::new(AtomicUsize::new(0));
    let event = active_event.clone();
    let admissions = calls.clone();
    *clients.hooks.admit_denial.lock().unwrap() = Some(Box::new(move |request| {
        admissions.fetch_add(1, Ordering::SeqCst);
        match request {
            FrontendRequest::GetDispatchConcurrency => None,
            FrontendRequest::RetryCiJob { .. } if event.load(Ordering::SeqCst) => None,
            _ => Some("background event required".into()),
        }
    }));

    for enabled in [true, false] {
        fixture.flags.set(CLIENT_OPERATOR_API_FLAG, enabled).unwrap();
        for has_event in [true, false] {
            active_event.store(has_event, Ordering::SeqCst);
            let before = calls.load(Ordering::SeqCst);
            let retry = clients
                .ci
                .retry_ci_job(req(
                    RetryCiJobRequest {
                        pr: "mono#1".into(),
                        job: "checks".into(),
                        reason: "disk full".into(),
                    },
                    None,
                ))
                .await;
            if !enabled {
                let status = retry.unwrap_err();
                assert_eq!(
                    status.metadata().get(DISABLED_FLAG_TRAILER).unwrap(),
                    CLIENT_OPERATOR_API_FLAG
                );
                assert_eq!(calls.load(Ordering::SeqCst), before);
            } else if has_event {
                assert_eq!(retry.unwrap().into_inner().receipt.unwrap().reason, "disk full");
                assert_eq!(calls.load(Ordering::SeqCst), before + 1);
            } else {
                assert_eq!(retry.unwrap_err().code(), Code::PermissionDenied);
                assert_eq!(calls.load(Ordering::SeqCst), before + 1);
            }
        }
        for limit in [None, Some(8)] {
            let result = clients
                .hosts
                .set_dispatch_concurrency(req(SetDispatchConcurrencyRequest { limit }, None))
                .await;
            if !enabled {
                assert_eq!(
                    result.unwrap_err().metadata().get(DISABLED_FLAG_TRAILER).unwrap(),
                    CLIENT_OPERATOR_API_FLAG
                );
            } else if limit.is_none() {
                assert_eq!(result.unwrap().into_inner().limit, 4);
            } else {
                assert_eq!(result.unwrap_err().code(), Code::PermissionDenied);
            }
        }
    }
    fixture.server.shutdown().await;
}

#[tokio::test]
async fn request_backed_policies_still_refuse_workers_and_devices() {
    let (fixture, mut clients) = Fixture::start(LocalPeerClass::Worker, None).await;
    let token = fixture.paired_token();
    for enabled in [true, false] {
        fixture.flags.set(CLIENT_OPERATOR_API_FLAG, enabled).unwrap();
        for remote in [false, true] {
            let ci = if remote {
                &mut clients.ci_remote
            } else {
                &mut clients.ci
            };
            let auth = remote.then_some(token.as_str());
            let status = ci
                .retry_ci_job(req(
                    RetryCiJobRequest {
                        pr: "mono#1".into(),
                        job: "checks".into(),
                        reason: "disk full".into(),
                    },
                    auth,
                ))
                .await
                .unwrap_err();
            assert_eq!(status.code(), Code::PermissionDenied);
            let settings = if remote {
                &mut clients.hosts_remote
            } else {
                &mut clients.hosts
            };
            for limit in [None, Some(8)] {
                let status = settings
                    .set_dispatch_concurrency(req(SetDispatchConcurrencyRequest { limit }, auth))
                    .await
                    .unwrap_err();
                assert_eq!(status.code(), Code::PermissionDenied);
            }
        }
    }
    fixture.server.shutdown().await;
}
