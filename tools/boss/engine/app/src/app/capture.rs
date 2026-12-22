//! Worker-facing capture job handlers.
//!
//! Identity comes from the authenticated worker connection. Repository,
//! source, plan, output-path and job-ownership confinement run on every
//! operation. Replies are typed views with no host names, endpoints or
//! credentials. Routing is delegated to [`capture_client`]; when the
//! installed endpoint manifest or trust bundle is absent, every new
//! admission is `not_configured`.

use super::*;

use std::collections::{BTreeMap, HashMap};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex as StdMutex;
#[cfg(test)]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use boss_metrics::Registry;
use boss_protocol::{
    CAPTURE_LOCAL_FALLBACK_WARNING, CAPTURE_LOCAL_RUNNER_REQUIREMENT, CaptureArtifact, CaptureJobState, CaptureJobView,
    CaptureLocalFallbackAuthorization, CaptureRefusal, CaptureRefusalCode, CaptureResultChunk, CaptureSourceChunkAck,
    CaptureSourceKind, MAX_CAPTURE_CHUNK_BYTES,
};
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};
use tokio::time::{Duration, Instant};

boss_metrics::register_counter!(
    CAPTURE_SUBMITTED,
    "capture.submitted",
    "CaptureSubmit admitted a remote capture job.",
);
boss_metrics::register_counter!(
    CAPTURE_REPLAYED,
    "capture.replayed",
    "CaptureSubmit returned an existing job for the same request id.",
);
boss_metrics::register_counter!(CAPTURE_REFUSED, "capture.refused", "A capture request was refused.",);
boss_metrics::register_counter!(
    CAPTURE_LOCAL_FALLBACK,
    "capture.local_fallback_authorized",
    "CaptureSubmit authorized a local fallback after remote unavailability.",
);

pub fn register_metrics(registry: &Registry) {
    registry.register_counter(&CAPTURE_SUBMITTED);
    registry.register_counter(&CAPTURE_REPLAYED);
    registry.register_counter(&CAPTURE_REFUSED);
    registry.register_counter(&CAPTURE_LOCAL_FALLBACK);
}

#[derive(Debug, Clone)]
pub(crate) enum CaptureTransportError {
    Busy,
    Disabled,
    Invalid(String),
    NotConfigured,
    OutcomeUnknown { request_id: String },
    RemoteUnavailable,
    Unauthorized,
}

#[derive(Debug, Clone)]
pub(crate) struct OverlayFile {
    pub path: String,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone)]
pub(crate) struct AssembledOverlay {
    pub manifest_json: String,
    pub files: Vec<OverlayFile>,
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
pub(crate) struct CaptureSubmitSpec {
    pub request_id: String,
    pub repository: String,
    pub commit_sha: String,
    pub source: CaptureSourceKind,
    pub plan_json: Vec<u8>,
    pub selected_states: Vec<String>,
    pub required_render_profile: String,
    pub wait_timeout: Duration,
    pub build_timeout: Option<Duration>,
    pub capture_timeout: Option<Duration>,
    pub tree_digest: Option<String>,
    pub overlay: Option<AssembledOverlay>,
}

#[async_trait]
pub(crate) trait CaptureRuntime: Send + Sync {
    fn configured(&self) -> bool;
    fn set_admissions_enabled(&self, enabled: bool);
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

struct NotConfiguredRuntime;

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

struct RouterRuntime {
    router: capture_client::Router,
}

impl RouterRuntime {
    fn from_installed(capture_dir: &Path, admissions_enabled: bool) -> anyhow::Result<Option<Arc<Self>>> {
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

fn map_router_error(err: anyhow::Error) -> CaptureTransportError {
    if let Some(unknown) = err.downcast_ref::<capture_client::OutcomeUnknown>() {
        return CaptureTransportError::OutcomeUnknown {
            request_id: unknown.request_id.clone(),
        };
    }
    let msg = err.to_string();
    if msg.contains("remote capture is disabled") {
        CaptureTransportError::Disabled
    } else if msg.contains("no eligible capture host")
        || msg.contains("capture queue deadline exceeded")
        || msg.contains("capture operation deadline exceeded")
    {
        CaptureTransportError::RemoteUnavailable
    } else if msg.contains("resource exhausted") || msg.contains("one job holds") {
        CaptureTransportError::Busy
    } else if msg.contains("not authorized") || msg.contains("permission denied") {
        CaptureTransportError::Unauthorized
    } else {
        tracing::warn!(error = %format!("{err:#}"), "capture transport failed");
        CaptureTransportError::Invalid("capture routing failed".into())
    }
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

fn map_job(job: capture_protocol::v1::Job, fallback_eligible: bool) -> CaptureJobView {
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
        .maybe_cleanup_failure((!job.cleanup_failure.is_empty()).then_some(job.cleanup_failure))
        .maybe_original_failure((!job.original_failure.is_empty()).then_some(job.original_failure))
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
    async fn submit(&self, spec: CaptureSubmitSpec) -> Result<CaptureJobView, CaptureTransportError> {
        if spec.source == CaptureSourceKind::Workspace && spec.overlay.is_none() {
            return Err(CaptureTransportError::Invalid(
                "workspace source requires a completed overlay upload".into(),
            ));
        }
        let overlay = spec.overlay.as_ref();
        let upload = overlay
            .map(|overlay| build_upload(&spec, overlay))
            .transpose()
            .map_err(CaptureTransportError::Invalid)?;
        let mut request = capture_protocol::v1::SubmitJobRequest {
            request_uuid: spec.request_id.clone(),
            canonical_request_hash: String::new(),
            source: Some(capture_protocol::v1::PinnedSource {
                repository: spec.repository,
                commit_sha: spec.commit_sha,
                upload_handle: String::new(),
                tree_digest: spec.tree_digest.unwrap_or_default(),
            }),
            plan_json: spec.plan_json,
            deadlines: Some(capture_protocol::v1::Deadlines {
                absolute_unix_ms: 0,
                preparation_ms: spec.wait_timeout.as_millis() as u64,
                build_ms: spec.build_timeout.map(|d| d.as_millis() as u64).unwrap_or(0),
                capture_ms: spec.capture_timeout.map(|d| d.as_millis() as u64).unwrap_or(0),
                cleanup_ms: 0,
            }),
            required_render_profile: spec.required_render_profile,
        };
        let _selected_states = spec.selected_states;
        request.canonical_request_hash = capture_protocol::request::request_hash(&request);
        let deadline = Instant::now() + spec.wait_timeout;
        let job = self
            .router
            .submit(request, upload.as_ref(), deadline)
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
        let deadline = Instant::now() + timeout.max(Duration::from_millis(1));
        loop {
            let job = self.status(request_id).await?;
            if job.cursor > cursor || is_terminal(job.state) {
                return Ok(job);
            }
            if Instant::now() >= deadline {
                return Ok(job);
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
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
        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|err| CaptureTransportError::Invalid(err.to_string()))?;
        }
        let file = tokio::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(dest)
            .await
            .map_err(|err| CaptureTransportError::Invalid(err.to_string()))?;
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

fn build_upload(spec: &CaptureSubmitSpec, overlay: &AssembledOverlay) -> Result<capture_client::Upload, String> {
    let mut files = BTreeMap::new();
    let mut entries = Vec::new();
    let dir = std::env::temp_dir().join(format!("boss-capture-{}", spec.request_id));
    std::fs::create_dir_all(&dir).map_err(|err| err.to_string())?;
    for file in &overlay.files {
        let path = dir.join(&file.path);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|err| err.to_string())?;
        }
        std::fs::write(&path, &file.bytes).map_err(|err| err.to_string())?;
        files.insert(file.path.clone(), path);
        entries.push(capture_protocol::v1::SourceEntry {
            path: file.path.clone(),
            change: Some(capture_protocol::v1::source_entry::Change::File(
                capture_protocol::v1::RegularFile {
                    size: file.bytes.len() as u64,
                    sha256: capture_protocol::sha256_hex(&file.bytes),
                    executable: false,
                },
            )),
        });
    }
    let _manifest_json = overlay.manifest_json.as_str();
    let base = capture_protocol::v1::PinnedSource {
        repository: spec.repository.clone(),
        commit_sha: spec.commit_sha.clone(),
        upload_handle: String::new(),
        tree_digest: spec.tree_digest.clone().unwrap_or_default(),
    };
    let content_digest = capture_protocol::source::content_digest(&base, &entries);
    Ok(capture_client::Upload {
        manifest: capture_protocol::v1::SourceManifest {
            base: Some(base),
            entries,
            content_digest,
        },
        files,
    })
}

fn is_terminal(state: CaptureJobState) -> bool {
    matches!(
        state,
        CaptureJobState::Succeeded
            | CaptureJobState::Failed
            | CaptureJobState::Cancelled
            | CaptureJobState::Quarantined
            | CaptureJobState::RemoteUnavailable
            | CaptureJobState::Disabled
            | CaptureJobState::NotConfigured
            | CaptureJobState::OutcomeUnknown
    )
}

#[derive(Clone, bon::Builder)]
#[builder(on(String, into))]
struct OwnedJob {
    request_id: String,
    execution_id: String,
    work_item_id: String,
    workspace: String,
    repository: String,
    commit_sha: String,
    source_kind: String,
    tree_digest: Option<String>,
    plan_sha256: String,
    output_dir: String,
    outcome: CaptureJobState,
    fallback_eligible: bool,
    content_hash: String,
}

struct OwnershipStore {
    conn: StdMutex<Connection>,
}

impl OwnershipStore {
    fn open(path: &Path) -> anyhow::Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS capture_jobs (
                request_id TEXT PRIMARY KEY,
                execution_id TEXT NOT NULL,
                work_item_id TEXT NOT NULL,
                workspace TEXT NOT NULL,
                repository TEXT NOT NULL,
                commit_sha TEXT NOT NULL,
                source_kind TEXT NOT NULL,
                tree_digest TEXT,
                plan_sha256 TEXT NOT NULL,
                output_dir TEXT NOT NULL,
                outcome TEXT NOT NULL,
                fallback_eligible INTEGER NOT NULL DEFAULT 0,
                content_hash TEXT NOT NULL
            );",
        )?;
        Ok(Self {
            conn: StdMutex::new(conn),
        })
    }

    fn get(&self, request_id: &str) -> anyhow::Result<Option<OwnedJob>> {
        let conn = self.conn.lock().expect("capture ownership lock");
        conn.query_row(
            "SELECT request_id, execution_id, work_item_id, workspace, repository, commit_sha,
                    source_kind, tree_digest, plan_sha256, output_dir, outcome, fallback_eligible, content_hash
             FROM capture_jobs WHERE request_id = ?1",
            params![request_id],
            row_to_owned,
        )
        .optional()
        .map_err(Into::into)
    }

    fn insert(&self, job: &OwnedJob) -> anyhow::Result<()> {
        let conn = self.conn.lock().expect("capture ownership lock");
        conn.execute(
            "INSERT INTO capture_jobs (
                request_id, execution_id, work_item_id, workspace, repository, commit_sha,
                source_kind, tree_digest, plan_sha256, output_dir, outcome, fallback_eligible, content_hash
             ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
            params![
                job.request_id,
                job.execution_id,
                job.work_item_id,
                job.workspace,
                job.repository,
                job.commit_sha,
                job.source_kind,
                job.tree_digest,
                job.plan_sha256,
                job.output_dir,
                state_name(job.outcome),
                job.fallback_eligible as i64,
                job.content_hash,
            ],
        )?;
        Ok(())
    }

    fn update_outcome(
        &self,
        request_id: &str,
        outcome: CaptureJobState,
        fallback_eligible: bool,
    ) -> anyhow::Result<()> {
        let conn = self.conn.lock().expect("capture ownership lock");
        conn.execute(
            "UPDATE capture_jobs SET outcome = ?2, fallback_eligible = ?3 WHERE request_id = ?1",
            params![request_id, state_name(outcome), fallback_eligible as i64],
        )?;
        Ok(())
    }
}

fn row_to_owned(row: &rusqlite::Row<'_>) -> rusqlite::Result<OwnedJob> {
    Ok(OwnedJob {
        request_id: row.get(0)?,
        execution_id: row.get(1)?,
        work_item_id: row.get(2)?,
        workspace: row.get(3)?,
        repository: row.get(4)?,
        commit_sha: row.get(5)?,
        source_kind: row.get(6)?,
        tree_digest: row.get(7)?,
        plan_sha256: row.get(8)?,
        output_dir: row.get(9)?,
        outcome: parse_state(&row.get::<_, String>(10)?),
        fallback_eligible: row.get::<_, i64>(11)? != 0,
        content_hash: row.get(12)?,
    })
}

fn state_name(state: CaptureJobState) -> &'static str {
    match state {
        CaptureJobState::Accepted => "accepted",
        CaptureJobState::Preparing => "preparing",
        CaptureJobState::Building => "building",
        CaptureJobState::Capturing => "capturing",
        CaptureJobState::Cleaning => "cleaning",
        CaptureJobState::Succeeded => "succeeded",
        CaptureJobState::Failed => "failed",
        CaptureJobState::Cancelled => "cancelled",
        CaptureJobState::Recovering => "recovering",
        CaptureJobState::Quarantined => "quarantined",
        CaptureJobState::RemoteUnavailable => "remote_unavailable",
        CaptureJobState::Disabled => "disabled",
        CaptureJobState::NotConfigured => "not_configured",
        CaptureJobState::OutcomeUnknown => "outcome_unknown",
    }
}

fn parse_state(name: &str) -> CaptureJobState {
    match name {
        "accepted" => CaptureJobState::Accepted,
        "preparing" => CaptureJobState::Preparing,
        "building" => CaptureJobState::Building,
        "capturing" => CaptureJobState::Capturing,
        "cleaning" => CaptureJobState::Cleaning,
        "succeeded" => CaptureJobState::Succeeded,
        "failed" => CaptureJobState::Failed,
        "cancelled" => CaptureJobState::Cancelled,
        "recovering" => CaptureJobState::Recovering,
        "quarantined" => CaptureJobState::Quarantined,
        "remote_unavailable" => CaptureJobState::RemoteUnavailable,
        "disabled" => CaptureJobState::Disabled,
        "not_configured" => CaptureJobState::NotConfigured,
        _ => CaptureJobState::OutcomeUnknown,
    }
}

struct PendingUpload {
    request_id: String,
    chunks: BTreeMap<u64, Vec<u8>>,
    manifest_json: Option<String>,
    eof: bool,
}

pub(crate) struct CaptureService {
    runtime: Arc<dyn CaptureRuntime>,
    ownership: OwnershipStore,
    uploads: StdMutex<HashMap<(String, String), PendingUpload>>,
    download_root: PathBuf,
}

impl CaptureService {
    pub(crate) fn open(
        state_root: &Path,
        runtime: Option<Arc<dyn CaptureRuntime>>,
        admissions_enabled: bool,
    ) -> anyhow::Result<Arc<Self>> {
        let capture_dir = state_root.join("capture");
        std::fs::create_dir_all(&capture_dir)?;
        let runtime: Arc<dyn CaptureRuntime> = match runtime {
            Some(runtime) => {
                runtime.set_admissions_enabled(admissions_enabled);
                runtime
            }
            None => match RouterRuntime::from_installed(&capture_dir, admissions_enabled)? {
                Some(runtime) => runtime,
                None => Arc::new(NotConfiguredRuntime),
            },
        };
        Ok(Arc::new(Self {
            runtime,
            ownership: OwnershipStore::open(&capture_dir.join("ownership.sqlite"))?,
            uploads: StdMutex::new(HashMap::new()),
            download_root: capture_dir.join("downloads"),
        }))
    }

    pub(crate) fn set_admissions_enabled(&self, enabled: bool) {
        self.runtime.set_admissions_enabled(enabled);
    }
}

#[cfg(test)]
#[derive(Clone, Copy)]
enum FakeSubmit {
    Accept,
    RemoteUnavailable,
    Busy,
    OutcomeUnknown,
    Disabled,
    NotConfigured,
}

#[cfg(test)]
pub(crate) struct FakeCapture {
    configured: AtomicBool,
    admissions: AtomicBool,
    next_submit: StdMutex<FakeSubmit>,
    jobs: StdMutex<HashMap<String, CaptureJobView>>,
    hashes: StdMutex<HashMap<String, String>>,
    artifacts: StdMutex<HashMap<String, HashMap<String, Vec<u8>>>>,
}

#[cfg(test)]
impl FakeCapture {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            configured: AtomicBool::new(true),
            admissions: AtomicBool::new(true),
            next_submit: StdMutex::new(FakeSubmit::Accept),
            jobs: StdMutex::new(HashMap::new()),
            hashes: StdMutex::new(HashMap::new()),
            artifacts: StdMutex::new(HashMap::new()),
        })
    }

    pub(crate) fn fail_next(&self, kind: &str) {
        *self.next_submit.lock().expect("fake capture") = match kind {
            "remote_unavailable" => FakeSubmit::RemoteUnavailable,
            "busy" => FakeSubmit::Busy,
            "outcome_unknown" => FakeSubmit::OutcomeUnknown,
            "disabled" => FakeSubmit::Disabled,
            "not_configured" => FakeSubmit::NotConfigured,
            _ => FakeSubmit::Accept,
        };
    }
}

#[cfg(test)]
#[async_trait]
impl CaptureRuntime for FakeCapture {
    fn configured(&self) -> bool {
        self.configured.load(Ordering::Acquire)
    }
    fn set_admissions_enabled(&self, enabled: bool) {
        self.admissions.store(enabled, Ordering::Release);
    }
    async fn submit(&self, spec: CaptureSubmitSpec) -> Result<CaptureJobView, CaptureTransportError> {
        if !self.configured() {
            return Err(CaptureTransportError::NotConfigured);
        }
        if !self.admissions.load(Ordering::Acquire) {
            return Err(CaptureTransportError::Disabled);
        }
        let hash = content_hash(&spec);
        if let Some(existing) = self.hashes.lock().expect("fake capture").get(&spec.request_id) {
            if existing == &hash {
                return self
                    .jobs
                    .lock()
                    .expect("fake capture")
                    .get(&spec.request_id)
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
            FakeSubmit::NotConfigured => return Err(CaptureTransportError::NotConfigured),
            FakeSubmit::OutcomeUnknown => {
                return Err(CaptureTransportError::OutcomeUnknown {
                    request_id: spec.request_id,
                });
            }
            FakeSubmit::RemoteUnavailable => {
                let job = view_for(&spec.request_id, CaptureJobState::RemoteUnavailable, true);
                self.store(&spec.request_id, &hash, job.clone(), Vec::new());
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
            .request_id(spec.request_id.clone())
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
        self.store(&spec.request_id, &hash, job.clone(), png);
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
        _timeout: Duration,
    ) -> Result<CaptureJobView, CaptureTransportError> {
        self.status(request_id).await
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

#[cfg(test)]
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

fn view_for(request_id: &str, state: CaptureJobState, fallback_eligible: bool) -> CaptureJobView {
    CaptureJobView::builder()
        .cleanup_verified(false)
        .cursor(1)
        .fallback_eligible(fallback_eligible)
        .request_id(request_id.to_owned())
        .state(state)
        .build()
}

#[cfg(test)]
fn content_hash(spec: &CaptureSubmitSpec) -> String {
    let mut hasher = Sha256::new();
    hasher.update(&spec.request_id);
    hasher.update(&spec.repository);
    hasher.update(&spec.commit_sha);
    hasher.update(format!("{:?}", spec.source));
    hasher.update(&spec.plan_json);
    hasher.update(spec.tree_digest.as_deref().unwrap_or(""));
    capture_protocol::hex(&hasher.finalize())
}

struct CallerContext {
    caller: proposals::AttributedCaller,
    workspace: PathBuf,
    product_slug: String,
}

fn attribute(ctx: &Dispatch, run_id: &str) -> Result<CallerContext, CaptureRefusal> {
    let caller = proposals::attribute_caller(&ctx.server_state, &ctx.work_db, ctx.peer_pid, run_id)
        .map_err(|error| refusal(CaptureRefusalCode::Unauthorized, false, None, error.message))?;
    let execution = ctx
        .work_db
        .get_execution(&caller.execution_id)
        .map_err(|err| refusal(CaptureRefusalCode::Unauthorized, false, None, err.to_string()))?;
    let workspace = execution
        .workspace_path
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| {
            refusal(
                CaptureRefusalCode::Confinement,
                false,
                None,
                "this execution has no workspace to confine capture to",
            )
        })?;
    let item = ctx
        .work_db
        .get_work_item(&caller.work_item_id)
        .map_err(|err| refusal(CaptureRefusalCode::Unauthorized, false, None, err.to_string()))?;
    let product = ctx
        .work_db
        .get_product(item.product_id())
        .ok()
        .flatten()
        .ok_or_else(|| {
            refusal(
                CaptureRefusalCode::Confinement,
                false,
                None,
                "this work item has no product repository",
            )
        })?;
    let product_slug = canonical_slug(product.repo_remote_url.as_deref().unwrap_or("")).ok_or_else(|| {
        refusal(
            CaptureRefusalCode::Confinement,
            false,
            None,
            "the product repository is not a GitHub remote",
        )
    })?;
    Ok(CallerContext {
        caller,
        workspace,
        product_slug,
    })
}

fn refusal(
    code: CaptureRefusalCode,
    fallback_eligible: bool,
    request_id: Option<String>,
    message: impl Into<String>,
) -> CaptureRefusal {
    CaptureRefusal::builder()
        .code(code)
        .fallback_eligible(fallback_eligible)
        .message(message.into())
        .maybe_request_id(request_id)
        .build()
}

fn refuse(
    code: CaptureRefusalCode,
    fallback_eligible: bool,
    request_id: Option<String>,
    message: impl Into<String>,
) -> FrontendEvent {
    FrontendEvent::CaptureRefused {
        refusal: refusal(code, fallback_eligible, request_id, message),
    }
}

fn send(ctx: &Dispatch, event: FrontendEvent) {
    if matches!(event, FrontendEvent::CaptureRefused { .. }) {
        CAPTURE_REFUSED.inc(&ctx.server_state.metrics);
    }
    send_response(&ctx.sink, &ctx.request_id, event);
}

fn send_refusal(ctx: &Dispatch, refusal: CaptureRefusal) {
    send(ctx, FrontendEvent::CaptureRefused { refusal });
}

fn require_uuid(id: &str) -> Result<String, CaptureRefusal> {
    capture_client::request_uuid(id)
        .map_err(|_| refusal(CaptureRefusalCode::Invalid, false, None, "request_id must be a UUID"))
}

fn require_commit_sha(sha: &str) -> Result<(), CaptureRefusal> {
    if sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err(refusal(
            CaptureRefusalCode::Invalid,
            false,
            None,
            "commit_sha must be a 40-character hex SHA",
        ))
    }
}

fn canonical_slug(value: &str) -> Option<String> {
    if let Some(slug) = boss_github::pr_url::parse_product_slug(value) {
        return Some(slug);
    }
    let trimmed = value.trim().trim_end_matches(".git");
    if trimmed.chars().filter(|c| *c == '/').count() == 1 && !trimmed.contains([':', ' ', '@']) {
        Some(trimmed.to_string())
    } else {
        None
    }
}

fn confine_output_dir(workspace: &Path, output_dir: &str) -> Result<PathBuf, CaptureRefusal> {
    if output_dir.is_empty() {
        return Err(refusal(
            CaptureRefusalCode::Confinement,
            false,
            None,
            "output_dir is required",
        ));
    }
    let requested = Path::new(output_dir);
    for component in requested.components() {
        match component {
            Component::Normal(_) | Component::RootDir | Component::Prefix(_) => {}
            _ => {
                return Err(refusal(
                    CaptureRefusalCode::Confinement,
                    false,
                    None,
                    "output_dir must stay inside the workspace",
                ));
            }
        }
    }
    let workspace = workspace.canonicalize().map_err(|err| {
        refusal(
            CaptureRefusalCode::Confinement,
            false,
            None,
            format!("workspace is unreadable: {err}"),
        )
    })?;
    let candidate = if requested.is_absolute() {
        requested.to_path_buf()
    } else {
        workspace.join(requested)
    };
    let mut existing = candidate.as_path();
    let mut missing = Vec::new();
    while !existing.exists() {
        match (existing.file_name(), existing.parent()) {
            (Some(name), Some(parent)) => {
                missing.push(name.to_owned());
                existing = parent;
            }
            _ => {
                return Err(refusal(
                    CaptureRefusalCode::Confinement,
                    false,
                    None,
                    "output_dir must stay inside the workspace",
                ));
            }
        }
    }
    let mut canonical = existing.canonicalize().map_err(|err| {
        refusal(
            CaptureRefusalCode::Confinement,
            false,
            None,
            format!("output_dir is unreadable: {err}"),
        )
    })?;
    for name in missing.into_iter().rev() {
        canonical.push(name);
    }
    if !canonical.starts_with(&workspace) {
        return Err(refusal(
            CaptureRefusalCode::Confinement,
            false,
            None,
            "output_dir must stay inside the workspace",
        ));
    }
    Ok(canonical)
}

fn decode_chunk(data_base64: &str) -> Result<Vec<u8>, CaptureRefusal> {
    let bytes = STANDARD
        .decode(data_base64.as_bytes())
        .map_err(|_| refusal(CaptureRefusalCode::Invalid, false, None, "chunk is not standard base64"))?;
    if bytes.len() > MAX_CAPTURE_CHUNK_BYTES {
        return Err(refusal(
            CaptureRefusalCode::Invalid,
            false,
            None,
            format!("chunk exceeds {MAX_CAPTURE_CHUNK_BYTES} bytes"),
        ));
    }
    Ok(bytes)
}

fn require_owned(
    service: &CaptureService,
    caller: &proposals::AttributedCaller,
    request_id: &str,
) -> Result<OwnedJob, CaptureRefusal> {
    let owned = service.ownership.get(request_id).map_err(|err| {
        refusal(
            CaptureRefusalCode::Unauthorized,
            false,
            Some(request_id.to_owned()),
            err.to_string(),
        )
    })?;
    let Some(owned) = owned else {
        return Err(refusal(
            CaptureRefusalCode::Unauthorized,
            false,
            Some(request_id.to_owned()),
            "this execution does not own that capture request",
        ));
    };
    if owned.execution_id != caller.execution_id {
        return Err(refusal(
            CaptureRefusalCode::Unauthorized,
            false,
            Some(request_id.to_owned()),
            "this execution does not own that capture request",
        ));
    }
    Ok(owned)
}

fn transport_event(err: CaptureTransportError, request_id: Option<String>) -> FrontendEvent {
    match err {
        CaptureTransportError::Busy => refuse(CaptureRefusalCode::Busy, false, request_id, "no capture host is free"),
        CaptureTransportError::Disabled => refuse(
            CaptureRefusalCode::Disabled,
            false,
            request_id,
            "remote capture is disabled",
        ),
        CaptureTransportError::Invalid(message) => refuse(CaptureRefusalCode::Invalid, false, request_id, message),
        CaptureTransportError::NotConfigured => refuse(
            CaptureRefusalCode::NotConfigured,
            false,
            request_id,
            "capture endpoint manifest or trust bundle is not installed",
        ),
        CaptureTransportError::OutcomeUnknown { request_id } => refuse(
            CaptureRefusalCode::OutcomeUnknown,
            false,
            Some(request_id),
            "acceptance on the journaled host could not be confirmed",
        ),
        CaptureTransportError::RemoteUnavailable => refuse(
            CaptureRefusalCode::RemoteUnavailable,
            true,
            request_id,
            "no eligible capture host before the queue deadline",
        ),
        CaptureTransportError::Unauthorized => refuse(
            CaptureRefusalCode::Unauthorized,
            false,
            request_id,
            "capture request is not authorized",
        ),
    }
}

fn validate_plan(plan_json: &str, selected_states: &[String]) -> Result<String, CaptureRefusal> {
    let plan = capture_protocol::plan::CapturePlan::decode(plan_json.as_bytes())
        .map_err(|err| refusal(CaptureRefusalCode::Invalid, false, None, err.to_string()))?;
    if selected_states.is_empty() {
        return Ok(capture_protocol::sha256_hex(plan_json.as_bytes()));
    }
    let mut seen = std::collections::BTreeSet::new();
    for name in selected_states {
        if !seen.insert(name) {
            return Err(refusal(
                CaptureRefusalCode::Invalid,
                false,
                None,
                format!("duplicate state {name}"),
            ));
        }
        if !plan.states.iter().any(|state| state.name == *name) {
            return Err(refusal(
                CaptureRefusalCode::Invalid,
                false,
                None,
                format!("unknown state {name}"),
            ));
        }
    }
    Ok(capture_protocol::sha256_hex(plan_json.as_bytes()))
}

fn flag_on(ctx: &Dispatch) -> bool {
    ctx.server_state
        .feature_flags
        .is_enabled(boss_feature_flags::REMOTE_SCREENSHOT_CAPTURE_FLAG)
}

pub(super) async fn handle_capture_submit(ctx: Dispatch, req: FrontendRequest) {
    let FrontendRequest::CaptureSubmit {
        run_id,
        request_id,
        repository,
        commit_sha,
        source,
        plan_json,
        selected_states,
        required_render_profile,
        wait_timeout_ms,
        build_timeout_ms,
        capture_timeout_ms,
        output_dir,
        local_after_unavailable,
        tree_digest,
        upload_id,
    } = req
    else {
        unreachable!()
    };
    let attributed = match attribute(&ctx, &run_id) {
        Ok(caller) => caller,
        Err(refusal) => return send_refusal(&ctx, refusal),
    };
    let request_id = match require_uuid(&request_id) {
        Ok(id) => id,
        Err(refusal) => return send_refusal(&ctx, refusal),
    };
    if let Err(refusal) = require_commit_sha(&commit_sha) {
        return send_refusal(&ctx, refusal);
    }
    let repo_slug = match canonical_slug(&repository) {
        Some(slug) if slug == attributed.product_slug => slug,
        _ => {
            return send(
                &ctx,
                refuse(
                    CaptureRefusalCode::Confinement,
                    false,
                    Some(request_id),
                    "repository is not the authenticated workspace's product remote",
                ),
            );
        }
    };
    let output_dir = match confine_output_dir(&attributed.workspace, &output_dir) {
        Ok(path) => path,
        Err(refusal) => return send_refusal(&ctx, refusal),
    };
    let plan_sha = match validate_plan(&plan_json, &selected_states) {
        Ok(sha) => sha,
        Err(refusal) => return send_refusal(&ctx, refusal),
    };
    if wait_timeout_ms == 0 {
        return send(
            &ctx,
            refuse(
                CaptureRefusalCode::Invalid,
                false,
                Some(request_id),
                "wait_timeout_ms must be positive",
            ),
        );
    }
    let service = &ctx.server_state.capture;
    if let Some(prior_id) = local_after_unavailable {
        return send(
            &ctx,
            authorize_local_fallback(
                &ctx,
                &attributed,
                &request_id,
                LocalFallbackMatch {
                    prior_id: &prior_id,
                    commit_sha: &commit_sha,
                    source,
                    tree_digest: &tree_digest,
                    plan_sha: &plan_sha,
                },
            ),
        );
    }
    if let Ok(Some(existing)) = service.ownership.get(&request_id) {
        if existing.execution_id != attributed.caller.execution_id {
            return send(
                &ctx,
                refuse(
                    CaptureRefusalCode::Unauthorized,
                    false,
                    Some(request_id),
                    "this execution does not own that capture request",
                ),
            );
        }
        let hash = submit_hash(&repo_slug, &commit_sha, source, &plan_sha, &tree_digest, &output_dir);
        if existing.content_hash != hash {
            return send(
                &ctx,
                refuse(
                    CaptureRefusalCode::Invalid,
                    false,
                    Some(request_id),
                    "request UUID was already used for different content",
                ),
            );
        }
        CAPTURE_REPLAYED.inc(&ctx.server_state.metrics);
        match service.runtime.status(&request_id).await {
            Ok(job) => {
                let _ = service
                    .ownership
                    .update_outcome(&request_id, job.state, job.fallback_eligible);
                return send(&ctx, FrontendEvent::CaptureJob { job });
            }
            Err(_) => {
                return send(
                    &ctx,
                    FrontendEvent::CaptureJob {
                        job: view_for(&request_id, existing.outcome, existing.fallback_eligible),
                    },
                );
            }
        }
    }
    if !flag_on(&ctx) {
        return send(
            &ctx,
            refuse(
                CaptureRefusalCode::Disabled,
                false,
                Some(request_id),
                "remote capture is disabled",
            ),
        );
    }
    if !service.runtime.configured() {
        return send(
            &ctx,
            refuse(
                CaptureRefusalCode::NotConfigured,
                false,
                Some(request_id),
                "capture endpoint manifest or trust bundle is not installed",
            ),
        );
    }
    let overlay = match (source, upload_id) {
        (CaptureSourceKind::Workspace, Some(upload_id)) => {
            match take_overlay(service, &attributed.caller.execution_id, &request_id, &upload_id) {
                Ok(overlay) => Some(overlay),
                Err(refusal) => return send_refusal(&ctx, refusal),
            }
        }
        (CaptureSourceKind::Workspace, None) => {
            return send(
                &ctx,
                refuse(
                    CaptureRefusalCode::Invalid,
                    false,
                    Some(request_id),
                    "workspace source requires a completed overlay upload",
                ),
            );
        }
        (CaptureSourceKind::Remote, _) => None,
    };
    let spec = CaptureSubmitSpec {
        request_id: request_id.clone(),
        repository: repo_slug.clone(),
        commit_sha: commit_sha.clone(),
        source,
        plan_json: plan_json.into_bytes(),
        selected_states,
        required_render_profile: required_render_profile.unwrap_or_default(),
        wait_timeout: Duration::from_millis(wait_timeout_ms),
        build_timeout: build_timeout_ms.map(Duration::from_millis),
        capture_timeout: capture_timeout_ms.map(Duration::from_millis),
        tree_digest: tree_digest.clone(),
        overlay,
    };
    let hash = submit_hash(&repo_slug, &commit_sha, source, &plan_sha, &tree_digest, &output_dir);
    match service.runtime.submit(spec).await {
        Ok(job) => {
            let owned = OwnedJob {
                request_id: request_id.clone(),
                execution_id: attributed.caller.execution_id,
                work_item_id: attributed.caller.work_item_id,
                workspace: attributed.workspace.to_string_lossy().into_owned(),
                repository: repo_slug,
                commit_sha,
                source_kind: source_name(source).into(),
                tree_digest,
                plan_sha256: plan_sha,
                output_dir: output_dir.to_string_lossy().into_owned(),
                outcome: job.state,
                fallback_eligible: job.fallback_eligible || job.state == CaptureJobState::RemoteUnavailable,
                content_hash: hash,
            };
            if let Err(err) = service.ownership.insert(&owned) {
                return send(
                    &ctx,
                    refuse(CaptureRefusalCode::Invalid, false, Some(request_id), err.to_string()),
                );
            }
            if job.state == CaptureJobState::RemoteUnavailable {
                CAPTURE_REFUSED.inc(&ctx.server_state.metrics);
                return send(
                    &ctx,
                    refuse(
                        CaptureRefusalCode::RemoteUnavailable,
                        true,
                        Some(request_id),
                        "no eligible capture host before the queue deadline",
                    ),
                );
            }
            CAPTURE_SUBMITTED.inc(&ctx.server_state.metrics);
            send(&ctx, FrontendEvent::CaptureJob { job })
        }
        Err(err) => {
            let fallback = matches!(err, CaptureTransportError::RemoteUnavailable);
            if fallback {
                let owned = OwnedJob {
                    request_id: request_id.clone(),
                    execution_id: attributed.caller.execution_id,
                    work_item_id: attributed.caller.work_item_id,
                    workspace: attributed.workspace.to_string_lossy().into_owned(),
                    repository: repo_slug,
                    commit_sha,
                    source_kind: source_name(source).into(),
                    tree_digest,
                    plan_sha256: plan_sha,
                    output_dir: output_dir.to_string_lossy().into_owned(),
                    outcome: CaptureJobState::RemoteUnavailable,
                    fallback_eligible: true,
                    content_hash: hash,
                };
                let _ = service.ownership.insert(&owned);
            }
            send(&ctx, transport_event(err, Some(request_id)))
        }
    }
}

fn source_name(source: CaptureSourceKind) -> &'static str {
    match source {
        CaptureSourceKind::Remote => "remote",
        CaptureSourceKind::Workspace => "workspace",
    }
}

fn submit_hash(
    repository: &str,
    commit_sha: &str,
    source: CaptureSourceKind,
    plan_sha: &str,
    tree_digest: &Option<String>,
    output_dir: &Path,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(repository);
    hasher.update(commit_sha);
    hasher.update(source_name(source));
    hasher.update(plan_sha);
    hasher.update(tree_digest.as_deref().unwrap_or(""));
    hasher.update(output_dir.to_string_lossy().as_bytes());
    capture_protocol::hex(&hasher.finalize())
}

struct LocalFallbackMatch<'a> {
    prior_id: &'a str,
    commit_sha: &'a str,
    source: CaptureSourceKind,
    tree_digest: &'a Option<String>,
    plan_sha: &'a str,
}

fn authorize_local_fallback(
    ctx: &Dispatch,
    attributed: &CallerContext,
    request_id: &str,
    matching: LocalFallbackMatch<'_>,
) -> FrontendEvent {
    if !flag_on(ctx) {
        return refuse(
            CaptureRefusalCode::Disabled,
            false,
            Some(request_id.to_owned()),
            "remote capture is disabled",
        );
    }
    let Ok(prior_id) = require_uuid(matching.prior_id) else {
        return refuse(
            CaptureRefusalCode::Invalid,
            false,
            Some(request_id.to_owned()),
            "after-unavailable request id must be a UUID",
        );
    };
    let owned = match ctx.server_state.capture.ownership.get(&prior_id) {
        Ok(Some(owned)) if owned.execution_id == attributed.caller.execution_id => owned,
        Ok(Some(_)) => {
            return refuse(
                CaptureRefusalCode::Unauthorized,
                false,
                Some(request_id.to_owned()),
                "this execution does not own that capture request",
            );
        }
        Ok(None) => {
            return refuse(
                CaptureRefusalCode::NotEligible,
                false,
                Some(request_id.to_owned()),
                "local fallback requires a current remote-unavailable result for a matching source and plan",
            );
        }
        Err(err) => {
            return refuse(
                CaptureRefusalCode::Unauthorized,
                false,
                Some(request_id.to_owned()),
                err.to_string(),
            );
        }
    };
    let source_matches = owned.commit_sha == matching.commit_sha
        && owned.source_kind == source_name(matching.source)
        && owned.tree_digest == *matching.tree_digest
        && owned.plan_sha256 == matching.plan_sha;
    if !source_matches || owned.outcome != CaptureJobState::RemoteUnavailable || !owned.fallback_eligible {
        return refuse(
            CaptureRefusalCode::NotEligible,
            false,
            Some(request_id.to_owned()),
            "local fallback requires a current remote-unavailable result for a matching source and plan",
        );
    }
    CAPTURE_LOCAL_FALLBACK.inc(&ctx.server_state.metrics);
    FrontendEvent::CaptureLocalFallbackAuthorized {
        authorization: CaptureLocalFallbackAuthorization::builder()
            .after_unavailable(prior_id)
            .request_id(request_id.to_owned())
            .runner_requirement(CAPTURE_LOCAL_RUNNER_REQUIREMENT)
            .warning(CAPTURE_LOCAL_FALLBACK_WARNING)
            .build(),
    }
}

fn take_overlay(
    service: &CaptureService,
    execution_id: &str,
    request_id: &str,
    upload_id: &str,
) -> Result<AssembledOverlay, CaptureRefusal> {
    let mut uploads = service.uploads.lock().expect("capture uploads lock");
    let Some(pending) = uploads.remove(&(execution_id.to_owned(), upload_id.to_owned())) else {
        return Err(refusal(
            CaptureRefusalCode::Invalid,
            false,
            Some(request_id.to_owned()),
            "workspace overlay upload is missing",
        ));
    };
    if pending.request_id != request_id || !pending.eof {
        return Err(refusal(
            CaptureRefusalCode::Invalid,
            false,
            Some(request_id.to_owned()),
            "workspace overlay upload is incomplete",
        ));
    }
    let mut bytes = Vec::new();
    let mut expected = 0;
    for (offset, chunk) in pending.chunks {
        if offset != expected {
            return Err(refusal(
                CaptureRefusalCode::Invalid,
                false,
                Some(request_id.to_owned()),
                "workspace overlay upload has a gap",
            ));
        }
        expected += chunk.len() as u64;
        bytes.extend(chunk);
    }
    Ok(AssembledOverlay {
        manifest_json: pending.manifest_json.unwrap_or_default(),
        files: vec![OverlayFile {
            path: "overlay.bin".into(),
            bytes,
        }],
    })
}

pub(super) async fn handle_capture_status(ctx: Dispatch, req: FrontendRequest) {
    let FrontendRequest::CaptureStatus { run_id, request_id } = req else {
        unreachable!()
    };
    reply_owned_job(&ctx, &run_id, &request_id, JobOp::Status).await;
}

pub(super) async fn handle_capture_watch(ctx: Dispatch, req: FrontendRequest) {
    let FrontendRequest::CaptureWatch {
        run_id,
        request_id,
        cursor,
        timeout_ms,
    } = req
    else {
        unreachable!()
    };
    reply_owned_job(&ctx, &run_id, &request_id, JobOp::Watch { cursor, timeout_ms }).await;
}

pub(super) async fn handle_cancel_capture(ctx: Dispatch, req: FrontendRequest) {
    let FrontendRequest::CancelCapture { run_id, request_id } = req else {
        unreachable!()
    };
    reply_owned_job(&ctx, &run_id, &request_id, JobOp::Cancel).await;
}

enum JobOp {
    Status,
    Watch { cursor: u64, timeout_ms: u64 },
    Cancel,
}

async fn reply_owned_job(ctx: &Dispatch, run_id: &str, request_id: &str, op: JobOp) {
    let attributed = match attribute(ctx, run_id) {
        Ok(caller) => caller,
        Err(refusal) => return send_refusal(ctx, refusal),
    };
    let request_id = match require_uuid(request_id) {
        Ok(id) => id,
        Err(refusal) => return send_refusal(ctx, refusal),
    };
    if let Err(refusal) = require_owned(&ctx.server_state.capture, &attributed.caller, &request_id) {
        return send_refusal(ctx, refusal);
    }
    let service = &ctx.server_state.capture;
    let result = match op {
        JobOp::Status => service.runtime.status(&request_id).await,
        JobOp::Watch { cursor, timeout_ms } => {
            service
                .runtime
                .watch(&request_id, cursor, Duration::from_millis(timeout_ms.max(1)))
                .await
        }
        JobOp::Cancel => service.runtime.cancel(&request_id).await,
    };
    match result {
        Ok(job) => {
            let _ = service
                .ownership
                .update_outcome(&request_id, job.state, job.fallback_eligible);
            send(ctx, FrontendEvent::CaptureJob { job })
        }
        Err(err) => send(ctx, transport_event(err, Some(request_id))),
    }
}

pub(super) async fn handle_capture_upload_source_chunk(ctx: Dispatch, req: FrontendRequest) {
    let FrontendRequest::CaptureUploadSourceChunk {
        run_id,
        request_id,
        upload_id,
        offset,
        data_base64,
        manifest_json,
        eof,
    } = req
    else {
        unreachable!()
    };
    let attributed = match attribute(&ctx, &run_id) {
        Ok(caller) => caller,
        Err(refusal) => return send_refusal(&ctx, refusal),
    };
    let request_id = match require_uuid(&request_id) {
        Ok(id) => id,
        Err(refusal) => return send_refusal(&ctx, refusal),
    };
    if upload_id.is_empty() || upload_id.len() > 128 {
        return send(
            &ctx,
            refuse(
                CaptureRefusalCode::Invalid,
                false,
                Some(request_id),
                "upload_id is invalid",
            ),
        );
    }
    let data = match decode_chunk(&data_base64) {
        Ok(data) => data,
        Err(refusal) => return send_refusal(&ctx, refusal),
    };
    let mut uploads = ctx.server_state.capture.uploads.lock().expect("capture uploads lock");
    let pending = uploads
        .entry((attributed.caller.execution_id.clone(), upload_id.clone()))
        .or_insert_with(|| PendingUpload {
            request_id: request_id.clone(),
            chunks: BTreeMap::new(),
            manifest_json: None,
            eof: false,
        });
    if pending.request_id != request_id {
        return send(
            &ctx,
            refuse(
                CaptureRefusalCode::Invalid,
                false,
                Some(request_id),
                "upload_id is bound to a different request",
            ),
        );
    }
    if pending.eof {
        return send(
            &ctx,
            FrontendEvent::CaptureSourceChunkAccepted {
                ack: CaptureSourceChunkAck::builder()
                    .eof(true)
                    .offset(offset)
                    .request_id(request_id)
                    .upload_id(upload_id)
                    .build(),
            },
        );
    }
    if let Some(existing) = pending.chunks.get(&offset)
        && existing != &data
    {
        return send(
            &ctx,
            refuse(
                CaptureRefusalCode::Invalid,
                false,
                Some(request_id),
                "chunk replay changed bytes at this offset",
            ),
        );
    }
    pending.chunks.insert(offset, data);
    if let Some(manifest) = manifest_json {
        pending.manifest_json = Some(manifest);
    }
    pending.eof = eof;
    send(
        &ctx,
        FrontendEvent::CaptureSourceChunkAccepted {
            ack: CaptureSourceChunkAck::builder()
                .eof(eof)
                .offset(offset)
                .request_id(request_id)
                .upload_id(upload_id)
                .build(),
        },
    );
}

pub(super) async fn handle_download_capture_result_chunk(ctx: Dispatch, req: FrontendRequest) {
    let FrontendRequest::DownloadCaptureResultChunk {
        run_id,
        request_id,
        artifact,
        offset,
        max_bytes,
    } = req
    else {
        unreachable!()
    };
    let attributed = match attribute(&ctx, &run_id) {
        Ok(caller) => caller,
        Err(refusal) => return send_refusal(&ctx, refusal),
    };
    let request_id = match require_uuid(&request_id) {
        Ok(id) => id,
        Err(refusal) => return send_refusal(&ctx, refusal),
    };
    if let Err(refusal) = require_owned(&ctx.server_state.capture, &attributed.caller, &request_id) {
        return send_refusal(&ctx, refusal);
    }
    if artifact.is_empty() || artifact.contains(['/', '\\', ':']) || artifact.contains("..") {
        return send(
            &ctx,
            refuse(
                CaptureRefusalCode::Confinement,
                false,
                Some(request_id),
                "artifact name must be a file name",
            ),
        );
    }
    let max = (max_bytes as usize).min(MAX_CAPTURE_CHUNK_BYTES);
    if max == 0 {
        return send(
            &ctx,
            refuse(
                CaptureRefusalCode::Invalid,
                false,
                Some(request_id),
                "max_bytes must be positive",
            ),
        );
    }
    let dest = ctx.server_state.capture.download_root.join(&request_id).join(&artifact);
    let listed = match ctx
        .server_state
        .capture
        .runtime
        .download(&request_id, &artifact, &dest)
        .await
    {
        Ok(listed) => listed,
        Err(err) => return send(&ctx, transport_event(err, Some(request_id))),
    };
    let bytes = match std::fs::read(&dest) {
        Ok(bytes) => bytes,
        Err(err) => {
            return send(
                &ctx,
                refuse(CaptureRefusalCode::Invalid, false, Some(request_id), err.to_string()),
            );
        }
    };
    if offset as usize > bytes.len() {
        return send(
            &ctx,
            refuse(
                CaptureRefusalCode::Invalid,
                false,
                Some(request_id),
                "offset is past the end of the artifact",
            ),
        );
    }
    let end = (offset as usize).saturating_add(max).min(bytes.len());
    let slice = &bytes[offset as usize..end];
    send(
        &ctx,
        FrontendEvent::CaptureResultChunk {
            chunk: CaptureResultChunk::builder()
                .data_base64(STANDARD.encode(slice))
                .eof(end == bytes.len())
                .offset(offset)
                .sha256(listed.sha256)
                .size(listed.size)
                .artifact(artifact)
                .request_id(request_id)
                .build(),
        },
    );
}
