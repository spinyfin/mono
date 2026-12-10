//! Content-keyed cache of already-built Bazel tool executables.
//!
//! This is the public face of [`crate::dispatch_cache`]: the same key, the same
//! on-disk layout, and the same staged binaries. Checkleft's formatter
//! resolution uses it so a warm rustfmt or buildifier is served without asking
//! the workspace Bazel server.

use std::path::{Path, PathBuf};

use crate::build_env::compute_env_key;
use crate::cache::cache_root_from_env;
use crate::dispatch_cache::{self, CACHE_VERSION};

const NO_CACHE_ENV: &str = "REPOBIN_NO_DISPATCH_CACHE";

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
    let env_key = compute_env_key(CACHE_VERSION, repo_root, target, build_flags, startup_flags)?;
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
    let env_key = compute_env_key(CACHE_VERSION, repo_root, target, build_flags, startup_flags)?;
    let inputs = dispatch_cache::collect_witnesses_and_globs(repo_root, target, &[])?;
    dispatch_cache::record_snapshot_in(cache_root, target, &env_key, executable, &inputs)
        .ok()
        .flatten()
}

/// Digest of the build environment for `target`, or `None` when a stamped
/// build cannot be keyed.
pub fn env_key(repo_root: &Path, target: &str, build_flags: &[String], startup_flags: &[String]) -> Option<String> {
    compute_env_key(CACHE_VERSION, repo_root, target, build_flags, startup_flags)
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
    fn lockfile_edit_misses_the_cached_external_tool() {
        let temp = TempDir::new().unwrap();
        let cache = temp.path().join("cache");
        let repo = temp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        fs::write(repo.join("MODULE.bazel"), "module(name = \"m\")\n").unwrap();
        fs::write(repo.join("MODULE.bazel.lock"), "{}\n").unwrap();
        let target = "@rules_rust//tools/upstream_wrapper:rustfmt";
        let exe = repo.join("bazel-bin/rustfmt");
        touch_exe(&exe, "binary");

        record(&cache, &repo, target, &[], &[], &exe).expect("record");
        assert!(lookup(&cache, &repo, target, &[], &[]).is_some());

        fs::write(repo.join("MODULE.bazel.lock"), "{}\n# changed\n").unwrap();
        assert!(lookup(&cache, &repo, target, &[], &[]).is_none());
    }
}
