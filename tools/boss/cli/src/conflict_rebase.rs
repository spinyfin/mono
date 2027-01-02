//! `boss engine conflicts resolve-rebase`: run the engine's deterministic
//! conflict resolvers over the conflicts a worker's own rebase left behind.
//!
//! The engine runs [`ResolverRegistry`] when it notices a PR conflicts with
//! its base. A worker that rebases its own change before pushing hits the
//! same lockfile and same-spot-insertion conflicts. This module applies the
//! same registry to the rebased
//! commits in the worker's workspace, so only conflicts no resolver handles
//! reach the worker.
//!
//! The walk goes from the rebase destination upward, one conflicted commit at
//! a time, because a conflict resolved in a commit has to be resolved in that
//! commit: `jj git push` refuses a branch with any conflicted commit in it.
//!
//! Safety rules, matching the engine path where it has an equivalent:
//!
//! - **A failed resolver changes nothing.** If a resolver's command fails,
//!   or a check below trips, every commit touched in this run gets its
//!   pre-resolution tree back and the command exits non-zero.
//! - **Only resolved files change.** After a commit's resolvers run, any
//!   other path that differs from the pre-resolution tree is restored. A
//!   resolver that declines after seeding or removing a file therefore
//!   leaves the conflict exactly as jj recorded it.
//! - **Deletion tripwire.** The rebased commit already holds every file
//!   either parent contributed, so a resolution that removes a file from it
//!   is refused. The engine's tripwire reads the pushed head through GitHub's
//!   compare API and cannot see an unpushed rebase; this is the same rule
//!   applied to the local trees.
//! - **Lockfiles are regenerated, never merged.** That is the resolvers' own
//!   behaviour; this module adds no resolution logic of its own.
//!
//! A file no resolver claims, or one a resolver cleanly declines, is not a
//! failure: it stays conflicted for the worker, and the files that did
//! resolve stay resolved.
//!
//! See also: `tools/boss/docs/worker-rebase-conflict-resolution.md`.
//!
//! Commits are followed across rewrites by change id and named to jj by
//! commit id. `jj op restore` and `jj undo` are never used: cube workspaces
//! share one operation log, so either would revert other workspaces' work.
//!
//! Following by change id needs one commit per change. Before the walk, a
//! change on the branch with more than one visible commit is repaired (see
//! `boss_jj_divergence::repair_divergence`): the published commit keeps the
//! id, a copy whose patch is identical and already applied below it is
//! abandoned, and any other copy gets a fresh change id with its patch
//! intact. The repair is reported, and kept if the resolution later rolls
//! back. When the engine's reply does not enable the repair, the command
//! refuses a divergent branch without touching it.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use boss_deterministic_resolvers::{ConflictedFile, RegistryResolution, ResolverRegistry};
use boss_jj_divergence::Repair;
use boss_protocol::{FrontendEvent, FrontendRequest, rpc};
use git_utils::jj_compat;
use serde::Serialize;

use crate::{CliError, EngineConflictsResolveRebaseArgs, RunContext, connect_for_work, print_entity};

/// One file a resolver resolved, in the commit it was resolved in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ResolvedConflict {
    pub(crate) change_id: String,
    pub(crate) path: String,
    /// The resolver's telemetry class, e.g. `bazel_module_lock`.
    pub(crate) resolver: String,
    pub(crate) summary: String,
}

/// One file left conflicted for the worker in one commit of the final branch.
/// A path conflicted in multiple commits has one entry for each commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct RemainingConflict {
    pub(crate) change_id: String,
    pub(crate) path: String,
    pub(crate) reason: String,
}

#[derive(Debug, Default, PartialEq, Eq, Serialize)]
pub(crate) struct Resolution {
    pub(crate) resolved: Vec<ResolvedConflict>,
    pub(crate) remaining: Vec<RemainingConflict>,
    pub(crate) cleanup_warning: Option<String>,
    /// Divergent changes repaired before the walk.
    pub(crate) repaired_divergence: Vec<Repair>,
}

/// The resolution stopped and was rolled back.
#[derive(Debug)]
pub(crate) struct ResolutionFailure {
    pub(crate) reason: String,
    /// `Err` when the rollback itself could not complete; the workspace then
    /// needs a look before anything is pushed.
    pub(crate) rollback: Result<(), String>,
    /// A divergence repair rewrote something and then failed.
    pub(crate) partial_repair: bool,
}

/// Prefix of the temporary bookmark a run holds on the branch it walks.
const TIP_PREFIX: &str = "boss-resolve-rebase-";

/// A leftover temporary bookmark this old belongs to no running command.
const LEFTOVER_AFTER: Duration = Duration::from_secs(24 * 60 * 60);

struct Jj {
    binary: OsString,
    version: jj_compat::Version,
    workspace: PathBuf,
    tip: String,
}

impl Jj {
    /// `BOSS_JJ_BIN` names the jj under test; otherwise the one on `PATH`,
    /// as the resolvers themselves do.
    async fn locate(workspace: &Path) -> Result<Self, String> {
        let binary = std::env::var_os("BOSS_JJ_BIN")
            .map(PathBuf::from)
            .map(|path| std::fs::canonicalize(&path).unwrap_or(path))
            .map_or_else(|| OsString::from("jj"), PathBuf::into_os_string);
        let version = jj_compat::detected_version(&binary)?;
        let mut jj = Self {
            binary,
            version,
            workspace: workspace.to_path_buf(),
            tip: format!("{TIP_PREFIX}{}-{}", std::process::id(), since_epoch()?.as_nanos()),
        };
        jj.workspace = PathBuf::from(jj.run(&["workspace", "root"]).await?.trim());
        Ok(jj)
    }

    /// Run jj in the workspace. `args` are written for jj 0.26 and respelled
    /// for the jj that runs them.
    async fn run(&self, args: &[&str]) -> Result<String, String> {
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        let output = tokio::process::Command::new(&self.binary)
            .arg("--no-pager")
            .args(jj_compat::arguments(self.version, &args))
            .current_dir(&self.workspace)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output()
            .await
            .map_err(|err| format!("could not run jj {args:?}: {err}"))?;
        if !output.status.success() {
            return Err(format!(
                "jj {args:?} failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    async fn lines(&self, args: &[&str]) -> Result<Vec<String>, String> {
        Ok(self
            .run(args)
            .await?
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect())
    }

    /// One template value per commit in `revset`, parents before children.
    async fn log(&self, revset: &str, template: &str) -> Result<Vec<String>, String> {
        self.lines(&[
            "log",
            "-r",
            revset,
            "--reversed",
            "--no-graph",
            "-T",
            &format!("{template} ++ \"\\n\""),
        ])
        .await
    }

    /// The commit currently carrying `change_id`, or `None` once it has been
    /// abandoned. Running it also snapshots the working copy.
    async fn commit_of(&self, change_id: &str) -> Result<Option<String>, String> {
        let mut commits = self
            .log(
                &git_utils::jj_provenance::candidate_revset(change_id, &format!("::{}", self.tip)),
                "commit_id",
            )
            .await?;
        match commits.len() {
            0 => Ok(None),
            1 => Ok(commits.pop()),
            _ => Err(format!(
                "change {change_id} is divergent ({} commits); resolve that first",
                commits.len()
            )),
        }
    }

    async fn working_copy_commit(&self) -> Result<String, String> {
        self.log("@", "commit_id")
            .await?
            .pop()
            .ok_or_else(|| "jj reported no working-copy commit".to_owned())
    }

    /// The conflicted paths in `commit`; empty when it has no conflicts
    /// (`jj resolve --list` itself fails on such a commit).
    async fn conflicted_paths(&self, commit: &str) -> Result<Vec<String>, String> {
        if self.log(commit, "conflict").await?.first().map(String::as_str) != Some("true") {
            return Ok(Vec::new());
        }
        self.lines(&["resolve", "--list", "-r", commit])
            .await?
            .iter()
            .map(|line| {
                conflicted_path(line)
                    .map(str::to_owned)
                    .ok_or_else(|| format!("unrecognized `jj resolve --list` line: {line:?}"))
            })
            .collect()
    }

    /// `(status, path)` for every path that differs between two commits.
    async fn changed_paths(&self, from: &str, to: &str) -> Result<Vec<(char, String)>, String> {
        self.lines(&["diff", "--from", from, "--to", to, "--summary"])
            .await?
            .iter()
            .map(|line| {
                let mut chars = line.chars();
                match (chars.next(), chars.next()) {
                    (Some(status), Some(' ')) => Ok((status, chars.as_str().to_owned())),
                    _ => Err(format!("unrecognized `jj diff --summary` line: {line:?}")),
                }
            })
            .collect()
    }

    /// Give `paths` in the working-copy commit the content they have in `from`.
    async fn restore_paths(&self, from: &str, paths: &[String]) -> Result<(), String> {
        let filesets: Vec<String> = paths.iter().map(|path| format!("root-file:{path:?}")).collect();
        let mut args = vec!["restore", "--from", from, "--"];
        args.extend(filesets.iter().map(String::as_str));
        self.run(&args).await.map(drop)
    }
}

#[async_trait::async_trait]
impl boss_jj_divergence::Runner for Jj {
    async fn run(&self, args: &[&str]) -> Result<String, String> {
        Jj::run(self, args).await
    }
}

fn since_epoch() -> Result<Duration, String> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|err| err.to_string())
}

/// Forgets the temporary bookmark if the run unwinds or is dropped before its
/// own cleanup. A killed process runs no destructor; [`forget_leftovers`]
/// collects what that leaves.
struct TipGuard<'a> {
    jj: &'a Jj,
    armed: bool,
}

impl Drop for TipGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let args = ["bookmark", "forget", self.jj.tip.as_str()].map(str::to_owned);
        // Best effort: there is no caller left to report to.
        let _ = std::process::Command::new(&self.jj.binary)
            .arg("--no-pager")
            .args(jj_compat::arguments(self.jj.version, &args))
            .current_dir(&self.jj.workspace)
            .stdin(std::process::Stdio::null())
            .output();
    }
}

/// Forget temporary bookmarks that interrupted runs left in the shared store
/// more than [`LEFTOVER_AFTER`] ago. The creation time is the last part of the
/// name; a name without one is left alone.
async fn forget_leftovers(workspace: &Path) -> Result<(), String> {
    let jj = Jj::locate(workspace).await?;
    let cutoff = since_epoch()?.saturating_sub(LEFTOVER_AFTER).as_nanos();
    let pattern = format!("glob:{TIP_PREFIX}*");
    let stale: BTreeSet<String> = jj
        .lines(&["bookmark", "list", "-T", "name ++ \"\\n\"", &pattern])
        .await?
        .into_iter()
        .filter(|name| {
            name.rsplit('-')
                .next()
                .and_then(|nanos| nanos.parse::<u128>().ok())
                .is_some_and(|nanos| nanos < cutoff)
        })
        .collect();
    if stale.is_empty() {
        return Ok(());
    }
    let mut args = vec!["bookmark", "forget"];
    args.extend(stale.iter().map(String::as_str));
    jj.run(&args).await.map(drop)
}
/// The path on a `jj resolve --list` line: `<path>    <n>-sided conflict…`.
fn conflicted_path(line: &str) -> Option<&str> {
    let path = jj_compat::strip_jj_conflict_descriptor(line);
    (path != line.trim() && !path.is_empty()).then_some(path)
}

/// Where the working copy was before the walk moved it.
struct Position {
    change_id: String,
    /// Parents to recreate an empty, undescribed working-copy commit on: jj
    /// abandons such a commit as soon as the working copy leaves it.
    parents: Vec<String>,
}

/// Run `registry` over every conflicted commit between `destination` and
/// the working copy, from the destination upward, after repairing divergent
/// changes on that branch when `repair_divergence` is set.
pub(crate) async fn resolve_rebase_conflicts(
    workspace: &Path,
    destination: &str,
    registry: &ResolverRegistry,
    repair_divergence: bool,
) -> Result<Resolution, ResolutionFailure> {
    let untouched = |reason: String| ResolutionFailure {
        reason,
        rollback: Ok(()),
        partial_repair: false,
    };
    let jj = Jj::locate(workspace).await.map_err(untouched)?;
    let repaired = if repair_divergence {
        boss_jj_divergence::repair_divergence(
            &jj,
            &format!("({destination})..@"),
            "::@",
            &format!("::remote_bookmarks() | ::({destination})"),
        )
        .await
        .map_err(repair_failure)?
    } else {
        Vec::new()
    };
    let position = Position {
        change_id: jj
            .log("@", "change_id")
            .await
            .map_err(untouched)?
            .pop()
            .ok_or_else(|| untouched("jj reported no working-copy commit".to_owned()))?,
        parents: jj.log("@-", "change_id").await.map_err(untouched)?,
    };
    let stack = jj
        .log(&format!("{destination}..@"), "change_id")
        .await
        .map_err(untouched)?;

    // The local bookmark follows descendants across rewrites and scopes change
    // lookups to this branch, including while the working copy edits an ancestor.
    let mut guard = TipGuard { jj: &jj, armed: true };
    jj.run(&["bookmark", "set", &jj.tip, "-r", "@"])
        .await
        .map_err(untouched)?;

    // (change, commit before its resolvers ran), in the order touched.
    let mut touched: Vec<(String, String)> = Vec::new();
    let walked = walk(&jj, &jj.workspace, registry, &stack, &mut touched).await;
    let failure = match walked {
        Ok(mut resolution) => match reposition(&jj, &position).await {
            Ok(()) => {
                let final_scan = final_conflicts(&jj, destination, &resolution.remaining).await;
                if let Ok(remaining) = final_scan {
                    resolution.remaining = remaining;
                    resolution.cleanup_warning = cleanup_bookmark(&jj).await;
                    resolution.repaired_divergence = repaired;
                    guard.armed = false;
                    return Ok(resolution);
                }
                final_scan.unwrap_err()
            }
            Err(reason) => reason,
        },
        Err(reason) => reason,
    };
    let rollback = roll_back(&jj, &touched, &position).await;
    let cleanup = jj.run(&["bookmark", "forget", &jj.tip]).await.map(drop);
    guard.armed = false;
    let rollback = rollback.and(cleanup);
    let mut reason = failure;
    for repair in &repaired {
        reason.push_str(&format!("\n(kept: divergence repaired before the walk: {repair})"));
    }
    Err(ResolutionFailure {
        reason,
        rollback,
        partial_repair: false,
    })
}

/// A repair that failed after rewriting something is not rolled back, so it
/// must not be reported as having changed nothing.
fn repair_failure(failure: boss_jj_divergence::RepairFailure) -> ResolutionFailure {
    ResolutionFailure {
        reason: format!("could not repair a divergent change: {failure}"),
        rollback: Ok(()),
        partial_repair: failure.changed_repository(),
    }
}

/// Cleanup cannot invalidate resolutions already kept in the branch.
async fn cleanup_bookmark(jj: &Jj) -> Option<String> {
    jj.run(&["bookmark", "forget", &jj.tip]).await.err().map(|reason| {
        format!(
            "Resolutions were kept, but temporary bookmark {} could not be forgotten: {reason}",
            jj.tip
        )
    })
}

/// The branch's final trees are authoritative, including conflicts introduced
/// when an ancestor's resolution rebases a previously clean descendant.
async fn final_conflicts(
    jj: &Jj,
    destination: &str,
    declined: &[RemainingConflict],
) -> Result<Vec<RemainingConflict>, String> {
    let mut remaining = Vec::new();
    for commit in jj
        .log(&format!("({destination}..@) & conflicts()"), "commit_id")
        .await?
    {
        let change_id = jj.log(&commit, "change_id").await?.remove(0);
        for path in jj.conflicted_paths(&commit).await? {
            let reason = declined.iter().find(|file| file.path == path).map_or_else(
                || "conflict remains after the resolver walk".to_owned(),
                |file| file.reason.clone(),
            );
            remaining.push(RemainingConflict {
                change_id: change_id.clone(),
                path,
                reason,
            });
        }
    }
    Ok(remaining)
}

async fn walk(
    jj: &Jj,
    workspace: &Path,
    registry: &ResolverRegistry,
    stack: &[String],
    touched: &mut Vec<(String, String)>,
) -> Result<Resolution, String> {
    let mut resolution = Resolution::default();
    // A path left for the worker stays conflicted in every descendant;
    // asking a resolver about it again there could only disagree with the
    // commit that introduced the conflict.
    let mut left: BTreeMap<String, RemainingConflict> = BTreeMap::new();

    for change_id in stack {
        // An ancestor's resolution may have cleared this commit, and an empty
        // undescribed working-copy commit is abandoned once the walk leaves it.
        let Some(commit) = jj.commit_of(change_id).await? else {
            continue;
        };
        let files: Vec<ConflictedFile> = jj
            .conflicted_paths(&commit)
            .await?
            .into_iter()
            .filter(|path| !left.contains_key(path))
            .map(|path| ConflictedFile {
                path,
                marker_count: None,
                shape: "content".to_owned(),
            })
            .collect();
        if files.is_empty() {
            continue;
        }

        if jj.working_copy_commit().await? != commit {
            jj.run(&["edit", &commit]).await?;
        }
        let before = jj.working_copy_commit().await?;
        touched.push((change_id.clone(), before.clone()));

        let (resolved, declined) = match registry.resolve_all(workspace, &files).await {
            RegistryResolution::AllResolved(resolved) => (resolved, Vec::new()),
            RegistryResolution::Declined { failed, .. } if !failed.is_empty() => {
                let failures: Vec<String> = failed
                    .iter()
                    .map(|file| format!("{}: {}", file.path, file.reason))
                    .collect();
                return Err(format!("a resolver failed: {}", failures.join("; ")));
            }
            RegistryResolution::Declined { resolved, declined, .. } => (resolved, declined),
        };
        let after = jj.working_copy_commit().await?;

        let resolved_paths: BTreeSet<&str> = resolved.iter().map(|file| file.path.as_str()).collect();
        let mut strays = Vec::new();
        for (status, path) in jj.changed_paths(&before, &after).await? {
            if !resolved_paths.contains(path.as_str()) {
                strays.push(path);
            } else if status == 'D' {
                return Err(format!(
                    "deletion tripwire: resolving {path} removed it from the rebased commit, which holds \
                     both parents' files"
                ));
            }
        }
        if !strays.is_empty() {
            jj.restore_paths(&before, &strays).await?;
        }
        let after = jj.working_copy_commit().await?;
        let still_conflicted = jj.conflicted_paths(&after).await?;
        if let Some(path) = still_conflicted
            .iter()
            .find(|path| resolved_paths.contains(path.as_str()))
        {
            return Err(format!(
                "a resolver reported {path} resolved, but it is still conflicted"
            ));
        }

        resolution
            .resolved
            .extend(resolved.into_iter().map(|file| ResolvedConflict {
                change_id: change_id.clone(),
                path: file.path,
                resolver: file.class.as_str().to_owned(),
                summary: file.summary,
            }));
        for file in declined {
            left.insert(
                file.path.clone(),
                RemainingConflict {
                    change_id: change_id.clone(),
                    path: file.path,
                    reason: file.reason,
                },
            );
        }
    }

    resolution.remaining = left.into_values().collect();
    Ok(resolution)
}

/// Put the working copy back on the commit it started on.
async fn reposition(jj: &Jj, position: &Position) -> Result<(), String> {
    if jj.log("@", "change_id").await?.first() == Some(&position.change_id) {
        return Ok(());
    }
    if let Some(commit) = jj.commit_of(&position.change_id).await? {
        return jj.run(&["edit", &commit]).await.map(drop);
    }
    let mut parents = Vec::new();
    for parent in &position.parents {
        parents.push(
            jj.commit_of(parent)
                .await?
                .ok_or_else(|| format!("the working copy's parent {parent} no longer exists"))?,
        );
    }
    let mut args = vec!["new"];
    args.extend(parents.iter().map(String::as_str));
    jj.run(&args).await.map(drop)
}

/// Give every touched commit its pre-resolution tree back, newest first.
async fn roll_back(jj: &Jj, touched: &[(String, String)], position: &Position) -> Result<(), String> {
    for (change_id, before) in touched.iter().rev() {
        let commit = jj
            .commit_of(change_id)
            .await?
            .ok_or_else(|| format!("change {change_id} disappeared during resolution"))?;
        if jj.working_copy_commit().await? != commit {
            jj.run(&["edit", &commit]).await?;
        }
        jj.run(&["restore", "--from", before]).await?;
    }
    reposition(jj, position).await
}

/// What `resolve-rebase` prints.
#[derive(Debug, Serialize, bon::Builder)]
#[builder(on(String, into))]
struct Report<'a> {
    /// `clean` (nothing was conflicted), `resolved` (every conflict was
    /// resolved mechanically) or `conflicts` (some are left for the caller).
    status: &'static str,
    resolved: &'a [ResolvedConflict],
    remaining: &'a [RemainingConflict],
    /// Where the resolved files were recorded: the `conflict_resolutions`
    /// row id, or the spoke gateway's receipt status.
    #[serde(skip_serializing_if = "Option::is_none")]
    recorded: Option<String>,
    /// Why the resolved files were not recorded. Never fails the command.
    #[serde(skip_serializing_if = "Option::is_none")]
    record_skipped: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rules_warning: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cleanup_warning: Option<String>,
    /// Divergent changes repaired before resolving.
    #[serde(skip_serializing_if = "<[Repair]>::is_empty")]
    #[builder(default)]
    repaired_divergence: &'a [Repair],
}

pub(crate) async fn run_resolve_rebase_command(
    args: &EngineConflictsResolveRebaseArgs,
    ctx: &RunContext,
) -> Result<(), CliError> {
    let workspace = match &args.workspace {
        Some(path) => path.clone(),
        None => std::env::current_dir().map_err(CliError::internal)?,
    };
    let fetched = fetch_registry(ctx, &args.destination).await;
    let prune_leftovers = fetched.as_ref().is_ok_and(|(_, _, prune)| *prune);
    let (registry, repair_divergence, rules_warning) = registry_or_fallback(
        &args.destination,
        fetched.map(|(registry, repair, _)| (registry, repair)),
    );
    // Housekeeping only: a failure must not stop the resolution, and the next
    // run tries again.
    if prune_leftovers && let Err(reason) = forget_leftovers(&workspace).await {
        eprintln!("Warning: leftover temporary bookmarks were not forgotten: {reason}");
    }
    let resolution = resolve_rebase_conflicts(&workspace, &args.destination, &registry, repair_divergence)
        .await
        .map_err(|failure| CliError::application(describe_failure(&failure)))?;

    let (recorded, record_skipped) = if !should_record(&resolution) {
        (None, None)
    } else {
        match record(args, ctx, &resolution).await {
            Ok(id) => (Some(id), None),
            Err(reason) => (None, Some(reason)),
        }
    };
    let status = match (resolution.resolved.is_empty(), resolution.remaining.is_empty()) {
        (true, true) => "clean",
        (false, true) => "resolved",
        (_, false) => "conflicts",
    };
    let report = Report::builder()
        .status(status)
        .resolved(&resolution.resolved)
        .remaining(&resolution.remaining)
        .maybe_recorded(recorded)
        .maybe_record_skipped(record_skipped)
        .maybe_rules_warning(rules_warning)
        .maybe_cleanup_warning(resolution.cleanup_warning.clone())
        .repaired_divergence(&resolution.repaired_divergence)
        .build();
    print_entity(ctx, &report, || print_report_human(&report))
}

/// An unavailable live switch must never re-enable history rewriting.
fn registry_or_fallback(
    destination: &str,
    result: Result<(ResolverRegistry, bool), String>,
) -> (ResolverRegistry, bool, Option<String>) {
    match result {
        Ok((registry, repair)) => (registry, repair, None),
        Err(reason) => (
            ResolverRegistry::with_builtins_from_base(destination),
            false,
            Some(format!(
                "Configured conflict rules unavailable ({reason}); using built-in resolvers only; \
                 automatic divergence repair disabled."
            )),
        ),
    }
}

/// The configured resolvers, divergence repair switch, and leftover cleanup permission.
async fn fetch_registry(ctx: &RunContext, destination: &str) -> Result<(ResolverRegistry, bool, bool), String> {
    let run_id = crate::pr::require_run_id().map_err(|err| err.to_string())?;
    let mut client = connect_for_work(ctx).await.map_err(|err| err.to_string())?;
    let response = client
        .call(rpc::GetConflictRules { run_id, refresh: true })
        .await
        .map(FrontendEvent::from)
        .or_else(|err| match err {
            boss_client::RpcCallError::Transport(err) => Err(err.to_string()),
            boss_client::RpcCallError::Reply(event) => Ok(*event),
        });
    let prune = pruning_allowed(&response);
    let (registry, repair_divergence) = registry_from_response(destination, response?)?;
    Ok((registry, repair_divergence, prune))
}

/// Only a successful, fresh response may authorize deleting leftover bookmarks.
fn pruning_allowed(response: &Result<FrontendEvent, String>) -> bool {
    matches!(response, Ok(FrontendEvent::ConflictRulesResult { rules, .. }) if rules.forget_leftover_bookmarks)
}

fn registry_from_response(destination: &str, response: FrontendEvent) -> Result<(ResolverRegistry, bool), String> {
    match response {
        FrontendEvent::ConflictRulesResult {
            rules,
            repair_divergence,
        } => {
            let rules = boss_deterministic_resolvers::ConflictRules {
                recipes: rules
                    .recipes
                    .into_iter()
                    .map(|rule| boss_deterministic_resolvers::ConflictRecipe {
                        name: rule.name,
                        glob: rule.glob,
                        resolve_command: rule.resolve_command,
                        verify_command: rule.verify_command,
                        workdir: rule.workdir,
                    })
                    .collect(),
                keep_both: rules
                    .keep_both
                    .into_iter()
                    .map(|rule| boss_deterministic_resolvers::KeepBothRule {
                        name: rule.name,
                        glob: rule.glob,
                        format_command: rule.format_command,
                    })
                    .collect(),
            };
            let registry =
                ResolverRegistry::with_rules_from_base(destination, &rules).map_err(|err| err.to_string())?;
            Ok((registry, repair_divergence))
        }
        FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => Err(message),
        FrontendEvent::ProposalRejected { error } => Err(error.message),
        other => Err(format!("unexpected conflict rules reply: {other:?}")),
    }
}

fn describe_failure(failure: &ResolutionFailure) -> String {
    let state = match &failure.rollback {
        Ok(()) if failure.partial_repair => {
            "A divergence repair stopped partway: the workspace WAS changed, as listed above. No conflict was \
             resolved. Inspect it with `jj st` and `jj log` before pushing anything."
                .to_owned()
        }
        Ok(()) => "No file was changed: every commit has the conflicts the rebase left.".to_owned(),
        Err(err) => format!(
            "Rolling the partial resolution back ALSO failed ({err}); inspect the workspace with `jj st` and \
             `jj log` before pushing anything."
        ),
    };
    format!(
        "mechanical conflict resolution stopped: {}\n{state}\nFix the cause and run this command again. Do not \
         hand-merge a lockfile.",
        failure.reason
    )
}

fn print_report_human(report: &Report<'_>) {
    if let Some(warning) = &report.rules_warning {
        println!("Warning: {warning}");
    }
    if let Some(warning) = &report.cleanup_warning {
        println!("Warning: {warning}");
    }
    for repair in report.repaired_divergence {
        println!("Repaired a divergent change before resolving: {repair}");
    }
    match report.status {
        "clean" => println!("No conflicted commits; nothing to resolve."),
        "resolved" => println!("Every conflict was resolved mechanically; nothing is left to resolve by hand."),
        _ => println!(
            "Conflicts remain that no deterministic resolver handles; resolve these by hand, then record all resolved and remaining paths together with record-producer:"
        ),
    }
    for file in report.remaining {
        println!(
            "  conflicted {} (change {}): {}",
            file.path,
            short(&file.change_id),
            file.reason
        );
    }
    for file in report.resolved {
        println!(
            "  resolved {} (change {}) with {}: {}",
            file.path,
            short(&file.change_id),
            file.resolver,
            file.summary
        );
    }
    if let Some(id) = &report.recorded {
        println!("Recorded for conflict telemetry ({id}); do not record the resolved files again.");
    }
    if let Some(reason) = &report.record_skipped {
        println!("Not recorded for telemetry: {reason}");
    }
}

fn short(change_id: &str) -> &str {
    change_id.get(..12).unwrap_or(change_id)
}

/// Only fully mechanical resolutions count as deterministic retirements.
fn should_record(resolution: &Resolution) -> bool {
    !resolution.resolved.is_empty() && resolution.remaining.is_empty()
}

/// Record a fully mechanical resolution as one producer-side conflict.
/// Telemetry only: a failure is reported, never raised.
async fn record(
    args: &EngineConflictsResolveRebaseArgs,
    ctx: &RunContext,
    resolution: &Resolution,
) -> Result<String, String> {
    let execution_id = std::env::var("BOSS_RUN_ID")
        .ok()
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(|| "BOSS_RUN_ID is not set (not a Boss worker session)".to_owned())?;
    // A file resolved in two commits of the stack is one conflicted file.
    let mut by_path: BTreeMap<&str, &str> = BTreeMap::new();
    for file in &resolution.resolved {
        by_path.entry(&file.path).or_insert(&file.resolver);
    }
    let request = FrontendRequest::RecordProducerSideConflict {
        head_branch: args
            .head_branch
            .clone()
            .unwrap_or_else(|| format!("boss/{execution_id}")),
        execution_id,
        base_branch: args.base_branch.clone(),
        conflicted_files: by_path.keys().map(|path| (*path).to_owned()).collect(),
        deterministic_resolvers: by_path
            .iter()
            .map(|(path, resolver)| ((*path).to_owned(), (*resolver).to_owned()))
            .collect(),
    };
    let mut client = connect_for_work(ctx).await.map_err(|err| err.to_string())?;
    match client.send_request(&request).await.map_err(|err| format!("{err:#}"))? {
        FrontendEvent::ConflictResolution { attempt } => Ok(attempt.id),
        // A spoke worker's write is queued for the hub, which records it.
        FrontendEvent::WorkerGatewayResult { status, .. } => Ok(format!("spoke gateway: {status}")),
        FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => Err(message),
        FrontendEvent::ProposalRejected { error } => Err(error.message),
        other => Err(format!("unexpected engine reply: {other:?}")),
    }
}

#[cfg(test)]
mod tests;
