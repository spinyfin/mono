use clap::{Args, Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(name = "cube")]
#[command(about = "Manage reusable agent workspaces and stacked changes")]
pub struct Cli {
    #[arg(long, global = true)]
    pub json: bool,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Internal worker; stdin carries the already-acquired sweep lock.
    #[command(hide = true)]
    ReleaseBookmarkGc {
        repo: String,
        #[arg(long)]
        database: Option<std::path::PathBuf>,
    },
    /// Internal process entry point for periodic cleanup outside lease dispatch.
    #[command(hide = true)]
    PeriodicCleanup {
        #[arg(long)]
        database: Option<std::path::PathBuf>,
    },
    /// Internal process entry point for background op-log catch-up of idle free workspaces.
    #[command(hide = true)]
    PeriodicCatchup {
        #[arg(long)]
        database: Option<std::path::PathBuf>,
    },
    Repo {
        #[command(subcommand)]
        command: RepoCommand,
    },
    Workspace {
        #[command(subcommand)]
        command: WorkspaceCommand,
    },
    Change {
        #[command(subcommand)]
        command: ChangeCommand,
    },
    Stack {
        #[command(subcommand)]
        command: StackCommand,
    },
    Pr {
        #[command(subcommand)]
        command: PrCommand,
    },
    Graph(GraphArgs),
    Doctor(DoctorArgs),
}

#[derive(Debug, Subcommand)]
pub enum RepoCommand {
    /// Resolve or materialize a repo pool from a name or origin URL.
    ///
    /// Pass a bare `<reponame>` to resolve it through the chain:
    /// registered slug → configured `repo-resolvers` → GitHub
    /// `<org>/<name>` fallback. Or pass `--origin <git-url>` to skip
    /// resolution and use the URL directly.
    Ensure {
        /// Repo name to resolve via the resolver chain.
        #[arg(conflicts_with = "origin", required_unless_present = "origin")]
        reponame: Option<String>,
        /// Origin URL for the repo (bypasses name resolution).
        #[arg(long, conflicts_with = "reponame")]
        origin: Option<String>,
    },
    /// Replace a damaged shared store, keeping a backup and repo configuration.
    ///
    /// Release all workspaces and stop processes using the store first.
    /// All cube jj operations on the host are blocked until recovery finishes.
    /// Dirty or quarantined workspaces require explicit discard authorization.
    /// Purges old workspaces; never deletes the old source store.
    Reclone {
        repo: String,
        /// Delete dirty or quarantined free workspaces, losing unsaved files.
        #[arg(long)]
        discard_dirty: bool,
    },
    /// List known repo pools.
    List,
    /// Show repo pool configuration.
    Info {
        /// Stable repo identifier such as `mono`.
        repo: String,
    },
    /// Remove a repo pool and all its workspaces and changes.
    ///
    /// Deletes the repo row and cascades to workspace, workspace_setup, and
    /// change records. By default the on-disk workspace directories are left
    /// intact; pass `--purge-workspaces` to delete them too.
    /// When the source store is missing, expired leases are swept first;
    /// unexpired leases still require `--force`.
    Remove {
        /// Stable repo identifier such as `mono`.
        repo: String,
        /// Remove even if one or more workspaces in the pool are currently leased.
        #[arg(long)]
        force: bool,
        /// Also delete on-disk workspace directories under the pool's workspace_root.
        #[arg(long)]
        purge_workspaces: bool,
    },
    /// Record the oldest jj release that shares a repo's store.
    ///
    /// Store upkeep refuses to collect with a `jj` newer than this, because a
    /// newer jj omits legacy predecessor commits from its index, prunes them,
    /// and leaves older clients unable to rebuild the store. The default is
    /// 0.26. Run this once, after every client sharing the store (workers,
    /// the engine, human shells) has been upgraded. The declaration is kept
    /// with the repo, so it applies to every collector however it is started.
    DeclareOldestJj {
        /// Stable repo identifier such as `mono`.
        repo: String,
        /// Oldest jj release still in use, as `major.minor` (for example `0.32`).
        version: String,
    },
    /// Bound the shared jj store's operation log: abandon operations older
    /// than the keep window and collect what no operation references.
    ///
    /// Every workspace of a repo shares one jj store, and every operation
    /// any of them records writes a view listing every bookmark in it, so
    /// an untended op log grows without bound. This runs `jj op abandon`
    /// for operations that ended before the keep window, then `jj util gc`.
    /// The collection is immediate (`--expire now`, keeping Git's two-week
    /// object grace period) once the store has had an instant with no `jj`
    /// process at work on it — every command that loaded the store before the
    /// abandon has then finished — and otherwise falls back to jj's two-week
    /// threshold. It also drops `refs/heads/pr/<n>` git refs whose `pr/<n>`
    /// bookmark is gone. The periodic pool GC pass starts this in the
    /// background once a day per repo, and again within the hour when the
    /// store was busy; one run per repo at a time.
    ///
    /// Before starting, upkeep checks whether any `jj` process is operating on
    /// this store and skips (retrying within the hour) when busy.
    /// `CUBE_STORE_GC=0` turns off automatic store upkeep (detached daily
    /// children and the hourly retry/trigger); this verb is unchanged.
    /// `CUBE_STORE_GC_PER_STORE_QUIET=0` restores the host-wide `ps` probe.
    Gc {
        /// Stable repo identifier such as `mono`.
        repo: String,
        /// Keep operations from the last this many hours (default 72).
        #[arg(long)]
        keep_hours: Option<u64>,
        /// Report what would be abandoned and removed without doing it.
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum WorkspaceCommand {
    /// Lease a reusable workspace for one task.
    Lease {
        /// Repo identifier to lease from.
        repo: String,
        /// Short task summary recorded with the lease.
        #[arg(long)]
        task: String,
        /// Preferred workspace id to lease (best-effort). If the named
        /// workspace is free it will be leased; otherwise lease falls
        /// back to the first free workspace in the repo, or provisions
        /// a new one if none is free.
        #[arg(long)]
        prefer: Option<String>,
        /// Reclaim the `--prefer` workspace *with its dirty working copy
        /// intact*, for recovery of stranded in-flight work. The normal
        /// lease path skips a dirty workspace and provisions a fresh one;
        /// with this flag cube claims the named workspace as-is and
        /// suppresses the `jj git fetch && jj new main@origin` reset so the
        /// uncommitted tree is handed to the new lease-holder. Requires
        /// `--prefer`. Unlike the best-effort `--prefer`, this never
        /// falls back: if the named workspace is missing, leased, or has
        /// no repo, the lease fails loudly rather than routing the
        /// recovering worker away from the only copy of the work.
        ///
        /// A successful `--allow-dirty` lease does NOT by itself mean
        /// anything was recovered — a workspace that had already been reset
        /// is handed over just as happily. The lease payload therefore
        /// reports `health_check[0].dirty_verified`: `true` when the
        /// working copy still held work that exists on no remote, `false`
        /// when there was nothing to recover and the caller must fall back
        /// to its own recovery artifact.
        #[arg(long, requires = "prefer")]
        allow_dirty: bool,
        /// Workspace ids to skip even if they are otherwise free and healthy.
        /// May be repeated: `--exclude mono-agent-037 --exclude mono-agent-012`.
        /// Used by the engine to avoid re-offering a workspace that was just
        /// refused (e.g. occupancy-guard rejection) so a single stuck workspace
        /// cannot livelock a dispatch loop.
        #[arg(long = "exclude", action = clap::ArgAction::Append)]
        exclude: Vec<String>,
        /// On a post-lease setup-step failure, release the lease before
        /// returning the error instead of retaining the workspace for
        /// `cube workspace setup` repair. The Boss engine passes this so an
        /// ambiguous "lease granted, then a setup step exited non-zero"
        /// (e.g. a missing non-git secrets file on a remote host) surfaces
        /// as a clean lease failure with NOTHING left leased — never a
        /// stranded workspace the caller can't release because it never
        /// learned the lease id. Interactive callers omit it and keep the
        /// retain-for-repair default.
        #[arg(long)]
        release_on_setup_failure: bool,
    },
    /// Release a workspace lease.
    ///
    /// Pass either a workspace id positionally (e.g.
    /// `cube workspace release mono-agent-004`) or the lease uuid
    /// via `--lease`. Use `--repo` to disambiguate when the same
    /// workspace id exists under multiple repos.
    Release {
        /// Workspace id to release (e.g. `mono-agent-004`).
        #[arg(conflicts_with = "lease", required_unless_present = "lease")]
        workspace: Option<String>,
        /// Lease id returned by `workspace lease`.
        #[arg(long, conflicts_with = "workspace")]
        lease: Option<String>,
        /// Optional repo filter; only used with the workspace-id form.
        #[arg(long, requires = "workspace")]
        repo: Option<String>,
        /// Annotate the release with a reason (e.g. `crash`, `oom`).
        /// Recorded in the workspaces row's `last_release_reason`.
        #[arg(long)]
        reason: Option<String>,
        /// Skip the `jj git fetch && jj new main@origin` reset on release
        /// unconditionally. The slot is freed in cube's registry but the
        /// workspace's working copy is left as-is for forensics. Pair with
        /// `--reason crash` for crash recovery.
        ///
        /// Note that release is *already* non-destructive when the working
        /// copy holds unpushed work — see `--force-reset`. This flag only
        /// adds "keep the tree even when it is provably safe to reset it".
        #[arg(long)]
        keep_dirty: bool,
        /// Run the destructive reset even when the release-time reuse guard
        /// says `@` holds non-empty work that exists on no remote.
        ///
        /// Release preserves such a working copy by default: a crashed
        /// worker's uncommitted work is only in that tree, and every caller
        /// having to remember `--keep-dirty` is the bug that lost it. Pass
        /// this when you know the tree is disposable (e.g. reclaiming a
        /// workspace full of build junk) and want a pristine checkout back
        /// in the pool immediately.
        #[arg(long, conflicts_with = "keep_dirty")]
        force_reset: bool,
    },
    /// Refresh a lease's expiry so it isn't reclaimed by the TTL sweep.
    ///
    /// Boss-engine pings this on a timer to keep its leases alive.
    Heartbeat {
        /// Lease id to refresh.
        #[arg(long)]
        lease: String,
        /// Override the new TTL in seconds. Defaults to the standard
        /// 24h window from now.
        #[arg(long)]
        ttl_seconds: Option<u64>,
    },
    /// Force-release a lease, or clear a quarantined workspace, without
    /// running the workspace reset.
    ///
    /// Bypasses ownership / holder checks. Intended for orphan
    /// reclamation after a holder process has crashed; pair with
    /// `cube workspace list --holder <pattern>` to find candidates.
    ///
    /// Also the salvage path for a `free-quarantined` workspace (see
    /// `cube workspace list --state free-quarantined`): the dirty-reclaim
    /// guard already released the lease, so there is no active lease to
    /// target, but the workspace id form still resolves it and clears the
    /// quarantine so it re-enters the pool. Inspect the workspace's `@`
    /// first — the guard tripped because a prior expired-lease holder's
    /// committed-but-unpushed work is still sitting there — before clearing.
    ForceRelease {
        /// Workspace id to release.
        #[arg(conflicts_with = "lease", required_unless_present = "lease")]
        workspace: Option<String>,
        /// Lease id to release.
        #[arg(long, conflicts_with = "workspace")]
        lease: Option<String>,
        /// Optional repo filter; only used with the workspace-id form.
        #[arg(long, requires = "workspace")]
        repo: Option<String>,
        /// Annotate the release with a reason (defaults to `force-released`;
        /// ignored when clearing a quarantine, which always records
        /// `quarantine-cleared`).
        #[arg(long)]
        reason: Option<String>,
    },
    /// Inspect workspace lease state.
    Status {
        /// Absolute workspace path.
        #[arg(long)]
        workspace: String,
    },
    /// Run workspace setup steps when configured.
    Setup {
        /// Absolute workspace path.
        #[arg(long)]
        workspace: String,
    },
    /// List workspaces in the registry.
    ///
    /// See also `cube workspace lease`, `release`, `force-release`,
    /// `heartbeat`, `status`, `setup`, `remove`.
    List {
        /// Filter by repo id.
        #[arg(long)]
        repo: Option<String>,
        /// Filter by state (`free`, `free-dirty`, `free-conflicted`,
        /// `free-quarantined`, or `leased`). `free-quarantined` marks a
        /// workspace the dirty-reclaim guard refused to destructively
        /// reset; it stays excluded from leasing until an operator runs
        /// `cube workspace force-release` on it.
        #[arg(long)]
        state: Option<String>,
        /// Filter by holder. SQLite GLOB pattern — `*` matches anything,
        /// e.g. `--holder boss/*`.
        #[arg(long)]
        holder: Option<String>,
    },
    /// List salvaged work from workspaces reclaimed after their retention
    /// window expired.
    ///
    /// A workspace withheld from the pool because it held unpushed work is
    /// retained for a bounded time (`[unhealthy-gc] max-age-hours`, 24h by
    /// default). When that window expires cube captures the work as a durable
    /// salvage record — a manifest plus one git-format patch per commit —
    /// before resetting the workspace. This lists those records, newest first.
    Salvage {
        /// Filter by repo id.
        #[arg(long)]
        repo: Option<String>,
        /// Filter by the workspace the work was salvaged from.
        #[arg(long)]
        workspace: Option<String>,
    },
    /// Forget consumed boss/exec_* bookmarks from workspace pools, recycle
    /// long-unhealthy workspaces, and clean workspaces under disk pressure.
    ///
    /// A bookmark is "consumed" when its tip is reachable from `main`
    /// (i.e. its PR has merged). Without `--workspace`, iterates every
    /// workspace in the pool; leased workspaces are skipped.
    ///
    /// Also runs the repo-declared workspace cleanup (the `cleanup:` command
    /// in a repo's `.cube/setup.yaml`) when free space on a workspace's volume
    /// is below the low-water mark (`[pool] min-free-bytes` /
    /// `min-free-percent`): it cleans free workspaces least recently used
    /// first, one at a time, until free space clears the high-water mark
    /// (the floor plus `[pool] cleanup-headroom-bytes`). Nothing is cleaned
    /// above the low-water mark. With `--dry-run` it lists the workspaces it
    /// would clean, in order, and changes nothing.
    Gc {
        /// Only process this workspace id.
        #[arg(long)]
        workspace: Option<String>,
        /// List what would be forgotten and cleaned without doing it.
        #[arg(long)]
        dry_run: bool,
        /// Lift the `failed` cleanup mark from workspaces (all, or just
        /// `--workspace`) before the cleanup pass, returning them to the pool.
        /// Use it for a workspace whose cleanup keeps failing and should go
        /// back to the pool as it is. Ignored with `--dry-run`.
        #[arg(long)]
        clear_failed_cleanup: bool,
    },
    /// Position the working copy on the head of a PR branch.
    ///
    /// Fetches from the GitHub remote, resolves the given bookmark or PR
    /// head, and creates a fresh editable child commit atop the resolved
    /// tip (`jj new <branch>@<remote>`). Idempotent: if `@` already
    /// has the resolved tip as a direct parent, the `jj new` step is
    /// skipped. Fails with a clear error if the bookmark does not exist
    /// on the remote.
    ///
    /// Exactly one of `--bookmark` or `--pr` must be supplied. `--workspace`
    /// is optional; when omitted the command operates on the current directory.
    ///
    /// Run from inside the leased cube workspace directory (or pass `--workspace`).
    Goto {
        /// Absolute workspace path. If omitted, uses the current directory.
        #[arg(long)]
        workspace: Option<String>,
        /// Branch bookmark to position on (e.g. `boss/exec_18b7d99_2af`).
        /// A trailing `@<remote>` suffix is accepted and stripped.
        /// Mutually exclusive with `--pr` and `--revision`.
        #[arg(long, conflicts_with_all = ["pr", "revision"])]
        bookmark: Option<String>,
        /// Position on the head of PR N. Resolves the head branch from
        /// GitHub (`gh pr view`). Mutually exclusive with `--bookmark` and
        /// `--revision`. Refuses a MERGED or CLOSED PR — use `--revision`
        /// with the merge commit SHA to position on landed history instead.
        #[arg(long, conflicts_with_all = ["bookmark", "revision"])]
        pr: Option<u64>,
        /// Position on an arbitrary commit SHA (e.g. a merge commit), rather
        /// than a PR branch head. Skips PR-state resolution entirely, so it
        /// works on a MERGED PR's merge commit. Mutually exclusive with
        /// `--bookmark` and `--pr`.
        #[arg(long, conflicts_with_all = ["bookmark", "pr"])]
        revision: Option<String>,
    },
    /// Fetch the PR's actual GitHub base (or an explicit base before PR creation)
    /// and rebase preserved work locally.
    /// Never publishes, collapses commits, or repositions the working copy.
    LocalRebase {
        /// PR whose current base branch is fetched from GitHub.
        #[arg(long, required_unless_present = "base", conflicts_with = "base")]
        pr: Option<u64>,
        /// Intended PR base branch, for a branch that has no PR yet.
        #[arg(long, required_unless_present = "pr", conflicts_with = "pr")]
        base: Option<String>,
    },
    /// Rebase the current workspace's boss branch onto the repo's integration branch.
    ///
    /// Fetches the latest integration branch (e.g. `main`, `master`, `trunk`)
    /// and boss branches from the GitHub remote, resolves this workspace's
    /// `boss/exec_*` branch, rebases it onto the configured integration branch
    /// using `--ignore-immutable` to handle jj's immutable-heads constraint,
    /// and — on a clean rebase — advances and pushes the boss bookmark so the
    /// PR is updated in one verb (nothing left manual).
    ///
    /// Branch resolution when no explicit override is given: the nearest
    /// `boss/exec_*` bookmark in `@`'s 5-ancestor window. When the workspace
    /// is pre-positioned via `cube workspace goto` (the engine's normal path),
    /// this window always contains the right bookmark. For repositioned or
    /// manually managed workspaces, use `--bookmark` or `--pr` to override.
    ///
    /// Self-heals a mispositioned `@`: when `@` is not in the ancestry of the
    /// resolved boss branch, the command repositions the workspace onto the
    /// boss head before rebasing.
    ///
    /// The target branch is read from the repo pool configuration
    /// (`main_branch` field) — not hardcoded. Repos that use `master`,
    /// `trunk`, or any other name are handled automatically.
    ///
    /// Leaves any resulting conflicts materialized in the working copy for the
    /// agent to resolve. Exit signal:
    ///   - `REBASED_CLEAN`: rebase succeeded with no conflicts (and the boss
    ///     bookmark was advanced + pushed unless `--no-push`).
    ///   - `REBASED_WITH_CONFLICTS`: conflicts in working copy — resolve them,
    ///     then publish with `cube workspace push --bookmark <bookmark>` (or `--pr <n>`).
    ///
    /// Run from inside the leased cube workspace directory.
    Rebase {
        /// Explicitly name the `boss/exec_*` bookmark to rebase (e.g.
        /// `boss/exec_18b7d99385981508_2af`). Overrides auto-discovery. A
        /// trailing `@<remote>` suffix is accepted and stripped. Mutually
        /// exclusive with `--pr`.
        #[arg(long, conflicts_with = "pr")]
        bookmark: Option<String>,
        /// Rebase the branch backing PR N. Resolves N's head branch from
        /// GitHub (`gh pr view`). Mutually exclusive with `--bookmark`.
        #[arg(long, conflicts_with = "bookmark")]
        pr: Option<u64>,
        /// Rebase only; do not advance/push the boss bookmark afterward. Use
        /// when you intend to push manually.
        #[arg(long)]
        no_push: bool,
    },
    /// Advance this workspace's `boss/exec_*` branch bookmark to `@` and
    /// push it to GitHub.
    ///
    /// This is the "land the now-resolved working copy" tail of `cube
    /// workspace rebase`, callable on its own without re-running the
    /// rebase. Use it after `cube workspace rebase` reports
    /// `REBASED_WITH_CONFLICTS` and the conflicts are then resolved by
    /// editing the conflicted files directly (e.g. an engine-side
    /// deterministic resolver regenerating a lockfile) rather than by a
    /// fresh rebase.
    ///
    /// Refuses if `@` still has unresolved jj conflicts — resolve them
    /// first (`jj resolve --list`, `jj st`). Advances the branch bookmark
    /// to `@` with `--allow-backwards` (a prior rebase already
    /// legitimately moved it, so this is expected, not a footgun) and
    /// pushes with `jj git push`, which uses jj's own tracked
    /// remote-bookmark state as its compare-and-swap token — no
    /// destructive `--force` needed as long as nothing else has pushed to
    /// the branch since the workspace's last fetch. Runs the same
    /// checkleft push gate as `cube pr push` before landing the diff. In a
    /// Bazel repository, then builds every Rust target, including manual
    /// targets, while skipping platform-incompatible targets. A failed
    /// query or build prevents the push.
    ///
    /// Branch resolution matches `cube workspace rebase`: explicit
    /// `--bookmark`, explicit `--pr` (resolves the head branch from
    /// GitHub), or the nearest `boss/exec_*` bookmark in `@`'s
    /// 5-ancestor window.
    ///
    /// Run from inside the leased cube workspace directory.
    Push {
        /// Explicitly name the `boss/exec_*` bookmark to push. A trailing
        /// `@<remote>` suffix is accepted and stripped. Mutually
        /// exclusive with `--pr`.
        #[arg(long, conflicts_with = "pr")]
        bookmark: Option<String>,
        /// Push the branch backing PR N. Resolves N's head branch from
        /// GitHub (`gh pr view`). Mutually exclusive with `--bookmark`.
        #[arg(long, conflicts_with = "bookmark")]
        pr: Option<u64>,
    },
    /// Reconcile cached workspace health in the DB with actual on-disk state.
    ///
    /// Re-runs `jj status` on every free workspace that the DB currently
    /// shows as `dirty` or `conflicted`, then updates the DB to match.
    /// Workspaces that are genuinely clean on disk are promoted back to
    /// `free`; workspaces that are still dirty/conflicted keep their
    /// current health marker (refreshed so `unhealthy_since_epoch_s`
    /// stays accurate).
    ///
    /// Use this after a manual workspace reset, after crash recovery, or
    /// whenever `cube workspace list` shows a `free-dirty` entry that you
    /// believe has been cleaned up. Without this command the only
    /// other path that updates health is `cube workspace lease`.
    ///
    /// Exit code 0 always (reconcile errors are printed to stderr and
    /// the rest of the pool is still processed).
    Reconcile {
        /// Only reconcile workspaces in this repo.
        #[arg(long)]
        repo: Option<String>,
        /// Only reconcile this specific workspace id.
        #[arg(long)]
        workspace: Option<String>,
        /// Show what would be updated without making any changes.
        #[arg(long)]
        dry_run: bool,
    },
    /// Remove a workspace row from the registry.
    ///
    /// Deletes the `workspaces` row (and cascades `workspace_setup`)
    /// for the given workspace id. By default the on-disk workspace
    /// directory is left untouched — it may already be gone, or the
    /// operator may want to inspect it. Use this to clean up dangling
    /// registry rows after a workspace directory has been wiped
    /// manually.
    ///
    /// Pass `--expunge` to also `rm -rf` the workspace directory after
    /// the row is deleted. Without `--expunge`, the next lease against
    /// the same repo will rediscover the directory via
    /// `discover_workspaces` + `sync_workspaces` and resurrect the row
    /// as `state=Free`. The `--expunge` form makes the removal durable.
    ///
    /// Refuses leased rows unless `--force`. The safer surgical default
    /// is to `cube workspace force-release` first, then `remove`.
    Remove {
        /// Workspace id to remove (e.g. `mono-agent-004`).
        workspace: String,
        /// Optional repo filter; required only when the workspace id
        /// matches multiple repos.
        #[arg(long)]
        repo: Option<String>,
        /// Remove even if the row is currently leased.
        #[arg(long)]
        force: bool,
        /// Also delete the on-disk workspace directory after the row
        /// is removed. Without this flag the next lease will
        /// rediscover the directory and resurrect the row.
        #[arg(long)]
        expunge: bool,
    },
    /// Remove bazel output-base directories that no longer belong to any
    /// registered workspace.
    ///
    /// Every cube workspace gets its own bazel output base, keyed by a hash
    /// of its path, under `<output_user_root>/_bazel_<user>/`. Destroying a
    /// workspace normally cleans up its own output base as part of teardown
    /// (`cube workspace remove --expunge`, and the automatic pool trim); this
    /// command instead sweeps the *whole* shared root for bases with no
    /// corresponding registered workspace — the backlog from before that
    /// cleanup existed, or from a crash, kill, or interrupted teardown since.
    ///
    /// Discovers the shared root by probing a real `bazel info output_base`
    /// in a configured repo's canonical source checkout, so it works
    /// wherever `output_user_root` is actually configured on this host
    /// rather than assuming a hardcoded default. Never removes a base whose
    /// hash matches a currently-registered workspace — membership is
    /// re-checked immediately before each individual removal, not just once
    /// up front, so a workspace minted while the sweep is running is safe.
    ///
    /// Each base can take 20-30s to remove (bazel marks its output trees
    /// read-only, so every directory has to be made writable before it can
    /// be unlinked) — a sweep over many orphans is not fast. Failures are
    /// always reported, never silently skipped.
    ReclaimBazelBases {
        /// List what would be removed without removing anything.
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum ChangeCommand {
    /// Create a new change node.
    Create(ChangeCreateArgs),
    /// Move the working copy to a change.
    Checkout {
        /// Local cube change id.
        #[arg(long)]
        change: String,
    },
    /// Show local change metadata.
    Info {
        /// Local cube change id.
        #[arg(long)]
        change: String,
    },
}

#[derive(Debug, Args)]
pub struct ChangeCreateArgs {
    /// Absolute workspace path.
    #[arg(long)]
    pub workspace: Option<String>,
    /// Optional parent change id.
    #[arg(long)]
    pub parent: Option<String>,
    /// Change title.
    #[arg(long)]
    pub title: String,
}

#[derive(Debug, Subcommand)]
pub enum StackCommand {
    /// Rebase a stack root or subtree.
    Rebase(StackRebaseArgs),
}

#[derive(Debug, Args)]
pub struct StackRebaseArgs {
    /// Root change id for a linear stack rebase.
    #[arg(long, conflicts_with = "subtree")]
    pub root: Option<String>,
    /// Root change id for a subtree rebase.
    #[arg(long, conflicts_with = "root")]
    pub subtree: Option<String>,
    /// Target change id or integration branch.
    #[arg(long)]
    pub onto: String,
}

#[derive(Debug, Subcommand)]
pub enum PrCommand {
    /// Open a new GitHub PR for the current jj bookmark.
    ///
    /// Resolves `owner/repo` from `jj git remote`, pushes the branch, and
    /// opens a PR. Prints the PR URL as the only stdout line. Uses
    /// `-R <owner/repo>` with `gh` so no `GIT_DIR` guess is needed.
    ///
    /// Safe to retry: if an open PR already exists for the branch (e.g. a
    /// prior invocation's push landed after your tool/shell killed it on a
    /// timeout), this returns that PR's URL with success semantics
    /// (`action: "already_exists"`) instead of erroring, and does NOT push
    /// again. If you have NEW commits to add to an already-open PR, use
    /// `cube pr update` instead — `create` never pushes onto an existing PR.
    Create(PrCreateArgs),
    /// Push new commits to the existing PR for the current jj bookmark.
    ///
    /// Resolves `owner/repo` from `jj git remote`, runs the pre-push checkleft
    /// gate, pushes the branch to its open PR's head, and prints the PR URL.
    /// Errors if no open PR exists for the branch — use `cube pr create` to
    /// open one (which is itself safe to retry without duplicating the PR).
    /// Never creates a PR.
    ///
    /// This is the whole publish step: do not run `checkleft run` first (the
    /// gate already does) and do not re-check the head with `gh pr view`
    /// afterwards. After pushing, cube waits a bounded time for GitHub to
    /// reflect the push, then reports GitHub's head SHA and the PR's
    /// mergeable state (`mergeable`, `merge_state`; `unknown` when GitHub has
    /// not settled by the bound — never a guess). `--json` prints them as
    /// fields. Set `CUBE_PR_CONFIRM=0` to skip that wait and the extra GitHub
    /// reads. `--body-file` sets the PR body in the same call;
    /// `--body-section`/`--section-file` replace one `## <heading>` section.
    Update(PrUpdateArgs),
    /// Deprecated alias for `cube pr create` / `cube pr update`.
    ///
    /// Creates a PR if none exists, otherwise reuses the existing one. This
    /// create-or-update behavior is being retired: use `cube pr create` to
    /// open a new PR and `cube pr update` to push commits to an existing one.
    /// Prints a deprecation pointer on stderr and will be removed in a future
    /// release.
    Ensure(PrCreateArgs),
    /// Advance an existing PR by pushing the current commit to its head branch.
    ///
    /// Advances the local and remote head branch to
    /// `@` (fast-forward only by default) and pushes to GitHub. Idempotent: a
    /// re-run with nothing new to land is a no-op. Refuses non-descendants,
    /// merged/closed PRs, and empty commits (unless already pushed).
    Push(PrPushArgs),
    /// Sync local change state to GitHub pull requests.
    Sync(PrSyncArgs),
    /// Merge one PR or a ready sub-stack.
    Merge(PrMergeArgs),
}

#[derive(Debug, Args)]
pub struct PrPushArgs {
    /// PR number to advance. If omitted, looked up on GitHub using the supplied
    /// branch or the nearest local branch bookmark in `@`'s ancestry.
    #[arg(long)]
    pub pr: Option<u64>,
    /// Head branch name to push. If omitted with --pr, uses GitHub's head.ref;
    /// otherwise uses the nearest local branch bookmark in `@`'s ancestry.
    #[arg(long)]
    pub branch: Option<String>,
    /// Force-push with lease semantics: verifies that GitHub's head has not
    /// advanced beyond the last-fetched state before force-pushing. Required
    /// for rewrite scenarios (amend, rebase). The default push is
    /// fast-forward only.
    #[arg(long)]
    pub force_with_lease: bool,
}

#[derive(Debug, Args)]
pub struct PrCreateArgs {
    /// Branch name to push and open a PR for.
    /// Defaults to the first bookmark on the current jj commit.
    #[arg(long)]
    pub branch: Option<String>,
    /// PR title (gh prompts interactively when omitted and stdin is a TTY).
    #[arg(long)]
    pub title: Option<String>,
    /// PR body text. WARNING: unsafe when the body contains backticks or $(...) because
    /// the shell evaluates them before cube sees the argument. Use --body-file instead.
    #[arg(long, conflicts_with = "body_file")]
    pub body: Option<String>,
    /// Path to a file containing the PR body. Preferred over --body: the file path is
    /// passed shell-safely, so backticks and $(...) in the body are never evaluated.
    #[arg(long, conflicts_with = "body")]
    pub body_file: Option<String>,
    /// Open the PR as a draft.
    #[arg(long)]
    pub draft: bool,
}

#[derive(Debug, Args)]
pub struct PrUpdateArgs {
    /// Explain an unavoidable history rewrite. For protected fix runs the
    /// exact reason must already appear in the PR body; ordinary fixes append.
    #[arg(long)]
    pub rewrite_reason: Option<String>,
    /// Branch name whose open PR to push commits to.
    /// Defaults to the first bookmark on the current jj commit.
    #[arg(long)]
    pub branch: Option<String>,
    /// Skip the check that the working copy (`@`) matches the branch head
    /// being pushed. Only for legitimate push-without-checkout flows — the
    /// default is to refuse, since a mismatch means any local build/test
    /// gate validated the wrong tree.
    #[arg(long)]
    pub allow_detached_push: bool,
    /// Also set the PR body from this file, in the same call as the push.
    /// Replaces the whole body; use `--body-section` to change one section.
    /// Pass `-` to read stdin.
    #[arg(long, conflicts_with_all = ["body_section", "section_file"])]
    pub body_file: Option<String>,
    /// Replace (or insert, when absent) the `## <HEADING>` section of the PR
    /// body with the contents of `--section-file`, leaving every other
    /// section untouched. Errors when the heading appears more than once.
    #[arg(long, requires = "section_file")]
    pub body_section: Option<String>,
    /// File holding the new content of the `--body-section` section (the
    /// text under the heading; a leading `## <heading>` line is accepted and
    /// ignored). Pass `-` to read stdin.
    #[arg(long, requires = "body_section")]
    pub section_file: Option<String>,
}

#[derive(Debug, Args)]
pub struct PrSyncArgs {
    /// Sync an entire stack from its root.
    #[arg(long, conflicts_with = "change")]
    pub root: Option<String>,
    /// Sync a single change.
    #[arg(long, conflicts_with = "root")]
    pub change: Option<String>,
}

#[derive(Debug, Args)]
pub struct PrMergeArgs {
    /// Merge a single change PR.
    #[arg(long, conflicts_with = "stack")]
    pub change: Option<String>,
    /// Merge a ready stack from its root.
    #[arg(long, conflicts_with = "change")]
    pub stack: Option<String>,
}

#[derive(Debug, Args)]
pub struct GraphArgs {
    /// Absolute workspace path to inspect.
    #[arg(long)]
    pub workspace: Option<String>,
}

#[derive(Debug, Args)]
pub struct DoctorArgs {
    /// Absolute workspace path to inspect.
    #[arg(long)]
    pub workspace: Option<String>,
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::{
        ChangeCommand, Cli, Command, PrCommand, PrCreateArgs, PrPushArgs, PrUpdateArgs, RepoCommand, WorkspaceCommand,
    };

    #[test]
    fn repo_ensure_matches_phase_a_shape() {
        let cli = Cli::parse_from(["cube", "repo", "ensure", "--origin", "git@github.com:spinyfin/mono.git"]);

        match cli.command {
            Command::Repo {
                command: RepoCommand::Ensure { reponame, origin },
            } => {
                assert!(reponame.is_none());
                assert_eq!(origin.as_deref(), Some("git@github.com:spinyfin/mono.git"));
            }
            _ => panic!("expected repo ensure command"),
        }
    }

    #[test]
    fn repo_ensure_accepts_positional_reponame() {
        let cli = Cli::parse_from(["cube", "repo", "ensure", "bduff"]);

        match cli.command {
            Command::Repo {
                command: RepoCommand::Ensure { reponame, origin },
            } => {
                assert_eq!(reponame.as_deref(), Some("bduff"));
                assert!(origin.is_none());
            }
            _ => panic!("expected repo ensure command"),
        }
    }

    #[test]
    fn repo_ensure_rejects_both_or_neither() {
        let both = Cli::try_parse_from(["cube", "repo", "ensure", "bduff", "--origin", "git@github.com:o/r.git"]);
        assert!(both.is_err());

        let neither = Cli::try_parse_from(["cube", "repo", "ensure"]);
        assert!(neither.is_err());
    }

    #[test]
    fn workspace_lease_matches_docs_shape() {
        let cli = Cli::parse_from(["cube", "workspace", "lease", "mono", "--task", "implement parser"]);

        match cli.command {
            Command::Workspace {
                command:
                    WorkspaceCommand::Lease {
                        repo,
                        task,
                        prefer,
                        allow_dirty,
                        ..
                    },
            } => {
                assert_eq!(repo, "mono");
                assert_eq!(task, "implement parser");
                assert!(prefer.is_none());
                assert!(!allow_dirty);
            }
            _ => panic!("expected workspace lease command"),
        }
    }

    #[test]
    fn workspace_lease_accepts_prefer_flag() {
        let cli = Cli::parse_from([
            "cube",
            "workspace",
            "lease",
            "mono",
            "--task",
            "resume parser work",
            "--prefer",
            "mono-agent-007",
        ]);

        match cli.command {
            Command::Workspace {
                command:
                    WorkspaceCommand::Lease {
                        repo,
                        task,
                        prefer,
                        allow_dirty,
                        ..
                    },
            } => {
                assert_eq!(repo, "mono");
                assert_eq!(task, "resume parser work");
                assert_eq!(prefer.as_deref(), Some("mono-agent-007"));
                assert!(!allow_dirty);
            }
            _ => panic!("expected workspace lease command"),
        }
    }

    #[test]
    fn workspace_lease_accepts_allow_dirty_with_prefer() {
        let cli = Cli::parse_from([
            "cube",
            "workspace",
            "lease",
            "mono",
            "--task",
            "recover stranded work",
            "--prefer",
            "mono-agent-007",
            "--allow-dirty",
        ]);

        match cli.command {
            Command::Workspace {
                command: WorkspaceCommand::Lease {
                    prefer, allow_dirty, ..
                },
            } => {
                assert_eq!(prefer.as_deref(), Some("mono-agent-007"));
                assert!(allow_dirty);
            }
            _ => panic!("expected workspace lease command"),
        }
    }

    #[test]
    fn workspace_lease_release_on_setup_failure_flag_defaults_off_and_parses() {
        // Default: retain-for-repair (interactive).
        let cli = Cli::parse_from(["cube", "workspace", "lease", "mono", "--task", "t"]);
        match cli.command {
            Command::Workspace {
                command:
                    WorkspaceCommand::Lease {
                        release_on_setup_failure,
                        ..
                    },
            } => assert!(!release_on_setup_failure, "flag must default off"),
            _ => panic!("expected workspace lease command"),
        }

        // Opt-in (the engine's fail-closed lease).
        let cli = Cli::parse_from([
            "cube",
            "workspace",
            "lease",
            "mono",
            "--task",
            "t",
            "--release-on-setup-failure",
        ]);
        match cli.command {
            Command::Workspace {
                command:
                    WorkspaceCommand::Lease {
                        release_on_setup_failure,
                        ..
                    },
            } => assert!(release_on_setup_failure, "flag must parse when passed"),
            _ => panic!("expected workspace lease command"),
        }
    }

    #[test]
    fn workspace_lease_allow_dirty_requires_prefer() {
        let result = Cli::try_parse_from([
            "cube",
            "workspace",
            "lease",
            "mono",
            "--task",
            "recover stranded work",
            "--allow-dirty",
        ]);
        assert!(result.is_err());
    }
    #[test]
    fn workspace_release_accepts_lease_or_workspace_id() {
        let by_lease = Cli::parse_from(["cube", "workspace", "release", "--lease", "abc-123"]);
        match by_lease.command {
            Command::Workspace {
                command: WorkspaceCommand::Release {
                    workspace, lease, repo, ..
                },
            } => {
                assert!(workspace.is_none());
                assert_eq!(lease.as_deref(), Some("abc-123"));
                assert!(repo.is_none());
            }
            _ => panic!("expected release command"),
        }

        let by_id = Cli::parse_from(["cube", "workspace", "release", "mono-agent-004"]);
        match by_id.command {
            Command::Workspace {
                command: WorkspaceCommand::Release {
                    workspace, lease, repo, ..
                },
            } => {
                assert_eq!(workspace.as_deref(), Some("mono-agent-004"));
                assert!(lease.is_none());
                assert!(repo.is_none());
            }
            _ => panic!("expected release command"),
        }

        let by_id_with_repo = Cli::parse_from(["cube", "workspace", "release", "mono-agent-004", "--repo", "mono"]);
        match by_id_with_repo.command {
            Command::Workspace {
                command: WorkspaceCommand::Release { workspace, repo, .. },
            } => {
                assert_eq!(workspace.as_deref(), Some("mono-agent-004"));
                assert_eq!(repo.as_deref(), Some("mono"));
            }
            _ => panic!("expected release command"),
        }
    }

    #[test]
    fn workspace_release_accepts_reason_and_keep_dirty() {
        let cli = Cli::parse_from([
            "cube",
            "workspace",
            "release",
            "--lease",
            "abc",
            "--reason",
            "crash",
            "--keep-dirty",
        ]);
        match cli.command {
            Command::Workspace {
                command: WorkspaceCommand::Release { reason, keep_dirty, .. },
            } => {
                assert_eq!(reason.as_deref(), Some("crash"));
                assert!(keep_dirty);
            }
            _ => panic!("expected release command"),
        }
    }

    #[test]
    fn workspace_heartbeat_parses() {
        let cli = Cli::parse_from([
            "cube",
            "workspace",
            "heartbeat",
            "--lease",
            "abc-123",
            "--ttl-seconds",
            "600",
        ]);
        match cli.command {
            Command::Workspace {
                command: WorkspaceCommand::Heartbeat { lease, ttl_seconds },
            } => {
                assert_eq!(lease, "abc-123");
                assert_eq!(ttl_seconds, Some(600));
            }
            _ => panic!("expected heartbeat command"),
        }
    }

    #[test]
    fn workspace_force_release_parses_both_forms() {
        let by_id = Cli::parse_from(["cube", "workspace", "force-release", "mono-agent-004"]);
        match by_id.command {
            Command::Workspace {
                command:
                    WorkspaceCommand::ForceRelease {
                        workspace,
                        lease,
                        reason,
                        ..
                    },
            } => {
                assert_eq!(workspace.as_deref(), Some("mono-agent-004"));
                assert!(lease.is_none());
                assert!(reason.is_none());
            }
            _ => panic!("expected force-release command"),
        }

        let by_lease = Cli::parse_from([
            "cube",
            "workspace",
            "force-release",
            "--lease",
            "abc",
            "--reason",
            "stuck",
        ]);
        match by_lease.command {
            Command::Workspace {
                command:
                    WorkspaceCommand::ForceRelease {
                        workspace,
                        lease,
                        reason,
                        ..
                    },
            } => {
                assert!(workspace.is_none());
                assert_eq!(lease.as_deref(), Some("abc"));
                assert_eq!(reason.as_deref(), Some("stuck"));
            }
            _ => panic!("expected force-release command"),
        }
    }

    #[test]
    fn workspace_release_rejects_both_or_neither() {
        // Both forms together
        let both = Cli::try_parse_from(["cube", "workspace", "release", "mono-agent-004", "--lease", "abc-123"]);
        assert!(both.is_err());

        // Neither
        let neither = Cli::try_parse_from(["cube", "workspace", "release"]);
        assert!(neither.is_err());

        // --repo without workspace id is also rejected (requires)
        let lonely_repo = Cli::try_parse_from(["cube", "workspace", "release", "--repo", "mono"]);
        assert!(lonely_repo.is_err());
    }

    #[test]
    fn workspace_list_accepts_filters() {
        let cli = Cli::parse_from([
            "cube",
            "workspace",
            "list",
            "--repo",
            "mono",
            "--state",
            "leased",
            "--holder",
            "boss/*",
        ]);

        match cli.command {
            Command::Workspace {
                command: WorkspaceCommand::List { repo, state, holder },
            } => {
                assert_eq!(repo.as_deref(), Some("mono"));
                assert_eq!(state.as_deref(), Some("leased"));
                assert_eq!(holder.as_deref(), Some("boss/*"));
            }
            _ => panic!("expected workspace list command"),
        }
    }

    #[test]
    fn workspace_list_with_no_flags_is_global() {
        let cli = Cli::parse_from(["cube", "workspace", "list"]);
        match cli.command {
            Command::Workspace {
                command: WorkspaceCommand::List { repo, state, holder },
            } => {
                assert!(repo.is_none());
                assert!(state.is_none());
                assert!(holder.is_none());
            }
            _ => panic!("expected workspace list command"),
        }
    }

    #[test]
    fn workspace_remove_parses_basic_form() {
        let cli = Cli::parse_from(["cube", "workspace", "remove", "mono-agent-004"]);
        match cli.command {
            Command::Workspace {
                command:
                    WorkspaceCommand::Remove {
                        workspace,
                        repo,
                        force,
                        expunge,
                    },
            } => {
                assert_eq!(workspace, "mono-agent-004");
                assert!(repo.is_none());
                assert!(!force);
                assert!(!expunge);
            }
            _ => panic!("expected workspace remove command"),
        }
    }

    #[test]
    fn workspace_remove_accepts_repo_and_force() {
        let cli = Cli::parse_from([
            "cube",
            "workspace",
            "remove",
            "mono-agent-004",
            "--repo",
            "mono",
            "--force",
        ]);
        match cli.command {
            Command::Workspace {
                command:
                    WorkspaceCommand::Remove {
                        workspace,
                        repo,
                        force,
                        expunge,
                    },
            } => {
                assert_eq!(workspace, "mono-agent-004");
                assert_eq!(repo.as_deref(), Some("mono"));
                assert!(force);
                assert!(!expunge);
            }
            _ => panic!("expected workspace remove command"),
        }
    }

    #[test]
    fn workspace_remove_accepts_expunge_flag() {
        let cli = Cli::parse_from(["cube", "workspace", "remove", "mono-agent-004", "--expunge"]);
        match cli.command {
            Command::Workspace {
                command:
                    WorkspaceCommand::Remove {
                        workspace,
                        force,
                        expunge,
                        ..
                    },
            } => {
                assert_eq!(workspace, "mono-agent-004");
                assert!(!force);
                assert!(expunge);
            }
            _ => panic!("expected workspace remove command"),
        }
    }

    #[test]
    fn workspace_remove_requires_workspace_id() {
        let result = Cli::try_parse_from(["cube", "workspace", "remove"]);
        assert!(result.is_err());
    }

    #[test]
    fn workspace_reclaim_bazel_bases_parses_default() {
        let cli = Cli::parse_from(["cube", "workspace", "reclaim-bazel-bases"]);
        match cli.command {
            Command::Workspace {
                command: WorkspaceCommand::ReclaimBazelBases { dry_run },
            } => assert!(!dry_run),
            _ => panic!("expected workspace reclaim-bazel-bases command"),
        }
    }

    #[test]
    fn workspace_reclaim_bazel_bases_accepts_dry_run() {
        let cli = Cli::parse_from(["cube", "workspace", "reclaim-bazel-bases", "--dry-run"]);
        match cli.command {
            Command::Workspace {
                command: WorkspaceCommand::ReclaimBazelBases { dry_run },
            } => assert!(dry_run),
            _ => panic!("expected workspace reclaim-bazel-bases command"),
        }
    }

    #[test]
    fn workspace_gc_parses_default() {
        let cli = Cli::parse_from(["cube", "workspace", "gc"]);
        match cli.command {
            Command::Workspace {
                command: WorkspaceCommand::Gc { workspace, dry_run, .. },
            } => {
                assert!(workspace.is_none());
                assert!(!dry_run);
            }
            _ => panic!("expected workspace gc command"),
        }
    }

    #[test]
    fn workspace_gc_parses_with_workspace_and_dry_run() {
        let cli = Cli::parse_from(["cube", "workspace", "gc", "--workspace", "mono-agent-001", "--dry-run"]);
        match cli.command {
            Command::Workspace {
                command: WorkspaceCommand::Gc { workspace, dry_run, .. },
            } => {
                assert_eq!(workspace.as_deref(), Some("mono-agent-001"));
                assert!(dry_run);
            }
            _ => panic!("expected workspace gc command"),
        }
    }

    #[test]
    fn workspace_reconcile_parses_default() {
        let cli = Cli::parse_from(["cube", "workspace", "reconcile"]);
        match cli.command {
            Command::Workspace {
                command:
                    WorkspaceCommand::Reconcile {
                        repo,
                        workspace,
                        dry_run,
                    },
            } => {
                assert!(repo.is_none());
                assert!(workspace.is_none());
                assert!(!dry_run);
            }
            _ => panic!("expected workspace reconcile command"),
        }
    }

    #[test]
    fn workspace_reconcile_parses_with_filters_and_dry_run() {
        let cli = Cli::parse_from([
            "cube",
            "workspace",
            "reconcile",
            "--repo",
            "mono",
            "--workspace",
            "mono-agent-008",
            "--dry-run",
        ]);
        match cli.command {
            Command::Workspace {
                command:
                    WorkspaceCommand::Reconcile {
                        repo,
                        workspace,
                        dry_run,
                    },
            } => {
                assert_eq!(repo.as_deref(), Some("mono"));
                assert_eq!(workspace.as_deref(), Some("mono-agent-008"));
                assert!(dry_run);
            }
            _ => panic!("expected workspace reconcile command"),
        }
    }

    #[test]
    fn workspace_local_rebase_requires_exactly_one_base_source() {
        for (flag, value) in [("--pr", "77"), ("--base", "parent-pr")] {
            let cli = Cli::try_parse_from(["cube", "workspace", "local-rebase", flag, value]).unwrap();
            let Command::Workspace {
                command: WorkspaceCommand::LocalRebase { pr, base },
            } = cli.command
            else {
                panic!("expected local-rebase");
            };
            assert_eq!(pr, (flag == "--pr").then_some(77));
            assert_eq!(base.as_deref(), (flag == "--base").then_some("parent-pr"));
        }
        assert!(Cli::try_parse_from(["cube", "workspace", "local-rebase"]).is_err());
        assert!(Cli::try_parse_from(["cube", "workspace", "local-rebase", "--pr", "77", "--base", "main"]).is_err());
    }

    #[test]
    fn workspace_goto_accepts_pr_flag() {
        let cli = Cli::parse_from(["cube", "workspace", "goto", "--pr", "1467"]);
        match cli.command {
            Command::Workspace {
                command:
                    WorkspaceCommand::Goto {
                        workspace,
                        bookmark,
                        pr,
                        revision,
                    },
            } => {
                assert!(workspace.is_none());
                assert!(bookmark.is_none());
                assert_eq!(pr, Some(1467));
                assert!(revision.is_none());
            }
            _ => panic!("expected workspace goto command"),
        }
    }

    #[test]
    fn workspace_goto_accepts_bookmark_flag() {
        let cli = Cli::parse_from(["cube", "workspace", "goto", "--bookmark", "boss/exec_abc_01"]);
        match cli.command {
            Command::Workspace {
                command:
                    WorkspaceCommand::Goto {
                        workspace,
                        bookmark,
                        pr,
                        revision,
                    },
            } => {
                assert!(workspace.is_none());
                assert_eq!(bookmark.as_deref(), Some("boss/exec_abc_01"));
                assert!(pr.is_none());
                assert!(revision.is_none());
            }
            _ => panic!("expected workspace goto command"),
        }
    }

    #[test]
    fn workspace_goto_accepts_workspace_flag() {
        let cli = Cli::parse_from([
            "cube",
            "workspace",
            "goto",
            "--workspace",
            "/ws/mono-agent-007",
            "--pr",
            "42",
        ]);
        match cli.command {
            Command::Workspace {
                command:
                    WorkspaceCommand::Goto {
                        workspace,
                        bookmark,
                        pr,
                        revision,
                    },
            } => {
                assert_eq!(workspace.as_deref(), Some("/ws/mono-agent-007"));
                assert!(bookmark.is_none());
                assert_eq!(pr, Some(42));
                assert!(revision.is_none());
            }
            _ => panic!("expected workspace goto command"),
        }
    }

    #[test]
    fn workspace_goto_rejects_both_bookmark_and_pr() {
        let result = Cli::try_parse_from(["cube", "workspace", "goto", "--bookmark", "boss/exec_abc", "--pr", "42"]);
        assert!(result.is_err(), "--bookmark and --pr must be mutually exclusive");
    }

    #[test]
    fn workspace_goto_accepts_revision_flag() {
        let cli = Cli::parse_from(["cube", "workspace", "goto", "--revision", "abc123def456"]);
        match cli.command {
            Command::Workspace {
                command:
                    WorkspaceCommand::Goto {
                        workspace,
                        bookmark,
                        pr,
                        revision,
                    },
            } => {
                assert!(workspace.is_none());
                assert!(bookmark.is_none());
                assert!(pr.is_none());
                assert_eq!(revision.as_deref(), Some("abc123def456"));
            }
            _ => panic!("expected workspace goto command"),
        }
    }

    #[test]
    fn workspace_goto_rejects_revision_with_pr() {
        let result = Cli::try_parse_from(["cube", "workspace", "goto", "--revision", "abc123", "--pr", "42"]);
        assert!(result.is_err(), "--revision and --pr must be mutually exclusive");
    }

    #[test]
    fn workspace_goto_rejects_revision_with_bookmark() {
        let result = Cli::try_parse_from([
            "cube",
            "workspace",
            "goto",
            "--revision",
            "abc123",
            "--bookmark",
            "boss/exec_abc",
        ]);
        assert!(result.is_err(), "--revision and --bookmark must be mutually exclusive");
    }

    #[test]
    fn change_create_accepts_workspace_or_parent() {
        let cli = Cli::parse_from([
            "cube",
            "change",
            "create",
            "--workspace",
            "/ws/mono-agent-007",
            "--title",
            "Add parser model",
        ]);

        match cli.command {
            Command::Change {
                command: ChangeCommand::Create(args),
            } => {
                assert_eq!(args.workspace.as_deref(), Some("/ws/mono-agent-007"));
                assert_eq!(args.parent, None);
                assert_eq!(args.title, "Add parser model");
            }
            _ => panic!("expected change create command"),
        }
    }

    #[test]
    fn pr_merge_requires_one_selector() {
        let cli = Cli::parse_from(["cube", "pr", "merge", "--change", "chg_a"]);

        match cli.command {
            Command::Pr {
                command: PrCommand::Merge(args),
            } => {
                assert_eq!(args.change.as_deref(), Some("chg_a"));
                assert_eq!(args.stack, None);
            }
            _ => panic!("expected pr merge command"),
        }
    }

    #[test]
    fn pr_create_accepts_all_flags() {
        let cli = Cli::parse_from([
            "cube",
            "pr",
            "create",
            "--branch",
            "boss/exec_abc123_01",
            "--title",
            "My PR",
            "--body",
            "A description",
            "--draft",
        ]);

        match cli.command {
            Command::Pr {
                command:
                    PrCommand::Create(PrCreateArgs {
                        branch,
                        title,
                        body,
                        body_file,
                        draft,
                    }),
            } => {
                assert_eq!(branch.as_deref(), Some("boss/exec_abc123_01"));
                assert_eq!(title.as_deref(), Some("My PR"));
                assert_eq!(body.as_deref(), Some("A description"));
                assert!(body_file.is_none());
                assert!(draft);
            }
            _ => panic!("expected pr create command"),
        }
    }

    #[test]
    fn pr_create_branch_is_optional() {
        let cli = Cli::parse_from(["cube", "pr", "create"]);

        match cli.command {
            Command::Pr {
                command:
                    PrCommand::Create(PrCreateArgs {
                        branch,
                        title,
                        body,
                        body_file,
                        draft,
                    }),
            } => {
                assert!(branch.is_none());
                assert!(title.is_none());
                assert!(body.is_none());
                assert!(body_file.is_none());
                assert!(!draft);
            }
            _ => panic!("expected pr create command"),
        }
    }

    #[test]
    fn pr_create_accepts_body_file_flag() {
        let cli = Cli::parse_from([
            "cube",
            "pr",
            "create",
            "--branch",
            "boss/exec_abc123_01",
            "--title",
            "My PR",
            "--body-file",
            "/tmp/pr-body.md",
        ]);

        match cli.command {
            Command::Pr {
                command:
                    PrCommand::Create(PrCreateArgs {
                        branch,
                        title,
                        body,
                        body_file,
                        draft,
                    }),
            } => {
                assert_eq!(branch.as_deref(), Some("boss/exec_abc123_01"));
                assert_eq!(title.as_deref(), Some("My PR"));
                assert!(body.is_none());
                assert_eq!(body_file.as_deref(), Some("/tmp/pr-body.md"));
                assert!(!draft);
            }
            _ => panic!("expected pr create command"),
        }
    }

    #[test]
    fn pr_update_accepts_branch() {
        let cli = Cli::parse_from(["cube", "pr", "update", "--branch", "boss/exec_abc123_01"]);

        match cli.command {
            Command::Pr {
                command:
                    PrCommand::Update(PrUpdateArgs {
                        branch,
                        allow_detached_push,
                        body_file,
                        body_section,
                        section_file,
                        ..
                    }),
            } => {
                assert_eq!(branch.as_deref(), Some("boss/exec_abc123_01"));
                assert!(!allow_detached_push);
                assert!(body_file.is_none() && body_section.is_none() && section_file.is_none());
            }
            _ => panic!("expected pr update command"),
        }
    }

    #[test]
    fn pr_update_branch_is_optional() {
        let cli = Cli::parse_from(["cube", "pr", "update"]);

        match cli.command {
            Command::Pr {
                command: PrCommand::Update(PrUpdateArgs { branch, .. }),
            } => {
                assert!(branch.is_none());
            }
            _ => panic!("expected pr update command"),
        }
    }

    #[test]
    fn pr_ensure_still_parses_as_deprecated_alias() {
        // `cube pr ensure` remains a transitional alias for one release.
        let cli = Cli::parse_from([
            "cube",
            "pr",
            "ensure",
            "--branch",
            "boss/exec_abc123_01",
            "--title",
            "My PR",
        ]);

        match cli.command {
            Command::Pr {
                command: PrCommand::Ensure(PrCreateArgs { branch, title, .. }),
            } => {
                assert_eq!(branch.as_deref(), Some("boss/exec_abc123_01"));
                assert_eq!(title.as_deref(), Some("My PR"));
            }
            _ => panic!("expected pr ensure command"),
        }
    }

    #[test]
    fn pr_push_parses_explicit_pr_and_branch() {
        let cli = Cli::parse_from(["cube", "pr", "push", "--pr", "42", "--branch", "boss/exec_abc123_01"]);
        match cli.command {
            Command::Pr {
                command:
                    PrCommand::Push(PrPushArgs {
                        pr,
                        branch,
                        force_with_lease,
                    }),
            } => {
                assert_eq!(pr, Some(42));
                assert_eq!(branch.as_deref(), Some("boss/exec_abc123_01"));
                assert!(!force_with_lease);
            }
            _ => panic!("expected pr push command"),
        }
    }

    #[test]
    fn pr_push_accepts_force_with_lease() {
        let cli = Cli::parse_from([
            "cube",
            "pr",
            "push",
            "--pr",
            "42",
            "--branch",
            "boss/exec_abc",
            "--force-with-lease",
        ]);
        match cli.command {
            Command::Pr {
                command:
                    PrCommand::Push(PrPushArgs {
                        pr,
                        branch,
                        force_with_lease,
                    }),
            } => {
                assert_eq!(pr, Some(42));
                assert_eq!(branch.as_deref(), Some("boss/exec_abc"));
                assert!(force_with_lease);
            }
            _ => panic!("expected pr push command"),
        }
    }

    #[test]
    fn pr_push_all_args_optional() {
        let cli = Cli::parse_from(["cube", "pr", "push"]);
        match cli.command {
            Command::Pr {
                command:
                    PrCommand::Push(PrPushArgs {
                        pr,
                        branch,
                        force_with_lease,
                    }),
            } => {
                assert!(pr.is_none());
                assert!(branch.is_none());
                assert!(!force_with_lease);
            }
            _ => panic!("expected pr push command"),
        }
    }
}
