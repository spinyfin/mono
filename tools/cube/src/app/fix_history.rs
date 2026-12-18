//! Publication policy supplied by the running engine, never cached in a lease.
use std::path::Path;

use super::errors::{CubeError, Result};
use crate::command_runner::{CommandRunner, RealCommandRunner};

/// Returns true after an append push. A documented rewrite returns false so
/// the caller can use the existing jj lease-protected replacement path.
pub(super) fn publish_protected(
    runner: &dyn CommandRunner,
    ctx: &super::pr::PrContext,
    rewrite_reason: Option<&str>,
) -> Result<bool> {
    let before = super::pr::fetch_github_sha(runner, &ctx.cwd, &ctx.owner_repo, &ctx.branch)?;
    let before = before.trim();
    if before.len() != 40 || !before.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(CubeError::InvalidArgument(
            "GitHub did not return a full PR head SHA".into(),
        ));
    }
    let head = super::pr::jj_commit_id(runner, &ctx.cwd, &ctx.branch)?;
    let ancestor = super::pr::jj_commit_id(runner, &ctx.cwd, &format!("present({before}) & ancestors({head})"))?;
    if !ancestor.trim().is_empty() {
        push_append(runner, &ctx.cwd, &ctx.github_remote, &ctx.branch, &head)?;
        return Ok(true);
    }
    let prs = super::gh_pr::list_open_prs_for_branch(runner, &ctx.cwd, &ctx.owner_repo, &ctx.branch)?;
    let number = prs
        .first()
        .and_then(|pr| pr["number"].as_u64())
        .filter(|_| prs.len() == 1)
        .ok_or_else(|| CubeError::InvalidArgument("rewrite needs exactly one open PR".into()))?;
    let pr = super::gh_pr::fetch_pr_json(runner, &ctx.cwd, &ctx.owner_repo, number)?;
    validate_rewrite_reason(rewrite_reason, pr["body"].as_str().unwrap_or_default())?;
    eprintln!(
        "cube: unavoidable PR history rewrite {before} -> {head}: {}",
        rewrite_reason.unwrap_or_default()
    );
    Ok(false)
}

pub(super) fn append_only(runner: &dyn CommandRunner, cwd: &Path) -> Result<bool> {
    let Some(boss) = super::workspace_local_rebase::worker_session_conflict_resolver(|key| std::env::var(key).ok())
    else {
        return Ok(false);
    };
    read_policy(runner, cwd, &boss)
}

pub(super) fn read_policy(runner: &dyn CommandRunner, cwd: &Path, boss: &str) -> Result<bool> {
    let output = runner.run(&RealCommandRunner::invocation(cwd, boss, &["pr", "status", "--json"]))?;
    let status: serde_json::Value = serde_json::from_str(&output)?;
    match status.get("append_only") {
        Some(serde_json::Value::Bool(value)) => Ok(*value),
        // Compatibility with engines predating the policy.
        None => Ok(false),
        _ => Err(CubeError::InvalidArgument(
            "invalid append_only publication policy".into(),
        )),
    }
}

/// Git itself enforces fast-forward at the server, including a concurrent push
/// after the caller's ancestry check. jj's bookmark replacement can force-push.
pub(super) fn push_append(
    runner: &dyn CommandRunner,
    cwd: &Path,
    remote: &str,
    branch: &str,
    head: &str,
) -> Result<()> {
    let git_dir = super::pr_head::store_git_dir(cwd)?;
    runner.run(&RealCommandRunner::invocation(
        cwd,
        "git",
        &[
            "--git-dir",
            &git_dir.display().to_string(),
            "push",
            "--no-force",
            remote,
            &format!("{head}:refs/heads/{branch}"),
        ],
    ))?;
    Ok(())
}

pub(super) fn validate_rewrite_reason(reason: Option<&str>, body: &str) -> Result<()> {
    let reason = reason.map(str::trim).filter(|reason| !reason.is_empty());
    if reason.is_some_and(|reason| body.contains(reason)) {
        return Ok(());
    }
    Err(CubeError::InvalidArgument(
        "fix runs must append commits. If rewriting is unavoidable, document why in the PR body and pass that exact explanation with --rewrite-reason; never squash prior commits".into(),
    ))
}
