//! Atomic, durable journal. The lock inode is never replaced or removed.
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use workspace_procs::{LiveProcess, Scope};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Identity {
    pub pid: i32,
    pub start_micros: u64,
}

impl From<&LiveProcess> for Identity {
    fn from(p: &LiveProcess) -> Self {
        Self {
            pid: p.pid,
            start_micros: p.start_micros,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Lease {
    pub id: String,
    pub workspace: PathBuf,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum Phase {
    Preparing,
    Building,
    Capturing,
    Cleaning,
    Complete,
    Quarantined,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Record {
    pub version: u32,
    pub owner: String,
    pub repo: String,
    pub revision: String,
    pub pool: PathBuf,
    pub runtime: PathBuf,
    pub output: PathBuf,
    pub lease_requested: bool,
    pub lease: Option<Lease>,
    pub output_roots: Vec<PathBuf>,
    pub processes: Vec<Identity>,
    pub supervisor: Identity,
    pub launchd_labels: Vec<String>,
    pub bundles: Vec<PathBuf>,
    pub deadline_ms: u64,
    pub phase_deadline_ms: u64,
    pub heartbeat_ms: u64,
    pub cleanup_deadline_ms: Option<u64>,
    pub phase: Phase,
    pub pending: String,
    pub cleanup_progress: Vec<String>,
    pub failure: Option<String>,
    pub cleanup_failure: Option<String>,
    pub command_sequence: u64,
}

impl Record {
    pub fn scope(&self) -> Scope {
        let mut scope = Scope {
            roots: self.processes.iter().map(|p| (p.pid, p.start_micros)).collect(),
            paths: vec![
                self.runtime.clone(),
                self.runtime.parent().expect("runtime parent").join("control"),
            ],
            include_bazel_output_bases: true,
            ..Scope::default()
        };
        if let Some(lease) = &self.lease {
            scope.paths.push(lease.workspace.clone());
        }
        scope.paths.extend(self.output_roots.clone());
        scope
    }

    pub fn expired(&self, now: u64, heartbeat_grace_ms: u64) -> bool {
        now >= self.deadline_ms
            || now >= self.phase_deadline_ms
            || now.saturating_sub(self.heartbeat_ms) >= heartbeat_grace_ms
    }
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub fn durable_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().context("journal needs parent")?;
    let temporary = path.with_extension("new");
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&temporary)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::rename(&temporary, path)?;
    File::open(parent)?.sync_all()?;
    Ok(())
}

pub struct Journal {
    pub root: PathBuf,
}

impl Journal {
    pub fn open(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        ensure!(root.is_absolute(), "job root must be absolute");
        fs::create_dir_all(&root)?;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
        // Persist creation of both the job and its jobs directory before any
        // journaled effect can outlive a power loss.
        for parent in root.ancestors().skip(1).take(2) {
            File::open(parent)?.sync_all()?;
        }
        let root = fs::canonicalize(root)?;
        Ok(Self { root })
    }

    pub fn lock(&self) -> Result<File> {
        self.try_lock()?
            .context("job already owned by another supervisor or cleaner")
    }

    pub fn try_lock(&self) -> Result<Option<File>> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.root.join("ownership.lock"))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(error)) => Err(error.into()),
        }
    }

    pub fn load(&self) -> Result<Record> {
        let record: Record = serde_json::from_slice(&fs::read(self.root.join("ownership.json"))?)?;
        ensure!(record.version == 1, "unsupported ownership version");
        ensure!(
            record.runtime == self.root.join("runtime"),
            "runtime ownership mismatch"
        );
        ensure!(record.output == self.root.join("output"), "output ownership mismatch");
        for bundle in &record.bundles {
            ensure!(bundle.starts_with(&record.runtime), "bundle outside owned runtime");
        }
        Ok(record)
    }

    pub fn save(&self, record: &Record) -> Result<()> {
        durable_write(&self.root.join("ownership.json"), &serde_json::to_vec_pretty(record)?)
    }

    pub fn before(&self, record: &mut Record, effect: &str) -> Result<()> {
        record.pending = effect.to_owned();
        record.heartbeat_ms = now_ms();
        self.save(record)
    }

    pub fn quarantine(&self, record: &mut Record, error: &anyhow::Error) -> Result<()> {
        record.phase = Phase::Quarantined;
        record.cleanup_failure = Some(format!("{error:#}"));
        self.save(record)
    }
}
