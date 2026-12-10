//! Content-keyed cache of already-built Bazel tool executables.
//!
//! This is the public face of [`crate::dispatch_cache`]: the same key, the same
//! on-disk layout, and the same staged binaries. Checkleft's formatter
//! resolution uses it so a warm rustfmt or buildifier is served without asking
//! the workspace Bazel server.
//!
//! The key hashes complete direct-module lockfile objects, conservatively
//! using the whole lockfile for generated repositories or aliases. A lockfile-only
//! rebase that rewrites unrelated facts is then a hit. Cache misses build
//! into a dedicated output base so they do not share the workspace Bazel
//! server (and do not wait on, or drop the analysis cache of, an in-flight
//! `bazel test`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::bazel::{DEDICATED_MAX_IDLE_SECS, extra_bazel_startup_flags};
use crate::build_env::{compute_external_tool_env_key, file_sha256, repo_identity};
use crate::cache::cache_root_from_env;
use crate::dispatch_cache::{self, CACHE_VERSION, CollectedInputs};

const NO_CACHE_ENV: &str = "REPOBIN_NO_DISPATCH_CACHE";
const NO_DEDICATED_OUTPUT_BASE_ENV: &str = "REPOBIN_NO_DEDICATED_OUTPUT_BASE";
/// Separate from repobin's `bazel-output-base` so a `checkleft_opt` rebuild
/// after a lockfile change does not serialize formatter resolution.
const TOOL_OUTPUT_BASE_DIR: &str = "checkleft-tool-output-base";

/// Cache root used by both `repobin exec` and checkleft, or `None` when the
/// cache is disabled or no cache directory can be resolved.
pub fn cache_root() -> Option<PathBuf> {
    if std::env::var_os(NO_CACHE_ENV).is_some() {
        return None;
    }
    cache_root_from_env().ok()
}

/// Return a previously staged executable for `target` when every input that
/// decides what the label resolves to still matches.
pub fn lookup(
    cache_root: &Path,
    repo_root: &Path,
    target: &str,
    build_flags: &[String],
    startup_flags: &[String],
) -> Option<PathBuf> {
    let env_key = compute_external_tool_env_key(CACHE_VERSION, repo_root, target, build_flags, startup_flags)?;
    match dispatch_cache::lookup_outcome_in(cache_root, repo_root, target, &env_key) {
        dispatch_cache::LookupOutcome::Hit(path) => Some(path),
        dispatch_cache::LookupOutcome::MissingCachedBinary { .. } | dispatch_cache::LookupOutcome::Miss => None,
    }
}

/// Stage `executable` under the content key for `target`. External-repository
/// labels are witnessed by the workspace module files; a missing executable or
/// empty witness set is a no-op.
pub fn record(
    cache_root: &Path,
    repo_root: &Path,
    target: &str,
    build_flags: &[String],
    startup_flags: &[String],
    executable: &Path,
) -> Option<PathBuf> {
    let env_key = compute_external_tool_env_key(CACHE_VERSION, repo_root, target, build_flags, startup_flags)?;
    let inputs = collect_external_tool_witnesses(repo_root)?;
    dispatch_cache::record_snapshot_in(cache_root, target, &env_key, executable, &inputs)
        .ok()
        .flatten()
}

/// Digest of the build environment for `target`, or `None` when a stamped
/// build cannot be keyed.
pub fn env_key(repo_root: &Path, target: &str, build_flags: &[String], startup_flags: &[String]) -> Option<String> {
    compute_external_tool_env_key(CACHE_VERSION, repo_root, target, build_flags, startup_flags)
}

/// Workspace files that decide an external tool's identity without the whole
/// lockfile. `MODULE.bazel.lock` is folded into the env key as a per-module
/// pin instead, so a lockfile-only rebase that does not touch this module
/// still hits.
fn collect_external_tool_witnesses(repo_root: &Path) -> Option<CollectedInputs> {
    let mut witnesses = BTreeMap::new();
    for root_file in ["MODULE.bazel", "WORKSPACE.bazel", "WORKSPACE", "WORKSPACE.bzlmod"] {
        if repo_root.join(root_file).is_file() {
            witnesses.insert(root_file.to_string(), file_sha256(&repo_root.join(root_file))?);
        }
    }
    if witnesses.is_empty() {
        return None;
    }
    Some(CollectedInputs {
        witnesses,
        glob_packages: BTreeMap::new(),
    })
}

/// Startup flags that send a cold tool resolution to a dedicated Bazel output
/// base. Empty in CI (`CI_BAZEL_STARTUP_FLAGS` set) and when dedicated bases
/// are disabled, so those invocations keep sharing the step's daemon.
pub fn resolution_startup_flags(repo_root: &Path) -> Vec<String> {
    let ci = extra_bazel_startup_flags();
    if !ci.is_empty() {
        return ci;
    }
    if std::env::var_os(NO_DEDICATED_OUTPUT_BASE_ENV).is_some_and(|v| !v.is_empty()) {
        return Vec::new();
    }
    match dedicated_tool_output_base(repo_root) {
        Some(output_base) => vec![
            format!("--output_base={}", output_base.display()),
            DEDICATED_MAX_IDLE_SECS.to_string(),
        ],
        None => Vec::new(),
    }
}

fn dedicated_tool_output_base(repo_root: &Path) -> Option<PathBuf> {
    cache_root().map(|root| root.join(TOOL_OUTPUT_BASE_DIR).join(repo_identity(repo_root)))
}

/// Lock only the output base actually selected by resolution_startup_flags.
/// Held across build, cquery and staging, bounded by the caller's check deadline.
/// CI startup flags and disabled dedicated bases do not acquire this lock.
pub fn hold_resolution_output_base(
    repo_root: &Path,
    target: &str,
    timeout: std::time::Duration,
) -> Result<Option<ResolutionLock>, crate::app::RepobinError> {
    let Some(output_base) = dedicated_tool_output_base(repo_root) else {
        return Ok(None);
    };
    let expected = format!("--output_base={}", output_base.display());
    if !extra_bazel_startup_flags().is_empty() || !resolution_startup_flags(repo_root).contains(&expected) {
        return Ok(None);
    }
    let Some(root) = cache_root() else { return Ok(None) };
    let inner = dispatch_cache::acquire_output_base_lock_until(
        &root,
        &output_base,
        target,
        Some(std::time::Instant::now() + timeout),
    )?;
    Ok(Some(ResolutionLock { _inner: inner }))
}

/// Guard for [`hold_resolution_output_base`]. Dropping it releases the lock.
pub struct ResolutionLock {
    _inner: dispatch_cache::BuildLock,
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    use tempfile::TempDir;

    use super::{lookup, record};

    fn touch_exe(path: &Path, contents: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, contents).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn external_tool_hits_after_record_without_the_workspace_binary() {
        let temp = TempDir::new().unwrap();
        let cache = temp.path().join("cache");
        let repo = temp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        fs::write(repo.join("MODULE.bazel"), "module(name = \"m\")\n").unwrap();
        fs::write(repo.join("MODULE.bazel.lock"), "{}\n").unwrap();
        let target = "@buildifier_prebuilt//:buildifier";
        let exe = repo.join("bazel-bin/external/buildifier");
        touch_exe(&exe, "#!/bin/sh\necho buildifier\n");

        let staged = record(&cache, &repo, target, &[], &[], &exe).expect("record");
        fs::remove_file(&exe).unwrap();

        let hit = lookup(&cache, &repo, target, &[], &[]).expect("warm hit");
        assert_eq!(hit, staged);
        assert_eq!(fs::read_to_string(&hit).unwrap(), "#!/bin/sh\necho buildifier\n");
    }

    #[test]
    fn unrelated_lockfile_edit_hits_the_cached_external_tool() {
        let temp = TempDir::new().unwrap();
        let cache = temp.path().join("cache");
        let repo = temp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        fs::write(repo.join("MODULE.bazel"), "module(name = \"m\")\n").unwrap();
        fs::write(
            repo.join("MODULE.bazel.lock"),
            "{\n  \"other\": 1,\n  \"modules/rules_rust/0.1\": \"abc\"\n}\n",
        )
        .unwrap();
        let target = "@rules_rust//tools/upstream_wrapper:rustfmt";
        let exe = repo.join("bazel-bin/rustfmt");
        touch_exe(&exe, "binary");

        let staged = record(&cache, &repo, target, &[], &[], &exe).expect("record");
        assert!(lookup(&cache, &repo, target, &[], &[]).is_some());

        fs::write(
            repo.join("MODULE.bazel.lock"),
            "{\n  \"other\": 2,\n  \"modules/rules_rust/0.1\": \"abc\"\n}\n",
        )
        .unwrap();
        let hit = lookup(&cache, &repo, target, &[], &[]).expect("unrelated lockfile facts must still hit");
        assert_eq!(hit, staged);
    }

    #[test]
    fn lockfile_edit_that_changes_the_module_misses_the_cached_external_tool() {
        let temp = TempDir::new().unwrap();
        let cache = temp.path().join("cache");
        let repo = temp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        fs::write(repo.join("MODULE.bazel"), "module(name = \"m\")\n").unwrap();
        fs::write(
            repo.join("MODULE.bazel.lock"),
            "{\n  \"modules/rules_rust/0.1\": \"abc\"\n}\n",
        )
        .unwrap();
        let target = "@rules_rust//tools/upstream_wrapper:rustfmt";
        let exe = repo.join("bazel-bin/rustfmt");
        touch_exe(&exe, "binary");

        record(&cache, &repo, target, &[], &[], &exe).expect("record");
        assert!(lookup(&cache, &repo, target, &[], &[]).is_some());

        fs::write(
            repo.join("MODULE.bazel.lock"),
            "{\n  \"modules/rules_rust/0.1\": \"def\"\n}\n",
        )
        .unwrap();
        assert!(
            lookup(&cache, &repo, target, &[], &[]).is_none(),
            "changing the module's own lockfile pin must miss"
        );
    }

    #[test]
    fn module_bazel_edit_misses_the_cached_external_tool() {
        let temp = TempDir::new().unwrap();
        let cache = temp.path().join("cache");
        let repo = temp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        fs::write(repo.join("MODULE.bazel"), "module(name = \"m\")\n").unwrap();
        fs::write(repo.join("MODULE.bazel.lock"), "{}\n").unwrap();
        let target = "@buildifier_prebuilt//:buildifier";
        let exe = repo.join("bazel-bin/buildifier");
        touch_exe(&exe, "binary");

        record(&cache, &repo, target, &[], &[], &exe).expect("record");
        fs::write(
            repo.join("MODULE.bazel"),
            "module(name = \"m\")\nbazel_dep(name = \"x\")\n",
        )
        .unwrap();
        assert!(lookup(&cache, &repo, target, &[], &[]).is_none());
    }
}
