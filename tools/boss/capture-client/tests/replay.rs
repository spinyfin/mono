use super::*;
use capture_protocol::v1::capture_service_server::{CaptureService, CaptureServiceServer};
use std::sync::{Arc, Mutex};
use tonic::{Request, Response, Status};

#[derive(Default)]
struct Calls {
    health: usize,
    uploads: usize,
    submissions: Vec<SubmitJobRequest>,
    lookups: usize,
    upload_times: Vec<Instant>,
}

#[derive(Clone)]
struct Scripted {
    calls: Arc<Mutex<Calls>>,
    replay_upload: bool,
}

type Stream<T> = futures::stream::BoxStream<'static, Result<T, Status>>;

#[tonic::async_trait]
impl CaptureService for Scripted {
    async fn health(&self, request: Request<HealthRequest>) -> Result<Response<HealthResponse>, Status> {
        let mut calls = self.calls.lock().unwrap();
        calls.health += 1;
        // A pinned replay waits through busy, quarantined and unready states.
        let slot = if self.replay_upload {
            match calls.health {
                1 => SlotState::Busy,
                2 => SlotState::Quarantined,
                3 => SlotState::Unavailable,
                _ => SlotState::Idle,
            }
        } else {
            SlotState::Idle
        };
        Ok(Response::new(HealthResponse {
            ready: slot == SlotState::Idle,
            compatible: true,
            slot: slot.into(),
            plan_versions: vec![1],
            capabilities: request.into_inner().required_capabilities,
            limits: Some(capture_protocol::v1::Limits {
                upload_bytes: 100_000,
                chunk_bytes: 4096,
                ..Default::default()
            }),
            ..Default::default()
        }))
    }

    async fn upload_source(
        &self,
        mut stream: Request<tonic::Streaming<SourceChunk>>,
    ) -> Result<Response<SourceHandle>, Status> {
        let mut digest = String::new();
        while let Some(chunk) = stream.get_mut().message().await? {
            if let Some(source_chunk::Body::Manifest(manifest)) = chunk.body {
                digest = manifest.content_digest;
            }
        }
        let mut calls = self.calls.lock().unwrap();
        assert!(calls.health >= 4, "upload began before readiness");
        calls.uploads += 1;
        calls.upload_times.push(Instant::now());
        if calls.uploads == 1 {
            let mut error = Status::resource_exhausted("upload spool busy");
            error
                .metadata_mut()
                .insert("grpc-retry-pushback-ms", "1200".parse().unwrap());
            return Err(error);
        }
        Ok(Response::new(SourceHandle {
            handle: "fresh-upload".into(),
            verified_digest: digest,
            ..Default::default()
        }))
    }

    async fn submit_job(&self, request: Request<SubmitJobRequest>) -> Result<Response<Job>, Status> {
        let request = request.into_inner();
        let mut calls = self.calls.lock().unwrap();
        calls.submissions.push(request.clone());
        if !self.replay_upload && calls.submissions.len() == 1 {
            return Err(Status::unavailable("reply lost before durable admission"));
        }
        assert_eq!(request.canonical_request_hash, request_hash(&request));
        Ok(Response::new(Job {
            request_uuid: request.request_uuid,
            state: JobState::Succeeded.into(),
            ..Default::default()
        }))
    }

    async fn get_job(&self, _: Request<JobReference>) -> Result<Response<Job>, Status> {
        self.calls.lock().unwrap().lookups += 1;
        Err(Status::not_found("no durable admission"))
    }

    type WatchJobStream = Stream<JobEvent>;
    async fn watch_job(&self, _: Request<WatchJobRequest>) -> Result<Response<Self::WatchJobStream>, Status> {
        Err(Status::unimplemented("unused"))
    }
    type ReadArtifactStream = Stream<ArtifactChunk>;
    async fn read_artifact(
        &self,
        _: Request<ReadArtifactRequest>,
    ) -> Result<Response<Self::ReadArtifactStream>, Status> {
        Err(Status::unimplemented("unused"))
    }
    async fn cancel_job(&self, _: Request<JobReference>) -> Result<Response<Job>, Status> {
        Err(Status::unimplemented("unused"))
    }
}

async fn exercise(replay_upload: bool) {
    let pki = Pki::new();
    let other = Root::new();
    let second = Host::start(&pki, Some(other.open(Limits::default()))).await;
    let client = Client::new(&pki, &[&second]);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (cert, key) = pki.leaf(HOST, true, false);
    let tls = tonic::transport::ServerTlsConfig::new()
        .identity(tonic::transport::Identity::from_pem(cert, key))
        .client_ca_root(tonic::transport::Certificate::from_pem(pki.0.pem()));
    let calls = Arc::new(Mutex::new(Calls::default()));
    let service = Scripted {
        calls: calls.clone(),
        replay_upload,
    };
    let incoming = futures::stream::unfold(listener, |listener| async {
        Some((listener.accept().await.map(|(socket, _)| socket), listener))
    });
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        tonic::transport::Server::builder()
            .tls_config(tls)
            .unwrap()
            .add_service(CaptureServiceServer::new(service))
            .serve_with_incoming_shutdown(incoming, async {
                let _ = stopped.await;
            })
            .await
            .unwrap();
    });
    let pinned = Endpoint {
        name: "scripted".into(),
        endpoint: format!("https://{address}"),
        server_name: HOST.into(),
        repositories: vec!["mono".into()],
    };
    client.inventory(vec![pinned.clone(), Client::endpoint(&second, 1)]);
    let mut submission = request(1);
    let upload = replay_upload.then(|| overlay(&client, &mut submission, b"source"));
    let original_hash = request_hash(&submission);
    if replay_upload {
        client.pin_unsubmitted(&pinned, &submission);
    }
    let router = client.open();
    let job = router.submit(submission, upload.as_ref(), deadline()).await.unwrap();
    assert_eq!(job.state(), JobState::Succeeded);
    assert_eq!(other.script.launches(), 0);
    {
        let calls = calls.lock().unwrap();
        assert_eq!(calls.lookups, 1);
        if replay_upload {
            assert_eq!(calls.uploads, 2);
            assert!(calls.upload_times[1].duration_since(calls.upload_times[0]) >= Duration::from_millis(1200));
            assert_eq!(router.telemetry().routing.busy_rejections, 1);
            let sent = &calls.submissions[0];
            assert_eq!(sent.source.as_ref().unwrap().upload_handle, "fresh-upload");
            assert_ne!(sent.canonical_request_hash, original_hash);
        } else {
            assert_eq!(calls.submissions.len(), 2);
            assert_eq!(calls.submissions[0], calls.submissions[1]);
        }
    }
    stop.send(()).unwrap();
    server.await.unwrap();
    second.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pinned_upload_waits_for_readiness_and_honors_pushback() {
    exercise(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lost_submit_reply_followed_by_not_found_resubmits_to_the_same_host() {
    exercise(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn journaled_overlay_is_reuploaded_and_accepted_by_the_pinned_host() {
    let pki = Pki::new();
    let root = Root::new();
    let other = Root::new();
    let host = Host::start(&pki, Some(root.open(Limits::default()))).await;
    let second = Host::start(&pki, Some(other.open(Limits::default()))).await;
    let client = Client::new(&pki, &[&second]);
    let mut submission = request(1);
    let upload = overlay(&client, &mut submission, b"source");
    client.pin_unsubmitted(&Client::endpoint(&host, 0), &submission);
    let router = client.open();
    let job = router.submit(submission, Some(&upload), deadline()).await.unwrap();
    let ended = router
        .watch(&job.request_uuid, 0, deadline(), |_| Ok(()))
        .await
        .unwrap();
    assert_eq!(ended.state(), JobState::Succeeded);
    assert_eq!(root.script.launches(), 1);
    assert_eq!(other.script.launches(), 0);
    assert_eq!(router.telemetry().transfer.upload_bytes, 6);
    host.stop().await;
    second.stop().await;
}
