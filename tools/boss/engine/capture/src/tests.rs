use crate::{
    CaptureCaller, CaptureService,
    fake::FakeCapture,
    ownership::OwnershipStore,
    validation::{FALLBACK_FRESH_MS, RequestIdentity, ResolvedTimeouts, effective_plan, unix_ms},
};
use boss_protocol::{CaptureJobState, CaptureRefusalCode, CaptureSourceKind, FrontendEvent, FrontendRequest};
use std::{path::Path, sync::atomic::Ordering};

pub(crate) const ID: &str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
pub(crate) const OTHER: &str = "bbbbbbbb-cccc-4ddd-8eee-ffffffffffff";

pub(crate) fn caller(root: &Path) -> CaptureCaller {
    CaptureCaller {
        execution_id: "capture-owner".into(),
        work_item_id: "capture-work".into(),
        workspace: root.to_owned(),
        product_slug: "spinyfin/mono".into(),
    }
}

pub(crate) fn request(id: &str) -> FrontendRequest {
    FrontendRequest::CaptureSubmit {
        run_id: "capture-owner".into(),
        request_id: id.into(),
        repository: "spinyfin/mono".into(),
        commit_sha: "a".repeat(40),
        source: CaptureSourceKind::Remote,
        plan_json: String::from_utf8(capture_test_support::fake::plan(r#"{"mode":"app_produced"}"#)).unwrap(),
        selected_states: Vec::new(),
        required_render_profile: None,
        wait_timeout_ms: 60_000,
        build_timeout_ms: None,
        capture_timeout_ms: None,
        output_dir: "captures".into(),
        local_after_unavailable: None,
        tree_digest: None,
        upload_id: None,
    }
}

pub(crate) fn identity(root: &Path) -> RequestIdentity {
    let FrontendRequest::CaptureSubmit { plan_json, .. } = request(ID) else {
        unreachable!()
    };
    RequestIdentity::builder()
        .repository("spinyfin/mono")
        .commit_sha("a".repeat(40))
        .source(CaptureSourceKind::Remote)
        .plan_json(effective_plan(&plan_json, &[]).unwrap())
        .required_render_profile("")
        .timeouts(ResolvedTimeouts::resolve(60_000, None, None).unwrap())
        .output_dir(root.canonicalize().unwrap().join("captures"))
        .build()
}

pub(crate) fn expect_refused(event: FrontendEvent, code: CaptureRefusalCode) {
    let FrontendEvent::CaptureRefused { refusal } = event else {
        panic!("expected refusal, got {event:?}");
    };
    assert_eq!(refusal.code, code, "{}", refusal.message);
    if code != CaptureRefusalCode::RemoteUnavailable {
        assert!(!refusal.fallback_eligible);
    }
}

#[tokio::test]
async fn lost_reply_retains_ownership_and_recovers_after_restart_with_admissions_off() {
    let root = tempfile::tempdir().unwrap();
    let fake = FakeCapture::new();
    *fake.reservation_path.lock().unwrap() = Some(root.path().join("capture/ownership.sqlite"));
    fake.fail_next("outcome_unknown");
    let caller = caller(root.path());
    let service = CaptureService::open(root.path(), Some(fake.clone()), true).unwrap();
    expect_refused(
        service.handle(&caller, request(ID)).await,
        CaptureRefusalCode::OutcomeUnknown,
    );
    let store = OwnershipStore::open(&root.path().join("capture/ownership.sqlite")).unwrap();
    let before = store.get(ID).unwrap().unwrap();
    assert_eq!(before.execution_id, caller.execution_id);
    assert!(before.absolute_unix_ms > unix_ms());
    drop(service);
    let service = CaptureService::open(root.path(), Some(fake), false).unwrap();
    for req in [
        FrontendRequest::CaptureStatus {
            run_id: "capture-owner".into(),
            request_id: ID.into(),
        },
        FrontendRequest::CancelCapture {
            run_id: "capture-owner".into(),
            request_id: ID.into(),
        },
        request(ID),
    ] {
        assert!(matches!(
            service.handle(&caller, req).await,
            FrontendEvent::CaptureJob { .. }
        ));
    }
    assert_eq!(
        store.get(ID).unwrap().unwrap().absolute_unix_ms,
        before.absolute_unix_ms
    );
}

#[tokio::test]
async fn reservation_survives_a_crash_before_the_router_is_called() {
    let root = tempfile::tempdir().unwrap();
    let caller = caller(root.path());
    let service = CaptureService::open(root.path(), Some(FakeCapture::new()), true).unwrap();
    let store = OwnershipStore::open(&root.path().join("capture/ownership.sqlite")).unwrap();
    let identity = identity(root.path());
    let absolute = identity.timeouts.deadlines(unix_ms()).absolute_unix_ms;
    assert!(store.reserve(ID, &caller, &identity, absolute).unwrap());
    assert!(!store.reserve(ID, &caller, &identity, absolute + 1).unwrap());
    drop(service);
    let service = CaptureService::open(root.path(), Some(FakeCapture::new()), false).unwrap();
    let event = service.handle(&caller, request(ID)).await;
    let FrontendEvent::CaptureJob { job } = event else {
        panic!("reservation was lost: {event:?}");
    };
    assert_eq!(job.state, CaptureJobState::OutcomeUnknown);
    let event = service
        .handle(
            &caller,
            FrontendRequest::CancelCapture {
                run_id: "capture-owner".into(),
                request_id: ID.into(),
            },
        )
        .await;
    let FrontendEvent::CaptureRefused { refusal } = event else {
        panic!("expected unknown remote request");
    };
    assert_ne!(refusal.code, CaptureRefusalCode::Unauthorized);
}

fn mutate(req: &mut FrontendRequest, index: usize) {
    let FrontendRequest::CaptureSubmit {
        repository,
        commit_sha,
        plan_json,
        required_render_profile,
        wait_timeout_ms,
        build_timeout_ms,
        capture_timeout_ms,
        output_dir,
        ..
    } = req
    else {
        unreachable!()
    };
    match index {
        0 => *required_render_profile = Some("retina".into()),
        1 => *wait_timeout_ms = 61_000,
        2 => *build_timeout_ms = Some(60_000),
        3 => *capture_timeout_ms = Some(60_000),
        4 => *output_dir = "different-captures".into(),
        5 => *commit_sha = "b".repeat(40),
        6 => *plan_json = plan_json.replace("default.png", "other.png"),
        7 => *repository = "other/repository".into(),
        _ => unreachable!(),
    }
}

#[tokio::test]
async fn replay_and_fallback_reject_every_execution_input_mutation() {
    let root = tempfile::tempdir().unwrap();
    let fake = FakeCapture::new();
    let service = CaptureService::open(root.path(), Some(fake.clone()), true).unwrap();
    let caller = caller(root.path());
    assert!(matches!(
        service.handle(&caller, request(ID)).await,
        FrontendEvent::CaptureJob { .. }
    ));
    for index in 0..8 {
        let mut req = request(ID);
        mutate(&mut req, index);
        expect_refused(
            service.handle(&caller, req).await,
            if index == 7 {
                CaptureRefusalCode::Confinement
            } else {
                CaptureRefusalCode::Invalid
            },
        );
    }
    fake.fail_next("remote_unavailable");
    expect_refused(
        service.handle(&caller, request(OTHER)).await,
        CaptureRefusalCode::RemoteUnavailable,
    );
    for index in 0..8 {
        let mut req = request(ID);
        mutate(&mut req, index);
        if let FrontendRequest::CaptureSubmit {
            local_after_unavailable,
            ..
        } = &mut req
        {
            *local_after_unavailable = Some(OTHER.into());
        }
        expect_refused(
            service.handle(&caller, req).await,
            if index == 7 {
                CaptureRefusalCode::Confinement
            } else {
                CaptureRefusalCode::NotEligible
            },
        );
    }
}

#[tokio::test]
async fn expired_unavailability_never_authorizes_fallback_or_refreshes_itself() {
    let root = tempfile::tempdir().unwrap();
    let fake = FakeCapture::new();
    fake.fail_next("remote_unavailable");
    let service = CaptureService::open(root.path(), Some(fake), true).unwrap();
    let caller = caller(root.path());
    expect_refused(
        service.handle(&caller, request(ID)).await,
        CaptureRefusalCode::RemoteUnavailable,
    );
    let conn = rusqlite::Connection::open(root.path().join("capture/ownership.sqlite")).unwrap();
    conn.execute(
        "UPDATE capture_jobs SET recorded_at_ms=?1",
        [unix_ms() - FALLBACK_FRESH_MS - 1],
    )
    .unwrap();
    let replay = service.handle(&caller, request(ID)).await;
    let FrontendEvent::CaptureJob { job } = replay else {
        panic!("expected replay");
    };
    assert!(!job.fallback_eligible);
    let mut req = request(OTHER);
    if let FrontendRequest::CaptureSubmit {
        local_after_unavailable,
        ..
    } = &mut req
    {
        *local_after_unavailable = Some(ID.into());
    }
    expect_refused(service.handle(&caller, req).await, CaptureRefusalCode::NotEligible);
}

#[tokio::test]
async fn concurrent_ranges_and_retries_download_exactly_once() {
    let root = tempfile::tempdir().unwrap();
    let fake = FakeCapture::new();
    let service = CaptureService::open(root.path(), Some(fake.clone()), true).unwrap();
    let caller = caller(root.path());
    service.handle(&caller, request(ID)).await;
    let req = |offset| FrontendRequest::DownloadCaptureResultChunk {
        run_id: "capture-owner".into(),
        request_id: ID.into(),
        artifact: "board.png".into(),
        offset,
        max_bytes: 4,
    };
    let (a, b, retry) = tokio::join!(
        service.handle(&caller, req(0)),
        service.handle(&caller, req(4)),
        service.handle(&caller, req(0))
    );
    let unpack = |event| match event {
        FrontendEvent::CaptureResultChunk { chunk } => chunk,
        other => panic!("{other:?}"),
    };
    let (a, b, retry) = (unpack(a), unpack(b), unpack(retry));
    assert_eq!(a.data_base64, retry.data_base64);
    assert_ne!(a.data_base64, b.data_base64);
    assert_eq!(a.sha256, b.sha256);
    assert_eq!(fake.downloads.load(Ordering::Relaxed), 1);
    let mut dot = req(0);
    if let FrontendRequest::DownloadCaptureResultChunk { artifact, .. } = &mut dot {
        *artifact = ".".into();
    }
    expect_refused(service.handle(&caller, dot).await, CaptureRefusalCode::Confinement);
}

#[tokio::test]
async fn watch_wait_is_clamped_before_reaching_the_runtime() {
    let root = tempfile::tempdir().unwrap();
    let fake = FakeCapture::new();
    let service = CaptureService::open(root.path(), Some(fake.clone()), true).unwrap();
    let caller = caller(root.path());
    service.handle(&caller, request(ID)).await;
    service
        .handle(
            &caller,
            FrontendRequest::CaptureWatch {
                run_id: caller.execution_id.clone(),
                request_id: ID.into(),
                cursor: 1,
                timeout_ms: u64::MAX,
            },
        )
        .await;
    assert_eq!(
        *fake.watch_timeout.lock().unwrap(),
        Some(std::time::Duration::from_millis(crate::validation::MAX_WATCH_MS))
    );
}

#[test]
fn confinement_rejects_dangling_and_existing_external_symlinks() {
    use std::os::unix::fs::symlink;
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    for (name, target) in [
        ("dangling", outside.path().join("missing/new")),
        ("existing", outside.path().to_owned()),
    ] {
        symlink(target, root.path().join(name)).unwrap();
        assert!(crate::validation::confine_output_dir(root.path(), &format!("{name}/captures")).is_err());
    }
    std::fs::create_dir(root.path().join("inside")).unwrap();
    symlink("inside", root.path().join("safe")).unwrap();
    assert_eq!(
        crate::validation::confine_output_dir(root.path(), "safe/new").unwrap(),
        root.path().canonicalize().unwrap().join("inside/new")
    );
}

#[test]
fn slug_normalization_and_storage_errors_are_worker_safe() {
    assert_eq!(
        crate::canonical_slug(" Spinyfin/Mono.git "),
        Some("spinyfin/mono".into())
    );
    for bad in ["/", "org/", "/repo", "org/a/b", "../repo", "org/..", "org/a\nb"] {
        assert!(crate::canonical_slug(bad).is_none());
    }
    let refusal = crate::internal("SQLITE error /private/engine/secrets key=sentinel");
    assert!(!refusal.message.contains("sentinel"));
    assert!(!refusal.message.contains("/private"));
}
