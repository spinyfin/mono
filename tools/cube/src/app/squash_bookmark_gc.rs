//! Consumed `boss/exec_*` bookmarks in squash-merge repos.
//!
//! A squash merge never puts the branch's commits into `main`, so ancestry
//! cannot tell a merged branch from an abandoned one. Here a bookmark is
//! consumed when no remote holds a branch of its name, every GitHub PR from
//! that branch is merged or closed, and its local commits are all contained in
//! a PR head, so nothing on it is unpushed. Callers fetch first.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::app::errors::Result;
use crate::app::gc::{forget_bookmarks, holding_exec_tips};
use crate::app::gh_pr;
use crate::app::jj::run_jj;
use crate::command_runner::{CommandRunner, RealCommandRunner};
use crate::store::Store;
use crate::{audit, config};

/// Most branches looked up on GitHub in one sweep. A cursor carries on from
/// there, so a large backlog drains over many sweeps without spending the
/// shared REST quota at once.
pub(super) const MAX_LOOKUPS_PER_SWEEP: usize = 30;

const LOOKUP_TIMEOUT: Duration = Duration::from_secs(10);

const LOCAL_NAMES_TEMPLATE: &str = r#"local_bookmarks.map(|b| b.name()).join("\n") ++ "\n""#;
const REMOTE_NAMES_TEMPLATE: &str = r#"remote_bookmarks.map(|b| b.name() ++ "\t" ++ b.remote()).join("\n") ++ "\n""#;

/// The `.jj/repo` directory a workspace's jj state lives in, following the
/// pointer file of a secondary workspace. `None` when there is no store.
pub(super) fn shared_store_dir(workspace_path: &Path) -> Option<PathBuf> {
    let jj = workspace_path.join(".jj");
    let repo = jj.join("repo");
    if repo.is_file() {
        let target = fs::read_to_string(&repo).ok()?;
        return fs::canonicalize(jj.join(target.trim())).ok();
    }
    if repo.is_dir() {
        return fs::canonicalize(repo).ok();
    }
    None
}

/// Forget (or with `dry_run`, list) the squash-merged and closed bookmarks.
/// Does nothing when switched off or outside a GitHub-backed jj store.
pub(super) fn sweep(
    runner: &dyn CommandRunner,
    database_path: Option<&Path>,
    workspace_path: &Path,
    dry_run: bool,
    deadline: Option<Instant>,
) -> Result<Vec<String>> {
    // An unreadable config may be hiding the off switch, so it counts as off.
    let enabled = config::load_config().is_ok_and(|c| c.bookmark_gc.sweep_squash_merged());
    let Some(store_dir) = shared_store_dir(workspace_path).filter(|_| enabled) else {
        return Ok(Vec::new());
    };
    let jj = |args: &[&str]| {
        run_jj(
            runner,
            database_path,
            &RealCommandRunner::invocation(workspace_path, "jj", args),
        )
    };
    let remotes = jj(&["git", "remote", "list"])?;
    let Some((_, owner_repo)) = git_utils::repo_slug::parse_github_remote(&remotes) else {
        return Ok(Vec::new());
    };

    let log = |revset: &str, template: &str| jj(&["log", "-r", revset, "--no-graph", "-T", template]);
    let local = log(r#"bookmarks(glob:"boss/exec_*") ~ ::main"#, LOCAL_NAMES_TEMPLATE)?;
    let remote = log(r#"remote_bookmarks(glob:"boss/exec_*")"#, REMOTE_NAMES_TEMPLATE)?;
    let on_remote: Vec<&str> = remote
        .lines()
        .filter_map(|line| line.trim().split_once('\t'))
        .filter(|(_, remote)| *remote != "git")
        .map(|(name, _)| name)
        .collect();
    let mut candidates: Vec<&str> = local
        .lines()
        .map(str::trim)
        .filter(|name| name.starts_with("boss/exec_") && !on_remote.contains(name))
        .collect();
    candidates.sort_unstable();
    candidates.dedup();
    if candidates.is_empty() {
        return Ok(Vec::new());
    }

    let store = match database_path {
        Some(path) => Store::open_at(path)?,
        None => Store::open_default()?,
    };
    let cursor_key = format!("squash_bookmark_gc_cursor:{}", store_dir.display());
    let start = store.get_pool_metadata_i(&cursor_key)?.unwrap_or(0).max(0) as usize % candidates.len();

    let mut closed: Vec<&str> = Vec::new();
    let mut heads: Vec<String> = Vec::new();
    let mut looked_up = 0;
    let mut lookup_error = None;
    for name in candidates
        .iter()
        .cycle()
        .skip(start)
        .take(candidates.len().min(MAX_LOOKUPS_PER_SWEEP))
    {
        if deadline.is_some_and(|d| Instant::now() >= d) {
            break;
        }
        looked_up += 1;
        let prs = match gh_pr::list_all_prs_for_branch(runner, workspace_path, &owner_repo, name, LOOKUP_TIMEOUT) {
            Ok(prs) => prs,
            Err(error) => {
                lookup_error = Some(error);
                break;
            }
        };
        if prs.is_empty() || prs.iter().any(|pr| gh_pr::state(pr) == "OPEN") {
            continue;
        }
        closed.push(name);
        // Only a full commit id may reach the revset.
        heads.extend(
            prs.iter()
                .filter_map(gh_pr::head_sha)
                .filter(|sha| sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit()))
                .map(str::to_string),
        );
    }

    let consumed: Vec<String> = if closed.is_empty() {
        Vec::new()
    } else {
        let holding = log(&holding_exec_tips(&heads), LOCAL_NAMES_TEMPLATE)?;
        let holding: Vec<&str> = holding.lines().map(str::trim).collect();
        closed
            .into_iter()
            .filter(|name| !holding.contains(name))
            .map(str::to_string)
            .collect()
    };

    if !dry_run {
        forget_bookmarks(runner, database_path, workspace_path, &consumed)?;
        // Forgotten names leave the list, so only the kept ones move the cursor.
        store.set_pool_metadata_i(&cursor_key, (start + looked_up - consumed.len()) as i64)?;
        if !consumed.is_empty() {
            audit!(
                database_path,
                "workspace.squash_bookmarks_forgotten",
                workspace_path = workspace_path.display().to_string(),
                count = consumed.len(),
                bookmarks = consumed.join(","),
            );
        }
    }
    match lookup_error {
        Some(error) => Err(error),
        None => Ok(consumed),
    }
}
