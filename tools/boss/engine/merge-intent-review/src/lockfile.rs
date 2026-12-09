//! Positive verification of generated lockfiles in post-repair PR heads.
//!
//! Instead of skipping a lockfile whose text patch GitHub omitted or whose hunk
//! changed across a rebase, the verifier snapshots the committed lockfile from
//! the repaired checkout, regenerates it from the merged manifests (seeded from
//! the repaired PR's merge base), requires byte-for-byte equality, and restores
//! the working tree before returning.

use std::collections::BTreeMap;
use std::path::{Component, Path};

use async_trait::async_trait;
use boss_deterministic_resolvers::{ConflictedFile, RegistryResolution, ResolverRegistry};

/// Inputs identifying the repaired commit and the generated lockfiles to verify.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockfileVerifyRequest {
    pub pr_url: String,
    pub base_repository: String,
    pub merge_base: String,
    pub repaired_head: String,
    pub lockfiles: Vec<String>,
}

/// Outcome of positive lockfile regeneration verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LockfileVerification {
    /// Every requested lockfile regenerated cleanly and equaled the committed bytes.
    Verified,
    /// A lockfile differed from its regenerated output or failed regeneration.
    /// Blocks automatic merge continuation and requires human review.
    Rejected(String),
    /// Transient infrastructure failure preparing the verification checkout.
    /// Retried under the bounded transient review budget; never authorizes a merge.
    Transient(String),
}

#[async_trait]
pub trait LockfileVerifier: Send + Sync {
    async fn verify(&self, request: &LockfileVerifyRequest) -> LockfileVerification;
}

/// Verify `lockfiles` inside `workspace_path` (positioned on the repaired head)
/// using the built-in generated-lockfile resolvers seeded from `merge_base`.
pub async fn verify_lockfiles_at_merge_base(
    workspace_path: &Path,
    merge_base: &str,
    lockfiles: &[String],
) -> LockfileVerification {
    let resolvers = ResolverRegistry::with_lockfile_builtins_from_base(merge_base);
    verify_lockfiles_in_workspace(workspace_path, &resolvers, lockfiles).await
}

/// Verify `lockfiles` inside `workspace_path` (already positioned on the
/// repaired head) using `resolvers` (normally seeded from `merge_base`).
///
/// Snapshots every target lockfile before invoking any resolver so a tool side
/// effect (for example `bazel run` touching `MODULE.bazel.lock` while updating
/// `Cargo.lock`) can never overwrite an unverified lockfile's committed bytes,
/// and unconditionally restores all snapshotted files before returning so a
/// leased workspace is left clean.
pub(crate) async fn verify_lockfiles_in_workspace(
    workspace_path: &Path,
    resolvers: &ResolverRegistry,
    lockfiles: &[String],
) -> LockfileVerification {
    let mut ordered: Vec<String> = lockfiles.to_vec();
    // Verify package-manager and Cargo lockfiles before `MODULE.bazel.lock`,
    // which records `Cargo.lock` inputs under Bzlmod Rust rules.
    ordered.sort_by(|a, b| lockfile_order_key(a).cmp(&lockfile_order_key(b)));
    ordered.dedup();

    for path in &ordered {
        if !is_safe_relative_path(path) {
            return LockfileVerification::Rejected(format!("refusing unsafe lockfile path `{path}`"));
        }
    }

    let mut committed: BTreeMap<String, Option<Vec<u8>>> = BTreeMap::new();
    for path in &ordered {
        let full_path = workspace_path.join(path);
        match std::fs::read(&full_path) {
            Ok(bytes) => {
                committed.insert(path.clone(), Some(bytes));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                committed.insert(path.clone(), None);
            }
            Err(err) => {
                return LockfileVerification::Transient(format!(
                    "could not read committed {path} for regeneration check: {err}"
                ));
            }
        }
    }

    let mut restore = RestoreOnDrop {
        workspace_path,
        committed: &committed,
        finished: false,
    };
    for path in &ordered {
        let file = ConflictedFile {
            path: path.clone(),
            marker_count: None,
            shape: "content".to_owned(),
        };
        let resolution = resolvers.resolve_all(workspace_path, &[file]).await;
        match resolution {
            RegistryResolution::Declined { declined, failed, .. } => {
                let reason = failed
                    .first()
                    .map(|entry| single_line(&entry.reason, 240))
                    .or_else(|| declined.first().map(|entry| single_line(&entry.reason, 240)))
                    .unwrap_or_else(|| "regeneration did not complete".to_owned());
                let outcome = if failed
                    .first()
                    .is_some_and(|entry| is_infrastructure_failure(&entry.reason))
                {
                    LockfileVerification::Transient(format!(
                        "could not verify generated lockfile {path} by regeneration: {reason}"
                    ))
                } else {
                    LockfileVerification::Rejected(format!(
                        "could not verify generated lockfile {path} by regeneration: {reason}"
                    ))
                };
                return finish_with_restore(&mut restore, outcome);
            }
            RegistryResolution::AllResolved(_) => {
                let regenerated = match std::fs::read(workspace_path.join(path)) {
                    Ok(bytes) => bytes,
                    Err(err) => {
                        return finish_with_restore(
                            &mut restore,
                            LockfileVerification::Rejected(format!("could not read regenerated {path}: {err}")),
                        );
                    }
                };
                let expected = committed.get(path).and_then(Option::as_deref);
                if expected != Some(regenerated.as_slice()) {
                    let detail = describe_mismatch(path, expected, &regenerated);
                    return finish_with_restore(&mut restore, LockfileVerification::Rejected(detail));
                }
            }
        }
    }

    finish_with_restore(&mut restore, LockfileVerification::Verified)
}

struct RestoreOnDrop<'a> {
    workspace_path: &'a Path,
    committed: &'a BTreeMap<String, Option<Vec<u8>>>,
    finished: bool,
}

impl Drop for RestoreOnDrop<'_> {
    fn drop(&mut self) {
        if !self.finished {
            let _ = restore_committed(self.workspace_path, self.committed);
        }
    }
}

fn finish_with_restore(restore: &mut RestoreOnDrop<'_>, outcome: LockfileVerification) -> LockfileVerification {
    let restored = restore_committed(restore.workspace_path, restore.committed);
    restore.finished = true;
    if restored {
        return outcome;
    }
    match outcome {
        LockfileVerification::Verified => LockfileVerification::Transient(
            "lockfile verification could not restore committed files; workspace left dirty".to_owned(),
        ),
        other => other,
    }
}

fn is_infrastructure_failure(reason: &str) -> bool {
    let lower = reason.to_ascii_lowercase();
    [
        "failed to spawn",
        "failed to query remote execution",
        "connection refused",
        "connection reset",
        "network is unreachable",
        "temporary failure in name resolution",
        "could not resolve host",
        "no such host",
        "unavailable: channel closed",
        "broken pipe",
    ]
    .iter()
    .any(|signal| lower.contains(signal))
}

fn lockfile_order_key(path: &str) -> (u8, &str) {
    let is_bazel_lock = Path::new(path).file_name().and_then(|name| name.to_str()) == Some("MODULE.bazel.lock");
    (u8::from(is_bazel_lock), path)
}

fn is_safe_relative_path(path: &str) -> bool {
    let candidate = Path::new(path);
    !path.is_empty()
        && !candidate.is_absolute()
        && candidate
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

pub(crate) fn restore_committed(workspace_path: &Path, committed: &BTreeMap<String, Option<Vec<u8>>>) -> bool {
    let mut ok = true;
    for (path, snapshot) in committed {
        let full_path = workspace_path.join(path);
        match snapshot {
            Some(bytes) => {
                let unchanged = std::fs::read(&full_path).is_ok_and(|current| current == *bytes);
                if !unchanged && let Err(err) = std::fs::write(&full_path, bytes) {
                    tracing::error!(
                        path,
                        error = %err,
                        "merge-intent lockfile verification: failed to restore committed lockfile; workspace is dirty"
                    );
                    ok = false;
                }
            }
            None => {
                if full_path.exists()
                    && let Err(err) = std::fs::remove_file(&full_path)
                {
                    tracing::error!(
                        path,
                        error = %err,
                        "merge-intent lockfile verification: failed to remove regenerated lockfile; workspace is dirty"
                    );
                    ok = false;
                }
            }
        }
    }
    ok
}

fn single_line(text: &str, max_chars: usize) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match collapsed.char_indices().nth(max_chars) {
        Some((cut, _)) => format!("{}...", &collapsed[..cut]),
        None => collapsed,
    }
}

fn describe_mismatch(path: &str, committed: Option<&[u8]>, regenerated: &[u8]) -> String {
    let Some(committed) = committed else {
        return format!(
            "committed {path} was deleted, but regenerating from the merged manifests produced {} bytes",
            regenerated.len()
        );
    };

    if let (Ok(committed_str), Ok(regenerated_str)) = (std::str::from_utf8(committed), std::str::from_utf8(regenerated))
    {
        let committed_lines: Vec<&str> = committed_str.lines().collect();
        let regenerated_lines: Vec<&str> = regenerated_str.lines().collect();
        let shared = committed_lines.len().min(regenerated_lines.len());
        for idx in 0..shared {
            if committed_lines[idx] != regenerated_lines[idx] {
                let line_no = idx + 1;
                return format!(
                    "committed {path} does not match regenerated lockfile at line {line_no} (committed `{}`, regenerated `{}`)",
                    single_line(committed_lines[idx], 80),
                    single_line(regenerated_lines[idx], 80),
                );
            }
        }
        if committed_lines.len() != regenerated_lines.len() {
            let line_no = shared + 1;
            return if committed_lines.len() > regenerated_lines.len() {
                format!(
                    "committed {path} does not match regenerated lockfile: committed has {} lines vs regenerated {} lines (extra line {line_no}: `{}`)",
                    committed_lines.len(),
                    regenerated_lines.len(),
                    single_line(committed_lines[shared], 80),
                )
            } else {
                format!(
                    "committed {path} does not match regenerated lockfile: committed has {} lines vs regenerated {} lines (missing line {line_no}: `{}`)",
                    committed_lines.len(),
                    regenerated_lines.len(),
                    single_line(regenerated_lines[shared], 80),
                )
            };
        }
        return format!(
            "committed {path} does not match regenerated lockfile: line endings or trailing newline differ (committed {} bytes vs regenerated {} bytes)",
            committed.len(),
            regenerated.len(),
        );
    }

    let first_diff = committed
        .iter()
        .zip(regenerated.iter())
        .position(|(a, b)| a != b)
        .unwrap_or_else(|| committed.len().min(regenerated.len()));
    format!(
        "committed {path} does not match regenerated lockfile at byte {first_diff} (committed {} bytes vs regenerated {} bytes)",
        committed.len(),
        regenerated.len(),
    )
}
