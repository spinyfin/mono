mod replay;

use std::collections::BTreeMap;
use std::fs;
use std::sync::atomic::Ordering;
use std::time::Duration;

use capture_client::{ConfigFiles, Host as Endpoint, Inventory, OutcomeUnknown, Router, Upload, request_uuid};
use capture_protocol::request::request_hash;
use capture_protocol::{sha256_hex, source::content_digest, v1::*};
use capture_service::jobs::Limits;
use capture_test_support::{
    fake::{self, Root, request},
    server::{ALLOWED, HOST, Host, Pki},
};
use tokio::io::AsyncWriteExt;
use tokio::time::Instant;

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(20)
}

struct Client {
    directory: tempfile::TempDir,
    config: ConfigFiles,
}

impl Client {
    fn new(pki: &Pki, hosts: &[&Host]) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let path = |name| directory.path().join(name);
        let (cert, key) = pki.leaf(ALLOWED, false, false);
        fs::write(path("cert.pem"), cert).unwrap();
        fs::write(path("key.pem"), key).unwrap();
        fs::write(path("ca.pem"), pki.0.pem()).unwrap();
        let config = ConfigFiles {
            inventory: path("hosts.json"),
            certificate: path("cert.pem"),
            private_key: path("key.pem"),
            ca: path("ca.pem"),
        };
        let client = Self { directory, config };
        client.inventory(
            hosts
                .iter()
                .enumerate()
                .map(|(i, host)| Self::endpoint(host, i))
                .collect(),
        );
        client
    }

    fn endpoint(host: &Host, i: usize) -> Endpoint {
        Endpoint {
            name: format!("host-{i}"),
            endpoint: format!("https://{}", host.addr),
            server_name: HOST.into(),
            repositories: vec!["mono".into()],
        }
    }

    fn inventory(&self, hosts: Vec<Endpoint>) {
        fs::write(
            &self.config.inventory,
            serde_json::to_vec(&Inventory { version: 1, hosts }).unwrap(),
        )
        .unwrap();
    }

    fn open(&self) -> Router {
        Router::open(self.config.clone(), &self.directory.path().join("journal")).unwrap()
    }

    fn journal_dir(&self) -> std::path::PathBuf {
        self.directory.path().join("journal")
    }

    /// Record a mapping as if the process crashed after the journal commit and
    /// before `SubmitJob` reached the host.
    fn pin_unsubmitted(&self, host: &Endpoint, submission: &SubmitJobRequest) {
        drop(self.open());
        self.pin_unsubmitted_row(host, submission);
    }

    fn pin_unsubmitted_row(&self, host: &Endpoint, submission: &SubmitJobRequest) {
        let mut destination = host.clone();
        destination.repositories.clear();
        rusqlite::Connection::open(self.journal_dir().join("requests.sqlite"))
            .unwrap()
            .execute(
                "INSERT INTO requests (id,hash,host) VALUES (?,?,?)",
                rusqlite::params![
                    submission.request_uuid,
                    request_hash(submission),
                    serde_json::to_string(&destination).unwrap(),
                ],
            )
            .unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dead_unready_unauthorized_and_busy_hosts_are_skipped_and_idle_ties_rotate() {
    let pki = Pki::new();
    let roots = [Root::new(), Root::new(), Root::new()];
    roots[0].script.pause_at("build");
    let jobs = roots[0].open(Limits::default());
    jobs.submit(ALLOWED, request(90)).unwrap();
    roots[0].script.wait_paused();
    let busy = Host::start(&pki, Some(jobs)).await;
    let first = Host::start(&pki, Some(roots[1].open(Limits::default()))).await;
    let second = Host::start(&pki, Some(roots[2].open(Limits::default()))).await;
    let unready = Host::start(&pki, None).await;
    let dead = Host::start(&pki, None).await;
    let mut dead_endpoint = Client::endpoint(&dead, 4);
    dead.stop().await;
    dead_endpoint.name = "dead".into();
    let client = Client::new(&pki, &[&busy, &first, &second, &unready]);
    let mut inventory = client.config.inventory().await.unwrap().hosts;
    inventory.insert(0, dead_endpoint);
    let mut unauthorized = Client::endpoint(&first, 5);
    unauthorized.endpoint = "https://127.0.0.1:1".into();
    unauthorized.repositories = vec!["other".into()];
    inventory.insert(0, unauthorized);
    client.inventory(inventory);
    let router = client.open();
    for id in [1, 2] {
        let job = router.submit(request(id), None, deadline()).await.unwrap();
        router
            .watch(&job.request_uuid, 0, deadline(), |_| Ok(()))
            .await
            .unwrap();
    }
    assert_eq!(roots[1].script.launches(), 1);
    assert_eq!(roots[2].script.launches(), 1);
    assert_eq!(roots[0].script.launches(), 1);
    roots[0].script.release();
    busy.stop().await;
    first.stop().await;
    second.stop().await;
    unready.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn definitive_busy_rejection_tries_the_next_host() {
    let pki = Pki::new();
    let full = Root::new();
    let free = Root::new();
    // Health is ready, but atomic admission cannot reserve the job's spool.
    let first = Host::start(
        &pki,
        Some(full.open(Limits {
            spool_bytes: 1,
            ..Limits::default()
        })),
    )
    .await;
    let second = Host::start(&pki, Some(free.open(Limits::default()))).await;
    let client = Client::new(&pki, &[&first, &second]);
    let router = client.open();
    router.submit(request(1), None, deadline()).await.unwrap();
    assert_eq!(router.telemetry().routing.busy_rejections, 1);
    assert_eq!(full.script.launches(), 0);
    assert_eq!(free.script.launches(), 1);
    first.stop().await;
    second.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn incompatible_profiles_and_modes_do_not_submit() {
    let pki = Pki::new();
    let root = Root::new();
    let host = Host::start(&pki, Some(root.open(Limits::default()))).await;
    let client = Client::new(&pki, &[&host]);
    let router = client.open();
    let mut profiled = request(1);
    profiled.required_render_profile = "verified-retina".into();
    assert!(
        router
            .submit(profiled, None, Instant::now() + Duration::from_millis(300))
            .await
            .is_err()
    );
    let mut window = request(2);
    window.plan_json = fake::plan(
        r#"{"mode":"window","window":{"kind":"exact_title","value":"Main"},"driver":{"executable":{"kind":"path","root":"artifacts","path":"driver"},"cwd":"."}}"#,
    );
    assert!(
        router
            .submit(window, None, Instant::now() + Duration::from_millis(300))
            .await
            .is_err()
    );
    assert_eq!(root.script.launches(), 0);
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hosts_lacking_fixtures_or_app_reuse_are_skipped() {
    let pki = Pki::new();
    let fixtures_root = Root::new();
    let reuse_root = Root::new();
    let fixtures_host = Host::start(&pki, Some(fixtures_root.open(Limits::default()))).await;
    let reuse_host = Host::start(
        &pki,
        Some(reuse_root.open_with_modes(Limits::default(), vec!["window-capture/1".into()])),
    )
    .await;
    let fixtures_client = Client::new(&pki, &[&fixtures_host]);
    let fixtures_router = fixtures_client.open();
    let mut fixtures = request(1);
    fixtures.plan_json = br#"{"version":1,
        "build":{"targets":["//app:app"],"artifacts":{"app":{"target":"//app:app","kind":"app_bundle","path":"App.app"}}},
        "fixtures":[{"name":"engine","timeout_ms":1000,"command":{"executable":{"kind":"path","root":"workspace","path":"fixtures/start"},"cwd":"."}}],
        "states":[{"name":"default",
            "app":{"executable":{"kind":"path","root":"artifacts","path":"app/App.app/Contents/MacOS/app"},"cwd":"."},
            "capture":{"mode":"app_produced"},"output_png":"default.png","timeout_ms":5000}]}"#
        .to_vec();
    let error = fixtures_router
        .submit(fixtures.clone(), None, Instant::now() + Duration::from_millis(400))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("no eligible capture host"), "{error:#}");
    assert!(
        fixtures_router
            .status(&fixtures.request_uuid, deadline())
            .await
            .unwrap_err()
            .to_string()
            .contains("unknown capture request")
    );
    assert_eq!(fixtures_root.script.launches(), 0);

    let reuse_client = Client::new(&pki, &[&reuse_host]);
    let reuse_router = reuse_client.open();
    let mut reuse = request(2);
    reuse.plan_json = br#"{"version":1,
        "build":{"targets":["//app:app"],"artifacts":{"app":{"target":"//app:app","kind":"app_bundle","path":"App.app"}}},
        "states":[
            {"name":"default","app":{"executable":{"kind":"path","root":"artifacts","path":"app/App.app/Contents/MacOS/app"},"cwd":"."},
             "capture":{"mode":"window","window":{"kind":"exact_title","value":"Main"},"driver":{"executable":{"kind":"path","root":"artifacts","path":"driver"},"cwd":"."}},
             "output_png":"default.png","timeout_ms":5000},
            {"name":"again","app":{"executable":{"kind":"path","root":"artifacts","path":"app/App.app/Contents/MacOS/app"},"cwd":"."},
             "capture":{"mode":"window","window":{"kind":"exact_title","value":"Main"},"driver":{"executable":{"kind":"path","root":"artifacts","path":"driver"},"cwd":"."}},
             "output_png":"again.png","timeout_ms":5000,"reuse_previous_app":true}
        ]}"#
        .to_vec();
    let error = reuse_router
        .submit(reuse.clone(), None, Instant::now() + Duration::from_millis(400))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("no eligible capture host"), "{error:#}");
    assert_eq!(reuse_root.script.launches(), 0);
    fixtures_host.stop().await;
    reuse_host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn watch_stays_on_an_idle_stream_through_a_quiet_build() {
    let pki = Pki::new();
    let root = Root::new();
    root.script.pause_at("build");
    let host = Host::start(&pki, Some(root.open(Limits::default()))).await;
    let client = Client::new(&pki, &[&host]);
    let router = client.open();
    let job = router.submit(request(1), None, deadline()).await.unwrap();
    root.script.wait_paused();
    let watch = router.watch(&job.request_uuid, 0, deadline(), |_| Ok(()));
    let hold = async {
        tokio::time::sleep(Duration::from_secs(6)).await;
        assert_eq!(router.telemetry().transfer.watch_reconnects, 0);
        root.script.release();
    };
    let (ended, _) = tokio::join!(watch, hold);
    assert_eq!(ended.unwrap().state(), JobState::Succeeded);
    assert_eq!(router.telemetry().transfer.watch_reconnects, 0);
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn missing_tls_credentials_fail_before_probing_hosts() {
    let pki = Pki::new();
    let root = Root::new();
    let host = Host::start(&pki, Some(root.open(Limits::default()))).await;
    let client = Client::new(&pki, &[&host]);
    fs::remove_file(&client.config.certificate).unwrap();
    let router = client.open();
    let started = Instant::now();
    let error = router.submit(request(1), None, deadline()).await.unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(2), "{error:#}");
    assert!(!error.to_string().contains("no eligible capture host"), "{error:#}");
    assert_eq!(router.telemetry().routing.health_probes, 0);
    assert_eq!(root.script.launches(), 0);
    host.stop().await;
}

#[tokio::test]
async fn journal_opens_a_single_component_relative_directory() {
    let pki = Pki::new();
    let client = Client::new(&pki, &[]);
    let root = tempfile::tempdir().unwrap();
    let previous = std::env::current_dir().unwrap();
    std::env::set_current_dir(root.path()).unwrap();
    let opened = Router::open(client.config.clone(), std::path::Path::new("journal"));
    std::env::set_current_dir(&previous).unwrap();
    opened.unwrap();
    assert!(root.path().join("journal").join("requests.sqlite").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn follow_up_calls_accept_uppercase_and_unhyphenated_request_ids() {
    let pki = Pki::new();
    let root = Root::new();
    let host = Host::start(&pki, Some(root.open(Limits::default()))).await;
    let client = Client::new(&pki, &[&host]);
    let router = client.open();
    let job = router.submit(request(1), None, deadline()).await.unwrap();
    let upper = job.request_uuid.to_uppercase();
    let compact = job.request_uuid.replace('-', "");
    router.status(&upper, deadline()).await.unwrap();
    router.status(&compact, deadline()).await.unwrap();
    assert_eq!(request_uuid(&upper).unwrap(), job.request_uuid);
    assert_eq!(request_uuid(&compact).unwrap(), job.request_uuid);
    host.stop().await;
}

fn overlay(client: &Client, submission: &mut SubmitJobRequest, bytes: &[u8]) -> Upload {
    let file = client.directory.path().join("overlay");
    fs::write(&file, bytes).unwrap();
    let base = submission.source.clone().unwrap();
    let entries = vec![SourceEntry {
        path: "source.txt".into(),
        change: Some(source_entry::Change::File(RegularFile {
            size: bytes.len() as u64,
            sha256: sha256_hex(bytes),
            executable: false,
        })),
    }];
    let digest = content_digest(&base, &entries);
    submission.source.as_mut().unwrap().tree_digest = digest.clone();
    Upload {
        manifest: SourceManifest {
            base: Some(base),
            entries,
            content_digest: digest,
        },
        files: BTreeMap::from([("source.txt".into(), file)]),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hosts_below_upload_limits_are_skipped_before_transfer() {
    let pki = Pki::new();
    let small = Root::new();
    let free = Root::new();
    let first = Host::start(
        &pki,
        Some(small.open(Limits {
            upload_bytes: 1,
            ..Limits::default()
        })),
    )
    .await;
    let second = Host::start(&pki, Some(free.open(Limits::default()))).await;
    let client = Client::new(&pki, &[&first, &second]);
    let router = client.open();
    let mut submission = request(1);
    let upload = overlay(&client, &mut submission, b"source");
    let job = router.submit(submission, Some(&upload), deadline()).await.unwrap();
    router
        .watch(&job.request_uuid, 0, deadline(), |_| Ok(()))
        .await
        .unwrap();
    assert_eq!(small.script.launches(), 0);
    assert_eq!(free.script.launches(), 1);
    first.stop().await;
    second.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lost_reply_and_router_restart_keep_the_same_host_even_when_inventory_changes() {
    let pki = Pki::new();
    let root = Root::new();
    let other = Root::new();
    root.script.pause_at("supervise");
    let host = Host::start(&pki, Some(root.open(Limits::default()))).await;
    let second = Host::start(&pki, Some(other.open(Limits::default()))).await;
    let client = Client::new(&pki, &[&host, &second]);
    let router = client.open();
    let submission = request(1);
    // The real RPC continues after the caller's deadline, while its durable
    // acceptance is committed but the reply is not yet available.
    let error = router
        .submit(submission.clone(), None, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap_err();
    assert!(error.is::<OutcomeUnknown>(), "{error:#}");
    root.script.wait_paused();
    root.script.release();
    drop(router);
    client.inventory(vec![Client::endpoint(&second, 1)]);
    let router = client.open();
    let job = router.submit(submission.clone(), None, deadline()).await.unwrap();
    router
        .watch(&job.request_uuid, 0, deadline(), |_| Ok(()))
        .await
        .unwrap();
    assert_eq!(root.script.launches(), 1);
    assert_eq!(other.script.launches(), 0);
    host.stop().await;
    let error = router.submit(submission, None, deadline()).await.unwrap_err();
    assert!(error.is::<OutcomeUnknown>());
    assert_eq!(other.script.launches(), 0);
    second.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn credentials_inventory_reload_and_disabled_admissions_preserve_existing_jobs() {
    let pki = Pki::new();
    let root = Root::new();
    root.script.pause_at("build");
    let host = Host::start(&pki, Some(root.open(Limits::default()))).await;
    let client = Client::new(&pki, &[]);
    let router = client.open();
    assert_eq!(router.telemetry().routing.health_probes, 0);
    client.inventory(vec![Client::endpoint(&host, 0)]);
    let job = router.submit(request(1), None, deadline()).await.unwrap();
    root.script.wait_paused();
    let (cert, key) = pki.leaf(ALLOWED, false, false);
    fs::write(&client.config.certificate, cert).unwrap();
    fs::write(&client.config.private_key, key).unwrap();
    router.admission_switch().store(false, Ordering::Release);
    let probes = router.telemetry().routing.health_probes;
    assert!(
        router
            .submit(request(2), None, deadline())
            .await
            .unwrap_err()
            .to_string()
            .contains("disabled")
    );
    assert_eq!(router.telemetry().routing.health_probes, probes);
    router.status(&job.request_uuid, deadline()).await.unwrap();
    router.cancel(&job.request_uuid, deadline()).await.unwrap();
    root.script.release();
    let ended = router
        .watch(&job.request_uuid, 0, deadline(), |_| Ok(()))
        .await
        .unwrap();
    assert_eq!(ended.state(), JobState::Cancelled);
    assert!(ended.cleanup_verified);
    // Replacing the certificate is observed even for a previously opened client.
    fs::write(&client.config.certificate, "invalid certificate").unwrap();
    assert!(router.status(&job.request_uuid, deadline()).await.is_err());
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn upload_watch_restart_resume_download_and_digest_verification() {
    let pki = Pki::new();
    let root = Root::new();
    root.script.image(fake::png(1_000_000));
    let jobs = root.open(Limits {
        chunk_bytes: 4096,
        ..Limits::default()
    });
    let host = Host::start(&pki, Some(jobs.clone())).await;
    let address = host.addr;
    let client = Client::new(&pki, &[&host]);
    let router = client.open();
    let bytes = vec![b'x'; 10_000];
    let file = client.directory.path().join("source");
    fs::write(&file, &bytes).unwrap();
    let mut submission = request(1);
    let base = submission.source.clone().unwrap();
    let entries = vec![SourceEntry {
        path: "fixture.txt".into(),
        change: Some(source_entry::Change::File(RegularFile {
            size: bytes.len() as u64,
            sha256: sha256_hex(&bytes),
            executable: false,
        })),
    }];
    let digest = content_digest(&base, &entries);
    submission.source.as_mut().unwrap().tree_digest = digest.clone();
    let upload = Upload {
        manifest: SourceManifest {
            base: Some(base),
            entries,
            content_digest: digest.clone(),
        },
        files: BTreeMap::from([("fixture.txt".into(), file)]),
    };
    let job = router.submit(submission, Some(&upload), deadline()).await.unwrap();
    let mut cursor = 0;
    let ended = router
        .watch(&job.request_uuid, 0, deadline(), |event| {
            assert!(event.cursor > cursor);
            cursor = event.cursor;
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(ended.state(), JobState::Succeeded);
    assert_eq!(
        ended.manifest.as_ref().unwrap().source.as_ref().unwrap().tree_digest,
        digest
    );
    host.stop().await;
    drop(jobs);
    let restarted = Host::start_on(&pki, Some(root.open(Limits::default())), address).await;
    assert_eq!(
        router
            .watch(&job.request_uuid, cursor, deadline(), |_| panic!(
                "already acknowledged events replayed"
            ))
            .await
            .unwrap(),
        ended
    );
    let artifact = &ended.manifest.unwrap().artifacts[0];
    let path = client.directory.path().join("partial");
    fs::write(&path, &fake::png(1_000_000)[..12345]).unwrap();
    let mut file = tokio::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .await
        .unwrap();
    router
        .download(&job.request_uuid, artifact, &mut file, deadline())
        .await
        .unwrap();
    assert_eq!(fs::read(&path).unwrap(), fake::png(1_000_000));
    file.set_len(0).await.unwrap();
    use tokio::io::AsyncSeekExt;
    file.seek(std::io::SeekFrom::Start(0)).await.unwrap();
    file.write_all(b"wrong prefix").await.unwrap();
    assert!(
        router
            .download(&job.request_uuid, artifact, &mut file, deadline())
            .await
            .unwrap_err()
            .to_string()
            .contains("digest mismatch")
    );
    assert_eq!(file.metadata().await.unwrap().len(), 0);
    restarted.stop().await;
}

#[tokio::test]
async fn journal_is_exclusively_owned_and_constructor_does_no_network_work() {
    let pki = Pki::new();
    let client = Client::new(&pki, &[]);
    fs::remove_file(&client.config.certificate).unwrap();
    let router = client.open();
    assert_eq!(router.telemetry().routing.health_probes, 0);
    assert!(Router::open(client.config.clone(), &client.journal_dir()).is_err());
    Router::open_read_only(client.config.clone(), &client.journal_dir()).unwrap();
    drop(router);
    client.open();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_journaled_request_never_seen_by_the_host_is_resubmitted_there() {
    let pki = Pki::new();
    let root = Root::new();
    let other = Root::new();
    let host = Host::start(&pki, Some(root.open(Limits::default()))).await;
    let second = Host::start(&pki, Some(other.open(Limits::default()))).await;
    let client = Client::new(&pki, &[&host, &second]);
    let submission = request(1);
    client.pin_unsubmitted(&Client::endpoint(&host, 0), &submission);
    let router = client.open();
    let error = router.status(&submission.request_uuid, deadline()).await.unwrap_err();
    assert_eq!(
        error.downcast_ref::<tonic::Status>().unwrap().code(),
        tonic::Code::NotFound
    );
    assert!(!error.is::<OutcomeUnknown>(), "{error:#}");
    let job = router.submit(submission.clone(), None, deadline()).await.unwrap();
    router
        .watch(&job.request_uuid, 0, deadline(), |_| Ok(()))
        .await
        .unwrap();
    assert_eq!(root.script.launches(), 1);
    assert_eq!(other.script.launches(), 0);
    host.stop().await;
    second.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn read_only_status_works_while_a_writer_owns_the_journal() {
    let pki = Pki::new();
    let root = Root::new();
    let host = Host::start(&pki, Some(root.open(Limits::default()))).await;
    let client = Client::new(&pki, &[&host]);
    let writer = client.open();
    let job = writer.submit(request(1), None, deadline()).await.unwrap();
    let reader = Router::open_diagnostic(client.config.clone(), &client.journal_dir()).unwrap();
    reader.status(&job.request_uuid, deadline()).await.unwrap();
    writer
        .watch(&job.request_uuid, 0, deadline(), |_| Ok(()))
        .await
        .unwrap();
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn active_watch_and_download_reconnect_after_service_shutdown() {
    let pki = Pki::new();
    let root = Root::new();
    root.script.pause_at("build");
    root.script.image(fake::png(4 * 1024 * 1024));
    let jobs = root.open(Limits {
        chunk_bytes: 64,
        ..Limits::default()
    });
    let host = Host::start(&pki, Some(jobs.clone())).await;
    let address = host.addr;
    let client = Client::new(&pki, &[&host]);
    let router = client.open();
    let job = router.submit(request(1), None, deadline()).await.unwrap();
    root.script.wait_paused();
    let (observed, ready) = tokio::sync::oneshot::channel();
    let mut observed = Some(observed);
    let mut cursor = 0;
    let watch = router.watch(&job.request_uuid, 0, deadline(), |event| {
        assert!(event.cursor > cursor);
        cursor = event.cursor;
        if let Some(tx) = observed.take() {
            tx.send(()).unwrap();
        }
        Ok(())
    });
    let restart = async {
        ready.await.unwrap();
        host.stop().await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        let restarted = Host::start_on(&pki, Some(jobs.clone()), address).await;
        root.script.release();
        restarted
    };
    let (ended, host) = tokio::join!(watch, restart);
    let ended = ended.unwrap();
    assert_eq!(ended.state(), JobState::Succeeded);
    assert!(router.telemetry().transfer.watch_reconnects > 0);
    let artifact = &ended.manifest.unwrap().artifacts[0];
    let path = client.directory.path().join("interrupted");
    let mut file = tokio::fs::OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .open(&path)
        .await
        .unwrap();
    let download = router.download(&job.request_uuid, artifact, &mut file, deadline());
    let restart = async {
        tokio::time::timeout(Duration::from_secs(10), async {
            while fs::metadata(&path).unwrap().len() == 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap();
        assert!(fs::metadata(&path).unwrap().len() < artifact.size);
        host.stop().await;
        drop(jobs);
        tokio::time::sleep(Duration::from_millis(150)).await;
        // Tiny chunks make the initial interruption observable. After restart,
        // use normal chunks so recovery does not require tens of thousands of
        // asynchronous disk reads and writes within the operation deadline.
        Host::start_on(&pki, Some(root.open(Limits::default())), address).await
    };
    let (downloaded, host) = tokio::join!(download, restart);
    downloaded.unwrap();
    assert!(router.telemetry().transfer.transfer_reconnects > 0);
    assert_eq!(fs::read(path).unwrap(), fake::png(4 * 1024 * 1024));
    assert_eq!(root.script.launches(), 1);
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_callers_cannot_submit_the_same_request_twice() {
    let pki = Pki::new();
    let root = Root::new();
    let host = Host::start(&pki, Some(root.open(Limits::default()))).await;
    let client = Client::new(&pki, &[&host]);
    let router = std::sync::Arc::new(client.open());
    let submission = request(1);
    let tasks: Vec<_> = (0..2)
        .map(|_| {
            let router = router.clone();
            let submission = submission.clone();
            tokio::spawn(async move { router.submit(submission, None, deadline()).await })
        })
        .collect();
    let mut accepted = false;
    for task in tasks {
        accepted |= task.await.unwrap().is_ok();
    }
    assert!(accepted);
    assert_eq!(root.script.launches(), 1);
    let mut changed = submission;
    changed.source.as_mut().unwrap().commit_sha = "b".repeat(40);
    assert!(
        router
            .submit(changed, None, deadline())
            .await
            .unwrap_err()
            .to_string()
            .contains("different content")
    );
    assert_eq!(root.script.launches(), 1);
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn busy_upload_tries_another_host_before_any_job_is_submitted() {
    let pki = Pki::new();
    let full = Root::new();
    let free = Root::new();
    let first = Host::start(
        &pki,
        Some(full.open(Limits {
            spool_bytes: 1,
            ..Limits::default()
        })),
    )
    .await;
    let second = Host::start(&pki, Some(free.open(Limits::default()))).await;
    let client = Client::new(&pki, &[&first, &second]);
    let router = client.open();
    let mut submission = request(1);
    let base = submission.source.clone().unwrap();
    let path = client.directory.path().join("overlay");
    fs::write(&path, b"source").unwrap();
    let entries = vec![SourceEntry {
        path: "source.txt".into(),
        change: Some(source_entry::Change::File(RegularFile {
            size: 6,
            sha256: sha256_hex(b"source"),
            executable: false,
        })),
    }];
    let digest = content_digest(&base, &entries);
    submission.source.as_mut().unwrap().tree_digest = digest.clone();
    let upload = Upload {
        manifest: SourceManifest {
            base: Some(base),
            entries,
            content_digest: digest,
        },
        files: BTreeMap::from([("source.txt".into(), path)]),
    };
    let job = router.submit(submission, Some(&upload), deadline()).await.unwrap();
    router
        .watch(&job.request_uuid, 0, deadline(), |_| Ok(()))
        .await
        .unwrap();
    assert_eq!(router.telemetry().routing.busy_rejections, 1);
    assert_eq!(full.script.launches(), 0);
    assert_eq!(free.script.launches(), 1);
    first.stop().await;
    second.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_explicit_content_conflict_is_not_reconciled_as_a_success() {
    let pki = Pki::new();
    let root = Root::new();
    let host = Host::start(&pki, Some(root.open(Limits::default()))).await;
    let original = Client::new(&pki, &[&host]);
    let router = original.open();
    let mut submission = request(1);
    let job = router.submit(submission.clone(), None, deadline()).await.unwrap();
    router
        .watch(&job.request_uuid, 0, deadline(), |_| Ok(()))
        .await
        .unwrap();
    let conflicting = Client::new(&pki, &[&host]);
    submission.source.as_mut().unwrap().commit_sha = "b".repeat(40);
    for _ in 0..2 {
        let router = conflicting.open();
        let error = router.submit(submission.clone(), None, deadline()).await.unwrap_err();
        assert_eq!(
            error.downcast_ref::<tonic::Status>().unwrap().code(),
            tonic::Code::AlreadyExists
        );
    }
    assert_eq!(root.script.launches(), 1);
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replaying_the_same_request_id_and_deadline_reconciles() {
    let pki = Pki::new();
    let root = Root::new();
    let host = Host::start(&pki, Some(root.open(Limits::default()))).await;
    let client = Client::new(&pki, &[&host]);
    let router = client.open();
    let mut submission = request(1);
    let job = router.submit(submission.clone(), None, deadline()).await.unwrap();
    router
        .watch(&job.request_uuid, 0, deadline(), |_| Ok(()))
        .await
        .unwrap();
    let again = router.submit(submission.clone(), None, deadline()).await.unwrap();
    assert_eq!(again.request_uuid, job.request_uuid);
    assert_eq!(router.telemetry().routing.reconciled, 1);
    submission.deadlines.as_mut().unwrap().absolute_unix_ms += 1;
    submission = fake::seal(submission);
    assert!(
        router
            .submit(submission, None, deadline())
            .await
            .unwrap_err()
            .to_string()
            .contains("different content")
    );
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn archive_drops_completed_mappings_and_keeps_unresolved() {
    let pki = Pki::new();
    let root = Root::new();
    let host = Host::start(&pki, Some(root.open(Limits::default()))).await;
    let client = Client::new(&pki, &[&host]);
    let router = client.open();
    let finished = router.submit(request(1), None, deadline()).await.unwrap();
    router
        .watch(&finished.request_uuid, 0, deadline(), |_| Ok(()))
        .await
        .unwrap();
    root.script.pause_at("build");
    let live = router.submit(request(2), None, deadline()).await.unwrap();
    root.script.wait_paused();
    assert_eq!(router.archive_completed(Duration::ZERO).unwrap(), 1);
    assert!(
        router
            .status(&finished.request_uuid, deadline())
            .await
            .unwrap_err()
            .to_string()
            .contains("unknown capture request")
    );
    router.status(&live.request_uuid, deadline()).await.unwrap();
    root.script.release();
    router.cancel(&live.request_uuid, deadline()).await.unwrap();
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_quarantined_host_does_not_permanently_refuse_the_request() {
    let pki = Pki::new();
    let sick = Root::new();
    sick.script.fail_at("verify");
    let sick_jobs = sick.open(Limits::default());
    let first = sick_jobs
        .submit(capture_test_support::fake::CLIENT, request(90))
        .unwrap();
    fake::wait_for(&sick_jobs, &fake::by_id(&first), JobState::Quarantined);
    let quarantined = Host::start(&pki, Some(sick_jobs)).await;
    let free = Root::new();
    let healthy = Host::start(&pki, Some(free.open(Limits::default()))).await;
    let client = Client::new(&pki, &[&quarantined, &healthy]);
    let router = client.open();
    let job = router.submit(request(1), None, deadline()).await.unwrap();
    router
        .watch(&job.request_uuid, 0, deadline(), |_| Ok(()))
        .await
        .unwrap();
    assert_eq!(free.script.launches(), 1);
    assert_eq!(sick.script.launches(), 1);
    quarantined.stop().await;
    healthy.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn standalone_observation_records_completion_for_a_fresh_archive() {
    let pki = Pki::new();
    let root = Root::new();
    root.script.pause_at("build");
    let host = Host::start(&pki, Some(root.open(Limits::default()))).await;
    let client = Client::new(&pki, &[&host]);
    let router = client.open();
    let job = router.submit(request(1), None, deadline()).await.unwrap();
    root.script.wait_paused();
    assert!(!matches!(job.state(), JobState::Succeeded | JobState::Failed));
    client.pin_unsubmitted_row(&Client::endpoint(&host, 0), &request(2));
    drop(router);
    let observer = Router::open_diagnostic(client.config.clone(), &client.journal_dir()).unwrap();
    root.script.release();
    observer
        .watch(&job.request_uuid, 0, deadline(), |_| Ok(()))
        .await
        .unwrap();
    drop(observer);
    let archiver = client.open();
    assert_eq!(archiver.archive_completed(Duration::ZERO).unwrap(), 1);
    assert!(
        archiver
            .status(&job.request_uuid, deadline())
            .await
            .unwrap_err()
            .to_string()
            .contains("unknown capture request")
    );
    assert_eq!(archiver.archive_completed(Duration::ZERO).unwrap(), 0);
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refused_not_found_replay_never_contacts_a_host() {
    let pki = Pki::new();
    let root = Root::new();
    let host = Host::start(&pki, Some(root.open(Limits::default()))).await;
    let client = Client::new(&pki, &[&host]);
    let submission = request(1);
    client.pin_unsubmitted(&Client::endpoint(&host, 0), &submission);
    rusqlite::Connection::open(client.journal_dir().join("requests.sqlite"))
        .unwrap()
        .execute(
            "UPDATE requests SET refusal=?, completed_unix_ms=1 WHERE id=?",
            rusqlite::params![tonic::Code::NotFound as i32, submission.request_uuid],
        )
        .unwrap();
    // Missing credentials make any accidental host contact observable.
    fs::remove_file(&client.config.certificate).unwrap();
    let router = client.open();
    let error = router.submit(submission, None, deadline()).await.unwrap_err();
    assert_eq!(
        error.downcast_ref::<tonic::Status>().unwrap().code(),
        tonic::Code::NotFound
    );
    assert_eq!(root.script.launches(), 0);
    assert_eq!(router.archive_completed(Duration::ZERO).unwrap(), 1);
    host.stop().await;
}

#[tokio::test]
async fn read_only_submit_fails_before_credentials_or_host_probes() {
    let pki = Pki::new();
    let client = Client::new(&pki, &[]);
    drop(client.open());
    fs::remove_file(&client.config.certificate).unwrap();
    let router = Router::open_read_only(client.config.clone(), &client.journal_dir()).unwrap();
    assert!(
        router
            .submit(request(1), None, deadline())
            .await
            .unwrap_err()
            .to_string()
            .contains("read-only")
    );
    assert_eq!(router.telemetry().routing.health_probes, 0);
}
