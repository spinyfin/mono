//! Rebase preserved work without publishing or collapsing history.
//!
//! Inside a Boss worker session a rebase that leaves conflicts is handed to
//! `boss engine conflicts resolve-rebase` before it is reported: that command
//! runs the engine's deterministic conflict resolvers (lockfile
//! regeneration, keep-both insertions) over the conflicted commits, so the
//! worker only sees the conflicts no resolver handles. cube stays free of the
//! resolvers themselves: it runs the `boss` the session already names in
//! `BOSS_BIN`, and outside a worker session nothing changes.
use std::path::Path;

use serde_json::json;

use super::errors::{CubeError, Result, RunResult};
use super::fetch_coalesce::coalesced_fetch;
use super::jj::{run_jj, run_jj_network};
use crate::command_runner::{CommandRunner, RealCommandRunner};

pub(super) fn local_rebase(
    database_path: Option<&Path>,
    runner: &dyn CommandRunner,
    pr: Option<u64>,
    base: Option<&str>,
) -> Result<RunResult> {
    let cwd = std::env::current_dir().map_err(CubeError::Io)?;
    let resolver = worker_session_conflict_resolver(|name| std::env::var(name).ok());
    let policy = super::fix_history::history_policy(runner, &cwd)?;
    rebase_with_policy(runner, database_path, &cwd, pr, base, resolver.as_deref(), &policy)
}

/// The `boss` binary of the Boss worker session cube is running in, if any.
/// `BOSS_RUN_ID` is what makes it a worker session: the engine's own cube
/// calls carry no run, and it applies the resolvers itself.
pub(super) fn worker_session_conflict_resolver(env: impl Fn(&str) -> Option<String>) -> Option<String> {
    let set = |name: &str| env(name).filter(|value| !value.trim().is_empty());
    set("BOSS_RUN_ID")?;
    set("BOSS_BIN")
}

const CONFLICT_LISTING_TEMPLATE: &str = "commit_id ++ \" conflicts=\" ++ conflict ++ \"\\n\"";

fn conflict_listing(
    runner: &dyn CommandRunner,
    database_path: Option<&Path>,
    cwd: &Path,
    destination: &str,
) -> Result<String> {
    run_jj(
        runner,
        database_path,
        &RealCommandRunner::invocation(
            cwd,
            "jj",
            &[
                "log",
                "-r",
                &format!("{destination}..@"),
                "--no-graph",
                "-T",
                CONFLICT_LISTING_TEMPLATE,
            ],
        ),
    )
}

/// The paths under `key` in the resolver's report, for the summary line.
fn reported_paths(report: &serde_json::Value, key: &str) -> Vec<String> {
    let mut paths: Vec<String> = report[key]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|file| file["path"].as_str().map(str::to_owned))
        .collect();
    paths.sort();
    paths.dedup();
    paths
}

#[cfg(test)]
pub(super) fn rebase_at(
    runner: &dyn CommandRunner,
    database_path: Option<&Path>,
    cwd: &Path,
    pr: Option<u64>,
    base: Option<&str>,
    conflict_resolver: Option<&str>,
) -> Result<RunResult> {
    rebase_with_policy(
        runner,
        database_path,
        cwd,
        pr,
        base,
        conflict_resolver,
        &super::fix_history::RevisionHistoryPolicy::default(),
    )
}

pub(super) fn rebase_with_policy(
    runner: &dyn CommandRunner,
    database_path: Option<&Path>,
    cwd: &Path,
    pr: Option<u64>,
    base: Option<&str>,
    conflict_resolver: Option<&str>,
    policy: &super::fix_history::RevisionHistoryPolicy,
) -> Result<RunResult> {
    if pr.is_some() == base.is_some() {
        return Err(CubeError::InvalidArgument(
            "specify exactly one of --pr or --base".into(),
        ));
    }
    if policy.append_only && pr.is_none() {
        return Err(CubeError::InvalidArgument(
            "append-only fix policy requires --pr <number> so PR mergeability and base branch can be verified; `--base` cannot bypass history protection".into(),
        ));
    }
    let (remote, owner_repo) = super::reset::resolve_github_remote_for_workspace(runner, database_path, cwd)?;
    let mut preserve_head = false;
    let base = if let Some(pr) = pr {
        let pr = super::gh_pr::fetch_pr_json(runner, cwd, &owner_repo, pr)?;
        if policy.append_only && !policy.rebase_required {
            preserve_head = pr["mergeable"].as_bool().ok_or_else(|| CubeError::InvalidArgument(
                "GitHub mergeability is unknown; retry local-rebase once it settles before deciding whether a rewrite is necessary".into(),
            ))?;
        }
        pr["base"]["ref"].as_str().unwrap_or_default().to_owned()
    } else {
        base.unwrap_or_default().to_owned()
    };
    let base = base.trim();
    if base.is_empty() {
        return Err(CubeError::InvalidArgument(
            "The PR base branch must not be empty".into(),
        ));
    }
    let fetch = RealCommandRunner::invocation(cwd, "jj", &["git", "fetch", "--remote", &remote]);
    coalesced_fetch(database_path, &fetch, None, || {
        run_jj_network(runner, database_path, &fetch)
    })?;
    // Quote symbols so branch names are never interpreted as revset operators.
    let destination = format!("{}@{}", serde_json::to_string(base)?, serde_json::to_string(&remote)?);
    if preserve_head {
        return RunResult::new(
            "Fetched the PR base; preserved the mergeable PR history. Append fix commits to the current head.",
            json!({"base_branch": base, "remote": remote, "destination": destination,
                   "history_preserved": true, "rebased": false}),
        );
    }
    let rebase_output = super::jj::rebase_branch_onto(runner, database_path, cwd, "@", &destination)?;
    let mut conflicts = conflict_listing(runner, database_path, cwd, &destination)?;
    let mut resolution = serde_json::Value::Null;
    let mut resolution_note = String::new();
    let conflicted = conflicts
        .lines()
        .any(|line| line.trim_end().ends_with("conflicts=true"));
    if let Some(boss) = conflict_resolver.filter(|_| conflicted) {
        let report = runner
            .run(&RealCommandRunner::invocation(
                cwd,
                boss,
                &[
                    "engine",
                    "conflicts",
                    "resolve-rebase",
                    "--destination",
                    &destination,
                    "--base-branch",
                    base,
                    "--json",
                ],
            ))
            .map_err(|err| {
                CubeError::InvalidArgument(format!(
                    "Local rebase onto {base}@{remote} completed, but mechanical conflict resolution \
                     failed. The branch is rebased and still has the conflicts the rebase left. Fix \
                     the cause below and run this command again; do not hand-merge a lockfile.\n{err}"
                ))
            })?;
        resolution = serde_json::from_str(&report).unwrap_or(serde_json::Value::String(report));
        let (resolved, remaining) = (
            reported_paths(&resolution, "resolved"),
            reported_paths(&resolution, "remaining"),
        );
        resolution_note = format!(
            "\nMechanical conflict resolution: resolved {} file(s) [{}]; {} left to resolve by hand [{}].",
            resolved.len(),
            resolved.join(", "),
            remaining.len(),
            remaining.join(", "),
        );
        if let Some(warning) = resolution.get("rules_warning").and_then(serde_json::Value::as_str) {
            resolution_note.push_str(&format!("\nWarning: {warning}"));
        }
        conflicts = conflict_listing(runner, database_path, cwd, &destination)?;
    }
    let rewrite_reason = if policy.append_only {
        Some(if policy.rebase_required {
            policy
                .rebase_required_reason
                .as_deref()
                .unwrap_or("Rebased onto the default branch as required by this revision")
        } else {
            "Rebased onto the default branch to resolve merge conflicts"
        })
    } else {
        None
    };
    RunResult::new(
        format!("Local rebase onto {base}@{remote}; no push or commit collapse.\n{conflicts}{resolution_note}"),
        json!({"base_branch": base, "remote": remote, "destination": destination, "rebased": true,
               "rewrite_reason": rewrite_reason,
               "rebase_output": rebase_output, "commits": conflicts,
               "mechanical_resolution": resolution}),
    )
}
