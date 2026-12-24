use crate::{
    CaptureService, CaptureTransportError,
    tests::{ID, OTHER, caller, expect_refused, request},
};
use boss_protocol::{CaptureJobState, CaptureRefusalCode, FrontendEvent, FrontendRequest};
use capture_client::{Host as Endpoint, Inventory};
use capture_protocol::{
    plan::{Capture, CapturePlan, WindowSelector},
    v1::{JobReference, job_reference::Key},
};
use capture_service::jobs::Limits;
use capture_test_support::{
    fake::{Root, request as fleet_request},
    server::{ALLOWED, HOST, Host, Pki},
};
use std::path::Path;

fn install(root: &Path, pki: &Pki, host: &Host, identity: &str) {
    let dir = root.join("capture");
    std::fs::create_dir_all(&dir).unwrap();
    let (cert, key) = pki.leaf(identity, false, false);
    for (name, value) in [("client.crt", cert), ("client.key", key), ("ca.crt", pki.0.pem())] {
        std::fs::write(dir.join(name), value).unwrap();
    }
    let inventory = Inventory {
        version: 1,
        hosts: vec![Endpoint {
            name: "sentinel-fleet-host".into(),
            endpoint: format!("https://{}", host.addr),
            server_name: HOST.into(),
            repositories: vec!["spinyfin/mono".into(), "mono".into()],
        }],
    };
    std::fs::write(dir.join("inventory.json"), serde_json::to_vec(&inventory).unwrap()).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn production_adapter_admits_omitted_and_explicit_timeouts_and_replays() {
    let pki = Pki::new();
    let fleet = Root::new();
    let jobs = fleet.open(Limits::default());
    let host = Host::start(&pki, Some(jobs.clone())).await;
    let root = tempfile::tempdir().unwrap();
    install(root.path(), &pki, &host, ALLOWED);
    let service = CaptureService::open(root.path(), None, true).unwrap();
    let caller = caller(root.path());
    for (id, explicit) in [(ID, false), (OTHER, true)] {
        let mut req = request(id);
        if let FrontendRequest::CaptureSubmit {
            build_timeout_ms,
            capture_timeout_ms,
            ..
        } = &mut req
            && explicit
        {
            *build_timeout_ms = Some(60_000);
            *capture_timeout_ms = Some(60_000);
        }
        let FrontendEvent::CaptureJob { job } = service.handle(&caller, req.clone()).await else {
            panic!("real service rejected valid timeouts");
        };
        assert_eq!(job.request_id, id);
        let mut cursor = job.cursor;
        loop {
            let result = service
                .handle(
                    &caller,
                    FrontendRequest::CaptureWatch {
                        run_id: caller.execution_id.clone(),
                        request_id: id.into(),
                        cursor,
                        timeout_ms: 30_000,
                    },
                )
                .await;
            let FrontendEvent::CaptureJob { job } = result else {
                panic!("real streaming watch failed: {result:?}");
            };
            if matches!(job.state, CaptureJobState::Succeeded | CaptureJobState::Failed) {
                break;
            }
            assert!(job.cursor > cursor);
            cursor = job.cursor;
        }
        assert!(
            jobs.get(
                ALLOWED,
                &JobReference {
                    key: Some(Key::RequestUuid(id.into()))
                }
            )
            .is_ok()
        );
        assert!(matches!(
            service.handle(&caller, req).await,
            FrontendEvent::CaptureJob { .. }
        ));
    }
    assert_eq!(fleet.script.launches(), 2);
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn selected_subset_is_the_service_plan_and_excludes_unneeded_capabilities() {
    let pki = Pki::new();
    let fleet = Root::new();
    fleet.script.pause_at("build");
    let jobs = fleet.open_with_modes(Limits::default(), vec!["app-produced-capture/1".into()]);
    let host = Host::start(&pki, Some(jobs.clone())).await;
    let root = tempfile::tempdir().unwrap();
    install(root.path(), &pki, &host, ALLOWED);
    let service = CaptureService::open(root.path(), None, true).unwrap();
    let mut req = request(ID);
    let FrontendRequest::CaptureSubmit {
        plan_json,
        selected_states,
        ..
    } = &mut req
    else {
        unreachable!()
    };
    let mut plan = CapturePlan::decode(plan_json.as_bytes()).unwrap();
    let mut window = plan.states[0].clone();
    window.name = "unselected".into();
    window.output_png = "unselected.png".into();
    window.capture = Capture::Window {
        driver: window.app.clone(),
        window: WindowSelector::ExactTitle("Main".into()),
    };
    plan.states.push(window);
    *plan_json = serde_json::to_string(&plan).unwrap();
    *selected_states = vec!["default".into()];
    assert!(matches!(
        service.handle(&caller(root.path()), req).await,
        FrontendEvent::CaptureJob { .. }
    ));
    fleet.script.wait_paused();
    let job = jobs
        .get(
            ALLOWED,
            &JobReference {
                key: Some(Key::RequestUuid(ID.into())),
            },
        )
        .unwrap();
    let submitted = std::fs::read(fleet.path("service/jobs").join(job.job_id).join("plan.json")).unwrap();
    let submitted = CapturePlan::decode(&submitted).unwrap();
    assert_eq!(submitted.states.len(), 1);
    assert_eq!(submitted.states[0].name, "default");
    fleet.script.release();
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn busy_health_and_authentication_failures_never_authorize_fallback_at_queue_expiry() {
    let pki = Pki::new();
    let fleet = Root::new();
    fleet.script.pause_at("build");
    let jobs = fleet.open(Limits::default());
    jobs.submit(ALLOWED, fleet_request(91)).unwrap();
    fleet.script.wait_paused();
    let host = Host::start(&pki, Some(jobs)).await;
    for (principal, expected) in [
        (ALLOWED, CaptureRefusalCode::Busy),
        ("urn:capture:client:not-authorized", CaptureRefusalCode::Unauthorized),
    ] {
        let root = tempfile::tempdir().unwrap();
        install(root.path(), &pki, &host, principal);
        let service = CaptureService::open(root.path(), None, true).unwrap();
        let mut req = request(ID);
        if let FrontendRequest::CaptureSubmit { wait_timeout_ms, .. } = &mut req {
            *wait_timeout_ms = 250;
        }
        expect_refused(service.handle(&caller(root.path()), req).await, expected);
    }
    fleet.script.release();
    host.stop().await;
}

#[test]
fn tonic_codes_and_ambiguous_deadlines_fail_closed() {
    for (code, expected) in [
        (tonic::Code::ResourceExhausted, "busy"),
        (tonic::Code::PermissionDenied, "auth"),
        (tonic::Code::Unauthenticated, "auth"),
        (tonic::Code::DeadlineExceeded, "invalid"),
    ] {
        let mapped = crate::runtime::map_router_error(
            tonic::Status::new(code, "sentinel /fleet/spool credential=private").into(),
        );
        assert!(matches!(
            (expected, mapped),
            ("busy", CaptureTransportError::Busy)
                | ("auth", CaptureTransportError::Unauthorized)
                | ("invalid", CaptureTransportError::Invalid(_))
        ));
    }
    assert!(matches!(
        crate::runtime::map_router_error(anyhow::anyhow!("no eligible capture host before queue deadline")),
        CaptureTransportError::Invalid(_)
    ));
    assert!(matches!(
        crate::runtime::map_router_error(capture_client::NotSubmitted.into()),
        CaptureTransportError::NotSubmitted
    ));
    // A status raised before journaling keeps its diagnosis under the marker.
    let marked = |code| {
        let error =
            anyhow::Error::from(tonic::Status::new(code, "source upload")).context(capture_client::NotSubmitted);
        crate::runtime::map_router_error(error)
    };
    assert!(matches!(
        marked(tonic::Code::PermissionDenied),
        CaptureTransportError::Unauthorized
    ));
    assert!(matches!(
        marked(tonic::Code::Unauthenticated),
        CaptureTransportError::Unauthorized
    ));
    assert!(matches!(
        marked(tonic::Code::ResourceExhausted),
        CaptureTransportError::Busy
    ));
    assert!(matches!(
        marked(tonic::Code::Internal),
        CaptureTransportError::NotSubmitted
    ));
    assert!(matches!(
        crate::runtime::map_router_error(capture_client::AdmissionFailure::Ambiguous.into()),
        CaptureTransportError::Unavailable
    ));
    assert!(matches!(
        crate::runtime::map_router_error(capture_client::AdmissionFailure::Incompatible.into()),
        CaptureTransportError::Incompatible
    ));
}

#[test]
fn selected_reuse_state_launches_its_declared_app_when_predecessor_was_skipped() {
    let mut plan = CapturePlan::decode(&capture_test_support::fake::plan(r#"{"mode":"window","driver":{"executable":{"kind":"path","root":"artifacts","path":"app"},"cwd":"."},"window":{"kind":"exact_title","value":"Main"}}"#)).unwrap();
    let mut second = plan.states[0].clone();
    second.name = "second".into();
    second.output_png = "second.png".into();
    second.reuse_previous_app = true;
    plan.states.push(second);
    let effective =
        crate::validation::effective_plan(&serde_json::to_string(&plan).unwrap(), &["second".into()]).unwrap();
    let plan = CapturePlan::decode(&effective).unwrap();
    assert_eq!(plan.states.len(), 1);
    assert!(!plan.states[0].reuse_previous_app);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn real_adapter_uploads_the_authenticated_manifest_to_the_service() {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    let pki = Pki::new();
    let fleet = Root::new();
    let jobs = fleet.open(Limits::default());
    let host = Host::start(&pki, Some(jobs.clone())).await;
    let root = tempfile::tempdir().unwrap();
    let (workspace, identity, overlay) = crate::source::tests::workspace(root.path());
    install(root.path(), &pki, &host, ALLOWED);
    let service = CaptureService::open(root.path(), None, true).unwrap();
    let caller = caller(&workspace);
    let upload = FrontendRequest::CaptureUploadSourceChunk {
        run_id: caller.execution_id.clone(),
        request_id: ID.into(),
        upload_id: "source".into(),
        offset: 0,
        data_base64: STANDARD.encode(overlay.bytes),
        manifest_json: Some(capture_protocol::source::encode_manifest(&overlay.manifest).unwrap()),
        eof: true,
    };
    assert!(matches!(
        service.handle(&caller, upload).await,
        FrontendEvent::CaptureSourceChunkAccepted { .. }
    ));
    let mut req = request(ID);
    if let FrontendRequest::CaptureSubmit {
        commit_sha,
        source,
        tree_digest,
        upload_id,
        ..
    } = &mut req
    {
        *commit_sha = identity.commit_sha;
        *source = boss_protocol::CaptureSourceKind::Workspace;
        *tree_digest = identity.tree_digest;
        *upload_id = Some("source".into());
    }
    let result = service.handle(&caller, req).await;
    assert!(matches!(result, FrontendEvent::CaptureJob { .. }), "{result:?}");
    let job = jobs
        .get(
            ALLOWED,
            &JobReference {
                key: Some(Key::RequestUuid(ID.into())),
            },
        )
        .unwrap();
    assert_eq!(job.request_uuid, ID);
    host.stop().await;
}
