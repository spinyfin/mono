use crate::source::FrozenUpload;
use async_trait::async_trait;
use boss_protocol::{CaptureArtifact, CaptureJobState, CaptureJobView};
use std::{
    path::Path,
    sync::{Arc, atomic::Ordering},
};
use tokio::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub enum CaptureTransportError {
    Busy,
    Disabled,
    Incompatible,
    Invalid(String),
    NotConfigured,
    NotSubmitted,
    OutcomeUnknown {
        request_id: String,
    },
    RemoteUnavailable,
    Unauthorized,
    /// Pre-acceptance failure where the fleet may still be reachable; unlike
    /// `RemoteUnavailable`, this never authorizes local fallback.
    Unavailable,
}

#[derive(bon::Builder)]
pub struct CaptureSubmitSpec {
    pub request: capture_protocol::v1::SubmitJobRequest,
    pub wait_timeout: Duration,
    pub upload: Option<FrozenUpload>,
}

#[async_trait]
pub trait CaptureRuntime: Send + Sync {
    fn configured(&self) -> bool;
    fn set_admissions_enabled(&self, enabled: bool);
    fn request_journaled(&self, _request_id: &str) -> bool {
        false
    }
    async fn submit(&self, spec: CaptureSubmitSpec) -> Result<CaptureJobView, CaptureTransportError>;
    async fn status(&self, request_id: &str) -> Result<CaptureJobView, CaptureTransportError>;
    async fn cancel(&self, request_id: &str) -> Result<CaptureJobView, CaptureTransportError>;
    async fn watch(
        &self,
        request_id: &str,
        cursor: u64,
        timeout: Duration,
    ) -> Result<CaptureJobView, CaptureTransportError>;
    async fn download(
        &self,
        request_id: &str,
        artifact: &str,
        dest: &Path,
    ) -> Result<CaptureArtifact, CaptureTransportError>;
}

pub(crate) struct NotConfiguredRuntime;

#[async_trait]
impl CaptureRuntime for NotConfiguredRuntime {
    fn configured(&self) -> bool {
        false
    }
    fn set_admissions_enabled(&self, _enabled: bool) {}
    async fn submit(&self, _spec: CaptureSubmitSpec) -> Result<CaptureJobView, CaptureTransportError> {
        Err(CaptureTransportError::NotConfigured)
    }
    async fn status(&self, _request_id: &str) -> Result<CaptureJobView, CaptureTransportError> {
        Err(CaptureTransportError::NotConfigured)
    }
    async fn cancel(&self, _request_id: &str) -> Result<CaptureJobView, CaptureTransportError> {
        Err(CaptureTransportError::NotConfigured)
    }
    async fn watch(
        &self,
        _request_id: &str,
        _cursor: u64,
        _timeout: Duration,
    ) -> Result<CaptureJobView, CaptureTransportError> {
        Err(CaptureTransportError::NotConfigured)
    }
    async fn download(
        &self,
        _request_id: &str,
        _artifact: &str,
        _dest: &Path,
    ) -> Result<CaptureArtifact, CaptureTransportError> {
        Err(CaptureTransportError::NotConfigured)
    }
}

pub struct RouterRuntime {
    router: capture_client::Router,
}

impl RouterRuntime {
    pub fn from_installed(capture_dir: &Path, admissions_enabled: bool) -> anyhow::Result<Option<Arc<Self>>> {
        let files = capture_client::ConfigFiles {
            inventory: capture_dir.join("inventory.json"),
            certificate: capture_dir.join("client.crt"),
            private_key: capture_dir.join("client.key"),
            ca: capture_dir.join("ca.crt"),
        };
        if !(files.inventory.is_file()
            && files.certificate.is_file()
            && files.private_key.is_file()
            && files.ca.is_file())
        {
            return Ok(None);
        }
        let router = capture_client::Router::open(files, &capture_dir.join("journal"))?;
        router.admission_switch().store(admissions_enabled, Ordering::Release);
        Ok(Some(Arc::new(Self { router })))
    }
}

pub(crate) fn map_router_error(err: anyhow::Error) -> CaptureTransportError {
    if let Some(unknown) = err.downcast_ref::<capture_client::OutcomeUnknown>() {
        return CaptureTransportError::OutcomeUnknown {
            request_id: unknown.request_id.clone(),
        };
    }
    tracing::warn!(error = %format!("{err:#}"), "capture transport failed");
    if let Some(cause) = err.downcast_ref::<capture_client::AdmissionFailure>() {
        return match cause {
            capture_client::AdmissionFailure::Disabled => CaptureTransportError::Disabled,
            capture_client::AdmissionFailure::Busy => CaptureTransportError::Busy,
            capture_client::AdmissionFailure::Unauthorized => CaptureTransportError::Unauthorized,
            capture_client::AdmissionFailure::Unreachable => CaptureTransportError::RemoteUnavailable,
            capture_client::AdmissionFailure::Incompatible => CaptureTransportError::Incompatible,
            capture_client::AdmissionFailure::Ambiguous => CaptureTransportError::Unavailable,
        };
    }
    let status = err.downcast_ref::<tonic::Status>();
    match status.map(tonic::Status::code) {
        Some(tonic::Code::ResourceExhausted) => return CaptureTransportError::Busy,
        Some(tonic::Code::PermissionDenied | tonic::Code::Unauthenticated) => {
            return CaptureTransportError::Unauthorized;
        }
        _ => {}
    }
    if err.downcast_ref::<capture_client::NotSubmitted>().is_some() {
        return CaptureTransportError::NotSubmitted;
    }
    CaptureTransportError::Invalid(if status.is_some() {
        "capture operation failed".into()
    } else {
        "capture routing failed".into()
    })
}

fn artifact_io_error(error: std::io::Error) -> CaptureTransportError {
    tracing::warn!(error = %error, "capture artifact storage failed");
    CaptureTransportError::Invalid("capture artifact storage failed".into())
}

fn map_job_state(state: capture_protocol::v1::JobState) -> CaptureJobState {
    use capture_protocol::v1::JobState;
    match state {
        JobState::Accepted => CaptureJobState::Accepted,
        JobState::Preparing => CaptureJobState::Preparing,
        JobState::Building => CaptureJobState::Building,
        JobState::Capturing => CaptureJobState::Capturing,
        JobState::Cleaning => CaptureJobState::Cleaning,
        JobState::Succeeded => CaptureJobState::Succeeded,
        JobState::Failed => CaptureJobState::Failed,
        JobState::Cancelled => CaptureJobState::Cancelled,
        JobState::Recovering => CaptureJobState::Recovering,
        JobState::Quarantined => CaptureJobState::Quarantined,
        JobState::Unspecified => CaptureJobState::OutcomeUnknown,
    }
}

pub(crate) fn map_job(job: capture_protocol::v1::Job, fallback_eligible: bool) -> CaptureJobView {
    if !job.original_failure.is_empty() || !job.cleanup_failure.is_empty() {
        tracing::warn!(
            request_id = job.request_uuid,
            original_failure = job.original_failure,
            cleanup_failure = job.cleanup_failure,
            "capture job failed"
        );
    }
    let artifacts = job
        .manifest
        .as_ref()
        .map(|manifest| {
            manifest
                .artifacts
                .iter()
                .map(|artifact| {
                    CaptureArtifact::builder()
                        .complete(artifact.complete)
                        .name(artifact.name.clone())
                        .sha256(artifact.sha256.clone())
                        .size(artifact.size)
                        .maybe_height((artifact.height > 0).then_some(artifact.height))
                        .maybe_media_type((!artifact.media_type.is_empty()).then(|| artifact.media_type.clone()))
                        .maybe_width((artifact.width > 0).then_some(artifact.width))
                        .build()
                })
                .collect()
        })
        .unwrap_or_default();
    CaptureJobView::builder()
        .cleanup_verified(job.cleanup_verified)
        .cursor(job.cursor)
        .fallback_eligible(fallback_eligible)
        .state(map_job_state(job.state()))
        .request_id(job.request_uuid)
        .artifacts(artifacts)
        .maybe_cleanup_failure((!job.cleanup_failure.is_empty()).then_some("capture cleanup failed"))
        .maybe_original_failure((!job.original_failure.is_empty()).then_some("capture job failed"))
        // Only the known phase names cross to a worker, never service text.
        .maybe_phase(
            ["preparing", "building", "capturing"]
                .into_iter()
                .find(|phase| *phase == job.failed_phase),
        )
        .build()
}

#[async_trait]
impl CaptureRuntime for RouterRuntime {
    fn configured(&self) -> bool {
        true
    }
    fn set_admissions_enabled(&self, enabled: bool) {
        self.router.admission_switch().store(enabled, Ordering::Release);
    }
    fn request_journaled(&self, request_id: &str) -> bool {
        self.router.request_journaled(request_id).unwrap_or(true)
    }
    async fn submit(&self, spec: CaptureSubmitSpec) -> Result<CaptureJobView, CaptureTransportError> {
        let deadline = Instant::now() + spec.wait_timeout;
        let mut request = spec.request;
        request.canonical_request_hash = capture_protocol::request::request_hash(&request);
        let job = self
            .router
            .submit(request, spec.upload.as_ref().map(|u| &u.upload), deadline)
            .await
            .map_err(map_router_error)?;
        Ok(map_job(job, false))
    }
    async fn status(&self, request_id: &str) -> Result<CaptureJobView, CaptureTransportError> {
        let job = self
            .router
            .status(request_id, Instant::now() + Duration::from_secs(15))
            .await
            .map_err(map_router_error)?;
        Ok(map_job(job, false))
    }
    async fn cancel(&self, request_id: &str) -> Result<CaptureJobView, CaptureTransportError> {
        let job = self
            .router
            .cancel(request_id, Instant::now() + Duration::from_secs(30))
            .await
            .map_err(map_router_error)?;
        Ok(map_job(job, false))
    }
    async fn watch(
        &self,
        request_id: &str,
        cursor: u64,
        timeout: Duration,
    ) -> Result<CaptureJobView, CaptureTransportError> {
        #[derive(Debug, thiserror::Error)]
        #[error("capture watch advanced")]
        struct Advanced;
        let deadline = Instant::now()
            + timeout.clamp(
                Duration::from_millis(1),
                Duration::from_millis(crate::validation::MAX_WATCH_MS),
            );
        let baseline = self
            .router
            .status(request_id, deadline)
            .await
            .map_err(map_router_error)?;
        if baseline.cursor > cursor
            || matches!(
                baseline.state(),
                capture_protocol::v1::JobState::Succeeded
                    | capture_protocol::v1::JobState::Failed
                    | capture_protocol::v1::JobState::Cancelled
                    | capture_protocol::v1::JobState::Quarantined
            )
        {
            return Ok(map_job(baseline, false));
        }
        let mut latest = None;
        let result = self
            .router
            .watch(request_id, cursor, deadline, |event| {
                if let Some(job) = &event.job {
                    latest = Some(job.clone());
                    return Err(Advanced.into());
                }
                Ok(())
            })
            .await;
        match (result, latest) {
            (Ok(job), _) | (Err(_), Some(job)) => Ok(map_job(job, false)),
            (Err(_), None) if Instant::now() >= deadline => Ok(map_job(baseline, false)),
            (Err(error), None) => Err(map_router_error(error)),
        }
    }
    async fn download(
        &self,
        request_id: &str,
        artifact: &str,
        dest: &Path,
    ) -> Result<CaptureArtifact, CaptureTransportError> {
        let job = self.status(request_id).await?;
        let listed = job
            .artifacts
            .iter()
            .find(|item| item.name == artifact)
            .cloned()
            .ok_or_else(|| CaptureTransportError::Invalid(format!("unknown artifact {artifact}")))?;
        if !crate::download::transferable(&listed) || listed.size > 64 * 1024 * 1024 {
            return Err(CaptureTransportError::Invalid(
                "capture artifact exceeds download bounds".into(),
            ));
        }
        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(artifact_io_error)?;
        }
        let file = tokio::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(dest)
            .await
            .map_err(artifact_io_error)?;
        let mut file = file;
        let proto = capture_protocol::v1::Artifact {
            name: listed.name.clone(),
            size: listed.size,
            sha256: listed.sha256.clone(),
            media_type: listed.media_type.clone().unwrap_or_default(),
            width: listed.width.unwrap_or(0),
            height: listed.height.unwrap_or(0),
            complete: listed.complete,
        };
        self.router
            .download(request_id, &proto, &mut file, Instant::now() + Duration::from_secs(60))
            .await
            .map_err(map_router_error)?;
        Ok(listed)
    }
}
