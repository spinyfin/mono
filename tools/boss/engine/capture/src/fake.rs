use crate::{CaptureRuntime, CaptureSubmitSpec, CaptureTransportError, view_for};
use async_trait::async_trait;
use boss_protocol::{CaptureArtifact, CaptureJobState, CaptureJobView};
use std::time::Duration;
use std::{
    collections::HashMap,
    path::Path,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};
#[derive(Clone, Copy)]
pub enum FakeSubmit {
    Accept,
    RemoteUnavailable,
    Busy,
    Incompatible,
    NotSubmitted,
    OutcomeUnknown,
    Disabled,
    Unavailable,
    NotConfigured,
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
pub struct FakeCapture {
    configured: AtomicBool,
    pub downloads: AtomicUsize,
    pub download_failures: AtomicUsize,
    pub watch_timeout: StdMutex<Option<Duration>>,
    pub reservation_path: StdMutex<Option<std::path::PathBuf>>,
    admissions: AtomicBool,
    next_submit: StdMutex<FakeSubmit>,
    jobs: StdMutex<HashMap<String, CaptureJobView>>,
    hashes: StdMutex<HashMap<String, String>>,
    artifacts: StdMutex<HashMap<String, HashMap<String, Vec<u8>>>>,
}

impl FakeCapture {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            configured: AtomicBool::new(true),
            downloads: AtomicUsize::new(0),
            download_failures: AtomicUsize::new(0),
            watch_timeout: StdMutex::new(None),
            reservation_path: StdMutex::new(None),
            admissions: AtomicBool::new(true),
            next_submit: StdMutex::new(FakeSubmit::Accept),
            jobs: StdMutex::new(HashMap::new()),
            hashes: StdMutex::new(HashMap::new()),
            artifacts: StdMutex::new(HashMap::new()),
        })
    }

    /// Add or replace one artifact of a stored job.
    pub fn put_artifact(&self, request_id: &str, artifact: CaptureArtifact, bytes: Vec<u8>) {
        self.artifacts
            .lock()
            .expect("fake capture")
            .entry(request_id.to_owned())
            .or_default()
            .insert(artifact.name.clone(), bytes);
        if let Some(job) = self.jobs.lock().expect("fake capture").get_mut(request_id) {
            job.artifacts.retain(|item| item.name != artifact.name);
            job.artifacts.push(artifact);
        }
    }

    pub fn fail_next(&self, kind: &str) {
        *self.next_submit.lock().expect("fake capture") = match kind {
            "remote_unavailable" => FakeSubmit::RemoteUnavailable,
            "busy" => FakeSubmit::Busy,
            "incompatible" => FakeSubmit::Incompatible,
            "not_submitted" => FakeSubmit::NotSubmitted,
            "outcome_unknown" => FakeSubmit::OutcomeUnknown,
            "disabled" => FakeSubmit::Disabled,
            "unavailable" => FakeSubmit::Unavailable,
            "not_configured" => FakeSubmit::NotConfigured,
            _ => FakeSubmit::Accept,
        };
    }
}

#[async_trait]
impl CaptureRuntime for FakeCapture {
    fn configured(&self) -> bool {
        self.configured.load(Ordering::Acquire)
    }
    fn set_admissions_enabled(&self, enabled: bool) {
        self.admissions.store(enabled, Ordering::Release);
    }
    fn request_journaled(&self, request_id: &str) -> bool {
        self.hashes.lock().expect("fake capture").contains_key(request_id)
    }
    async fn submit(&self, spec: CaptureSubmitSpec) -> Result<CaptureJobView, CaptureTransportError> {
        if let Some(path) = self.reservation_path.lock().expect("reservation path").as_ref() {
            let store = crate::ownership::OwnershipStore::open(path).expect("durable capture ownership");
            let owned = store
                .get(&spec.request.request_uuid)
                .expect("read reservation")
                .expect("reserve ownership before submission");
            assert_eq!(
                owned.absolute_unix_ms,
                spec.request.deadlines.as_ref().unwrap().absolute_unix_ms
            );
        }
        if !self.configured() {
            return Err(CaptureTransportError::NotConfigured);
        }
        if !self.admissions.load(Ordering::Acquire) {
            return Err(CaptureTransportError::Disabled);
        }
        let hash = content_hash(&spec);
        if let Some(existing) = self
            .hashes
            .lock()
            .expect("fake capture")
            .get(&spec.request.request_uuid)
        {
            if existing == &hash {
                return self
                    .jobs
                    .lock()
                    .expect("fake capture")
                    .get(&spec.request.request_uuid)
                    .cloned()
                    .ok_or(CaptureTransportError::Invalid("missing replayed job".into()));
            }
            return Err(CaptureTransportError::Invalid(
                "request UUID was already used for different content".into(),
            ));
        }
        let outcome = *self.next_submit.lock().expect("fake capture");
        *self.next_submit.lock().expect("fake capture") = FakeSubmit::Accept;
        match outcome {
            FakeSubmit::Busy => return Err(CaptureTransportError::Busy),
            FakeSubmit::Disabled => return Err(CaptureTransportError::Disabled),
            FakeSubmit::Incompatible => return Err(CaptureTransportError::Incompatible),
            FakeSubmit::NotSubmitted => return Err(CaptureTransportError::NotSubmitted),
            FakeSubmit::Unavailable => return Err(CaptureTransportError::Unavailable),
            FakeSubmit::NotConfigured => return Err(CaptureTransportError::NotConfigured),
            FakeSubmit::OutcomeUnknown => {}
            FakeSubmit::RemoteUnavailable => {
                let job = view_for(&spec.request.request_uuid, CaptureJobState::RemoteUnavailable, true);
                self.store(&spec.request.request_uuid, &hash, job.clone(), Vec::new());
                return Ok(job);
            }
            FakeSubmit::Accept => {}
        }
        let png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        let digest = capture_protocol::sha256_hex(&png);
        let job = CaptureJobView::builder()
            .cleanup_verified(true)
            .cursor(1)
            .fallback_eligible(false)
            .request_id(spec.request.request_uuid.clone())
            .state(CaptureJobState::Succeeded)
            .artifacts(vec![
                CaptureArtifact::builder()
                    .complete(true)
                    .name("board.png")
                    .sha256(digest)
                    .size(png.len() as u64)
                    .media_type("image/png")
                    .width(1)
                    .height(1)
                    .build(),
            ])
            .build();
        self.store(&spec.request.request_uuid, &hash, job.clone(), png);
        if matches!(outcome, FakeSubmit::OutcomeUnknown) {
            return Err(CaptureTransportError::OutcomeUnknown {
                request_id: spec.request.request_uuid,
            });
        }
        Ok(job)
    }
    async fn status(&self, request_id: &str) -> Result<CaptureJobView, CaptureTransportError> {
        self.jobs
            .lock()
            .expect("fake capture")
            .get(request_id)
            .cloned()
            .ok_or_else(|| CaptureTransportError::Invalid("unknown capture request".into()))
    }
    async fn cancel(&self, request_id: &str) -> Result<CaptureJobView, CaptureTransportError> {
        let mut jobs = self.jobs.lock().expect("fake capture");
        let Some(job) = jobs.get_mut(request_id) else {
            return Err(CaptureTransportError::Invalid("unknown capture request".into()));
        };
        job.state = CaptureJobState::Cancelled;
        job.cursor = job.cursor.saturating_add(1);
        Ok(job.clone())
    }
    async fn watch(
        &self,
        request_id: &str,
        _cursor: u64,
        timeout: Duration,
    ) -> Result<CaptureJobView, CaptureTransportError> {
        *self.watch_timeout.lock().expect("watch timeout") = Some(timeout);
        self.status(request_id).await
    }
    async fn download(
        &self,
        request_id: &str,
        artifact: &str,
        dest: &Path,
    ) -> Result<CaptureArtifact, CaptureTransportError> {
        self.downloads.fetch_add(1, Ordering::Relaxed);
        if self
            .download_failures
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
            .is_ok()
        {
            std::fs::write(dest, b"partial").expect("fake partial download");
            return Err(CaptureTransportError::Invalid("interrupted transfer".into()));
        }
        let job = self.status(request_id).await?;
        let listed = job
            .artifacts
            .iter()
            .find(|item| item.name == artifact)
            .cloned()
            .ok_or_else(|| CaptureTransportError::Invalid(format!("unknown artifact {artifact}")))?;
        let bytes = self
            .artifacts
            .lock()
            .expect("fake capture")
            .get(request_id)
            .and_then(|files| files.get(artifact).cloned())
            .unwrap_or_default();
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|err| CaptureTransportError::Invalid(err.to_string()))?;
        }
        std::fs::write(dest, bytes).map_err(|err| CaptureTransportError::Invalid(err.to_string()))?;
        Ok(listed)
    }
}

impl FakeCapture {
    fn store(&self, request_id: &str, hash: &str, job: CaptureJobView, png: Vec<u8>) {
        self.hashes
            .lock()
            .expect("fake capture")
            .insert(request_id.to_owned(), hash.to_owned());
        self.jobs
            .lock()
            .expect("fake capture")
            .insert(request_id.to_owned(), job);
        if !png.is_empty() {
            self.artifacts
                .lock()
                .expect("fake capture")
                .entry(request_id.to_owned())
                .or_default()
                .insert("board.png".into(), png);
        }
    }
}

fn content_hash(spec: &CaptureSubmitSpec) -> String {
    capture_protocol::request::request_hash(&spec.request)
}
