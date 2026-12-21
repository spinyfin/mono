//! Main evidence from immutable Git objects, independent of compare response limits.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::source::{BinaryChange, FileEvidence, FilePatch, PrDiff, SourceError};

pub struct SnapshotRequest<'a> {
    pub pr_url: &'a str,
    pub repository: &'a str,
    pub base: &'a str,
    pub head: &'a str,
}

#[async_trait::async_trait]
pub trait MainSnapshotSource: Send + Sync {
    /// Return the complete diff of the pinned objects, after verifying ancestry.
    async fn snapshot(&self, request: &SnapshotRequest<'_>) -> Result<String, SourceError>;
}

fn launch_error(error: std::io::Error) -> SourceError {
    let detail = format!("cannot start main snapshot Git command: {error}");
    match error.kind() {
        std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied => SourceError::Incomplete(detail),
        _ => SourceError::Fetch(detail),
    }
}

/// Read only immutable objects in an already prepared workspace. No checkout,
/// ref updates, external diff drivers, text conversions, or network access.
pub async fn read_workspace_snapshot(workspace: &Path, base: &str, head: &str) -> Result<String, SourceError> {
    for sha in [base, head] {
        if sha.len() != 40 || !sha.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(SourceError::Incomplete("main snapshot requires full commit IDs".into()));
        }
    }
    let git_dir = boss_conflict_diagnosis::resolve_git_dir(workspace)
        .map_err(|error| SourceError::Incomplete(format!("cannot locate snapshot objects: {error}")))?;
    let run = |args: &[&str]| {
        let mut command = tokio::process::Command::new("git");
        command
            .arg("--git-dir")
            .arg(&git_dir)
            .args(args)
            .current_dir(workspace)
            .env("GIT_TERMINAL_PROMPT", "0")
            .kill_on_drop(true);
        command
    };
    let ancestry = run(&["merge-base", "--is-ancestor", base, head])
        .output()
        .await
        .map_err(launch_error)?;
    if !ancestry.status.success() {
        return Err(SourceError::Incomplete(format!(
            "cannot verify main ancestry {base}..{head}: exit {:?}: {}",
            ancestry.status.code(),
            String::from_utf8_lossy(&ancestry.stderr)
        )));
    }
    let output = run(&[
        "-c",
        "core.quotePath=true",
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
        "--ignore-submodules=none",
        "--full-index",
        "--find-renames",
        "--no-relative",
        "--src-prefix=a/",
        "--dst-prefix=b/",
        "--unified=3",
        base,
        head,
        "--",
    ])
    .output()
    .await
    .map_err(launch_error)?;
    if !output.status.success() {
        return Err(SourceError::Incomplete(format!(
            "cannot read main objects {base}..{head}: exit {:?}: {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    String::from_utf8(output.stdout)
        .map_err(|error| SourceError::Incomplete(format!("main diff contains unsupported non-UTF-8 text: {error}")))
}

pub(crate) fn parse_snapshot(
    text: &str,
    base: &str,
    head: &str,
    paths: &BTreeSet<&str>,
) -> Result<PrDiff, SourceError> {
    let parsed = crate::diff_text::parse_unified_diff(text)?;
    let mut files = Vec::new();
    let mut positioned_patches = BTreeMap::new();
    for (path, section) in parsed {
        if !paths.contains(path.as_str())
            && !section
                .identity
                .previous_path
                .as_deref()
                .is_some_and(|p| paths.contains(p))
        {
            continue;
        }
        if section.mode_changed {
            return Err(SourceError::Incomplete(format!(
                "main changed file mode or type for {path}"
            )));
        }
        let pure_rename = section.similarity == Some(100) && section.identity.previous_path.is_some();
        let patch = match section.patch {
            Some(patch) => {
                let normalized = boss_engine_unified_patch::normalize(&patch, None)
                    .map_err(|error| SourceError::Incomplete(format!("{path}: {error}")))?;
                positioned_patches.insert(path.clone(), patch);
                normalized
            }
            // Empty added/deleted files have an index header but no hunks.
            None if section.is_binary
                || pure_rename
                || section.identity.blob_sha.as_deref() == Some("e69de29bb2d1d6434b8b29ae775ad8c2e48c5391") =>
            {
                String::new()
            }
            None => return Err(SourceError::Incomplete(format!("no complete main patch for {path}"))),
        };
        files.push(FilePatch {
            path,
            previous_path: section.identity.previous_path,
            status: section.identity.status.into(),
            patch,
            evidence: FileEvidence {
                blob_sha: section.identity.blob_sha,
                binary: section.is_binary.then_some(BinaryChange { size_bytes: None }),
                pure_rename_verified: pure_rename && !section.is_binary,
            },
        });
    }
    Ok(PrDiff {
        merge_base: base.into(),
        head: head.into(),
        files,
        positioned_patches,
    })
}
