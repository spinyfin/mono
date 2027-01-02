//! Publication policy supplied by the running engine, never cached in a lease.
use std::path::Path;

use super::errors::{CubeError, Result};
use crate::command_runner::{CommandRunner, RealCommandRunner};

/// Live revision history policy returned by `boss pr status --json`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct RevisionHistoryPolicy {
    pub(super) append_only: bool,
    pub(super) rebase_required: bool,
    pub(super) rebase_required_reason: Option<String>,
}

/// Outcome of [`publish_protected`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ProtectedPublish {
    /// Pushed fast-forward via `git push --no-force`.
    Appended,
    /// Non-fast-forward rewrite was justified by `--rewrite-reason` in the
    /// effective PR description; caller should publish any pending body update
    /// first, then run [`push_rewrite`] to replace `before` with `head`.
    RewriteAuthorized { before: String, head: String },
}

/// Enforce append-only publication for ordinary fix commits, or validate
/// `--rewrite-reason` against the effective PR description for unavoidable
/// rewrites.
pub(super) fn publish_protected(
    runner: &dyn CommandRunner,
    ctx: &super::pr::PrContext,
    effective_body: Option<&str>,
    rewrite_reason: Option<&str>,
) -> Result<ProtectedPublish> {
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
        validate_outgoing_commits(runner, &ctx.cwd, before, &head)?;
        let output = push_append(runner, &ctx.cwd, &ctx.github_remote, &ctx.branch, &head)?;
        if let Some(receipt) = transport_receipt(&output, &ctx.branch, before, &head) {
            eprintln!("{receipt}");
        }
        return Ok(ProtectedPublish::Appended);
    }
    let fetched_body;
    let body = match effective_body {
        Some(body) => body,
        None => {
            let prs = super::gh_pr::list_open_prs_for_branch(runner, &ctx.cwd, &ctx.owner_repo, &ctx.branch)?;
            let number = prs
                .first()
                .and_then(|pr| pr["number"].as_u64())
                .filter(|_| prs.len() == 1)
                .ok_or_else(|| CubeError::InvalidArgument("rewrite needs exactly one open PR".into()))?;
            let pr = super::gh_pr::fetch_pr_json(runner, &ctx.cwd, &ctx.owner_repo, number)?;
            fetched_body = pr["body"].as_str().unwrap_or_default().to_owned();
            fetched_body.as_str()
        }
    };
    validate_rewrite_reason(rewrite_reason, body)?;
    // Refuse, as `jj git push` does, to replace commits this workspace has never
    // fetched. Checked before the caller publishes anything.
    let tracked = super::pr::jj_commit_id(
        runner,
        &ctx.cwd,
        &format!(
            "remote_bookmarks(exact:\"{}\", exact:\"{}\")",
            ctx.branch, ctx.github_remote
        ),
    )?;
    if tracked.trim() != before {
        return Err(CubeError::InvalidArgument(format!(
            "refusing to rewrite `{}`: GitHub is at {before}, which is not the head last fetched from `{}`; \
             run `jj git fetch` and rebase onto what is there",
            ctx.branch, ctx.github_remote
        )));
    }
    validate_outgoing_commits(runner, &ctx.cwd, before, &head)?;
    eprintln!(
        "cube: unavoidable PR history rewrite {before} -> {head}: {}",
        rewrite_reason.unwrap_or_default()
    );
    Ok(ProtectedPublish::RewriteAuthorized {
        before: before.to_owned(),
        head,
    })
}

pub(super) fn history_policy(runner: &dyn CommandRunner, cwd: &Path) -> Result<RevisionHistoryPolicy> {
    let Some(boss) = super::workspace_local_rebase::worker_session_conflict_resolver(|key| runner.session_env(key))
    else {
        return Ok(RevisionHistoryPolicy::default());
    };
    read_policy(runner, cwd, &boss)
}

pub(super) fn append_only(runner: &dyn CommandRunner, cwd: &Path) -> Result<bool> {
    Ok(history_policy(runner, cwd)?.append_only)
}

/// Whether the engine wants a PR this worker opens to start as a draft. `false`
/// outside a worker session.
pub(super) fn create_draft(runner: &dyn CommandRunner, cwd: &Path) -> Result<bool> {
    let Some(boss) = super::workspace_local_rebase::worker_session_conflict_resolver(|key| runner.session_env(key))
    else {
        return Ok(false);
    };
    read_create_draft(runner, cwd, &boss)
}

pub(super) fn read_create_draft(runner: &dyn CommandRunner, cwd: &Path, boss: &str) -> Result<bool> {
    match read_status(runner, cwd, boss)?.get("create_draft") {
        Some(serde_json::Value::Bool(value)) => Ok(*value),
        // Compatibility with engines predating the policy.
        None => Ok(false),
        _ => Err(CubeError::InvalidArgument(
            "invalid create_draft publication policy".into(),
        )),
    }
}

fn read_status(runner: &dyn CommandRunner, cwd: &Path, boss: &str) -> Result<serde_json::Value> {
    let output = runner.run(&RealCommandRunner::invocation(cwd, boss, &["pr", "status", "--json"]))?;
    Ok(serde_json::from_str(&output)?)
}

pub(super) fn read_policy(runner: &dyn CommandRunner, cwd: &Path, boss: &str) -> Result<RevisionHistoryPolicy> {
    let status = read_status(runner, cwd, boss)?;
    let append_only = match status.get("append_only") {
        Some(serde_json::Value::Bool(value)) => *value,
        // Compatibility with engines predating the policy.
        None => false,
        _ => {
            return Err(CubeError::InvalidArgument(
                "invalid append_only publication policy".into(),
            ));
        }
    };
    let rebase_required = match status.get("rebase_required") {
        Some(serde_json::Value::Bool(value)) => *value,
        None => false,
        _ => {
            return Err(CubeError::InvalidArgument(
                "invalid rebase_required publication policy".into(),
            ));
        }
    };
    let rebase_required_reason = match status.get("rebase_required_reason") {
        Some(serde_json::Value::String(value)) if !value.trim().is_empty() => Some(value.clone()),
        Some(serde_json::Value::Null) | None => None,
        Some(serde_json::Value::String(_)) => None,
        _ => {
            return Err(CubeError::InvalidArgument(
                "invalid rebase_required_reason publication policy".into(),
            ));
        }
    };
    Ok(RevisionHistoryPolicy {
        append_only,
        rebase_required,
        rebase_required_reason,
    })
}

/// Mirror `jj git push`'s refusal of outgoing commits that still contain
/// conflicts or have no description. `push_append` invokes raw `git push
/// --no-force`, which does not know about jj conflicts or jj's description
/// rule, and an append-only PR cannot easily undo a bad publish afterward.
pub(super) fn validate_outgoing_commits(
    runner: &dyn CommandRunner,
    cwd: &Path,
    before: &str,
    head: &str,
) -> Result<()> {
    let revset = format!("({before}..{head}) & (conflicts() | description(exact:\"\"))");
    let template = r#"commit_id.short() ++ "\t" ++ change_id.short() ++ "\t" ++ if(conflict, "conflict", "") ++ "\t" ++ if(description, "", "empty-description") ++ "\n""#;
    let out = runner
        .run(&RealCommandRunner::invocation(
            cwd,
            "jj",
            &["log", "-r", &revset, "--no-graph", "-T", template],
        ))
        .map_err(|e| {
            CubeError::InvalidArgument(format!("failed to inspect outgoing commits `{before}..{head}`: {e}"))
        })?;

    let mut problems = Vec::new();
    for line in out.lines().filter(|l| !l.trim().is_empty()) {
        let mut parts = line.split('\t');
        let commit = parts.next().unwrap_or_default().trim();
        let change = parts.next().unwrap_or_default().trim();
        let conflict = parts.next().unwrap_or_default().trim();
        let empty_desc = parts.next().unwrap_or_default().trim();
        let mut reasons = Vec::new();
        if !conflict.is_empty() {
            reasons.push("has conflict");
        }
        if !empty_desc.is_empty() {
            reasons.push("has no description");
        }
        if reasons.is_empty() {
            reasons.push("invalid outgoing commit");
        }
        problems.push(format!("{commit} (change {change}): {}", reasons.join(", ")));
    }

    if problems.is_empty() {
        return Ok(());
    }

    Err(CubeError::InvalidArgument(format!(
        "refusing to push outgoing commit(s) in `{before}..{head}`: {}",
        problems.join("; ")
    )))
}

/// The line a Boss engine reads to learn which ref a push replaced.
fn transport_receipt(output: &str, branch: &str, before: &str, head: &str) -> Option<String> {
    transport_updated_ref(output, branch, before, head).then(|| format!("cube ref-update {before} {head}"))
}

/// Replace `before` with `head` for an authorised history rewrite. The explicit
/// lease makes the server refuse unless the branch is still at `before`.
/// Returns the receipt when Git reports that the ref moved.
pub(super) fn push_rewrite(
    runner: &dyn CommandRunner,
    cwd: &Path,
    remote: &str,
    branch: &str,
    before: &str,
    head: &str,
) -> Result<Option<String>> {
    let lease = format!("--force-with-lease=refs/heads/{branch}:{before}");
    let output = push_porcelain(runner, cwd, remote, branch, head, &lease)?;
    Ok(transport_receipt(&output, branch, before, head))
}

/// Git itself enforces fast-forward at the server, including a concurrent push
/// after the caller's ancestry check. jj's bookmark replacement can force-push.
///
/// Routed through [`super::stage::run_stage`] and [`super::jj::run_jj_push`] so
/// append pushes retain the configured push timeout, heartbeat-capable
/// `run_with_timeout`, bounded transient-network retry, and progress reporting.
pub(super) fn push_append(
    runner: &dyn CommandRunner,
    cwd: &Path,
    remote: &str,
    branch: &str,
    head: &str,
) -> Result<String> {
    push_porcelain(runner, cwd, remote, branch, head, "--no-force")
}

fn push_porcelain(
    runner: &dyn CommandRunner,
    cwd: &Path,
    remote: &str,
    branch: &str,
    head: &str,
    force_mode: &str,
) -> Result<String> {
    let git_dir = super::pr_head::store_git_dir(cwd)?;
    let git_dir_str = git_dir.display().to_string();
    let refspec = format!("{head}:refs/heads/{branch}");
    let output = super::stage::run_stage(&format!("pushing branch `{branch}`"), || {
        super::jj::run_jj_push(
            runner,
            &RealCommandRunner::invocation(
                cwd,
                "git",
                &[
                    "--git-dir",
                    &git_dir_str,
                    "push",
                    "--porcelain",
                    force_mode,
                    remote,
                    &refspec,
                ],
            ),
        )
        .map_err(|e| CubeError::InvalidArgument(format!("failed to push branch `{branch}`: {e}")))
    })?;
    super::jj::import_after_git_push(runner, cwd)?;
    Ok(output)
}

/// Porcelain reports the server's actual replaced ref, unlike a pre-push read.
/// Ignore up-to-date, rejected, new-ref and unexpected-range reports.
pub(super) fn transport_updated_ref(output: &str, branch: &str, before: &str, after: &str) -> bool {
    output.lines().any(|line| {
        let mut fields = line.split('\t');
        // Porcelain separates a fast-forward range with two dots and a forced
        // one with three.
        let range = match fields.next() {
            Some(" ") => "..",
            Some("+") => "...",
            _ => return false,
        };
        let Some(refs) = fields.next() else {
            return false;
        };
        if refs.rsplit_once(':').map(|(_, target)| target) != Some(format!("refs/heads/{branch}").as_str()) {
            return false;
        }
        let Some((old, new)) = fields
            .next()
            .and_then(|s| s.split_whitespace().next())
            .and_then(|s| s.split_once(range))
        else {
            return false;
        };
        old.len() >= 7 && new.len() >= 7 && before.starts_with(old) && after.starts_with(new) && before != after
    })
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
