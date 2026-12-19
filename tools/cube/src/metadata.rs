use std::path::PathBuf;

use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RepoRecord {
    pub repo: String,
    pub origin: String,
    pub main_branch: String,
    pub workspace_root: PathBuf,
    pub workspace_prefix: String,
    pub source: Option<PathBuf>,
    /// Resolver-supplied clone command (with `{name}` already substituted),
    /// used in place of `jj git clone` when materializing this repo's source.
    /// `None` means cube clones the origin with plain `jj git clone`.
    pub clone_command: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceState {
    Free,
    Leased,
}

impl WorkspaceState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Free => "free",
            Self::Leased => "leased",
        }
    }
}

impl std::str::FromStr for WorkspaceState {
    type Err = ();

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "free" => Ok(Self::Free),
            "leased" => Ok(Self::Leased),
            _ => Err(()),
        }
    }
}

/// Cached on-disk health of a free workspace. Written by the lease handler
/// when it health-checks candidates, and persisted so `cube workspace list`
/// can surface it without running `jj status` on every workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceHealth {
    /// Working copy is clean and no bookmarks are in conflict.
    Clean,
    /// Working copy has uncommitted changes from a prior worker session.
    Dirty,
    /// One or more bookmarks are in a conflicted state; working copy itself is empty.
    Conflicted,
    /// Reclaimed from an expired lease whose prior holder's `@` still had
    /// committed-but-unpushed work off the repo's main branch (the
    /// dirty-reclaim guard in `reset_workspace_guarded` tripped). Unlike
    /// `Dirty`/`Conflicted`, this state is durable: it is never selected by
    /// the lease health-check candidate discovery and never auto-recovered by
    /// health reconciliation.
    ///
    /// It is not, however, permanent. A quarantine that were never lifted
    /// would remove the workspace from the pool forever, which is how cube
    /// accumulated a large majority of permanently ineligible workspaces. It
    /// is cleared by any of:
    ///
    /// - an explicit `cube workspace force-release`, the operator escape
    ///   hatch, which clears it without inspecting the working copy;
    /// - the aged-unhealthy pool GC, once older than the configured
    ///   `unhealthy_gc` age;
    /// - a lease call that would otherwise mint a new workspace.
    ///
    /// The last two are *verified*: they re-run the guard's own probe and
    /// clear the marker only when `@` holds nothing that resetting would leave
    /// behind — it is empty, or a remote already has it. A workspace whose `@`
    /// still holds an unpushed working copy stays quarantined.
    Quarantined,
}

impl WorkspaceHealth {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Clean => "clean",
            Self::Dirty => "dirty",
            Self::Conflicted => "conflicted",
            Self::Quarantined => "quarantined",
        }
    }
}

impl std::str::FromStr for WorkspaceHealth {
    type Err = ();

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "clean" => Ok(Self::Clean),
            "dirty" => Ok(Self::Dirty),
            "conflicted" => Ok(Self::Conflicted),
            "quarantined" => Ok(Self::Quarantined),
            _ => Err(()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorkspaceRecord {
    pub repo: String,
    pub workspace_id: String,
    pub workspace_path: PathBuf,
    pub state: WorkspaceState,
    pub lease_id: Option<String>,
    pub holder: Option<String>,
    pub task: Option<String>,
    pub leased_at_epoch_s: Option<i64>,
    pub lease_expires_at_epoch_s: Option<i64>,
    pub head_commit: Option<String>,
    pub last_release_reason: Option<String>,
    /// Last-known health status, written by the lease health-check phase.
    /// `None` means health has not been checked since the row was created or
    /// last released.
    pub health_status: Option<WorkspaceHealth>,
    /// Unix timestamp (seconds) when this workspace first entered an unhealthy
    /// state (`dirty` or `conflicted`). Cleared when the workspace is claimed
    /// or released clean. A dirty→conflicted (or vice-versa) transition while
    /// continuously unhealthy does NOT reset this clock.
    pub unhealthy_since_epoch_s: Option<i64>,
    /// The `holder` this workspace had when its last lease ended, snapshotted
    /// on the release / quarantine / TTL-expiry paths just before `holder` is
    /// nulled.
    ///
    /// `holder` and `task` describe the *current* lease and must be cleared
    /// when there is none — otherwise `cube workspace list` would show a free
    /// workspace as held. But retention GC runs long after the release, and by
    /// then the live columns are always `NULL`, so the salvage manifest's
    /// "whose work is this?" fields (and the `prior_holder` / `prior_task`
    /// audit fields on the same path) were reliably empty in practice. These
    /// two columns keep the breadcrumb without lying about the lease state.
    pub last_holder: Option<String>,
    /// The `task` this workspace had when its last lease ended. See
    /// [`WorkspaceRecord::last_holder`].
    pub last_task: Option<String>,
    /// Unix timestamp (seconds) of the last time a lease started or ended on
    /// this workspace — stamped on mint, claim, release, force-release and
    /// TTL expiry. Unlike [`WorkspaceRecord::leased_at_epoch_s`] (which is
    /// nulled on release, because it describes the *current* lease) this one
    /// survives, which is what lets pool GC ask "how long has this been sitting
    /// idle?" of a free workspace.
    ///
    /// `None` means cube has never leased it since discovering the directory —
    /// a row adopted from disk by `sync_workspaces` and never used. Reclamation
    /// treats that as maximally idle: it is the strongest possible evidence
    /// that nobody wants the workspace, and the reuse probe still gates
    /// anything destructive.
    pub last_activity_at_epoch_s: Option<i64>,
    /// Stamp of the latest claim on this workspace. Every claim draws a new
    /// value from a per-repo counter that outlives workspace rows, so a stamp
    /// is never issued twice in a repo, even to a workspace id re-minted after
    /// its row was deleted. The stamp is never changed or cleared on release.
    /// A caller that recorded the generation of its own lease can later prove
    /// no other lease was claimed since: the workspace is free and the
    /// generation is unchanged. A deleted-and-rediscovered row restarts at
    /// zero, which never matches a recorded non-zero generation.
    pub lease_generation: i64,
    /// Consecutive lease-time health probe failures (timeouts or errors)
    /// recorded on this free workspace. Cleared on claim, release, health
    /// classification/promotion, or background reconciliation.
    pub probe_failures: u32,
    /// Unix timestamp (seconds) until which lease health scans skip this
    /// workspace because recent probes timed out or errored. Cleared alongside
    /// [`Self::probe_failures`].
    pub probe_backoff_until_epoch_s: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceCandidate {
    pub workspace_id: String,
    pub workspace_path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ChangeRecord {
    pub change_id: String,
    pub repo: String,
    pub workspace_path: PathBuf,
    pub parent_change_id: Option<String>,
    pub title: String,
    pub jj_change_id: String,
    pub head_commit: String,
    pub created_at_epoch_s: i64,
}
