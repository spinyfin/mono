//! gRPC handlers: authorize, move blocking work off the runtime and stream
//! results. Lifecycle decisions live in [`crate::jobs`].
use std::fs::File;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncReadExt;

use capture_protocol::v1::capture_service_server::CaptureService;
use capture_protocol::v1::source_chunk::Body;
use capture_protocol::{MAX_MESSAGE_BYTES, MAX_PLAN_BYTES, PLAN_VERSION, v1::*};
use tokio::sync::{Semaphore, mpsc, watch};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status, Streaming};

use crate::jobs::{Jobs, exhausted};
use crate::refusal::Refusal;
use crate::source::internal;
use crate::tls::Security;
use crate::{CAPABILITIES, RUNNER_UNAVAILABLE};

const CONCURRENT_UPLOADS: usize = 2;
const UPLOAD_IDLE: Duration = Duration::from_secs(30);
const WATCH_POLL: Duration = Duration::from_millis(200);
/// Room for artifact metadata beside the data in one message.
const CHUNK_OVERHEAD: usize = 4 * 1024;

pub(crate) struct Service {
    security: Security,
    /// Absent when no runner is configured.
    jobs: Option<Arc<Jobs>>,
    uploads: Semaphore,
    /// Ends long-lived streams so that shutdown can complete.
    stopped: watch::Receiver<bool>,
}

impl Service {
    pub(crate) fn new(security: Security, jobs: Option<Arc<Jobs>>, stopped: watch::Receiver<bool>) -> Self {
        Self {
            security,
            jobs,
            uploads: Semaphore::new(CONCURRENT_UPLOADS),
            stopped,
        }
    }

    fn client<T>(&self, request: &Request<T>) -> Result<(String, Arc<Jobs>), Refusal> {
        let client = self.security.authorize(request).map_err(Status::from)?;
        let jobs = self
            .jobs
            .clone()
            .ok_or_else(|| Status::unavailable(RUNNER_UNAVAILABLE))?;
        Ok((client, jobs))
    }
}

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> Result<T, Refusal> + Send + 'static) -> Result<T, Refusal> {
    tokio::task::spawn_blocking(work).await.map_err(internal)?
}

async fn next_chunk(stream: &mut Streaming<SourceChunk>) -> Result<Option<SourceChunk>, Refusal> {
    let message = tokio::time::timeout(UPLOAD_IDLE, stream.message())
        .await
        .map_err(|_| Status::deadline_exceeded("upload stalled"))?;
    Ok(message?)
}

fn required(job: Option<JobReference>) -> Result<JobReference, Refusal> {
    Ok(job.ok_or_else(|| Status::invalid_argument("a job reference is required"))?)
}

#[tonic::async_trait]
impl CaptureService for Service {
    async fn health(&self, request: Request<HealthRequest>) -> Result<Response<HealthResponse>, Status> {
        self.security.authorize(&request)?;
        let request = request.into_inner();
        let mut capabilities: Vec<String> = CAPABILITIES.iter().map(|s| (*s).into()).collect();
        let (slot, reason, limits) = match &self.jobs {
            // No GUI has been probed and no runner resources are available.
            None => (
                SlotState::Unavailable,
                RUNNER_UNAVAILABLE.into(),
                Limits {
                    chunk_bytes: MAX_MESSAGE_BYTES as u32,
                    plan_bytes: MAX_PLAN_BYTES as u32,
                    ..Default::default()
                },
            ),
            Some(jobs) => {
                capabilities.extend(jobs.modes().iter().cloned());
                let limits = jobs.limits().advertised();
                let jobs = jobs.clone();
                let (slot, reason) = blocking(move || Ok(jobs.health())).await?;
                (slot, reason, limits)
            }
        };
        let compatible = (request.plan_versions.is_empty() || request.plan_versions.contains(&PLAN_VERSION))
            && request
                .required_capabilities
                .iter()
                .all(|cap| capabilities.contains(cap));
        Ok(Response::new(HealthResponse {
            service_version: env!("CARGO_PKG_VERSION").into(),
            ready: slot == SlotState::Idle,
            compatible,
            plan_versions: vec![PLAN_VERSION],
            capabilities,
            slot: slot.into(),
            unavailable_reason: reason,
            // No render profile has been verified.
            render_profile: None,
            limits: Some(limits),
        }))
    }

    async fn upload_source(&self, request: Request<Streaming<SourceChunk>>) -> Result<Response<SourceHandle>, Status> {
        let (client, jobs) = self.client(&request)?;
        let _permit = self
            .uploads
            .try_acquire()
            .map_err(|_| exhausted("too many uploads in progress"))?;
        let mut stream = request.into_inner();
        let first = next_chunk(&mut stream)
            .await?
            .ok_or_else(|| Status::invalid_argument("upload is empty"))?;
        let Some(Body::Manifest(manifest)) = first.body else {
            return Err(Status::invalid_argument("the first chunk must be the manifest"));
        };
        let store = jobs.uploads().clone();
        let mut upload = blocking(move || store.begin(&client, &first.upload_id, manifest)).await?;
        while let Some(chunk) = next_chunk(&mut stream).await? {
            let Some(Body::File(file)) = chunk.body else {
                return Err(Status::invalid_argument("only the first chunk may be a manifest"));
            };
            upload = blocking(move || {
                upload.chunk(&chunk.upload_id, file)?;
                Ok(upload)
            })
            .await?;
        }
        Ok(Response::new(blocking(move || upload.finish()).await?))
    }

    async fn submit_job(&self, request: Request<SubmitJobRequest>) -> Result<Response<Job>, Status> {
        let (client, jobs) = self.client(&request)?;
        let request = request.into_inner();
        // Runs to completion even if the caller goes away.
        Ok(Response::new(blocking(move || jobs.submit(&client, request)).await?))
    }

    async fn get_job(&self, request: Request<JobReference>) -> Result<Response<Job>, Status> {
        let (client, jobs) = self.client(&request)?;
        let reference = request.into_inner();
        Ok(Response::new(blocking(move || jobs.get(&client, &reference)).await?))
    }

    async fn cancel_job(&self, request: Request<JobReference>) -> Result<Response<Job>, Status> {
        let (client, jobs) = self.client(&request)?;
        let reference = request.into_inner();
        Ok(Response::new(blocking(move || jobs.cancel(&client, &reference)).await?))
    }

    type WatchJobStream = ReceiverStream<Result<JobEvent, Status>>;

    async fn watch_job(&self, request: Request<WatchJobRequest>) -> Result<Response<Self::WatchJobStream>, Status> {
        let (client, jobs) = self.client(&request)?;
        let request = request.into_inner();
        let reference = required(request.job)?;
        let poll = move |after| {
            let (jobs, client, reference) = (jobs.clone(), client.clone(), reference.clone());
            blocking(move || jobs.events(&client, &reference, after))
        };
        let mut after = request.after_cursor;
        // Unknown jobs and bad cursors fail the call rather than the stream.
        let mut batch = poll(after).await?;
        let (tx, rx) = mpsc::channel(16);
        let mut stopped = self.stopped.clone();
        tokio::spawn(async move {
            let follow = async {
                loop {
                    let (events, done) = batch;
                    let idle = events.is_empty();
                    for event in events {
                        after = event.cursor;
                        if tx.send(Ok(event)).await.is_err() {
                            return;
                        }
                    }
                    if done {
                        return;
                    }
                    if idle {
                        tokio::time::sleep(WATCH_POLL).await;
                    }
                    batch = match poll(after).await {
                        Ok(batch) => batch,
                        Err(status) => {
                            let _ = tx.send(Err(status.into())).await;
                            return;
                        }
                    };
                }
            };
            tokio::select! {
                _ = follow => {}
                _ = tx.closed() => {}
                _ = stopped.changed() => {}
            }
        });
        Ok(Response::new(ReceiverStream::new(rx)))
    }

    type ReadArtifactStream = ReceiverStream<Result<ArtifactChunk, Status>>;

    async fn read_artifact(
        &self,
        request: Request<ReadArtifactRequest>,
    ) -> Result<Response<Self::ReadArtifactStream>, Status> {
        let (client, jobs) = self.client(&request)?;
        let request = request.into_inner();
        let reference = required(request.job)?;
        let chunk = (jobs.limits().chunk_bytes as usize).clamp(1, MAX_MESSAGE_BYTES - CHUNK_OVERHEAD) as u64;
        let (name, offset) = (request.artifact_name, request.offset);
        let (artifact, file) = blocking(move || jobs.artifact(&client, &reference, &name, offset)).await?;
        let (tx, rx) = mpsc::channel(2);
        let mut stopped = self.stopped.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = send_artifact(tx, artifact.to_proto(), file, offset, chunk) => {}
                _ = stopped.changed() => {}
            }
        });
        Ok(Response::new(ReceiverStream::new(rx)))
    }
}

/// At least one chunk is sent, so a resume at the end still carries metadata.
async fn send_artifact(
    tx: mpsc::Sender<Result<ArtifactChunk, Status>>,
    artifact: Artifact,
    file: File,
    mut offset: u64,
    chunk: u64,
) {
    let mut file = tokio::fs::File::from_std(file);
    loop {
        let mut data = Vec::new();
        if let Err(error) = (&mut file).take(chunk).read_to_end(&mut data).await {
            let _ = tx.send(Err(internal(error).into())).await;
            return;
        }
        let sent = data.len() as u64;
        let message = ArtifactChunk {
            artifact: Some(artifact.clone()),
            offset,
            data,
        };
        if tx.send(Ok(message)).await.is_err() {
            return;
        }
        offset += sent;
        if sent == 0 || offset >= artifact.size {
            return;
        }
    }
}
