//! The crate's error type (`CubeError`), its exit-code mapping, and the
//! `RunResult` envelope every command returns.

use std::io;
use std::path::PathBuf;
use std::process::ExitCode;

use serde::Serialize;
use serde_json::Value;
use thiserror::Error;

pub(super) type Result<T> = std::result::Result<T, CubeError>;

#[derive(Debug, Clone)]
pub struct RunResult {
    pub message: String,
    pub payload: Value,
}

impl RunResult {
    pub(super) fn new(message: impl Into<String>, payload: impl Serialize) -> Result<Self> {
        Ok(Self {
            message: message.into(),
            payload: serde_json::to_value(payload)?,
        })
    }
}

/// Non-open GitHub pull request state carried on a structured positioning refusal
/// so callers distinguish an ended PR from an open-PR refusal without parsing prose.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NonOpenPrState {
    Merged,
    Closed,
}

impl NonOpenPrState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Merged => "MERGED",
            Self::Closed => "CLOSED",
        }
    }
}

/// Structured payload of [`CubeError::PositioningRefused`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PositioningRefusal {
    pub message: String,
    pub pr_state: Option<NonOpenPrState>,
}

impl std::fmt::Display for PositioningRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl From<String> for PositioningRefusal {
    fn from(message: String) -> Self {
        Self {
            message,
            pr_state: None,
        }
    }
}

impl From<&str> for PositioningRefusal {
    fn from(message: &str) -> Self {
        Self::from(message.to_owned())
    }
}

#[derive(Debug, Error)]
pub enum CubeError {
    #[error("shared-store maintenance is rewriting the operation log; retry shortly (temporary contention)")]
    MaintenanceBusy,
    /// Repository state must change before positioning can succeed.
    #[error("{0}")]
    PositioningRefused(PositioningRefusal),
    #[error(
        "jj maintenance recovery pending for {0}; retry shortly or run `cube repo gc <repo>` for the owning store; an unknown owner requires verified operator recovery"
    )]
    MaintenanceQuarantined(String),
    #[error("{0}")]
    InvalidArgument(String),
    #[error("{0}")]
    NotImplemented(String),
    #[error("repo `{0}` is not configured")]
    RepoNotFound(String),
    #[error("no free workspace is available for repo `{0}`")]
    NoAvailableWorkspace(String),
    #[error("workspace `{0}` is not tracked")]
    WorkspaceNotFound(String),
    #[error("lease `{0}` is not tracked")]
    LeaseNotFound(String),
    #[error("setup step `{step}` failed: {error}")]
    SetupStepFailed { step: String, error: String },
    #[error("failed to access Cube metadata: {0}")]
    Storage(#[source] rusqlite::Error),
    #[error("failed to create workspace directory `{path}`: {source}")]
    WorkspaceDirCreate { path: PathBuf, source: io::Error },
    #[error("failed to read workspace directory `{path}`: {source}")]
    WorkspaceDirRead { path: PathBuf, source: io::Error },
    #[error("failed to remove workspace directory `{path}`: {source}")]
    WorkspaceDirRemove { path: PathBuf, source: io::Error },
    /// Processes are still running inside a workspace directory after cube
    /// tried to kill them, so the directory must not be removed under them.
    /// `processes` lists `pid (command)` for each survivor.
    #[error(
        "refusing to remove workspace directory `{path}`: processes are still running inside it after \
         SIGTERM and SIGKILL: {processes}"
    )]
    WorkspaceBusy { path: PathBuf, processes: String },
    /// Cube could not establish whether anything is running inside a
    /// workspace directory (the process table was unreadable, in the initial
    /// scan or after signalling), so it did not remove it.
    #[error(
        "refusing to remove workspace directory `{path}`: could not verify that no process is running inside it: {error}"
    )]
    WorkspaceUnverified { path: PathBuf, error: String },
    /// A read-only occupancy check found live processes inside a workspace a
    /// lease was about to hand over. Nothing was signalled or removed.
    #[error("workspace directory `{path}` is occupied by running processes (none were signalled): {processes}")]
    WorkspaceOccupied { path: PathBuf, processes: String },
    #[error("failed to remove bazel output base `{path}`: {source}")]
    BazelOutputBaseRemove { path: PathBuf, source: io::Error },
    #[error("failed to create repo source directory `{path}`: {source}")]
    RepoSourceDirCreate { path: PathBuf, source: io::Error },
    #[error("failed to open state database at `{path}`: {source}")]
    StateDbIo { path: PathBuf, source: io::Error },
    #[error("failed to write audit log entry at `{path}`: {source}")]
    AuditLogIo { path: PathBuf, source: io::Error },
    #[error("failed to acquire repo lock at `{path}`: {source}")]
    LockIo { path: PathBuf, source: io::Error },
    #[error(
        "timed out after {wait_secs}s waiting for shared-store git transport lock at `{path}` before `{program} {}`",
        args.join(" ")
    )]
    GitTransportLockTimeout {
        program: String,
        args: Vec<String>,
        path: PathBuf,
        wait_secs: u64,
    },
    #[error("I/O error: {0}")]
    Io(#[source] io::Error),
    #[error(
        "command `{program} {}` failed{}{}",
        args.join(" "),
        status
            .map(|code| format!(" with exit code {code}"))
            .unwrap_or_default(),
        if stderr.is_empty() {
            String::new()
        } else {
            format!(": {stderr}")
        }
    )]
    CommandFailed {
        program: String,
        args: Vec<String>,
        status: Option<i32>,
        stderr: String,
    },
    #[error(
        "command `{program} {}` did not complete within {timeout_secs}s and was killed",
        args.join(" ")
    )]
    CommandTimedOut {
        program: String,
        args: Vec<String>,
        timeout_secs: u64,
    },
    /// A caller's wall-clock budget was already exhausted, so the command was
    /// never started. Distinct from [`CubeError::CommandTimedOut`] (which
    /// means a subprocess *ran* and was killed): this one costs nothing and is
    /// how a time-budgeted pass declines to start work it cannot finish.
    #[error(
        "did not start `{program} {}`: the caller's time budget was already exhausted",
        args.join(" ")
    )]
    DeadlineExceeded { program: String, args: Vec<String> },
    /// A retention salvage could not be proven complete, so the workspace it
    /// was taken for must NOT be reclaimed. See `crate::app::salvage`'s module
    /// docs: `Ok` from a salvage is what licenses a destructive reset, so
    /// "captured nothing" and "captured only the newest N of more than N" are
    /// failures rather than smaller records.
    #[error("salvage of workspace `{workspace_id}` is incomplete: {reason}")]
    SalvageIncomplete { workspace_id: String, reason: String },
    /// Growing the pool would have been written onto a volume that is already
    /// below cube's free-space floor, and reclamation could not clear it.
    ///
    /// This is NOT a pool-size cap. cube has no limit on how many workspaces a
    /// repo may have and a lease that can reuse an existing free workspace
    /// still succeeds; the only quantity that produces this error is bytes
    /// left on the volume. It fires after a compaction pass has already run
    /// and failed to recover the shortfall, which is why the message points at
    /// the volume rather than at the pool.
    #[error(
        "refusing to provision a new workspace for `{repo}`: only {available} is free on the volume \
         holding `{workspace_root}`, below cube's floor of {floor} (short by {shortfall}). \
         Reclamation already ran and could not recover enough. Free space on that volume, or lower \
         `[pool] min-free-bytes` / `min-free-percent` in cube.toml. Leasing an existing free \
         workspace for this repo is unaffected — this blocks only growing the pool."
    )]
    InsufficientDiskSpace {
        repo: String,
        workspace_root: PathBuf,
        available: String,
        floor: String,
        shortfall: String,
    },
    #[error("failed to serialize output: {0}")]
    Json(#[from] serde_json::Error),
    #[error("workspace `{workspace_path}` is stale and could not be auto-recovered: {cause}")]
    StaleRecoveryFailed {
        workspace_path: PathBuf,
        #[source]
        cause: Box<CubeError>,
    },
    /// The lease handler tried to reclaim a workspace whose previous
    /// lease had expired (so cube flipped it back to `free`), but the
    /// workspace's `@` still has the prior holder's uncommitted /
    /// non-main work. A destructive `jj new <main>` would have silently
    /// destroyed it — most likely from underneath a worker whose lease
    /// expired but who is still active. Surface this loudly instead.
    /// Operators recover with `cube workspace force-release` after
    /// confirming the prior worker is genuinely gone.
    #[error(
        "workspace `{workspace_path}` was reclaimed from an expired lease (prior holder: {prior_holder}, \
         lease: {prior_lease_id}) but its working copy still has uncommitted work; refusing to \
         destructively reset it. Use `cube workspace force-release --lease {prior_lease_id}` to \
         acknowledge data loss and re-attempt the lease."
    )]
    LeaseExpiredWorkspaceDirty {
        workspace_path: PathBuf,
        prior_lease_id: String,
        prior_holder: String,
    },
}

/// Stable substring jj prints when a working copy is stale relative to
/// the shared op log. Verified against the version pinned in
/// `tools/jj/` — the wording has been stable across releases.
pub(super) const JJ_STALE_SIGNATURE: &str = "working copy is stale";

/// Alternate stale signature emitted by newer jj versions when the op-log
/// entry for the working copy cannot be read at all (distinct from "the copy
/// IS stale" phrasing). Also fixed by `jj workspace update-stale`.
/// Seen in the wild as: "Could not read working copy's operation. Hint: Run
/// jj workspace update-stale to recover."
pub(super) const JJ_STALE_OP_SIGNATURE: &str = "could not read working copy's operation";

/// Stable substring jj prints when the repo was loaded at an operation
/// that is a sibling of the working copy's operation (op-log divergence).
/// Both the stale-working-copy and op-log-diverged cases are fixed by
/// `jj workspace update-stale`. The wording has been stable across releases.
pub(super) const JJ_OP_DIVERGED_SIGNATURE: &str = "seems to be a sibling";

/// Stable substring jj prints when a jj repo does not exist in the
/// current directory. If a `.git/` directory is present alongside the
/// missing `.jj/`, `jj git init --colocate` can recover the workspace.
pub(super) const JJ_NO_JJ_REPO_SIGNATURE: &str = "there is no jj repo";

/// Stable substring jj prints from `jj bookmark track <name>@<remote>`
/// when the named remote bookmark does not exist in the repo (e.g.
/// asking it to track `main@origin` in a repo that uses `master`). Lets
/// cube swallow this specific failure during the post-clone "promote
/// the default branch" step without papering over other jj errors.
pub(super) const JJ_NO_REMOTE_BOOKMARK_SIGNATURE: &str = "no such remote bookmark";

/// Stable substring jj prints when a revset references a revision that
/// does not exist — e.g. `jj bookmark set master -r master@origin` in a
/// workspace whose recorded default branch has no matching `@origin`
/// remote bookmark. Lets cube tolerate a misconfigured default branch
/// during the on-lease fast-forward without bricking the lease.
pub(super) const JJ_REVISION_DOESNT_EXIST_SIGNATURE: &str = "doesn't exist";

impl CubeError {
    pub fn positioning_refused_non_open_pr(pr_state: NonOpenPrState, message: impl Into<String>) -> Self {
        Self::PositioningRefused(PositioningRefusal {
            message: message.into(),
            pr_state: Some(pr_state),
        })
    }

    /// Machine-readable classification; callers must never parse the diagnostic.
    pub fn json_error(&self) -> Value {
        let mut payload = serde_json::json!({
            "error": self.to_string(),
        });
        // Only variants that have a stable kind carry `error_kind`. Labelling
        // every other failure `command_failed` would pretend classification
        // that is not actually known.
        if let Self::PositioningRefused(refusal) = self {
            payload["error_kind"] = Value::String("workspace_positioning_refused".into());
            if let Some(pr_state) = refusal.pr_state {
                payload["pr_state"] = Value::String(pr_state.as_str().into());
            }
        }
        // Only variants whose retryability is known carry the field; an
        // unclassified error says nothing rather than claiming it is retryable.
        // `CommandFailed` covers deterministic jj/git state errors as well as
        // transient ones, so it stays unclassified.
        let retryable = match self {
            Self::PositioningRefused(_) => Some(false),
            Self::MaintenanceBusy | Self::CommandTimedOut { .. } | Self::DeadlineExceeded { .. } => Some(true),
            _ => None,
        };
        if let Some(retryable) = retryable {
            payload["retryable"] = Value::Bool(retryable);
        }
        payload
    }

    pub fn exit_code(&self) -> ExitCode {
        match self {
            Self::InvalidArgument(_) | Self::NotImplemented(_) | Self::PositioningRefused(_) => ExitCode::from(2),
            Self::RepoNotFound(_) => ExitCode::from(3),
            Self::NoAvailableWorkspace(_) => ExitCode::from(4),
            Self::MaintenanceBusy | Self::MaintenanceQuarantined(_) => ExitCode::from(75),
            Self::WorkspaceNotFound(_) | Self::LeaseNotFound(_) => ExitCode::from(5),
            Self::SetupStepFailed { .. } => ExitCode::from(6),
            Self::Storage(_)
            | Self::Io(_)
            | Self::WorkspaceDirCreate { .. }
            | Self::WorkspaceDirRead { .. }
            | Self::WorkspaceDirRemove { .. }
            | Self::WorkspaceBusy { .. }
            | Self::WorkspaceUnverified { .. }
            | Self::WorkspaceOccupied { .. }
            | Self::BazelOutputBaseRemove { .. }
            | Self::RepoSourceDirCreate { .. }
            | Self::StateDbIo { .. }
            | Self::AuditLogIo { .. }
            | Self::LockIo { .. }
            | Self::GitTransportLockTimeout { .. }
            | Self::CommandFailed { .. }
            | Self::CommandTimedOut { .. }
            | Self::DeadlineExceeded { .. }
            | Self::SalvageIncomplete { .. }
            | Self::Json(_)
            | Self::StaleRecoveryFailed { .. } => ExitCode::FAILURE,
            // Surfaced as its own exit code so the engine's heartbeat
            // failure path can detect "I lost a lease and the workspace
            // still has work" specifically and surface it as a
            // `WorkAttentionItem` rather than a generic lease failure.
            Self::LeaseExpiredWorkspaceDirty { .. } => ExitCode::from(7),
            // Also its own code: "the host is out of disk" is an operator
            // problem with an operator remedy, and a caller retrying it as if
            // it were a transient pool failure would just burn dispatch
            // attempts against a machine that needs a human.
            Self::InsufficientDiskSpace { .. } => ExitCode::from(8),
        }
    }
}
