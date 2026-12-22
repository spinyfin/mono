use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

use anyhow::{Result, ensure};
use capture_protocol::plan::{CapturePlan, required_modes};
use capture_protocol::rejection::{PUSHBACK_MS_KEY, SLOT_KEY, SLOT_QUARANTINED};
use capture_protocol::request::request_hash;
use capture_protocol::v1::*;
use tokio::time::Instant;
use tonic::Code;

const DEFAULT_BUSY_PUSHBACK: std::time::Duration = std::time::Duration::from_secs(1);

use crate::{
    ConfigFiles, Host, Upload, backoff, bounded,
    journal::{self, Journal},
    request_uuid,
};

#[derive(Debug, thiserror::Error)]
#[error(
    "OUTCOME_UNKNOWN: request {request_id} remains pinned to {host}; query that request before starting another attempt"
)]
pub struct OutcomeUnknown {
    pub request_id: String,
    pub host: String,
    #[source]
    pub cause: anyhow::Error,
}

/// Fixed-size counters; no per-request labels, log content or credentials.
#[derive(Clone, Debug, Default)]
pub struct Telemetry {
    pub routing: RoutingTelemetry,
    pub transfer: TransferTelemetry,
    pub queue_ms_total: u64,
}

#[derive(Clone, Debug, Default)]
pub struct RoutingTelemetry {
    pub health_probes: u64,
    pub busy_rejections: u64,
    pub accepted: u64,
    pub reconciled: u64,
    pub unknown: u64,
}

#[derive(Clone, Debug, Default)]
pub struct TransferTelemetry {
    pub upload_bytes: u64,
    pub download_bytes: u64,
    pub watch_reconnects: u64,
    pub transfer_reconnects: u64,
}

pub struct Router {
    pub(crate) config: ConfigFiles,
    pub(crate) journal: Journal,
    pub(crate) enabled: Arc<AtomicBool>,
    rotation: AtomicUsize,
    telemetry: Mutex<Telemetry>,
}

pub(crate) fn reference(id: &str) -> JobReference {
    JobReference {
        key: Some(job_reference::Key::RequestUuid(id.into())),
    }
}

pub(crate) fn terminal(job: &Job) -> bool {
    matches!(
        job.state(),
        JobState::Succeeded | JobState::Failed | JobState::Cancelled | JobState::Quarantined
    )
}

impl Router {
    pub fn open(config: ConfigFiles, journal_directory: &Path) -> Result<Self> {
        Ok(Self::with_journal(config, Journal::open(journal_directory)?))
    }

    /// Record standalone completions, or inspect read-only when a live consumer
    /// already owns the journal. Only lock contention permits the fallback.
    pub fn open_diagnostic(config: ConfigFiles, journal_directory: &Path) -> Result<Self> {
        Ok(Self::with_journal(config, Journal::open_diagnostic(journal_directory)?))
    }

    /// Status, watch, cancel and download against a journal a live consumer owns.
    pub fn open_read_only(config: ConfigFiles, journal_directory: &Path) -> Result<Self> {
        Ok(Self::with_journal(config, Journal::open_read_only(journal_directory)?))
    }

    fn with_journal(config: ConfigFiles, journal: Journal) -> Self {
        Self {
            config,
            journal,
            enabled: Arc::new(AtomicBool::new(true)),
            rotation: AtomicUsize::new(0),
            telemetry: Mutex::default(),
        }
    }

    /// The consumer's runtime kill switch: off stops new admissions and probes.
    /// Status, cancellation, watch and downloads remain available.
    pub fn admission_switch(&self) -> Arc<AtomicBool> {
        self.enabled.clone()
    }
    pub fn telemetry(&self) -> Telemetry {
        self.telemetry.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Drop completed mappings whose terminal timestamp is at least `older_than` ago.
    /// Unresolved mappings stay so a replay can still find its host.
    pub fn archive_completed(&self, older_than: std::time::Duration) -> Result<u64> {
        let cutoff = journal::unix_ms()?.saturating_sub(older_than.as_millis() as u64);
        self.journal.archive(cutoff)
    }

    pub(crate) fn note_terminal(&self, id: &str, job: &Job) -> Result<()> {
        if terminal(job) {
            self.journal.completed(id, journal::unix_ms()?)?;
        }
        Ok(())
    }
    pub(crate) fn count(&self, update: impl FnOnce(&mut Telemetry)) {
        update(&mut self.telemetry.lock().unwrap_or_else(|e| e.into_inner()));
    }

    pub(crate) fn pinned(&self, id: &str) -> Result<(String, Host)> {
        let id = request_uuid(id)?;
        let mapping = self
            .journal
            .get(&id)?
            .ok_or_else(|| anyhow::anyhow!("unknown capture request {id}"))?;
        if let Some(code) = mapping.refusal {
            return Err(refusal_status(code).into());
        }
        Ok((id, mapping.host))
    }

    pub async fn status(&self, id: &str, deadline: Instant) -> Result<Job> {
        let (id, host) = self.pinned(id)?;
        match self.lookup_job(&id, &host, deadline).await {
            Ok(job) => {
                self.note_terminal(&id, &job)?;
                Ok(job)
            }
            Err(cause) if not_found(&cause) => Err(cause),
            Err(cause) => Err(unknown(&id, &host, cause)),
        }
    }

    pub async fn cancel(&self, id: &str, deadline: Instant) -> Result<Job> {
        let (id, host) = self.pinned(id)?;
        let mut attempt = 0;
        loop {
            let result = async {
                let mut client = self.config.connect(&host, deadline).await?;
                bounded(deadline, async {
                    Ok(client.cancel_job(reference(&id)).await?.into_inner())
                })
                .await
            }
            .await;
            match result {
                Ok(job) => {
                    self.note_terminal(&id, &job)?;
                    return Ok(job);
                }
                Err(error) if !retryable(&error) => return Err(error),
                Err(_) => {
                    backoff(attempt, deadline).await?;
                    attempt += 1;
                }
            }
        }
    }

    /// A replay is always reconciled with its journaled host, even if it has
    /// disappeared from inventory. A missing response is not proof of rejection:
    /// the server can still be committing after the transport was cancelled.
    pub async fn submit(
        &self,
        mut request: SubmitJobRequest,
        upload: Option<&Upload>,
        deadline: Instant,
    ) -> Result<Job> {
        self.journal.writable()?;
        let queued_at = Instant::now();
        request.request_uuid = request_uuid(&request.request_uuid)?;
        let plan = CapturePlan::decode(&request.plan_json)?;
        let source = request
            .source
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("source is required"))?;
        let repository = source.repository.clone();
        ensure!(
            source.upload_handle.is_empty(),
            "pass workspace content as an Upload, not a host-specific handle"
        );
        if let Some(upload) = upload {
            upload.validate(source)?;
        }
        let upload_size = upload.map(Upload::size).transpose()?;
        let hash = request_hash(&request);
        if let Some(mapping) = self.journal.get(&request.request_uuid)? {
            ensure!(
                mapping.hash == hash,
                "request UUID was already used for different content"
            );
            if let Some(code) = mapping.refusal {
                return Err(refusal_status(code).into());
            }
            match self.lookup_job(&request.request_uuid, &mapping.host, deadline).await {
                Ok(job) => {
                    self.count(|t| t.routing.reconciled = t.routing.reconciled.saturating_add(1));
                    self.note_terminal(&request.request_uuid, &job)?;
                    return Ok(job);
                }
                Err(error) if not_found(&error) => {
                    return self
                        .submit_journaled(&request, upload, &mapping.host, deadline, queued_at)
                        .await;
                }
                Err(error) => return Err(unknown(&request.request_uuid, &mapping.host, error)),
            }
        }
        let required: Vec<String> = required_modes(&plan)
            .into_iter()
            .map(str::to_string)
            .chain(["capture-api/1".into()])
            .collect();
        let mut attempt = 0;
        let mut cooling = BTreeMap::<String, Instant>::new();
        loop {
            ensure!(self.enabled.load(Ordering::Acquire), "remote capture is disabled");
            ensure!(
                Instant::now() < deadline,
                "no eligible capture host before queue deadline"
            );
            let tls = self.config.load_tls().await?;
            let inventory = self.config.inventory().await?;
            let hosts: Vec<_> = inventory
                .hosts
                .into_iter()
                .filter(|h| {
                    h.repositories.contains(&repository)
                        && cooling.get(&h.endpoint).is_none_or(|until| *until <= Instant::now())
                })
                .collect();
            let probes = hosts
                .into_iter()
                .map(|host| {
                    let required = required.clone();
                    let config = &self.config;
                    let enabled = &self.enabled;
                    let tls = tls.clone();
                    async move {
                        if !enabled.load(Ordering::Acquire) {
                            return None;
                        }
                        let mut client = config.connect_with(&tls, &host, deadline).await.ok()?;
                        if !enabled.load(Ordering::Acquire) {
                            return None;
                        }
                        let health = bounded(deadline, async {
                            Ok(client
                                .health(HealthRequest {
                                    plan_versions: vec![plan.version],
                                    required_capabilities: required.clone(),
                                })
                                .await?
                                .into_inner())
                        })
                        .await
                        .ok()?;
                        Some((host, health))
                    }
                })
                .collect::<Vec<_>>();
            self.count(|t| t.routing.health_probes = t.routing.health_probes.saturating_add(probes.len() as u64));
            let mut eligible: Vec<_> = futures::future::join_all(probes)
                .await
                .into_iter()
                .flatten()
                .filter(|(_, h)| {
                    h.ready
                        && h.compatible
                        && h.slot() == SlotState::Idle
                        && h.plan_versions.contains(&plan.version)
                        && required.iter().all(|c| h.capabilities.contains(c))
                        && (request.required_render_profile.is_empty()
                            || h.render_profile
                                .as_ref()
                                .is_some_and(|p| p.id == request.required_render_profile))
                        && match upload_size {
                            Some(size) => h
                                .limits
                                .as_ref()
                                .is_some_and(|l| l.chunk_bytes > 0 && l.upload_bytes >= size),
                            None => true,
                        }
                })
                .collect();
            // One-slot hosts have equal load when idle. Rotate the stable inventory
            // order so repeated requests do not always choose the first host.
            if !eligible.is_empty() {
                let rotate = self.rotation.load(Ordering::Relaxed) % eligible.len();
                eligible.rotate_left(rotate);
            }
            for (host, health) in eligible {
                ensure!(self.enabled.load(Ordering::Acquire), "remote capture is disabled");
                let mut client = match self.config.connect_with(&tls, &host, deadline).await {
                    Ok(c) => c,
                    Err(_) => continue,
                };
                let mut submission = request.clone();
                if let Some(upload) = upload {
                    let limits = health
                        .limits
                        .ok_or_else(|| anyhow::anyhow!("host omitted transfer limits"))?;
                    let handle = match self.upload_attempt(&host, upload, &limits, &tls, deadline).await? {
                        Ok(handle) => handle,
                        Err(delay) => {
                            cooling.insert(host.endpoint, Instant::now() + delay);
                            continue;
                        }
                    };
                    let source = submission.source.as_mut().expect("validated source");
                    source.upload_handle = handle.handle;
                }
                ensure!(self.enabled.load(Ordering::Acquire), "remote capture is disabled");
                ensure!(Instant::now() < deadline, "capture queue deadline exceeded");
                submission.canonical_request_hash = request_hash(&submission);
                self.journal.insert(&request.request_uuid, &hash, &host)?;
                tracing::info!(
                    request_id = request.request_uuid,
                    host = host.name,
                    "capture submission journaled"
                );
                let result = bounded(deadline, async {
                    Ok(client.submit_job(submission).await?.into_inner())
                })
                .await;
                match result {
                    Ok(job) => {
                        self.rotation.fetch_add(1, Ordering::Relaxed);
                        self.count(|t| {
                            t.routing.accepted = t.routing.accepted.saturating_add(1);
                            t.queue_ms_total = t
                                .queue_ms_total
                                .saturating_add(queued_at.elapsed().as_millis().min(u64::MAX as u128) as u64);
                        });
                        self.note_terminal(&request.request_uuid, &job)?;
                        return Ok(job);
                    }
                    Err(error) if try_another_host(&error).is_some() => {
                        self.journal.rejected(&request.request_uuid)?;
                        self.count(|t| t.routing.busy_rejections = t.routing.busy_rejections.saturating_add(1));
                        cooling.insert(
                            host.endpoint,
                            Instant::now() + try_another_host(&error).expect("matched host-level rejection"),
                        );
                    }
                    Err(error) if refused_code(&error).is_some() => {
                        self.journal
                            .refuse(&request.request_uuid, refused_code(&error).expect("matched status"))?;
                        return Err(error);
                    }
                    Err(_) => match self.lookup_job(&request.request_uuid, &host, deadline).await {
                        Ok(job) => {
                            self.count(|t| t.routing.reconciled = t.routing.reconciled.saturating_add(1));
                            self.note_terminal(&request.request_uuid, &job)?;
                            return Ok(job);
                        }
                        Err(error) if not_found(&error) => {
                            return self
                                .submit_journaled(&request, upload, &host, deadline, queued_at)
                                .await;
                        }
                        Err(cause) => {
                            self.count(|t| t.routing.unknown = t.routing.unknown.saturating_add(1));
                            return Err(unknown(&request.request_uuid, &host, cause));
                        }
                    },
                }
            }
            backoff(attempt, deadline).await?;
            attempt += 1;
        }
    }

    /// Return a cooling delay for host pushback or a transient upload failure.
    async fn upload_attempt(
        &self,
        host: &Host,
        upload: &Upload,
        limits: &Limits,
        tls: &crate::config::TlsMaterial,
        deadline: Instant,
    ) -> Result<std::result::Result<SourceHandle, std::time::Duration>> {
        match self.upload(host, upload, limits, tls, deadline).await {
            Ok(handle) => Ok(Ok(handle)),
            Err(error) if try_another_host(&error).is_some() => {
                self.count(|t| t.routing.busy_rejections = t.routing.busy_rejections.saturating_add(1));
                Ok(Err(try_another_host(&error).expect("matched host-level rejection")))
            }
            Err(error) if retryable(&error) => Ok(Err(DEFAULT_BUSY_PUSHBACK)),
            Err(error) => Err(error),
        }
    }

    async fn lookup_job(&self, id: &str, host: &Host, deadline: Instant) -> Result<Job> {
        let mut client = self.config.connect(host, deadline).await?;
        bounded(deadline, async {
            Ok(client.get_job(reference(id)).await?.into_inner())
        })
        .await
    }

    /// Resubmit a request that is already pinned to `host`. Busy and quarantine
    /// wait on that host; they must not clear the journal row.
    async fn submit_journaled(
        &self,
        request: &SubmitJobRequest,
        upload: Option<&Upload>,
        host: &Host,
        deadline: Instant,
        queued_at: Instant,
    ) -> Result<Job> {
        let mut attempt = 0;
        loop {
            ensure!(self.enabled.load(Ordering::Acquire), "remote capture is disabled");
            ensure!(Instant::now() < deadline, "capture queue deadline exceeded");
            let tls = self.config.load_tls().await?;
            let mut client = match self.config.connect_with(&tls, host, deadline).await {
                Ok(client) => client,
                Err(cause) if retryable(&cause) => {
                    backoff(attempt, deadline).await?;
                    attempt += 1;
                    continue;
                }
                Err(cause) => {
                    self.count(|t| t.routing.unknown = t.routing.unknown.saturating_add(1));
                    return Err(unknown(&request.request_uuid, host, cause));
                }
            };
            let mut submission = request.clone();
            if let Some(upload) = upload {
                let health = bounded(deadline, async {
                    Ok(client
                        .health(HealthRequest {
                            plan_versions: Vec::new(),
                            required_capabilities: Vec::new(),
                        })
                        .await?
                        .into_inner())
                })
                .await;
                let limits = match health {
                    Ok(health) => {
                        if !health.ready || !health.compatible || health.slot() != SlotState::Idle {
                            backoff(attempt, deadline).await?;
                            attempt += 1;
                            continue;
                        }
                        health
                            .limits
                            .ok_or_else(|| anyhow::anyhow!("host omitted transfer limits"))?
                    }
                    Err(error) if retryable(&error) => {
                        backoff(attempt, deadline).await?;
                        attempt += 1;
                        continue;
                    }
                    Err(cause) => {
                        self.count(|t| t.routing.unknown = t.routing.unknown.saturating_add(1));
                        return Err(unknown(&request.request_uuid, host, cause));
                    }
                };
                match self.upload_attempt(host, upload, &limits, &tls, deadline).await? {
                    Ok(handle) => {
                        submission.source.as_mut().expect("validated source").upload_handle = handle.handle;
                    }
                    Err(delay) => {
                        tokio::time::sleep_until(deadline.min(Instant::now() + delay)).await;
                        attempt += 1;
                        continue;
                    }
                }
            }
            ensure!(self.enabled.load(Ordering::Acquire), "remote capture is disabled");
            ensure!(Instant::now() < deadline, "capture queue deadline exceeded");
            submission.canonical_request_hash = request_hash(&submission);
            let result = bounded(deadline, async {
                Ok(client.submit_job(submission).await?.into_inner())
            })
            .await;
            match result {
                Ok(job) => {
                    self.rotation.fetch_add(1, Ordering::Relaxed);
                    self.count(|t| {
                        t.routing.accepted = t.routing.accepted.saturating_add(1);
                        t.queue_ms_total = t
                            .queue_ms_total
                            .saturating_add(queued_at.elapsed().as_millis().min(u64::MAX as u128) as u64);
                    });
                    self.note_terminal(&request.request_uuid, &job)?;
                    return Ok(job);
                }
                Err(error) if try_another_host(&error).is_some() => {
                    self.count(|t| t.routing.busy_rejections = t.routing.busy_rejections.saturating_add(1));
                    let delay = try_another_host(&error).expect("matched host-level rejection");
                    tokio::time::sleep_until(deadline.min(Instant::now() + delay)).await;
                    attempt += 1;
                }
                Err(error) if refused_code(&error).is_some() => {
                    self.journal
                        .refuse(&request.request_uuid, refused_code(&error).expect("matched status"))?;
                    return Err(error);
                }
                Err(_) => match self.lookup_job(&request.request_uuid, host, deadline).await {
                    Ok(job) => {
                        self.count(|t| t.routing.reconciled = t.routing.reconciled.saturating_add(1));
                        self.note_terminal(&request.request_uuid, &job)?;
                        return Ok(job);
                    }
                    Err(error) if not_found(&error) => {
                        backoff(attempt, deadline).await?;
                        attempt += 1;
                    }
                    Err(cause) => {
                        self.count(|t| t.routing.unknown = t.routing.unknown.saturating_add(1));
                        return Err(unknown(&request.request_uuid, host, cause));
                    }
                },
            }
        }
    }
}

fn refusal_status(code: i32) -> tonic::Status {
    tonic::Status::new(
        Code::from_i32(code),
        "capture request was rejected; correct it and use a new request UUID",
    )
}

fn unknown(id: &str, host: &Host, cause: anyhow::Error) -> anyhow::Error {
    OutcomeUnknown {
        request_id: id.into(),
        host: host.name.clone(),
        cause,
    }
    .into()
}

fn not_found(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<tonic::Status>()
        .is_some_and(|status| status.code() == Code::NotFound)
}

fn refused_code(error: &anyhow::Error) -> Option<Code> {
    let status = error.downcast_ref::<tonic::Status>()?;
    matches!(
        status.code(),
        Code::InvalidArgument
            | Code::AlreadyExists
            | Code::PermissionDenied
            | Code::Unauthenticated
            | Code::FailedPrecondition
            | Code::NotFound
    )
    .then_some(status.code())
}

fn pushback_ms(status: &tonic::Status) -> Option<std::time::Duration> {
    let delay = status
        .metadata()
        .get(PUSHBACK_MS_KEY)?
        .to_str()
        .ok()?
        .parse::<u64>()
        .ok()?;
    Some(std::time::Duration::from_millis(delay.clamp(100, 60_000)))
}

/// Busy or host-quarantined: nothing was accepted for this UUID, try elsewhere.
fn try_another_host(error: &anyhow::Error) -> Option<std::time::Duration> {
    let status = error.downcast_ref::<tonic::Status>()?;
    match status.code() {
        Code::ResourceExhausted => Some(pushback_ms(status).unwrap_or(DEFAULT_BUSY_PUSHBACK)),
        Code::FailedPrecondition
            if status
                .metadata()
                .get(SLOT_KEY)
                .is_some_and(|v| v.to_str().is_ok_and(|s| s == SLOT_QUARANTINED)) =>
        {
            Some(pushback_ms(status).unwrap_or(std::time::Duration::from_secs(15)))
        }
        _ => None,
    }
}

pub(crate) fn retryable(error: &anyhow::Error) -> bool {
    error.is::<tonic::transport::Error>()
        || error.is::<tokio::time::error::Elapsed>()
        || error.downcast_ref::<tonic::Status>().is_some_and(|s| {
            matches!(
                s.code(),
                Code::Unavailable | Code::DeadlineExceeded | Code::Cancelled | Code::Unknown
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tonic::metadata::MetadataValue;

    fn status_error(code: Code, message: &str, slot: Option<&'static str>, pushback_ms: Option<u64>) -> anyhow::Error {
        let mut status = tonic::Status::new(code, message);
        if let Some(slot) = slot {
            status.metadata_mut().insert(SLOT_KEY, MetadataValue::from_static(slot));
        }
        if let Some(ms) = pushback_ms {
            status.metadata_mut().insert(PUSHBACK_MS_KEY, MetadataValue::from(ms));
        }
        status.into()
    }

    #[test]
    fn a_quarantined_host_is_retried_elsewhere_unlike_a_bad_request() {
        let quarantined = status_error(
            Code::FailedPrecondition,
            "host is quarantined",
            Some(SLOT_QUARANTINED),
            Some(15_000),
        );
        assert_eq!(
            try_another_host(&quarantined),
            Some(std::time::Duration::from_millis(15_000))
        );
        let unsupported = status_error(Code::FailedPrecondition, "unsupported capture mode", None, None);
        assert_eq!(try_another_host(&unsupported), None);
        let busy = status_error(
            Code::ResourceExhausted,
            "one job holds the host slot",
            None,
            Some(15_000),
        );
        assert_eq!(try_another_host(&busy), Some(std::time::Duration::from_millis(15_000)));
        let busy_without_header = status_error(Code::ResourceExhausted, "one job holds the host slot", None, None);
        assert_eq!(try_another_host(&busy_without_header), Some(DEFAULT_BUSY_PUSHBACK));
    }
}
