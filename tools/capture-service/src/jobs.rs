//! The durable job lifecycle over the runner's journal: single-slot admission,
//! idempotent acceptance, events, cancellation, outcomes and retention.
//!
//! The service never supervises a job itself. A separate runner process owns
//! each job and an independent watchdog observes it, so a service restart
//! neither stops cleanup nor gets the service killed as a stale supervisor.
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use capture_protocol::plan::CapturePlan;
use capture_protocol::rejection::{PUSHBACK_MS_KEY, SLOT_KEY, SLOT_QUARANTINED};
use capture_protocol::request::request_hash;
use capture_protocol::v1::job_reference::Key;
use capture_protocol::v1::*;
use capture_protocol::{MAX_PLAN_BYTES, sha256_hex};
use capture_runner::admission::{self, NewJob, Slot};
use capture_runner::job::{PLAN_FILE, SOURCE_DIR, TOOLS_FILE, Tools, required_modes};
use capture_runner::ownership::{
    Bounds, Identity, Journal, Phase, Record, Step, durable_write, identity_of, is_alive, now_ms,
};
use tonic::Status;

use crate::refusal::Refusal;
use tonic::metadata::MetadataValue;

use crate::artifacts::{self, StoredArtifact};
use crate::metrics::Metrics;
use crate::source::{SpoolBudget, SpoolReservation, UploadStore, internal, is_hex, materialize};
use crate::spool::{Acceptance, Event, EventLog, Finished, load_record, record_path, records, save_record};

/// Sent with every busy rejection. The service keeps no queue.
pub const RETRY_AFTER_MS: u64 = 15_000;
const EVENT_BATCH: usize = 64;
const REWATCH_EVERY: Duration = Duration::from_secs(30);

/// Every ceiling is finite; all are advertised through health.
#[derive(Clone, Debug)]
pub struct Limits {
    pub upload_bytes: u64,
    pub images: u32,
    pub image_bytes: u64,
    pub log_bytes: u64,
    /// Ceiling on spool usage and upfront reservations (uploads + retained
    /// job log and images). Transient per-command stdout/stderr logs under
    /// `jobs/<id>/control/` (bounded per stream by `capture_runner::command`
    /// and deleted on completion) sit outside the upfront job reservation
    /// though counted in `used_bytes()` while on disk.
    pub spool_bytes: u64,
    pub preparation_ms: u64,
    pub build_ms: u64,
    /// One plan state.
    pub state_ms: u64,
    /// The whole capture phase.
    pub capture_ms: u64,
    pub cleanup_ms: u64,
    pub total_ms: u64,
    pub chunk_bytes: u32,
    pub artifact_retention_ms: u64,
    pub idempotency_retention_ms: u64,
    pub upload_retention_ms: u64,
    /// How often expired jobs, tombstones and uploads are removed.
    pub sweep_ms: u64,
}

impl Default for Limits {
    fn default() -> Self {
        const MINUTE: u64 = 60_000;
        const HOUR: u64 = 60 * MINUTE;
        Self {
            upload_bytes: 256 << 20,
            images: 64,
            image_bytes: 16 << 20,
            log_bytes: 4 << 20,
            spool_bytes: 4 << 30,
            preparation_ms: 30 * MINUTE,
            build_ms: 2 * HOUR,
            state_ms: 2 * MINUTE,
            capture_ms: 10 * MINUTE,
            cleanup_ms: MINUTE,
            total_ms: 5 * HOUR,
            chunk_bytes: 512 << 10,
            artifact_retention_ms: 24 * HOUR,
            idempotency_retention_ms: 7 * 24 * HOUR,
            upload_retention_ms: HOUR,
            sweep_ms: MINUTE,
        }
    }
}

impl Limits {
    pub fn advertised(&self) -> capture_protocol::v1::Limits {
        capture_protocol::v1::Limits {
            upload_bytes: self.upload_bytes,
            images: self.images,
            image_bytes: self.image_bytes,
            log_bytes: self.log_bytes,
            spool_bytes: self.spool_bytes,
            queue_wait_ms: 0,
            build_ms: self.build_ms,
            state_ms: self.state_ms,
            capture_ms: self.capture_ms,
            cleanup_ms: self.cleanup_ms,
            total_ms: self.total_ms,
            chunk_bytes: self.chunk_bytes,
            artifact_retention_ms: self.artifact_retention_ms,
            idempotency_retention_ms: self.idempotency_retention_ms,
            plan_bytes: MAX_PLAN_BYTES as u32,
        }
    }
}

/// How jobs are executed: real runner processes in production.
pub trait Executor: Send + Sync + 'static {
    /// Start the process that will supervise the job about to be published at
    /// `job_root`, and name it.
    fn supervise(&self, job_root: &Path) -> Result<Identity>;
    /// Ensure an independent watchdog observes the published job.
    fn watch(&self, job_root: &Path) -> Result<()>;
    /// The capture modes the installed runner implements.
    fn capture_modes(&self) -> Result<Vec<String>>;
}

pub struct ProcessExecutor {
    pub runner: PathBuf,
    pub service_root: PathBuf,
    pub window: Option<capture_runner::driver::WindowHelper>,
}

impl ProcessExecutor {
    fn spawn(&self, action: &'static str, job_root: &Path) -> Result<u32> {
        let mut child = Command::new(&self.runner)
            .arg(action)
            .arg("--job")
            .arg(job_root)
            .current_dir(&self.service_root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            // Signals aimed at the service must not reach the job's owners.
            .process_group(0)
            .spawn()
            .with_context(|| format!("start capture runner {action}"))?;
        let pid = child.id();
        std::thread::spawn(move || match child.wait() {
            Ok(status) if status.success() => {}
            status => tracing::warn!(?status, action, "capture runner process failed"),
        });
        Ok(pid)
    }
}

impl Executor for ProcessExecutor {
    fn supervise(&self, job_root: &Path) -> Result<Identity> {
        identity_of(self.spawn("run-job", job_root)?.try_into()?)
    }

    fn watch(&self, job_root: &Path) -> Result<()> {
        self.spawn("watch", job_root).map(drop)
    }

    fn capture_modes(&self) -> Result<Vec<String>> {
        let mut command = Command::new(&self.runner);
        command.arg("capabilities");
        if let Some(window) = &self.window {
            command
                .arg("--capture-helper")
                .arg(&window.path)
                .arg("--capture-team-id")
                .arg(&window.team_id);
        }
        let output = command.output()?;
        anyhow::ensure!(output.status.success(), "capabilities exited {}", output.status);
        Ok(serde_json::from_slice(&output.stdout)?)
    }
}

pub struct Config {
    pub service_root: PathBuf,
    pub tools: Tools,
    pub metrics_dir: Option<PathBuf>,
    pub limits: Limits,
    pub allowed_repositories: Option<BTreeSet<String>>,
}

struct State {
    /// Jobs without a committed outcome.
    active: BTreeSet<String>,
    /// Spool reservations held by active jobs until they commit.
    reservations: BTreeMap<String, SpoolReservation>,
    swept: Instant,
    rewatched: Instant,
    watch_failed: BTreeSet<String>,
}

/// A validated submission, not yet accepted.
struct Admitted {
    plan_json: Vec<u8>,
    source: PinnedSource,
    upload: Option<PathBuf>,
    images: u64,
    deadline_ms: u64,
    bounds: Bounds,
}

pub struct Jobs {
    root: PathBuf,
    requests: PathBuf,
    tools: Tools,
    limits: Limits,
    allowed_repositories: Option<BTreeSet<String>>,
    executor: Box<dyn Executor>,
    modes: Vec<String>,
    /// Why this host cannot accept work at all.
    unavailable: Option<String>,
    uploads: UploadStore,
    metrics: Metrics,
    /// Serializes admission, outcome commits and retention.
    state: Mutex<State>,
    _lock: File,
    #[cfg(test)]
    fail_after_publish: std::sync::atomic::AtomicBool,
}

/// The last working phase a job entered, ignoring its later cleanup.
fn reached_phase(steps: impl DoubleEndedIterator<Item = Step>) -> &'static str {
    steps
        .rev()
        .find_map(|step| match step {
            Step::Preparing => Some("preparing"),
            Step::Building => Some("building"),
            Step::Capturing => Some("capturing"),
            _ => None,
        })
        .unwrap_or_default()
}

fn job_id(client: &str, uuid: &str) -> String {
    let mut id = sha256_hex(format!("{client}\0{uuid}").as_bytes());
    id.truncate(32);
    id
}

fn parse_uuid(value: &str) -> Result<String, Refusal> {
    uuid::Uuid::try_parse(value)
        .map(|uuid| uuid.hyphenated().to_string())
        .map_err(|_| Status::invalid_argument("request UUID is malformed").into())
}

pub(crate) fn exhausted(reason: &str) -> Refusal {
    let mut status = Status::resource_exhausted(format!("{reason}; retry after {RETRY_AFTER_MS} ms"));
    status
        .metadata_mut()
        .insert(PUSHBACK_MS_KEY, MetadataValue::from(RETRY_AFTER_MS));
    status.into()
}

/// Host-level: nothing was accepted. Callers may try another compatible host.
fn host_quarantined() -> Refusal {
    let mut status = Status::failed_precondition("host is quarantined");
    status
        .metadata_mut()
        .insert(SLOT_KEY, MetadataValue::from_static(SLOT_QUARANTINED));
    status
        .metadata_mut()
        .insert(PUSHBACK_MS_KEY, MetadataValue::from(RETRY_AFTER_MS));
    status.into()
}

fn invalid(message: impl Into<String>) -> Refusal {
    Status::invalid_argument(message.into()).into()
}

impl Jobs {
    /// Take exclusive ownership of the service root and reconcile whatever an
    /// earlier instance left in flight.
    pub fn open(config: Config, executor: Box<dyn Executor>) -> Result<Self> {
        fs::create_dir_all(&config.service_root)?;
        let root = fs::canonicalize(&config.service_root)?;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(root.join("service.lock"))?;
        lock.try_lock().context("another capture service owns this root")?;
        let requests = root.join("requests");
        let uploads = root.join("uploads");
        for directory in [&requests, &uploads, &root.join("jobs"), &root.join("staging")] {
            fs::create_dir_all(directory)?;
        }
        // Nothing staged or partially uploaded was ever acknowledged.
        for entry in fs::read_dir(root.join("staging"))? {
            fs::remove_dir_all(entry?.path())?;
        }
        for entry in fs::read_dir(&uploads)? {
            let entry = entry?;
            if entry.file_name().to_string_lossy().starts_with(".partial-") {
                fs::remove_dir_all(entry.path())?;
            }
        }
        if let Some(directory) = &config.metrics_dir {
            fs::create_dir_all(directory)?;
        }
        let mut unavailable = None;
        let modes = executor.capture_modes().unwrap_or_else(|error| {
            unavailable = Some(format!("capture runner is unusable: {error:#}"));
            Vec::new()
        });
        let tools = config.tools.resolve().unwrap_or_else(|error| {
            unavailable = Some(format!("capture tools are unusable: {error:#}"));
            config.tools.clone()
        });
        if let Err(error) = admission::service_pool(&root) {
            unavailable = Some(format!("{error:#}"));
        }
        let active: BTreeSet<String> = records(&requests)?
            .into_iter()
            .filter(|record| record.finished.is_none())
            .map(|record| record.job_id)
            .collect();
        let upload_store = UploadStore {
            directory: uploads,
            upload_bytes: config.limits.upload_bytes,
            retention_ms: config.limits.upload_retention_ms,
            spool_bytes: config.limits.spool_bytes,
            service_root: root.clone(),
            budget: SpoolBudget::new(),
            publication: Default::default(),
        };
        let mut reservations = BTreeMap::new();
        for job_id in &active {
            let plan_path = root.join("jobs").join(job_id).join(PLAN_FILE);
            if let Ok(bytes) = fs::read(&plan_path)
                && let Ok(plan) = CapturePlan::decode(&bytes)
            {
                let reserved = config
                    .limits
                    .log_bytes
                    .saturating_add((plan.states.len() as u64).saturating_mul(config.limits.image_bytes));
                reservations.insert(job_id.clone(), upload_store.record_reservation(reserved));
            }
        }
        let jobs = Self {
            uploads: upload_store,
            metrics: Metrics::new(config.metrics_dir),
            limits: config.limits,
            allowed_repositories: config.allowed_repositories,
            tools,
            executor,
            modes,
            unavailable,
            state: Mutex::new(State {
                active,
                reservations,
                swept: Instant::now(),
                rewatched: Instant::now(),
                watch_failed: BTreeSet::new(),
            }),
            requests,
            root,
            _lock: lock,
            #[cfg(test)]
            fail_after_publish: std::sync::atomic::AtomicBool::new(false),
        };
        jobs.recover();
        jobs.tick();
        Ok(jobs)
    }

    fn recover(&self) {
        let mut state = self.lock();
        for job_id in state.active.clone() {
            let root = self.job_root(&job_id);
            if root.join("ownership.json").exists() && watchable(&root) {
                tracing::info!(job_id, "reconciling in-flight job");
                if let Err(error) = self.start_watch(&mut state, &job_id, &root) {
                    tracing::error!(job_id, %error, "cannot start watchdog; will retry");
                }
            }
        }
    }

    fn start_watch(&self, state: &mut State, job_id: &str, root: &Path) -> Result<()> {
        match self.executor.watch(root) {
            Ok(()) => {
                state.watch_failed.remove(job_id);
                Ok(())
            }
            Err(error) => {
                state.watch_failed.insert(job_id.to_owned());
                Err(error)
            }
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn job_root(&self, job_id: &str) -> PathBuf {
        self.root.join("jobs").join(job_id)
    }

    pub fn limits(&self) -> &Limits {
        &self.limits
    }

    pub fn modes(&self) -> &[String] {
        &self.modes
    }

    pub fn uploads(&self) -> &UploadStore {
        &self.uploads
    }

    /// The host slot and, unless idle, why.
    pub fn health(&self) -> (SlotState, String) {
        if let Some(reason) = &self.unavailable {
            return (SlotState::Unavailable, reason.clone());
        }
        match admission::draining(&self.root) {
            Ok(true) => return (SlotState::Draining, "host is draining for maintenance".into()),
            Ok(false) => {}
            Err(error) => {
                tracing::error!(%error, "cannot read drain fence");
                return (SlotState::Unavailable, "host state cannot be read".into());
            }
        }
        let (slot, reason) = match admission::slot(&self.root) {
            Ok(Slot::Free) => (SlotState::Idle, ""),
            Ok(Slot::Busy(root)) if interrupted(&root) => (SlotState::Recovering, "recovering an interrupted job"),
            Ok(Slot::Busy(_)) => (SlotState::Busy, "one job holds the host slot"),
            Ok(Slot::Quarantined(_)) => (
                SlotState::Quarantined,
                "cleanup could not be verified; an operator must intervene",
            ),
            Err(error) => {
                tracing::error!(%error, "cannot read host state");
                (SlotState::Unavailable, "host state cannot be read")
            }
        };
        (slot, reason.into())
    }

    pub fn submit(&self, client: &str, request: SubmitJobRequest) -> Result<Job, Refusal> {
        let uuid = parse_uuid(&request.request_uuid)?;
        let hash = request_hash(&request);
        if request.canonical_request_hash != hash {
            return Err(invalid("canonical_request_hash does not match the request"));
        }
        let job_id = job_id(client, &uuid);
        let mut state = self.lock();
        // An identical resubmission is answered before anything that could
        // have changed since acceptance, such as deadlines or uploads.
        if let Some(mut record) = load_record(&self.requests, &job_id).map_err(internal)? {
            if record.request_hash != hash {
                self.reject("conflict");
                return Err(Status::already_exists("request UUID was already used for different content").into());
            }
            return self.observe(&mut state, &mut record);
        }
        let admitted = self.validate(client, &request)?;
        let Some(_claim) = admission::try_claim(&self.root).map_err(internal)? else {
            self.reject("busy");
            return Err(exhausted("another admission is in progress"));
        };
        if admission::draining(&self.root).map_err(internal)? {
            self.reject("draining");
            return Err(exhausted("host is draining for maintenance"));
        }
        match admission::slot(&self.root).map_err(internal)? {
            Slot::Free => {}
            Slot::Busy(_) => {
                self.reject("busy");
                return Err(exhausted("one job holds the host slot"));
            }
            Slot::Quarantined(_) => {
                self.reject("quarantined");
                return Err(host_quarantined());
            }
        }
        // Budget retained output (log + images). Transient per-command output
        // under jobs/<id>/control/ sits outside this upfront reservation.
        let reservation_bytes = self
            .limits
            .log_bytes
            .saturating_add(admitted.images.saturating_mul(self.limits.image_bytes));
        let Some(reservation) = self.uploads.reserve(reservation_bytes) else {
            self.reject("spool_full");
            return Err(exhausted("capture spool is full"));
        };
        let mut record = Acceptance {
            job_id: job_id.clone(),
            client: client.into(),
            request_uuid: uuid,
            request_hash: hash,
            repository: admitted.source.repository.clone(),
            commit_sha: admitted.source.commit_sha.clone(),
            overlay_digest: admitted.source.tree_digest.clone(),
            plan_sha256: sha256_hex(&admitted.plan_json),
            accepted_unix_ms: now_ms(),
            finished: None,
        };
        // Durable before the first effect.
        save_record(&self.requests, &record).map_err(internal)?;
        state.active.insert(job_id.clone());
        state.reservations.insert(job_id.clone(), reservation);
        tracing::info!(
            job_id,
            request_uuid = record.request_uuid,
            commit = record.commit_sha,
            overlay_digest = record.overlay_digest,
            "capture job accepted"
        );
        if let Err(error) = self.publish(&mut state, &record, admitted) {
            let root = self.job_root(&record.job_id);
            let unpublished = matches!(root.join("ownership.json").try_exists(), Ok(false));
            if unpublished {
                tracing::error!(job_id, %error, "capture job could not be started");
                let failure = format!("job could not be started: {error:#}");
                self.commit_unpublished(&mut state, &mut record, failure)
                    .map_err(internal)?;
            } else {
                tracing::error!(
                    job_id,
                    %error,
                    "capture job failed after publication; keeping active for reconciliation"
                );
                if let Err(watch_error) = self.start_watch(&mut state, &job_id, &root) {
                    tracing::error!(
                        job_id,
                        error = %watch_error,
                        "cannot start watchdog after post-publish error; will retry"
                    );
                }
            }
        }
        self.observe(&mut state, &mut record)
    }

    fn validate(&self, client: &str, request: &SubmitJobRequest) -> Result<Admitted, Refusal> {
        if let Some(reason) = &self.unavailable {
            return Err(Status::unavailable(reason.clone()).into());
        }
        if !request.required_render_profile.is_empty() {
            return Err(Status::failed_precondition("no render profile is verified on this host").into());
        }
        let plan = CapturePlan::decode(&request.plan_json).map_err(|e| invalid(e.to_string()))?;
        let missing: Vec<&str> = required_modes(&plan)
            .into_iter()
            .filter(|mode| !self.modes.iter().any(|installed| installed == mode))
            .collect();
        if !missing.is_empty() {
            return Err(
                Status::failed_precondition(format!("unsupported capture mode: {}", missing.join(", "))).into(),
            );
        }
        if plan.states.len() > self.limits.images as usize {
            return Err(invalid("plan declares more images than the limit"));
        }
        if plan.states.iter().any(|s| s.timeout_ms > self.limits.state_ms) {
            return Err(invalid("a state timeout exceeds the per-state limit"));
        }
        let source = request.source.clone().ok_or_else(|| invalid("source is required"))?;
        let name = &source.repository;
        if name.is_empty()
            || name.len() > 128
            || name.starts_with('-')
            || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-/".contains(&b))
        {
            return Err(invalid("repository name is malformed"));
        }
        if let Some(allowed) = &self.allowed_repositories
            && !allowed.contains(name)
        {
            return Err(Status::permission_denied(format!("repository {name} is not allowed on this host")).into());
        }
        if !is_hex(&source.commit_sha, 40) {
            return Err(invalid("a full lowercase commit SHA is required"));
        }
        let upload = if source.upload_handle.is_empty() {
            if !source.tree_digest.is_empty() {
                return Err(invalid("a tree digest requires an upload"));
            }
            None
        } else {
            let (directory, manifest) = self.uploads.lookup(client, &source.upload_handle)?;
            let base = manifest.base.unwrap_or_default();
            if base.repository != source.repository
                || base.commit_sha != source.commit_sha
                || manifest.content_digest != source.tree_digest
            {
                return Err(invalid("upload does not match the pinned source"));
            }
            Some(directory)
        };
        let deadlines = request.deadlines.ok_or_else(|| invalid("deadlines are required"))?;
        let now = now_ms();
        if deadlines.absolute_unix_ms <= now || deadlines.absolute_unix_ms > now + self.limits.total_ms {
            return Err(invalid("absolute deadline is past or beyond the total limit"));
        }
        for (phase, requested, ceiling) in [
            ("preparation", deadlines.preparation_ms, self.limits.preparation_ms),
            ("build", deadlines.build_ms, self.limits.build_ms),
            ("capture", deadlines.capture_ms, self.limits.capture_ms),
            ("cleanup", deadlines.cleanup_ms, self.limits.cleanup_ms),
        ] {
            if requested == 0 || requested > ceiling {
                return Err(invalid(format!("{phase} deadline must be 1..{ceiling} ms")));
            }
        }
        Ok(Admitted {
            plan_json: request.plan_json.clone(),
            source,
            upload,
            images: plan.states.len() as u64,
            deadline_ms: deadlines.absolute_unix_ms,
            bounds: Bounds {
                preparation_ms: Some(deadlines.preparation_ms),
                build_ms: Some(deadlines.build_ms),
                capture_ms: Some(deadlines.capture_ms),
                cleanup_ms: Some(deadlines.cleanup_ms),
            },
        })
    }

    /// Make the job visible to the runner. Becoming visible claims the slot.
    fn publish(&self, state: &mut State, record: &Acceptance, admitted: Admitted) -> Result<()> {
        let supervisor = self.executor.supervise(&self.job_root(&record.job_id))?;
        let pool = admission::service_pool(&self.root)?;
        let (journal, lock, _) = Journal::publish(&self.root, &record.job_id, |staging, root| {
            durable_write(&staging.join(TOOLS_FILE), &serde_json::to_vec(&self.tools)?)?;
            durable_write(&staging.join(PLAN_FILE), &admitted.plan_json)?;
            if let Some(upload) = &admitted.upload {
                materialize(upload, &staging.join(SOURCE_DIR))?;
            }
            let job = NewJob {
                job: record.job_id.clone(),
                repo: admitted.source.repository,
                revision: admitted.source.commit_sha,
                pool,
                supervisor,
                deadline_ms: admitted.deadline_ms,
                bounds: admitted.bounds,
            };
            Ok(admission::fresh_record(job, root))
        })?;
        drop(lock);
        #[cfg(test)]
        if self.fail_after_publish.swap(false, std::sync::atomic::Ordering::SeqCst) {
            anyhow::bail!("injected post-rename publish error");
        }
        if let Err(error) = self.start_watch(state, &record.job_id, &journal.root) {
            tracing::error!(job_id = record.job_id, %error, "cannot start watchdog; will retry");
        }
        Ok(())
    }

    fn find(&self, client: &str, reference: &JobReference) -> Result<Acceptance, Refusal> {
        let job_id = match &reference.key {
            Some(Key::JobId(id)) if is_hex(id, 32) => id.clone(),
            Some(Key::RequestUuid(uuid)) => job_id(client, &parse_uuid(uuid)?),
            _ => return Err(invalid("a job ID or request UUID is required")),
        };
        load_record(&self.requests, &job_id)
            .map_err(internal)?
            .filter(|record| record.client == client)
            .ok_or_else(|| Status::not_found("unknown job").into())
    }

    pub fn get(&self, client: &str, reference: &JobReference) -> Result<Job, Refusal> {
        let mut state = self.lock();
        let mut record = self.find(client, reference)?;
        self.observe(&mut state, &mut record)
    }

    /// Idempotent: a job already cleaning, recovering or finished is unchanged.
    pub fn cancel(&self, client: &str, reference: &JobReference) -> Result<Job, Refusal> {
        let mut state = self.lock();
        let mut record = self.find(client, reference)?;
        let job = self.observe(&mut state, &mut record)?;
        let settling = [JobState::Cleaning, JobState::Recovering, JobState::Quarantined];
        if record.finished.is_some() || settling.contains(&job.state()) {
            return Ok(job);
        }
        Journal::existing(self.job_root(&record.job_id))
            .and_then(|journal| journal.request_cancel("client requested cancellation"))
            .map_err(internal)?;
        tracing::info!(
            job_id = record.job_id,
            reason = "client request",
            "capture job cancellation"
        );
        self.observe(&mut state, &mut record)
    }

    /// Retained events after `after`, and whether the stream is complete.
    pub fn events(&self, client: &str, reference: &JobReference, after: u64) -> Result<(Vec<JobEvent>, bool), Refusal> {
        let mut state = self.lock();
        let mut record = self.find(client, reference)?;
        let job = self.observe(&mut state, &mut record)?;
        let settled = record.finished.is_some() || job.state() == JobState::Quarantined;
        let root = self.job_root(&record.job_id);
        let ahead = || Refusal::from(Status::out_of_range("cursor is beyond the latest event"));
        if !root.join("events").exists() {
            // Retention removed the log; report the gap with the outcome.
            if after > job.cursor {
                return Err(ahead());
            }
            let gap = (after < job.cursor).then(|| JobEvent {
                cursor: job.cursor,
                first_available_cursor: job.cursor,
                job: Some(job),
                log_chunk: Vec::new(),
            });
            return Ok((gap.into_iter().collect(), true));
        }
        let log = EventLog::open(&root).map_err(internal)?;
        if after > log.latest() {
            return Err(ahead());
        }
        let batch = log.read(after, EVENT_BATCH).map_err(internal)?;
        let last = batch.last().map_or(after, |(cursor, _)| *cursor);
        let events = batch
            .into_iter()
            .map(|(cursor, event)| {
                let (job, log_chunk) = match event {
                    Event::Log(bytes) => (None, bytes),
                    // The current job carries the outcome; earlier states
                    // only name the transition.
                    Event::State(past) if past == job.state() => (Some(Job { cursor, ..job.clone() }), Vec::new()),
                    Event::State(past) => (
                        Some(Job {
                            job_id: job.job_id.clone(),
                            request_uuid: job.request_uuid.clone(),
                            state: past.into(),
                            cursor,
                            ..Job::default()
                        }),
                        Vec::new(),
                    ),
                };
                JobEvent {
                    cursor,
                    job,
                    log_chunk,
                    first_available_cursor: log.complete_from(),
                }
            })
            .collect();
        Ok((events, settled && last >= log.latest()))
    }

    pub fn artifact(
        &self,
        client: &str,
        reference: &JobReference,
        name: &str,
        offset: u64,
    ) -> Result<(StoredArtifact, File), Refusal> {
        let mut state = self.lock();
        let mut record = self.find(client, reference)?;
        self.observe(&mut state, &mut record)?;
        let finished = record
            .finished
            .ok_or_else(|| Status::failed_precondition("job has not finished"))?;
        let artifact = finished
            .artifacts
            .iter()
            .find(|a| a.name == name)
            .ok_or_else(|| Status::not_found("no such artifact in the result manifest"))?;
        if offset > artifact.size {
            return Err(Status::out_of_range("offset is beyond the artifact").into());
        }
        let root = self.job_root(&record.job_id);
        if finished.artifacts_expire_unix_ms <= now_ms() || !root.join("artifacts").exists() {
            return Err(Status::failed_precondition("artifacts have expired").into());
        }
        artifacts::open(&root, &finished.artifacts, name, offset)
            .map_err(internal)?
            .ok_or_else(|| internal("manifest entry has no file"))
    }

    fn observe(&self, state: &mut State, record: &mut Acceptance) -> Result<Job, Refusal> {
        self.sync(state, record).map_err(internal)?;
        self.view(record).map_err(internal)
    }

    fn view(&self, record: &Acceptance) -> Result<Job> {
        let mut job = Job {
            job_id: record.job_id.clone(),
            request_uuid: record.request_uuid.clone(),
            ..Job::default()
        };
        if let Some(finished) = &record.finished {
            job.state = finished.state;
            job.cursor = finished.cursor;
            job.original_failure = finished.original_failure.clone();
            job.failed_phase = finished.failed_phase.clone();
            job.cleanup_failure = finished.cleanup_failure.clone();
            job.cleanup_verified = finished.cleanup_verified;
            job.manifest = Some(ResultManifest {
                source: Some(PinnedSource {
                    repository: record.repository.clone(),
                    commit_sha: record.commit_sha.clone(),
                    upload_handle: String::new(),
                    tree_digest: record.overlay_digest.clone(),
                }),
                plan_sha256: record.plan_sha256.clone(),
                render_profile: None,
                artifacts: finished.artifacts.iter().map(StoredArtifact::to_proto).collect(),
                expires_unix_ms: finished.artifacts_expire_unix_ms,
            });
            return Ok(job);
        }
        let root = self.job_root(&record.job_id);
        let ledger = Journal::existing(&root)?.load()?;
        let events = EventLog::open(&root)?;
        job.state = events.state().unwrap_or(JobState::Accepted).into();
        job.cursor = events.latest();
        job.original_failure = ledger.failure.unwrap_or_default();
        job.cleanup_failure = ledger.cleanup_failure.unwrap_or_default();
        if job.cleanup_failure.is_empty()
            && let Ok(marker) = fs::read(root.join("quarantine.json"))
        {
            job.cleanup_failure = serde_json::from_slice(&marker)?;
        }
        Ok(job)
    }

    fn emit(&self, record: &Acceptance, events: &mut EventLog, next: JobState) -> Result<()> {
        if !events.push_state(next)? {
            return Ok(());
        }
        tracing::info!(
            job_id = record.job_id,
            request_uuid = record.request_uuid,
            commit = record.commit_sha,
            overlay_digest = record.overlay_digest,
            state = next.as_str_name(),
            "capture job state"
        );
        match next {
            JobState::Recovering => self.metrics.add("capture_recoveries_total", 1.0),
            JobState::Quarantined => self.metrics.add("capture_quarantines_total", 1.0),
            _ => {}
        }
        Ok(())
    }

    /// Bring the event log and outcome up to date with the runner's journal.
    fn sync(&self, state: &mut State, record: &mut Acceptance) -> Result<()> {
        if record.finished.is_some() {
            return Ok(());
        }
        let root = self.job_root(&record.job_id);
        if !root.join("ownership.json").try_exists()? {
            let failure = "service stopped before the job was published".into();
            return self.commit_unpublished(state, record, failure);
        }
        let journal = Journal::existing(&root)?;
        let ledger = journal.load()?;
        let quarantined = journal.ensure_not_quarantined().is_err() || ledger.phase == Phase::Quarantined;
        let cancelled = journal.cancel_requested()?;
        let mut events = EventLog::open(&root)?;

        // Replay every boundary, so a short phase is never skipped. Once a
        // watchdog has taken over, its cleanup is part of recovery.
        let mut recovering = false;
        for (index, mark) in ledger.timeline.iter().enumerate() {
            recovering |= mark.step == Step::Recovering;
            if index < events.marks() {
                continue;
            }
            events.set_marks(index + 1);
            if matches!(
                events.state(),
                Some(JobState::Cleaning | JobState::Recovering | JobState::Quarantined)
            ) && matches!(
                mark.step,
                Step::Published | Step::Preparing | Step::Building | Step::Capturing
            ) {
                continue;
            }
            let next = match mark.step {
                Step::Published => JobState::Accepted,
                Step::Preparing => JobState::Preparing,
                Step::Building => JobState::Building,
                Step::Capturing => JobState::Capturing,
                Step::Cleaning if !recovering => JobState::Cleaning,
                Step::Cleaning | Step::Recovering => JobState::Recovering,
                Step::Quarantined => JobState::Quarantined,
                Step::Complete => continue,
            };
            self.emit(record, &mut events, next)?;
        }
        events.set_marks(ledger.timeline.len());
        // After the transitions already reached, so output never precedes
        // acceptance; before the outcome, so nothing follows it.
        events.follow(&root.join("control"), self.limits.log_bytes)?;

        if quarantined {
            self.emit(record, &mut events, JobState::Quarantined)?;
            events.save()?;
            return Ok(());
        }
        if ledger.phase != Phase::Complete {
            // An uninspectable supervisor is presumed alive.
            if recovering || !is_alive(&ledger.supervisor).unwrap_or(true) {
                self.emit(record, &mut events, JobState::Recovering)?;
            } else if cancelled {
                self.emit(record, &mut events, JobState::Cleaning)?;
            }
            events.save()?;
            return Ok(());
        }

        // Persist event metadata before the fallible export step so a retry
        // never replays transitions or log chunks.
        events.save()?;
        let plan = CapturePlan::decode(&fs::read(root.join(PLAN_FILE))?)?;
        let export = artifacts::export(
            &root,
            &plan,
            &events.retained_log()?,
            !events.truncated(),
            self.limits.image_bytes,
        )?;
        let missing = export.missing.filter(|_| !cancelled);
        let original_failure = ledger.failure.clone().or(missing).unwrap_or_default();
        let cleanup_failure = ledger.cleanup_failure.clone().unwrap_or_default();
        let outcome = if cancelled {
            JobState::Cancelled
        } else if original_failure.is_empty() && cleanup_failure.is_empty() {
            JobState::Succeeded
        } else {
            JobState::Failed
        };
        self.emit(record, &mut events, outcome)?;
        events.save()?;
        let now = now_ms();
        let failed_phase = if original_failure.is_empty() {
            String::new()
        } else {
            reached_phase(ledger.timeline.iter().map(|mark| mark.step)).to_owned()
        };
        record.finished = Some(Finished {
            state: outcome.into(),
            cursor: events.latest(),
            original_failure,
            failed_phase,
            cleanup_failure,
            // The runner records completion only after verifying cleanup.
            cleanup_verified: true,
            finished_unix_ms: now,
            artifacts_expire_unix_ms: now.saturating_add(self.limits.artifact_retention_ms),
            artifacts: export.artifacts,
        });
        self.commit(state, record, Some(&ledger))?;
        // Only the exported copies are retained.
        for directory in ["control", "output", "source", "runtime"] {
            if let Err(error) = fs::remove_dir_all(root.join(directory))
                && error.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(job_id = record.job_id, directory, %error, "cannot trim finished job");
            }
        }
        Ok(())
    }

    /// Fail an accepted job that never became visible to the runner, so it
    /// had no effects to clean up.
    fn commit_unpublished(&self, state: &mut State, record: &mut Acceptance, failure: String) -> Result<()> {
        let now = now_ms();
        record.finished = Some(Finished {
            state: JobState::Failed.into(),
            cursor: 1,
            original_failure: failure,
            failed_phase: String::new(),
            cleanup_failure: String::new(),
            cleanup_verified: true,
            finished_unix_ms: now,
            artifacts_expire_unix_ms: now,
            artifacts: Vec::new(),
        });
        self.commit(state, record, None)
    }

    fn commit(&self, state: &mut State, record: &Acceptance, ledger: Option<&Record>) -> Result<()> {
        save_record(&self.requests, record)?;
        state.active.remove(&record.job_id);
        state.reservations.remove(&record.job_id);
        let Some(finished) = &record.finished else {
            return Ok(());
        };
        let outcome = JobState::try_from(finished.state).unwrap_or_default().as_str_name();
        self.metrics
            .add(&format!("capture_jobs_total{{outcome=\"{outcome}\"}}"), 1.0);
        if !finished.cleanup_failure.is_empty() {
            self.metrics.add("capture_cleanup_failures_total", 1.0);
        }
        for pair in ledger.map_or(&[][..], |l| &l.timeline[..]).windows(2) {
            let phase = format!("{{phase=\"{:?}\"}}", pair[0].step);
            let seconds = pair[1].at_ms.saturating_sub(pair[0].at_ms) as f64 / 1000.0;
            self.metrics
                .add(&format!("capture_phase_duration_seconds_sum{phase}"), seconds);
            self.metrics
                .add(&format!("capture_phase_duration_seconds_count{phase}"), 1.0);
        }
        let images: Vec<_> = finished
            .artifacts
            .iter()
            .map(|a| (&a.name, a.size, &a.sha256))
            .collect();
        tracing::info!(
            job_id = record.job_id,
            request_uuid = record.request_uuid,
            commit = record.commit_sha,
            outcome,
            cleanup_verified = finished.cleanup_verified,
            duration_ms = finished.finished_unix_ms.saturating_sub(record.accepted_unix_ms),
            artifacts = ?images,
            "capture job finished"
        );
        Ok(())
    }

    fn reject(&self, reason: &str) {
        self.metrics
            .add(&format!("capture_rejections_total{{reason=\"{reason}\"}}"), 1.0);
        self.metrics.flush();
    }

    /// Advance active jobs, revive watchdogs and apply retention. Errors are
    /// logged so one job cannot stall the others.
    pub fn tick(&self) {
        let mut state = self.lock();
        let rewatch = state.rewatched.elapsed() >= REWATCH_EVERY;
        if rewatch {
            state.rewatched = Instant::now();
        }
        for job_id in state.active.clone() {
            let result = load_record(&self.requests, &job_id).and_then(|record| {
                let Some(mut record) = record else {
                    state.active.remove(&job_id);
                    return Ok(());
                };
                self.sync(&mut state, &mut record)?;
                let root = self.job_root(&job_id);
                if rewatch
                    && record.finished.is_none()
                    && watchable(&root)
                    && (state.watch_failed.contains(&job_id) || interrupted(&root))
                {
                    self.start_watch(&mut state, &job_id, &root)?;
                }
                Ok(())
            });
            if let Err(error) = result {
                tracing::error!(job_id, %error, "cannot reconcile capture job");
            }
        }
        if state.swept.elapsed() >= Duration::from_millis(self.limits.sweep_ms) {
            state.swept = Instant::now();
            if let Err(error) = self.sweep() {
                tracing::error!(%error, "capture retention sweep failed");
            }
        }
        self.metrics.set("capture_active_jobs", state.active.len() as f64);
        self.metrics.flush();
    }

    fn sweep(&self) -> Result<()> {
        let now = now_ms();
        for record in records(&self.requests)? {
            let Some(finished) = &record.finished else { continue };
            let root = self.job_root(&record.job_id);
            let forget = now
                >= finished
                    .finished_unix_ms
                    .saturating_add(self.limits.idempotency_retention_ms);
            if (forget || now >= finished.artifacts_expire_unix_ms) && root.try_exists()? {
                if !sweep_safe(&root) {
                    tracing::warn!(
                        job_id = record.job_id,
                        "skipping retention sweep for job root whose journal is not complete"
                    );
                    continue;
                }
                // Removal is not atomic; take the job out of the slot's
                // view first so that nothing reads half of it.
                let trash = self.root.join("staging").join(format!("{}.expired", record.job_id));
                fs::rename(&root, &trash)?;
                fs::remove_dir_all(&trash)?;
            }
            if forget {
                fs::remove_file(record_path(&self.requests, &record.job_id))?;
            }
        }
        self.uploads.expire()?;
        self.metrics
            .set("capture_spool_bytes", self.uploads.used_bytes() as f64);
        Ok(())
    }
}

/// Defence in depth: never sweep a job root whose journal is missing Complete.
fn sweep_safe(job_root: &Path) -> bool {
    match job_root.join("ownership.json").try_exists() {
        Ok(false) => true,
        Ok(true) => Journal::existing(job_root)
            .and_then(|journal| journal.load())
            .is_ok_and(|ledger| ledger.phase == Phase::Complete),
        Err(_) => false,
    }
}

fn watchable(job_root: &Path) -> bool {
    Journal::existing(job_root).is_ok_and(|journal| {
        journal.ensure_not_quarantined().is_ok()
            && journal
                .load()
                .is_ok_and(|r| !matches!(r.phase, Phase::Complete | Phase::Quarantined))
    })
}

/// Whether a watchdog has taken over, or must.
fn interrupted(job_root: &Path) -> bool {
    Journal::existing(job_root)
        .and_then(|journal| journal.load())
        .is_ok_and(|ledger| {
            watchable(job_root)
                && (capture_runner::watchdog::overdue(&ledger, 30_000, capture_runner::ownership::now_ms())
                    || ledger.timeline.iter().any(|m| m.step == Step::Recovering)
                    || !is_alive(&ledger.supervisor).unwrap_or(true))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct TestExecutor {
        modes: Vec<String>,
        watched: Arc<AtomicUsize>,
        fail_first: bool,
    }

    impl Executor for TestExecutor {
        fn supervise(&self, _job_root: &Path) -> Result<Identity> {
            identity_of(std::process::id().try_into()?)
        }
        fn watch(&self, _job_root: &Path) -> Result<()> {
            let attempt = self.watched.fetch_add(1, Ordering::SeqCst);
            anyhow::ensure!(!self.fail_first || attempt != 0, "injected watchdog launch failure");
            Ok(())
        }
        fn capture_modes(&self) -> Result<Vec<String>> {
            Ok(self.modes.clone())
        }
    }

    fn test_request(uuid: u8) -> SubmitJobRequest {
        let mut req = SubmitJobRequest {
            request_uuid: format!("00000000-0000-4000-8000-0000000000{uuid:02x}"),
            source: Some(PinnedSource {
                repository: "mono".into(),
                commit_sha: "a".repeat(40),
                ..Default::default()
            }),
            plan_json: br#"{"version":1,
                "build":{"targets":["//app:app"],"artifacts":{"app":{"target":"//app:app","kind":"app_bundle","path":"App.app"}}},
                "states":[{"name":"default",
                    "app":{"executable":{"kind":"path","root":"artifacts","path":"app/App.app/Contents/MacOS/app"},"cwd":"."},
                    "capture":{"mode":"app_produced"},"output_png":"default.png","timeout_ms":5000}]}"#
                .to_vec(),
            deadlines: Some(Deadlines {
                absolute_unix_ms: now_ms() + 600_000,
                preparation_ms: 60_000,
                build_ms: 60_000,
                capture_ms: 60_000,
                cleanup_ms: 60_000,
            }),
            ..Default::default()
        };
        req.canonical_request_hash = request_hash(&req);
        req
    }

    fn open_test_jobs(dir: &Path, limits: Limits, modes: Vec<String>) -> (Jobs, Arc<AtomicUsize>) {
        fs::create_dir_all(dir.join("service/cube")).unwrap();
        for tool in ["cube", "bazel", "jj"] {
            fs::write(dir.join(tool), b"").unwrap();
        }
        let watched = Arc::new(AtomicUsize::new(0));
        let jobs = Jobs::open(
            Config {
                service_root: dir.join("service"),
                tools: Tools {
                    cube: dir.join("cube"),
                    bazel: dir.join("bazel"),
                    jj: dir.join("jj"),
                    window: None,
                },
                metrics_dir: None,
                limits,
                allowed_repositories: None,
            },
            Box::new(TestExecutor {
                modes,
                watched: watched.clone(),
                fail_first: false,
            }),
        )
        .unwrap();
        (jobs, watched)
    }

    #[test]
    fn cancellation_consumes_late_forward_marks_without_reverting_state() {
        let dir = tempfile::tempdir().unwrap();
        let (jobs, _) = open_test_jobs(dir.path(), Limits::default(), vec!["app-produced-capture/1".into()]);
        let job = jobs.submit("client", test_request(1)).unwrap();
        let reference = JobReference {
            key: Some(Key::JobId(job.job_id.clone())),
        };
        assert_eq!(jobs.cancel("client", &reference).unwrap().state(), JobState::Cleaning);
        let journal = Journal::existing(jobs.job_root(&job.job_id)).unwrap();
        for phase in [Phase::Preparing, Phase::Building, Phase::Capturing] {
            let mut ledger = journal.load().unwrap();
            ledger.enter(phase);
            journal.save(&ledger).unwrap();
            let cursor = EventLog::open(&journal.root).unwrap().latest();
            assert_eq!(jobs.cancel("client", &reference).unwrap().state(), JobState::Cleaning);
            let events = EventLog::open(&journal.root).unwrap();
            assert_eq!(events.latest(), cursor);
            assert_eq!(events.marks(), ledger.timeline.len());
        }
    }

    #[test]
    fn watchdog_retries_failed_launches_and_overdue_live_jobs_but_not_quarantine() {
        let dir = tempfile::tempdir().unwrap();
        let (mut jobs, watched) = open_test_jobs(dir.path(), Limits::default(), vec!["app-produced-capture/1".into()]);
        jobs.executor = Box::new(TestExecutor {
            modes: vec![],
            watched: watched.clone(),
            fail_first: true,
        });
        let job = jobs.submit("client", test_request(1)).unwrap();
        let journal = Journal::existing(jobs.job_root(&job.job_id)).unwrap();
        let retry = || {
            jobs.lock().rewatched = Instant::now() - REWATCH_EVERY;
            jobs.tick();
        };
        assert!(jobs.lock().watch_failed.contains(&job.job_id));
        retry();
        assert_eq!(watched.load(Ordering::SeqCst), 2);
        assert!(!jobs.lock().watch_failed.contains(&job.job_id));
        let mut ledger = journal.load().unwrap();
        ledger.heartbeat_ms = 0;
        journal.save(&ledger).unwrap();
        retry();
        assert_eq!(watched.load(Ordering::SeqCst), 3);
        ledger.phase = Phase::Quarantined;
        journal.save(&ledger).unwrap();
        jobs.lock().watch_failed.insert(job.job_id.clone());
        retry();
        jobs.recover();
        assert_eq!(watched.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn post_rename_publish_error_keeps_job_active_and_protected_from_sweep() {
        let dir = tempfile::tempdir().unwrap();
        let (jobs, watched) = open_test_jobs(
            dir.path(),
            Limits {
                artifact_retention_ms: 0,
                sweep_ms: 0,
                ..Limits::default()
            },
            vec!["app-produced-capture/1".into()],
        );
        jobs.fail_after_publish.store(true, Ordering::SeqCst);

        let job = jobs.submit("urn:capture:client:a", test_request(1)).unwrap();
        assert_ne!(
            job.state(),
            JobState::Failed,
            "post-rename error must not commit_unpublished"
        );
        assert!(watched.load(Ordering::SeqCst) >= 1, "watchdog must be started");
        assert_eq!(jobs.health().0, SlotState::Busy);

        // Second submission is rejected because the live job still holds the slot.
        let busy = jobs.submit("urn:capture:client:a", test_request(2)).unwrap_err();
        assert_eq!(busy.code(), tonic::Code::ResourceExhausted);

        // Even if a sweep runs immediately, the live job root is untouched.
        jobs.sweep().unwrap();
        let root = jobs.job_root(&job.job_id);
        assert!(root.join("ownership.json").exists());
    }

    #[test]
    fn sweep_skips_expired_record_whose_journal_is_not_complete() {
        let dir = tempfile::tempdir().unwrap();
        let (jobs, _) = open_test_jobs(
            dir.path(),
            Limits {
                artifact_retention_ms: 0,
                idempotency_retention_ms: 0,
                sweep_ms: 0,
                ..Limits::default()
            },
            vec!["app-produced-capture/1".into()],
        );
        let job = jobs.submit("urn:capture:client:a", test_request(1)).unwrap();
        let root = jobs.job_root(&job.job_id);

        // Simulate a stale/buggy finished acceptance record while the journal
        // is still in Building phase.
        let mut ledger = Journal::existing(&root).unwrap().load().unwrap();
        ledger.phase = Phase::Building;
        Journal::existing(&root).unwrap().save(&ledger).unwrap();

        let mut acceptance = load_record(&jobs.requests, &job.job_id).unwrap().unwrap();
        acceptance.finished = Some(Finished {
            state: JobState::Failed.into(),
            cursor: 1,
            original_failure: "stale".into(),
            failed_phase: String::new(),
            cleanup_failure: String::new(),
            cleanup_verified: true,
            finished_unix_ms: 0,
            artifacts_expire_unix_ms: 0,
            artifacts: Vec::new(),
        });
        save_record(&jobs.requests, &acceptance).unwrap();

        jobs.sweep().unwrap();
        assert!(root.join("ownership.json").exists(), "live journal must not be swept");
        assert!(
            record_path(&jobs.requests, &job.job_id).exists(),
            "acceptance record must not be deleted while journal is live"
        );
    }

    #[test]
    fn validate_checks_all_required_modes_against_installed_runner() {
        let dir = tempfile::tempdir().unwrap();
        // Installed runner reports no modes at all.
        let (jobs, _) = open_test_jobs(dir.path(), Limits::default(), Vec::new());
        let err = jobs.submit("urn:capture:client:a", test_request(1)).unwrap_err();
        assert_eq!(err.code(), tonic::Code::FailedPrecondition);
        assert!(err.message().contains("app-produced-capture/1"), "{err:?}");

        // Installed runner reports window-capture/1, so a window-capture plan
        // is accepted by validate() rather than refused from compiled-in lists.
        let dir2 = tempfile::tempdir().unwrap();
        let (jobs2, _) = open_test_jobs(dir2.path(), Limits::default(), vec!["window-capture/1".into()]);
        let mut window_req = test_request(2);
        window_req.plan_json = br#"{"version":1,
            "build":{"targets":["//app:app"],"artifacts":{"app":{"target":"//app:app","kind":"app_bundle","path":"App.app"}}},
            "states":[{"name":"default",
                "app":{"executable":{"kind":"path","root":"artifacts","path":"app/App.app/Contents/MacOS/app"},"cwd":"."},
                "capture":{"mode":"window","window":{"kind":"exact_title","value":"Main"},
                    "driver":{"executable":{"kind":"path","root":"artifacts","path":"app/App.app/Contents/MacOS/app"},"cwd":"."}},
                "output_png":"default.png","timeout_ms":5000}]}"#
            .to_vec();
        window_req.canonical_request_hash = request_hash(&window_req);
        let ok = jobs2.submit("urn:capture:client:a", window_req);
        assert!(ok.is_ok(), "installed runner supports window-capture/1: {ok:?}");
    }
}
