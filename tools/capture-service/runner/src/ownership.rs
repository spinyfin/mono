//! Atomic, durable journal. The lock inode is never replaced or removed.
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use workspace_procs::{LiveProcess, Scope, WorkspaceProcessTable};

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

/// What became of a recorded process.
#[derive(Debug, PartialEq, Eq)]
pub enum Liveness {
    Alive(LiveProcess),
    Exited,
    /// Exited, and its PID now names another process that must not be signalled.
    Reused,
}

/// A start-time mismatch proves the recorded process exited. An identity from
/// before the current boot has exited even if its PID cannot be inspected.
pub fn liveness(table: &dyn WorkspaceProcessTable, identity: &Identity) -> std::io::Result<Liveness> {
    let predates_boot = || identity.start_micros < boot_micros();
    match table.snapshot(identity.pid) {
        Ok(live) if live.start_micros == identity.start_micros => Ok(Liveness::Alive(live)),
        Ok(_) if predates_boot() => Ok(Liveness::Exited),
        Ok(_) => Ok(Liveness::Reused),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound || error.raw_os_error() == Some(libc::ESRCH) => {
            Ok(Liveness::Exited)
        }
        Err(_) if predates_boot() => Ok(Liveness::Exited),
        Err(error) => Err(error),
    }
}

/// Zero when unavailable, which disables the pre-boot rule.
#[cfg(target_os = "macos")]
fn boot_micros() -> u64 {
    let mut time = libc::timeval { tv_sec: 0, tv_usec: 0 };
    let mut size = std::mem::size_of::<libc::timeval>();
    let mut name = [libc::CTL_KERN, libc::KERN_BOOTTIME];
    // SAFETY: the name and output buffers are valid for the sizes passed.
    let status = unsafe {
        libc::sysctl(
            name.as_mut_ptr(),
            2,
            std::ptr::from_mut(&mut time).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if status != 0 {
        return 0;
    }
    (time.tv_sec as u64).saturating_mul(1_000_000) + time.tv_usec as u64
}

#[cfg(not(target_os = "macos"))]
fn boot_micros() -> u64 {
    fs::read_to_string("/proc/stat")
        .ok()
        .and_then(|stat| {
            stat.lines()
                .find_map(|line| line.strip_prefix("btime "))
                .and_then(|seconds| seconds.trim().parse::<u64>().ok())
        })
        .map_or(0, |seconds| seconds.saturating_mul(1_000_000))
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
    /// Evidence of recorded processes whose PID was later seen reused.
    #[serde(default)]
    pub reused_pids: Vec<Identity>,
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
                self.output.clone(),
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

    /// Drop recorded identities that have exited. One that cannot be
    /// inspected stays, so that cleanup still has to account for it.
    pub fn prune_exited(&mut self, table: &dyn WorkspaceProcessTable) {
        let reused = &mut self.reused_pids;
        self.processes.retain(|identity| match liveness(table, identity) {
            Ok(Liveness::Alive(_)) | Err(_) => true,
            Ok(Liveness::Exited) => false,
            Ok(Liveness::Reused) => {
                reused.push(identity.clone());
                false
            }
        });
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

    /// Open a published job without creating or syncing anything.
    pub fn existing(root: impl AsRef<Path>) -> Result<Self> {
        let root = fs::canonicalize(root.as_ref())?;
        ensure!(root.is_dir(), "job root must be a directory");
        Ok(Self { root })
    }

    /// Make `jobs/<job>` appear complete or not at all: `prepare` fills a
    /// staging directory, whose record must name paths under the final root.
    /// The returned job lock is held from before the job becomes visible.
    /// Callers must hold the host admission lock.
    pub fn publish(
        service_root: &Path,
        job: &str,
        prepare: impl FnOnce(&Path, &Path) -> Result<Record>,
    ) -> Result<(Self, File, Record)> {
        let jobs = service_root.join("jobs");
        fs::create_dir_all(&jobs)?;
        let jobs = fs::canonicalize(jobs)?;
        let root = jobs.join(job);
        ensure!(!root.try_exists()?, "job already exists; use watchdog reconciliation");
        let staging_root = service_root.join("staging").join(job);
        // Left by a creator that died before publishing; it ran no effects.
        if staging_root.try_exists()? {
            fs::remove_dir_all(&staging_root)?;
        }
        let staging = Self::open(staging_root)?;
        let lock = staging.lock()?;
        let record = prepare(&staging.root, &root)?;
        staging.save(&record)?;
        fs::rename(&staging.root, &root)?;
        for directory in [jobs.as_path(), &service_root.join("staging"), service_root] {
            File::open(directory)?.sync_all()?;
        }
        Ok((Self { root }, lock, record))
    }

    /// Refuse to start or continue forward effects on a quarantined job.
    pub fn ensure_not_quarantined(&self) -> Result<()> {
        ensure!(
            !self.root.join("quarantine.json").try_exists()?,
            "job quarantined by watchdog"
        );
        Ok(())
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
