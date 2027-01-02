//! The job lifecycle: admission, idempotency, events, cancellation, restart,
//! retention and the same over gRPC.
use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::panic::{AssertUnwindSafe, catch_unwind};

use capture_protocol::rejection::{PUSHBACK_MS_KEY, SLOT_KEY, SLOT_QUARANTINED};
use capture_protocol::sha256_hex;
use capture_protocol::source::content_digest;
use capture_protocol::v1::job_reference::Key;
use capture_protocol::v1::source_entry::Change;
use capture_protocol::v1::{
    HealthRequest, JobEvent, JobReference, JobState, ReadArtifactRequest, RegularFile, SlotState, SourceChunk,
    SourceEntry, SourceFileChunk, SourceManifest, WatchJobRequest, source_chunk,
};
use capture_runner::job::Tools;
use capture_service::jobs::{Jobs, Limits, ProcessExecutor, RETRY_AFTER_MS};
use tonic::Code;

use capture_test_support::fake::{CLIENT, Root, by_id, by_uuid, plan, png, request, seal, wait_for};
use capture_test_support::server::{ALLOWED, HOST, Host, Pki};

fn all_events(jobs: &Jobs, reference: &JobReference) -> Vec<JobEvent> {
    let mut events: Vec<JobEvent> = Vec::new();
    loop {
        let after = events.last().map_or(0, |e| e.cursor);
        let (batch, done) = jobs.events(CLIENT, reference, after).unwrap();
        events.extend(batch);
        if done {
            return events;
        }
    }
}

fn states(events: &[JobEvent]) -> Vec<JobState> {
    events
        .iter()
        .filter_map(|e| e.job.as_ref().map(|j| j.state()))
        .collect()
}

fn read(jobs: &Jobs, reference: &JobReference, name: &str, offset: u64) -> Result<Vec<u8>, Code> {
    let (_, mut file) = jobs
        .artifact(CLIENT, reference, name, offset)
        .map_err(|status| status.code())?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).unwrap();
    Ok(bytes)
}

#[test]
fn a_job_runs_every_state_and_keeps_verified_artifacts_and_resubmissions() {
    let root = Root::new();
    root.script.log(b"building\n".to_vec());
    let jobs = root.open(Limits::default());
    let submission = request(1);

    // The first reply is treated as lost: only the request UUID is known.
    jobs.submit(CLIENT, submission.clone()).unwrap();
    let job = wait_for(&jobs, &by_uuid(&submission), JobState::Succeeded);
    assert!(job.cleanup_verified);
    assert_eq!((job.original_failure.as_str(), job.cleanup_failure.as_str()), ("", ""));

    let events = all_events(&jobs, &by_id(&job));
    assert_eq!(
        states(&events),
        [
            JobState::Accepted,
            JobState::Preparing,
            JobState::Building,
            JobState::Capturing,
            JobState::Cleaning,
            JobState::Succeeded,
        ]
    );
    assert!(events.windows(2).all(|pair| pair[0].cursor < pair[1].cursor));
    assert!(events.iter().all(|e| e.first_available_cursor == 1));
    assert!(events.iter().any(|e| e.log_chunk == b"building\n"));
    assert_eq!(events.last().unwrap().cursor, job.cursor);
    let ahead = jobs.events(CLIENT, &by_id(&job), job.cursor + 1).unwrap_err();
    assert_eq!(ahead.code(), Code::OutOfRange);

    let manifest = job.manifest.clone().unwrap();
    assert_eq!(manifest.plan_sha256, sha256_hex(&submission.plan_json));
    let image = &manifest.artifacts[0];
    assert_eq!((image.name.as_str(), image.width, image.height), ("default.png", 4, 3));
    assert_eq!(read(&jobs, &by_id(&job), "default.png", 0).unwrap(), png(64));
    assert_eq!(read(&jobs, &by_id(&job), "default.png", 40).unwrap(), png(64)[40..]);
    assert_eq!(image.sha256, sha256_hex(&png(64)));
    assert_eq!(read(&jobs, &by_id(&job), "capture.log", 0).unwrap(), b"building\n");
    for (name, offset, code) in [
        ("default.png", 65, Code::OutOfRange),
        ("../ownership.json", 0, Code::NotFound),
        ("artifacts/0", 0, Code::NotFound),
    ] {
        assert_eq!(read(&jobs, &by_id(&job), name, offset).unwrap_err(), code, "{name}");
    }

    assert_eq!(jobs.submit(CLIENT, submission.clone()).unwrap(), job);
    let mut changed = submission.clone();
    changed.plan_json.push(b' ');
    let conflict = jobs.submit(CLIENT, seal(changed)).unwrap_err();
    assert_eq!(conflict.code(), Code::AlreadyExists);
    assert_eq!(root.script.launches(), 1);

    let other = "urn:capture:client:engine-b";
    assert_eq!(jobs.get(other, &by_id(&job)).unwrap_err().code(), Code::NotFound);

    // A restart keeps the outcome, the tombstone and the artifacts.
    drop(jobs);
    let jobs = root.open(Limits::default());
    assert_eq!(jobs.submit(CLIENT, submission).unwrap(), job);
    assert_eq!(read(&jobs, &by_id(&job), "default.png", 0).unwrap(), png(64));
    jobs.tick();
    let metrics = fs::read_to_string(root.path("metrics/capture_service.prom")).unwrap();
    assert!(metrics.contains("capture_active_jobs 0"), "{metrics}");
}

#[test]
fn one_job_holds_the_slot_and_nothing_queues() {
    let root = Root::new();
    root.script.pause_at("build");
    let jobs = root.open(Limits::default());
    let submission = request(1);
    let first = jobs.submit(CLIENT, submission.clone()).unwrap();
    root.script.wait_paused();

    let second = request(2);
    let busy = jobs.submit(CLIENT, second.clone()).unwrap_err();
    assert_eq!(busy.code(), Code::ResourceExhausted);
    let delay = busy.metadata().get(PUSHBACK_MS_KEY).unwrap();
    assert_eq!(delay.to_str().unwrap(), RETRY_AFTER_MS.to_string());
    assert_eq!(jobs.health().0, SlotState::Busy);
    // An identical resubmission of the running job is not "busy".
    assert_eq!(jobs.submit(CLIENT, submission).unwrap().job_id, first.job_id);

    root.script.release();
    wait_for(&jobs, &by_id(&first), JobState::Succeeded);
    assert_eq!(jobs.get(CLIENT, &by_uuid(&second)).unwrap_err().code(), Code::NotFound);
    assert_eq!(root.script.launches(), 1);
    assert_eq!(jobs.health().0, SlotState::Idle);
    let next = jobs.submit(CLIENT, second).unwrap();
    wait_for(&jobs, &by_id(&next), JobState::Succeeded);
}

#[test]
fn cancellation_is_idempotent_and_ends_after_cleanup() {
    let root = Root::new();
    root.script.pause_at("build");
    let jobs = root.open(Limits::default());
    let job = jobs.submit(CLIENT, request(1)).unwrap();
    root.script.wait_paused();

    let cancelling = jobs.cancel(CLIENT, &by_id(&job)).unwrap();
    assert_eq!(cancelling.state(), JobState::Cleaning);
    assert_eq!(jobs.cancel(CLIENT, &by_id(&job)).unwrap(), cancelling);
    root.script.release();
    let cancelled = wait_for(&jobs, &by_id(&job), JobState::Cancelled);
    assert!(cancelled.cleanup_verified);
    assert_eq!(jobs.cancel(CLIENT, &by_id(&job)).unwrap(), cancelled);
    assert!(!states(&all_events(&jobs, &by_id(&job))).contains(&JobState::Capturing));
}

#[test]
fn unverified_cleanup_quarantines_the_host_across_restarts() {
    let root = Root::new();
    root.script.fail_at("verify");
    let jobs = root.open(Limits::default());
    let job = jobs.submit(CLIENT, request(1)).unwrap();
    let job = wait_for(&jobs, &by_id(&job), JobState::Quarantined);
    assert!(!job.cleanup_verified);
    assert!(job.cleanup_failure.contains("simulated failure at verify"), "{job:?}");
    assert!(states(&all_events(&jobs, &by_id(&job))).ends_with(&[JobState::Quarantined]));

    drop(jobs);
    let jobs = root.open(Limits::default());
    assert_eq!(jobs.health().0, SlotState::Quarantined);
    let refused = jobs.submit(CLIENT, request(2)).unwrap_err();
    assert_eq!(refused.code(), Code::FailedPrecondition);
    assert_eq!(
        refused.metadata().get(SLOT_KEY).unwrap().to_str().unwrap(),
        SLOT_QUARANTINED
    );
    let delay = refused.metadata().get(PUSHBACK_MS_KEY).unwrap();
    assert_eq!(delay.to_str().unwrap(), RETRY_AFTER_MS.to_string());
}

#[test]
fn a_supervisor_lost_at_any_transition_is_cleaned_up_after_restart() {
    for step in ["position", "build", "capture", "stop", "verify"] {
        let root = Root::new();
        root.script.pause_at(step);
        let jobs = root.open(Limits::default());
        let submission = request(1);
        let job = jobs.submit(CLIENT, submission.clone()).unwrap();
        root.script.wait_paused();
        drop(jobs);
        root.script.crash();

        let jobs = root.open(Limits::default());
        let ended = wait_for(&jobs, &by_id(&job), JobState::Failed);
        assert!(ended.cleanup_verified, "{step}");
        assert!(
            ended.original_failure.contains("supervisor stopped"),
            "{step}: {ended:?}"
        );
        let seen = states(&all_events(&jobs, &by_id(&job)));
        assert!(seen.contains(&JobState::Recovering), "{step}: {seen:?}");
        assert_eq!(jobs.submit(CLIENT, submission).unwrap(), ended, "{step}");
        assert_eq!(root.script.launches(), 1, "{step}");
        assert_eq!(jobs.health().0, SlotState::Idle, "{step}");
    }
}

#[test]
fn a_restart_leaves_a_live_job_running() {
    let root = Root::new();
    root.script.pause_at("build");
    let jobs = root.open(Limits::default());
    let job = jobs.submit(CLIENT, request(1)).unwrap();
    root.script.wait_paused();
    let second_owner = Jobs::open(
        root.config(Limits::default()),
        Box::new(ProcessExecutor {
            runner: "/usr/bin/false".into(),
            service_root: root.path("service"),
            window: None,
        }),
    );
    assert!(second_owner.is_err(), "one service owns a root");
    drop(jobs);

    let jobs = root.open(Limits::default());
    assert_eq!(jobs.get(CLIENT, &by_id(&job)).unwrap().state(), JobState::Building);
    root.script.release();
    wait_for(&jobs, &by_id(&job), JobState::Succeeded);
}

#[test]
fn a_crash_between_acceptance_and_publication_fails_without_effects() {
    let root = Root::new();
    root.script.crash_publication();
    let jobs = root.open(Limits::default());
    let submission = request(1);
    assert!(catch_unwind(AssertUnwindSafe(|| jobs.submit(CLIENT, submission.clone()))).is_err());
    drop(jobs);

    let jobs = root.open(Limits::default());
    let job = jobs.submit(CLIENT, submission).unwrap();
    assert_eq!(job.state(), JobState::Failed);
    assert!(job.cleanup_verified);
    assert!(job.original_failure.contains("before the job was published"));
    assert_eq!(root.script.launches(), 0);
    assert_eq!(jobs.health().0, SlotState::Idle);
}

#[test]
fn invalid_and_unsupported_requests_are_refused_without_a_job() {
    let root = Root::new();
    let jobs = root.open(Limits::default());
    let window = |mut r: capture_protocol::v1::SubmitJobRequest| {
        r.plan_json = plan(
            r#"{"mode":"window","window":{"kind":"exact_title","value":"Main"},
                "driver":{"executable":{"kind":"path","root":"artifacts","path":"app/App.app/Contents/MacOS/app"},"cwd":"."}}"#,
        );
        r
    };
    let mut wrong_hash = request(1);
    wrong_hash.canonical_request_hash = "0".repeat(64);
    let mut late = request(1);
    late.deadlines.as_mut().unwrap().absolute_unix_ms = 1;
    let mut unbounded = request(1);
    unbounded.deadlines.as_mut().unwrap().build_ms = 0;
    let mut profiled = request(1);
    profiled.required_render_profile = "retina".into();
    let mut unknown_upload = request(1);
    unknown_upload.source.as_mut().unwrap().upload_handle = "b".repeat(64);
    let mut slow_state = request(1);
    let slow = String::from_utf8(slow_state.plan_json)
        .unwrap()
        .replace("5000", "120001");
    slow_state.plan_json = slow.into_bytes();
    for (bad, code) in [
        (seal(slow_state), Code::InvalidArgument),
        (wrong_hash, Code::InvalidArgument),
        (seal(late), Code::InvalidArgument),
        (seal(unbounded), Code::InvalidArgument),
        (seal(profiled), Code::FailedPrecondition),
        (seal(window(request(1))), Code::FailedPrecondition),
        (seal(unknown_upload), Code::NotFound),
    ] {
        let status = jobs.submit(CLIENT, bad).unwrap_err();
        assert_eq!(status.code(), code, "{status:?}");
    }
    assert_eq!(
        jobs.get(CLIENT, &by_uuid(&request(1))).unwrap_err().code(),
        Code::NotFound
    );
    assert_eq!(root.script.launches(), 0);
}

#[test]
fn a_missing_or_oversized_image_fails_the_job() {
    for image in [Vec::new(), png(2048)] {
        let root = Root::new();
        root.script.image(image);
        let jobs = root.open(Limits {
            image_bytes: 1024,
            ..Limits::default()
        });
        let job = jobs.submit(CLIENT, request(1)).unwrap();
        let job = wait_for(&jobs, &by_id(&job), JobState::Failed);
        assert!(job.original_failure.contains("default.png"), "{job:?}");
        assert_eq!(job.failed_phase, "capturing");
        assert!(job.cleanup_verified);
        let names: Vec<_> = job.manifest.unwrap().artifacts.into_iter().map(|a| a.name).collect();
        assert_eq!(names, ["capture.log"]);
    }
}

#[test]
fn the_spool_and_log_are_bounded_and_gaps_are_reported() {
    let root = Root::new();
    let full = root.open(Limits {
        spool_bytes: 1 << 20,
        ..Limits::default()
    });
    assert_eq!(
        full.submit(CLIENT, request(1)).unwrap_err().code(),
        Code::ResourceExhausted
    );
    drop(full);

    root.script.log(vec![b'x'; 4096]);
    let jobs = root.open(Limits {
        log_bytes: 1024,
        ..Limits::default()
    });
    let job = jobs.submit(CLIENT, request(1)).unwrap();
    let job = wait_for(&jobs, &by_id(&job), JobState::Succeeded);
    let events = all_events(&jobs, &by_id(&job));
    assert!(events[0].first_available_cursor > 2, "{events:?}");
    let log = job.manifest.unwrap().artifacts.pop().unwrap();
    assert_eq!(
        (log.name.as_str(), log.size, log.complete),
        ("capture.log", 1024, false)
    );
}

#[test]
fn retention_expires_artifacts_then_the_tombstone() {
    let root = Root::new();
    let expired_artifacts = Limits {
        artifact_retention_ms: 0,
        sweep_ms: 0,
        ..Limits::default()
    };
    let jobs = root.open(expired_artifacts.clone());
    let submission = request(1);
    let job = jobs.submit(CLIENT, submission.clone()).unwrap();
    let job = wait_for(&jobs, &by_id(&job), JobState::Succeeded);
    jobs.tick();
    assert_eq!(
        read(&jobs, &by_id(&job), "default.png", 0).unwrap_err(),
        Code::FailedPrecondition
    );
    let (events, done) = jobs.events(CLIENT, &by_id(&job), 0).unwrap();
    assert!(done);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].first_available_cursor, job.cursor);
    assert_eq!(jobs.submit(CLIENT, submission).unwrap(), job);
    drop(jobs);

    let jobs = root.open(Limits {
        idempotency_retention_ms: 0,
        ..expired_artifacts
    });
    jobs.tick();
    assert_eq!(jobs.get(CLIENT, &by_id(&job)).unwrap_err().code(), Code::NotFound);
}

/// The production executor: separate supervisor and watchdog processes from
/// the real runner binary. Cube refuses the lease, so no build starts.
#[test]
fn real_runner_processes_fail_a_job_and_verify_its_cleanup() {
    let root = Root::new();
    let cube = root.path("cube");
    fs::write(
        &cube,
        "#!/bin/sh\n[ \"$2\" = list ] && { echo '{\"workspaces\":[]}'; exit 0; }\necho 'no such repository' >&2\nexit 1\n",
    )
    .unwrap();
    fs::set_permissions(&cube, fs::Permissions::from_mode(0o755)).unwrap();
    let mut config = root.config(Limits::default());
    config.tools = Tools {
        cube,
        bazel: "/usr/bin/false".into(),
        jj: "/usr/bin/false".into(),
        window: None,
    };
    let executor = ProcessExecutor {
        runner: fs::canonicalize(env!("RUNNER_BIN")).unwrap(),
        service_root: root.path("service"),
        window: None,
    };
    let jobs = Jobs::open(config, Box::new(executor)).unwrap();
    assert_eq!(jobs.modes(), ["app-produced-capture/1"]);
    let job = jobs.submit(CLIENT, request(1)).unwrap();
    let job = wait_for(&jobs, &by_id(&job), JobState::Failed);
    assert!(job.cleanup_verified, "{job:?}");
    let log = read(&jobs, &by_id(&job), "capture.log", 0).unwrap();
    assert!(String::from_utf8_lossy(&log).contains("no such repository"), "{job:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn grpc_clients_watch_resume_downloads_and_see_only_their_own_jobs() {
    const OTHER: &str = "urn:capture:client:engine-b";
    let root = Root::new();
    root.script.image(png(1000));
    root.script.pause_at("build");
    let jobs = root.open(Limits {
        chunk_bytes: 256,
        ..Limits::default()
    });
    let pki = Pki::new();
    let host = Host::start(&pki, Some(jobs)).await;
    host.security.reload(pki.trust(&[ALLOWED, OTHER]));
    let mut client = host.dial(&pki, Some(pki.client(ALLOWED, false)), HOST).await.unwrap();

    let health = client.health(HealthRequest::default()).await.unwrap().into_inner();
    assert!(health.ready, "{health:?}");
    assert!(health.capabilities.iter().any(|c| c == "app-produced-capture/1"));
    assert!(health.limits.unwrap().artifact_retention_ms > 0);
    let needs_window = client
        .health(HealthRequest {
            required_capabilities: vec!["window-capture/1".into()],
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner();
    assert!(!needs_window.compatible);

    let submission = request(1);
    let job = client.submit_job(submission.clone()).await.unwrap().into_inner();
    let watch = |after_cursor| WatchJobRequest {
        job: Some(by_uuid(&submission)),
        after_cursor,
    };
    let mut stream = client.watch_job(watch(0)).await.unwrap().into_inner();
    let first = stream.message().await.unwrap().unwrap();
    assert_eq!(first.job.unwrap().state(), JobState::Accepted);
    drop(stream);

    // Resume from the last cursor, then release the build.
    let mut stream = client.watch_job(watch(first.cursor)).await.unwrap().into_inner();
    root.script.wait_paused();
    root.script.release();
    let mut last = None;
    while let Some(event) = stream.message().await.unwrap() {
        assert!(event.cursor > first.cursor);
        last = event.job.or(last);
    }
    assert_eq!(last.unwrap().state(), JobState::Succeeded);

    let artifact = |offset| ReadArtifactRequest {
        job: Some(by_id(&job)),
        artifact_name: "default.png".into(),
        offset,
    };
    let mut stream = client.read_artifact(artifact(0)).await.unwrap().into_inner();
    let chunk = stream.message().await.unwrap().unwrap();
    assert_eq!((chunk.offset, chunk.data.len()), (0, 256));
    let expected = chunk.artifact.unwrap();
    drop(stream);
    let mut bytes = chunk.data;
    let mut stream = client.read_artifact(artifact(256)).await.unwrap().into_inner();
    while let Some(chunk) = stream.message().await.unwrap() {
        assert_eq!(chunk.offset, bytes.len() as u64);
        bytes.extend(chunk.data);
    }
    assert_eq!(bytes.len() as u64, expected.size);
    assert_eq!(sha256_hex(&bytes), expected.sha256);
    let mut stream = client.read_artifact(artifact(1000)).await.unwrap().into_inner();
    let empty = stream.message().await.unwrap().unwrap();
    assert!(empty.data.is_empty() && empty.artifact.is_some());

    let mut other = host.dial(&pki, Some(pki.client(OTHER, false)), HOST).await.unwrap();
    let hidden = other.get_job(by_id(&job)).await.unwrap_err();
    assert_eq!(hidden.code(), Code::NotFound);
    let unknown = client
        .cancel_job(JobReference {
            key: Some(Key::JobId("0".repeat(32))),
        })
        .await
        .unwrap_err();
    assert_eq!(unknown.code(), Code::NotFound);
    host.stop().await;
}

/// An upload of one six-byte file, split into the given chunks.
fn overlay(chunks: &[&str]) -> (SourceManifest, Vec<SourceChunk>) {
    let base = request(1).source.unwrap();
    let entries = vec![SourceEntry {
        path: "a.txt".into(),
        change: Some(Change::File(RegularFile {
            size: 6,
            sha256: sha256_hex(b"abcdef"),
            executable: false,
        })),
    }];
    let manifest = SourceManifest {
        content_digest: content_digest(&base, &entries),
        base: Some(base),
        entries,
    };
    let message = |body| SourceChunk {
        upload_id: "overlay".into(),
        body: Some(body),
    };
    let mut messages = vec![message(source_chunk::Body::Manifest(manifest.clone()))];
    let mut offset = 0;
    for data in chunks {
        messages.push(message(source_chunk::Body::File(SourceFileChunk {
            path: "a.txt".into(),
            offset,
            data: (*data).into(),
        })));
        offset += data.len() as u64;
    }
    (manifest, messages)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn uploaded_overlays_stream_in_and_bind_to_a_job() {
    let root = Root::new();
    let jobs = root.open(Limits {
        upload_bytes: 6,
        ..Limits::default()
    });
    let pki = Pki::new();
    let host = Host::start(&pki, Some(jobs.clone())).await;
    let mut client = host.dial(&pki, Some(pki.client(ALLOWED, false)), HOST).await.unwrap();

    let interrupted = tokio_stream::iter(overlay(&["abc"]).1);
    let status = client.upload_source(interrupted).await.unwrap_err();
    assert_eq!(status.code(), Code::InvalidArgument);
    let oversized = tokio_stream::iter(overlay(&["abcdef", "g"]).1);
    let status = client.upload_source(oversized).await.unwrap_err();
    assert_eq!(status.code(), Code::InvalidArgument);

    let (manifest, messages) = overlay(&["abc", "def"]);
    let handle = client
        .upload_source(tokio_stream::iter(messages))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(handle.verified_digest, manifest.content_digest);

    let mut submission = request(1);
    let source = submission.source.as_mut().unwrap();
    source.upload_handle = handle.handle;
    source.tree_digest = "0".repeat(64);
    let status = client.submit_job(seal(submission.clone())).await.unwrap_err();
    assert_eq!(status.code(), Code::InvalidArgument, "{status}");
    submission.source.as_mut().unwrap().tree_digest = handle.verified_digest.clone();
    let job = client.submit_job(seal(submission)).await.unwrap().into_inner();
    let job = wait_for(&jobs, &by_id(&job), JobState::Succeeded);
    assert_eq!(
        job.manifest.unwrap().source.unwrap().tree_digest,
        handle.verified_digest
    );
    host.stop().await;
}

#[test]
fn upload_arriving_while_a_job_is_admitted_respects_job_spool_reservation() {
    let root = Root::new();
    root.script.pause_at("build");
    // Job reserves log_bytes (1024) + 1 * image_bytes (1024) = 2048 bytes.
    // Give just enough room for the job plus its acceptance/journal files,
    // leaving less than 512 bytes free while the job is admitted.
    let jobs = root.open(Limits {
        log_bytes: 1024,
        image_bytes: 1024,
        upload_bytes: 1024,
        spool_bytes: 4096,
        ..Limits::default()
    });
    let job = jobs.submit(CLIENT, request(1)).unwrap();
    root.script.wait_paused();

    // Measure current used_bytes and construct an upload that fits in
    // spool_bytes - used_bytes, but NOT in spool_bytes - used_bytes - reserved.
    let used = jobs.uploads().used_bytes();
    let reserved = jobs.uploads().budget.reserved_bytes();
    assert_eq!(reserved, 2048, "admitted job must hold its spool reservation");
    let remaining_with_reservation = jobs.limits().spool_bytes.saturating_sub(used + reserved);
    let upload_size = (remaining_with_reservation + 64).min(jobs.limits().upload_bytes);
    let content = vec![b'z'; upload_size as usize];
    let base = request(1).source.unwrap();
    let entries = vec![SourceEntry {
        path: "big.bin".into(),
        change: Some(Change::File(RegularFile {
            size: content.len() as u64,
            sha256: sha256_hex(&content),
            executable: false,
        })),
    }];
    let manifest = SourceManifest {
        content_digest: content_digest(&base, &entries),
        base: Some(base),
        entries,
    };

    let err = jobs
        .uploads()
        .begin(CLIENT, "while-job-admitted", manifest.clone())
        .err()
        .unwrap();
    assert_eq!(err.code(), Code::ResourceExhausted);

    // Once the job finishes, its upfront reservation is released (only actual
    // small exported artifacts remain on disk), so the upload now fits.
    root.script.release();
    wait_for(&jobs, &by_id(&job), JobState::Succeeded);
    assert_eq!(jobs.uploads().budget.reserved_bytes(), 0);
    let upload = jobs.uploads().begin(CLIENT, "after-job-finished", manifest);
    assert!(upload.is_ok(), "upload should succeed after job releases reservation");
}
