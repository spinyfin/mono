//! The single host slot. A published job holds it until its cleanup is
//! verified; `admission.lock` serializes checking and publishing a new one.
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};

use crate::ownership::{Bounds, Identity, Journal, Phase, Record, Step, now_ms};

#[derive(Debug, PartialEq, Eq)]
pub enum Slot {
    Free,
    Busy(PathBuf),
    Quarantined(PathBuf),
}

pub fn job_roots(service_root: &Path) -> Result<Vec<PathBuf>> {
    let dir = service_root.join("jobs");
    if !dir.try_exists()? {
        return Ok(Vec::new());
    }
    let mut roots = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            roots.push(entry.path());
        }
    }
    Ok(roots)
}

pub const DRAIN_FENCE_FILE: &str = "draining";

/// True while the host is fenced for drain/maintenance and must not admit new jobs.
pub fn draining(service_root: &Path) -> Result<bool> {
    Ok(service_root.join(DRAIN_FENCE_FILE).try_exists()?)
}

/// `None` while another process is deciding admission.
pub fn try_claim(service_root: &Path) -> Result<Option<File>> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(service_root.join("admission.lock"))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(error)) => Err(error.into()),
    }
}

/// Quarantine outranks busy: it needs a person, not a retry.
pub fn slot(service_root: &Path) -> Result<Slot> {
    let mut slot = Slot::Free;
    for root in job_roots(service_root)? {
        let journal = Journal::existing(&root)?;
        if journal.ensure_not_quarantined().is_err() {
            return Ok(Slot::Quarantined(root));
        }
        match journal.load()?.phase {
            Phase::Complete => {}
            Phase::Quarantined => return Ok(Slot::Quarantined(root)),
            _ => slot = Slot::Busy(root),
        }
    }
    Ok(slot)
}

/// The Cube pool this service owns; never an ordinary worker pool.
pub fn service_pool(service_root: &Path) -> Result<PathBuf> {
    let pool = fs::canonicalize(service_root.join("cube")).context("configure the service-owned Cube pool first")?;
    ensure!(pool == service_root.join("cube"), "service pool must not be a symlink");
    if let Some(existing) = std::env::var_os("CUBE_DATA_DIR") {
        ensure!(
            fs::canonicalize(existing).ok().as_ref() != Some(&pool),
            "refusing inherited worker Cube pool"
        );
    }
    Ok(pool)
}

/// What a controller decides about a job before publishing it.
pub struct NewJob {
    pub job: String,
    pub repo: String,
    pub revision: String,
    pub pool: PathBuf,
    pub supervisor: Identity,
    pub deadline_ms: u64,
    pub bounds: Bounds,
}

/// The journal of a job that has had no effects yet, rooted at `root`.
pub fn fresh_record(new: NewJob, root: &Path) -> Record {
    let mut record = Record {
        version: 1,
        owner: format!("capture/{}", new.job),
        repo: new.repo,
        revision: new.revision,
        pool: new.pool,
        runtime: root.join("runtime"),
        output: root.join("output"),
        lease_requested: false,
        lease: None,
        overlay_applied: false,
        output_roots: Vec::new(),
        processes: Vec::new(),
        reused_pids: Vec::new(),
        supervisor: new.supervisor,
        launchd_labels: Vec::new(),
        bundles: Vec::new(),
        deadline_ms: new.deadline_ms,
        phase_deadline_ms: new.deadline_ms,
        heartbeat_ms: now_ms(),
        cleanup_deadline_ms: None,
        cleanup_retries: 0,
        phase: Phase::Preparing,
        pending: "start watchdog".into(),
        cleanup_progress: Vec::new(),
        failure: None,
        cleanup_failure: None,
        command_sequence: 0,
        bounds: new.bounds,
        timeline: Vec::new(),
    };
    record.mark(Step::Published);
    record
}
