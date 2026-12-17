//! Pinned cube workspace verification and engine-owned git-object link validation.

use anyhow::{Context, Result, ensure};
use boss_pr_review_sources::SourcePacket;
use boss_review_guide::ConciseCheckPolicy;

#[cfg(test)]
mod tests;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Run subprocess-spawning verification without pinning a Tokio worker.
///
/// `verify` and `validate` shell out to `git` and `jj` and wait for them.
/// Their async callers (`run_execution`, the review-guide finalizer and the
/// proposal handler) run on runtime workers, so on the production multithread
/// runtime this hands the worker's core back first. Synchronous callers and
/// current-thread test runtimes run the closure inline.
pub fn off_runtime_worker<T>(work: impl FnOnce() -> T) -> T {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(work)
        }
        _ => work(),
    }
}

fn require_sha(sha: &str) -> Result<()> {
    ensure!(
        sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit()),
        "review comparison must contain full immutable SHAs"
    );
    Ok(())
}

pub fn verify_previous_head(workspace: &Path, sha: &str) -> Result<()> {
    require_sha(sha)?;
    ensure!(
        git(workspace, &["cat-file", "-t", sha])? == b"commit\n",
        "previous guide head is not a local commit"
    );
    Ok(())
}

fn git(workspace: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = Command::new("git")
        .args(args)
        .current_dir(workspace)
        .env("GIT_DIR", boss_conflict_diagnosis::resolve_git_dir(workspace)?)
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .output()
        .context("reading pinned git objects")?;
    ensure!(
        output.status.success(),
        "pinned git read failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output.stdout)
}

/// Cube represents a detached checkout as a fresh empty jj change on the
/// requested commit. Verify that exact parent and empty tree, not a moving ref.
pub fn verify(workspace: &Path, packet: &SourcePacket) -> Result<PathBuf> {
    require_sha(&packet.head_sha)?;
    require_sha(&packet.merge_base_sha)?;
    let binary = std::env::var_os("BOSS_JJ_BIN").unwrap_or_else(|| "jj".into());
    let binary = if Path::new(&binary).components().count() > 1 {
        std::fs::canonicalize(binary)?.into_os_string()
    } else {
        binary
    };
    let output = Command::new(binary)
        .current_dir(workspace)
        .args([
            "--repository",
            &workspace.display().to_string(),
            "log",
            "--no-graph",
            "-r",
            "@",
            "-T",
            "if(empty, parents.map(|p| p.commit_id()).join(\",\"), \"dirty\")",
        ])
        .output()
        .context("verifying review-guide workspace SHA")?;
    ensure!(
        output.status.success(),
        "could not verify review-guide checkout: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    ensure!(
        String::from_utf8_lossy(&output.stdout).trim() == packet.head_sha,
        "review-guide checkout does not match pinned head {} (got {})",
        packet.head_sha,
        String::from_utf8_lossy(&output.stdout).trim()
    );
    for sha in [&packet.merge_base_sha, &packet.head_sha] {
        ensure!(
            git(workspace, &["cat-file", "-t", sha])? == b"commit\n",
            "comparison revision is not a local commit"
        );
    }
    Ok(boss_conflict_diagnosis::resolve_git_dir(workspace)?)
}

/// Read the object, not the working file. cat-file does not invoke diff drivers,
/// filters, hooks, a pager, credentials, or network fetching.
fn range_exists(workspace: &Path, sha: &str, path: &str, start: u32, end: u32) -> Result<()> {
    require_sha(sha)?;
    ensure!(boss_review_guide::valid_linked_path(path), "invalid repository path");
    let object = format!("{sha}:{path}");
    let size = String::from_utf8(git(workspace, &["cat-file", "-s", &object])?)?
        .trim()
        .parse::<u64>()?;
    ensure!(
        size <= 16 * 1024 * 1024,
        "linked source exceeds 16 MiB validation limit"
    );
    let blob = git(workspace, &["cat-file", "blob", &object])?;
    ensure!(
        boss_review_guide::linked_range_ok(path, start, end, &blob),
        "linked range does not exist in textual source"
    );
    Ok(())
}

pub fn validate(
    workspace: &Path,
    packet: &SourcePacket,
    raw: &str,
    check_policy: ConciseCheckPolicy,
) -> Result<boss_review_guide::ValidatedGuide> {
    let failures = std::cell::RefCell::new(Vec::new());
    boss_review_guide::validate_guide_output_with_resolver(raw, packet, check_policy, |sha, path, start, end| {
        match range_exists(workspace, sha, path, start, end) {
            Ok(()) => true,
            Err(error) => {
                failures.borrow_mut().push(format!("{sha}:{path}: {error:#}"));
                false
            }
        }
    })
    .map_err(|issues| {
        let mut reasons = issues.iter().map(ToString::to_string).collect::<Vec<_>>();
        reasons.extend(failures.into_inner());
        anyhow::anyhow!(reasons.join("; "))
    })
}
