use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::app::RepobinError;
use crate::build_env::{file_sha256, hex_digest, list_package_files, parse_bazelignore, slash_path, update_framed};
use crate::cache::lock_exclusive_file;

// v5: content-addressed cross-workspace binary cache.
//   - Manifests store repo-relative witness paths + SHA-256 digests and package
//     glob listings rather than workspace-absolute paths or mtimes.
//   - Built executables are copied into `<cache_root>/binaries/<content_key>/bin`
//     so workspaces with identical tool inputs share one cached binary without
//     invoking Bazel and without depending on any workspace's `bazel-out/`.
pub(crate) const CACHE_VERSION: u32 = 5;
const MANIFESTS_SUBDIR: &str = "manifests";
const BINARIES_SUBDIR: &str = "binaries";
const LOCKS_SUBDIR: &str = "locks";
const CACHE_INDEX_LOCK_FILE: &str = "cache-index.lock";
const CACHED_BIN_NAME: &str = "bin";
const MAX_MANIFEST_ENTRIES: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ManifestFile {
    version: u32,
    target: String,
    entries: Vec<ManifestEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ManifestEntry {
    env_key: String,
    content_key: String,
    /// Sorted repo-relative file path -> lowercase hex sha256.
    witnesses: BTreeMap<String, String>,
    /// Sorted repo-relative package dir -> sorted non-subpackage relative file
    /// list for every witnessed package whose BUILD/BUILD.bazel calls `glob(`.
    #[serde(default)]
    glob_packages: BTreeMap<String, Vec<String>>,
    /// True when the target has non-trivial runfiles materialized alongside
    /// `binaries/<content_key>/bin` as `bin.runfiles/` and `bin.runfiles_manifest`.
    #[serde(default)]
    has_runfiles: bool,
}

#[derive(Debug)]
pub struct BuildLock {
    _file: crate::cache::LockedFile,
}

/// Identity of one build single-flight: the workspace-level `env_key` plus the
/// checkout it is built from.
///
/// `env_key` deliberately excludes the tool's own sources (those are folded into
/// the content key only after a Bazel source query), so keying the lock on it
/// alone would serialise two checkouts of the same target that cannot share a
/// build anyway. Adding the checkout path keeps different checkouts parallel;
/// concurrent misses from the *same* checkout still share one build.
pub fn build_lock_id(env_key: &str, repo_root: &Path) -> String {
    let mut hasher = Sha256::new();
    update_framed(&mut hasher, "env_key", env_key.as_bytes());
    update_framed(&mut hasher, "repo_root", repo_root.as_os_str().as_encoded_bytes());
    hex_digest(hasher)
}

/// Acquire an exclusive cross-process lock for one [`build_lock_id`].
///
/// Misses with a different id do not wait on each other here. Whether their
/// Bazel invocations may overlap is decided separately by
/// [`acquire_output_base_lock`].
///
/// Lock files are empty and one is created per distinct id; they are not
/// pruned. Unlinking a lock file another process has already opened would let
/// two holders lock different inodes, so the (tiny) growth is accepted instead.
pub fn acquire_build_lock(cache_root: &Path, lock_id: &str, target: &str) -> Result<BuildLock, RepobinError> {
    let locks_dir = cache_root.join(LOCKS_SUBDIR);
    let lock_file_name = format!("build-{lock_id}.lock");
    let label = format!("build of {target}");
    let file = lock_exclusive_file(&locks_dir, &lock_file_name, Some(&label))?;
    Ok(BuildLock { _file: file })
}

/// Acquire an exclusive lock scoped to one Bazel output base.
///
/// A shared output base is bound to a single workspace path and its
/// `bazel-out` tree is overwritten by whichever checkout built last. The
/// sequence build -> resolve executable -> copy into the content-addressed
/// cache is therefore only correct if no other checkout builds into the same
/// output base in between. Hold this lock across that whole sequence. Builds
/// that use distinct output bases (CI's per-agent daemons) never contend.
pub fn acquire_output_base_lock(
    cache_root: &Path,
    output_base: &Path,
    target: &str,
) -> Result<BuildLock, RepobinError> {
    acquire_output_base_lock_until(cache_root, output_base, target, None)
}

pub(crate) fn acquire_output_base_lock_until(
    cache_root: &Path,
    output_base: &Path,
    target: &str,
    deadline: Option<std::time::Instant>,
) -> Result<BuildLock, RepobinError> {
    let mut hasher = Sha256::new();
    // Plain SHA-256 of the path bytes: the bootstrap shim derives the same file
    // name with `printf %s <path> | sha256sum`, so both share one lock.
    hasher.update(output_base.as_os_str().as_encoded_bytes());
    let lock_file_name = format!("output-base-{}.lock", hex_digest(hasher));
    let label = format!("shared Bazel output base for {target}");
    let file = crate::cache::lock_exclusive_file_until(
        &cache_root.join(LOCKS_SUBDIR),
        &lock_file_name,
        |path| {
            eprintln!("repobin: waiting for {label} lock at {}", path.display());
        },
        deadline,
    )?;
    Ok(BuildLock { _file: file })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LookupOutcome {
    Hit(PathBuf),
    MissingCachedBinary { path: PathBuf },
    Miss,
}

pub fn lookup_outcome_in(cache_root: &Path, repo_root: &Path, target: &str, env_key: &str) -> LookupOutcome {
    let manifest_file_path = manifest_path(cache_root, target);
    let Ok(raw) = fs::read(&manifest_file_path) else {
        return LookupOutcome::Miss;
    };
    let Ok(manifest) = serde_json::from_slice::<ManifestFile>(&raw) else {
        return LookupOutcome::Miss;
    };

    if manifest.version != CACHE_VERSION || manifest.target != target {
        return LookupOutcome::Miss;
    }

    let bazelignore = parse_bazelignore(repo_root);
    let mut sha_memo: HashMap<String, Option<String>> = HashMap::new();
    let mut glob_memo: HashMap<String, Option<Vec<String>>> = HashMap::new();
    let mut first_missing: Option<PathBuf> = None;

    for entry in &manifest.entries {
        if entry.env_key != env_key || entry.witnesses.is_empty() {
            continue;
        }

        let globs_match = entry.glob_packages.iter().all(|(pkg_dir, expected_files)| {
            let actual = glob_memo
                .entry(pkg_dir.clone())
                .or_insert_with(|| list_package_files(repo_root, pkg_dir, &bazelignore));
            actual.as_ref() == Some(expected_files)
        });
        if !globs_match {
            continue;
        }

        let witnesses_match = entry.witnesses.iter().all(|(rel_path, expected_sha)| {
            if !is_safe_rel_path(rel_path) {
                return false;
            }
            let actual = sha_memo
                .entry(rel_path.clone())
                .or_insert_with(|| file_sha256(&repo_root.join(rel_path)));
            actual.as_ref() == Some(expected_sha)
        });
        if !witnesses_match {
            continue;
        }

        let expected_content_key = compute_content_key(&entry.env_key, &entry.witnesses, &entry.glob_packages);
        if expected_content_key != entry.content_key {
            continue;
        }

        let bin = binary_path(cache_root, &entry.content_key);
        if !is_executable_file(&bin) {
            first_missing.get_or_insert(bin);
            continue;
        }
        if entry.has_runfiles && !runfiles_dir_for(&bin).is_dir() {
            first_missing.get_or_insert_with(|| runfiles_dir_for(&bin));
            continue;
        }

        return LookupOutcome::Hit(bin);
    }

    match first_missing {
        Some(path) => LookupOutcome::MissingCachedBinary { path },
        None => LookupOutcome::Miss,
    }
}

#[cfg(test)]
pub fn record_in(
    cache_root: &Path,
    repo_root: &Path,
    target: &str,
    env_key: &str,
    executable_path: &Path,
    source_files: &[PathBuf],
) -> Result<Option<PathBuf>, RepobinError> {
    let Some(inputs) = collect_witnesses_and_globs(repo_root, target, source_files) else {
        return Ok(None);
    };
    record_snapshot_in(cache_root, target, env_key, executable_path, &inputs)
}

/// Publish a freshly built binary under a pre-verified input snapshot, then
/// evict any cached binary directories no longer referenced by any manifest.
///
/// Targets with non-trivial sibling `.runfiles` trees or `.runfiles_manifest`
/// entries have their runfiles resolved and materialized into the immutable
/// `binaries/<content_key>/` directory alongside `bin` so concurrent rebuilds
/// in the shared Bazel output base can never overwrite a warm hit's binary or
/// runfiles.
///
/// A short global `locks/cache-index.lock` serializes staging, manifest
/// read-modify-write, and pruning across repositories without holding the
/// global lock across Bazel builds.
pub(crate) fn record_snapshot_in(
    cache_root: &Path,
    target: &str,
    env_key: &str,
    executable_path: &Path,
    inputs: &CollectedInputs,
) -> Result<Option<PathBuf>, RepobinError> {
    record_snapshot_in_with_hook(cache_root, target, env_key, executable_path, inputs, || {})
}

fn record_snapshot_in_with_hook<F: FnOnce()>(
    cache_root: &Path,
    target: &str,
    env_key: &str,
    executable_path: &Path,
    inputs: &CollectedInputs,
    after_stage: F,
) -> Result<Option<PathBuf>, RepobinError> {
    if !executable_path.is_file() || inputs.witnesses.is_empty() {
        return Ok(None);
    }

    let has_runfiles = has_non_trivial_runfiles(executable_path);
    let content_key = compute_content_key(env_key, &inputs.witnesses, &inputs.glob_packages);
    let _index_lock = lock_exclusive_file(&cache_root.join(LOCKS_SUBDIR), CACHE_INDEX_LOCK_FILE, None)?;

    let Some(resolved_bin) = stage_cached_binary(cache_root, &content_key, executable_path, has_runfiles)? else {
        return Ok(None);
    };

    after_stage();

    let mpath = manifest_path(cache_root, target);
    if let Some(parent) = mpath.parent() {
        fs::create_dir_all(parent).map_err(|source| RepobinError::CreateCacheDir {
            path: parent.to_path_buf(),
            source,
        })?;
    }

    let mut manifest = fs::read(&mpath)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<ManifestFile>(&bytes).ok())
        .filter(|m| m.version == CACHE_VERSION && m.target == target)
        .unwrap_or_else(|| ManifestFile {
            version: CACHE_VERSION,
            target: target.to_string(),
            entries: Vec::new(),
        });

    manifest.entries.retain(|existing| existing.content_key != content_key);
    manifest.entries.insert(
        0,
        ManifestEntry {
            env_key: env_key.to_string(),
            content_key,
            witnesses: inputs.witnesses.clone(),
            glob_packages: inputs.glob_packages.clone(),
            has_runfiles,
        },
    );
    manifest.entries.truncate(MAX_MANIFEST_ENTRIES);

    let serialized = serde_json::to_vec(&manifest)
        .map_err(io::Error::other)
        .map_err(|source| RepobinError::WriteCacheMetadata {
            path: mpath.clone(),
            source,
        })?;
    write_atomic(&mpath, &serialized)?;
    prune_unreferenced_binaries(cache_root);

    let validated = crate::bazel::validate_executable(resolved_bin, target)?;
    Ok(Some(validated))
}

fn prune_unreferenced_binaries(cache_root: &Path) {
    let manifests_dir = cache_root.join(MANIFESTS_SUBDIR);
    let binaries_dir = cache_root.join(BINARIES_SUBDIR);
    let Ok(manifest_entries) = fs::read_dir(&manifests_dir) else {
        return;
    };
    let mut referenced = HashSet::new();
    for entry in manifest_entries.filter_map(Result::ok) {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        if let Ok(bytes) = fs::read(&path)
            && let Ok(manifest) = serde_json::from_slice::<ManifestFile>(&bytes)
            && manifest.version == CACHE_VERSION
        {
            for item in manifest.entries {
                referenced.insert(item.content_key);
            }
        }
    }

    let Ok(bin_entries) = fs::read_dir(&binaries_dir) else {
        return;
    };
    for entry in bin_entries.filter_map(Result::ok) {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.starts_with('.') {
            continue;
        }
        if !referenced.contains(name_str) {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

/// Detect whether `executable_path` depends on Bazel runfiles beyond the
/// trivial entries Bazel emits for every binary (the executable itself and
/// `_repo_mapping`).
pub(crate) fn has_non_trivial_runfiles(executable_path: &Path) -> bool {
    let canon_exe = fs::canonicalize(executable_path).unwrap_or_else(|_| executable_path.to_path_buf());

    let mut manifest_os = OsString::from(executable_path.as_os_str());
    manifest_os.push(".runfiles_manifest");
    let manifest_path = PathBuf::from(manifest_os);
    if let Ok(contents) = fs::read_to_string(&manifest_path) {
        for raw_line in contents.lines() {
            let line = raw_line.trim();
            if line.is_empty() {
                continue;
            }
            let (rlocation, target) = match line.split_once(' ') {
                Some((k, v)) => (k, Some(v.trim())),
                None => (line, None),
            };
            if rlocation == "_repo_mapping" {
                continue;
            }
            if let Some(target_str) = target {
                let target_path = Path::new(target_str);
                if target_path == executable_path
                    || fs::canonicalize(target_path).ok().as_deref() == Some(canon_exe.as_path())
                {
                    continue;
                }
            }
            return true;
        }
        return false;
    }

    let mut runfiles_os = OsString::from(executable_path.as_os_str());
    runfiles_os.push(".runfiles");
    let runfiles_dir = PathBuf::from(runfiles_os);
    if !runfiles_dir.is_dir() {
        return false;
    }
    dir_has_non_trivial_runfiles(&runfiles_dir, &canon_exe)
}

fn dir_has_non_trivial_runfiles(dir: &Path, canon_exe: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.filter_map(Result::ok) {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if matches!(name_str.as_ref(), "MANIFEST" | "_repo_mapping") {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_dir() {
            if dir_has_non_trivial_runfiles(&path, canon_exe) {
                return true;
            }
        } else if fs::canonicalize(&path).ok().as_deref() != Some(canon_exe) {
            return true;
        }
    }
    false
}

fn runfiles_dir_for(executable_path: &Path) -> PathBuf {
    let mut os = OsString::from(executable_path.as_os_str());
    os.push(".runfiles");
    PathBuf::from(os)
}

fn runfiles_manifest_for(executable_path: &Path) -> PathBuf {
    let mut os = OsString::from(executable_path.as_os_str());
    os.push(".runfiles_manifest");
    PathBuf::from(os)
}

const MAX_RUNFILES_DEPTH: usize = 64;

/// Copy a file (following symlinks) to `dest`, preserving whether it is
/// executable. Returns `Ok(false)` if the source cannot be read (e.g. broken
/// symlink) so the caller can decline caching without failing execution.
fn copy_materialized_file(source: &Path, dest: &Path, err_path: &Path) -> Result<bool, RepobinError> {
    let Ok(meta) = fs::metadata(source) else {
        return Ok(false);
    };
    if !meta.is_file() {
        return Ok(false);
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|source| RepobinError::CreateCacheDir {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    fs::copy(source, dest).map_err(|source| RepobinError::WriteCacheMetadata {
        path: err_path.to_path_buf(),
        source,
    })?;
    let mode = if meta.permissions().mode() & 0o111 != 0 {
        0o755
    } else {
        0o644
    };
    fs::set_permissions(dest, fs::Permissions::from_mode(mode)).map_err(|source| RepobinError::WriteCacheMetadata {
        path: err_path.to_path_buf(),
        source,
    })?;
    Ok(true)
}

struct MaterializeCtx<'a> {
    final_runfiles_dir: &'a Path,
    manifest_entries: &'a mut BTreeMap<String, PathBuf>,
    err_path: &'a Path,
}

fn copy_materialized_dir(
    source_dir: &Path,
    dest_dir: &Path,
    rel_prefix: &str,
    ctx: &mut MaterializeCtx<'_>,
    depth: usize,
    skip_top_manifest: bool,
) -> Result<bool, RepobinError> {
    if depth > MAX_RUNFILES_DEPTH {
        return Ok(false);
    }
    let Ok(entries) = fs::read_dir(source_dir) else {
        return Ok(false);
    };
    fs::create_dir_all(dest_dir).map_err(|source| RepobinError::CreateCacheDir {
        path: dest_dir.to_path_buf(),
        source,
    })?;
    for entry in entries {
        let Ok(entry) = entry else {
            return Ok(false);
        };
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            return Ok(false);
        };
        if skip_top_manifest && depth == 0 && name_str == "MANIFEST" {
            continue;
        }
        let child_rel = if rel_prefix.is_empty() {
            name_str.to_string()
        } else {
            format!("{rel_prefix}/{name_str}")
        };
        if !is_safe_rel_path(&child_rel) {
            return Ok(false);
        }
        let src_path = entry.path();
        let Ok(meta) = fs::metadata(&src_path) else {
            return Ok(false);
        };
        let dst_path = dest_dir.join(name_str);
        if meta.is_dir() {
            if !copy_materialized_dir(&src_path, &dst_path, &child_rel, ctx, depth + 1, false)? {
                return Ok(false);
            }
        } else if meta.is_file() {
            if !copy_materialized_file(&src_path, &dst_path, ctx.err_path)? {
                return Ok(false);
            }
            ctx.manifest_entries
                .insert(child_rel.clone(), ctx.final_runfiles_dir.join(&child_rel));
        } else {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Resolve and materialize `source_exe`'s runfiles into `staging_runfiles_dir`
/// and emit rewritten `bin.runfiles_manifest` + `bin.runfiles/MANIFEST` files
/// pointing at `final_runfiles_dir`. Returns `Ok(false)` if any runfile cannot
/// be safely materialized (e.g. broken symlink or unsafe path).
fn materialize_runfiles(
    source_exe: &Path,
    staging_runfiles_dir: &Path,
    staging_manifest: &Path,
    final_runfiles_dir: &Path,
    err_path: &Path,
) -> Result<bool, RepobinError> {
    let mut manifest_entries: BTreeMap<String, PathBuf> = BTreeMap::new();
    let src_manifest = runfiles_manifest_for(source_exe);
    if let Ok(contents) = fs::read_to_string(&src_manifest) {
        fs::create_dir_all(staging_runfiles_dir).map_err(|source| RepobinError::CreateCacheDir {
            path: staging_runfiles_dir.to_path_buf(),
            source,
        })?;
        for raw_line in contents.lines() {
            let line = raw_line.trim();
            if line.is_empty() {
                continue;
            }
            let (rlocation, target) = match line.split_once(' ') {
                Some((k, v)) => (k, v.trim()),
                None => (line, ""),
            };
            if rlocation == "MANIFEST" {
                continue;
            }
            if !is_safe_rel_path(rlocation) {
                return Ok(false);
            }
            let dest_path = staging_runfiles_dir.join(rlocation);
            if target.is_empty() {
                if let Some(parent) = dest_path.parent() {
                    fs::create_dir_all(parent).map_err(|source| RepobinError::CreateCacheDir {
                        path: parent.to_path_buf(),
                        source,
                    })?;
                }
                fs::write(&dest_path, b"").map_err(|source| RepobinError::WriteCacheMetadata {
                    path: err_path.to_path_buf(),
                    source,
                })?;
                manifest_entries.insert(rlocation.to_string(), final_runfiles_dir.join(rlocation));
            } else {
                let target_path = Path::new(target);
                let Ok(meta) = fs::metadata(target_path) else {
                    return Ok(false);
                };
                if meta.is_dir() {
                    let mut ctx = MaterializeCtx {
                        final_runfiles_dir,
                        manifest_entries: &mut manifest_entries,
                        err_path,
                    };
                    if !copy_materialized_dir(target_path, &dest_path, rlocation, &mut ctx, 0, false)? {
                        return Ok(false);
                    }
                    manifest_entries.insert(rlocation.to_string(), final_runfiles_dir.join(rlocation));
                } else if meta.is_file() {
                    if !copy_materialized_file(target_path, &dest_path, err_path)? {
                        return Ok(false);
                    }
                    manifest_entries.insert(rlocation.to_string(), final_runfiles_dir.join(rlocation));
                } else {
                    return Ok(false);
                }
            }
        }
    } else {
        let src_dir = runfiles_dir_for(source_exe);
        if !src_dir.is_dir() {
            return Ok(false);
        }
        let mut ctx = MaterializeCtx {
            final_runfiles_dir,
            manifest_entries: &mut manifest_entries,
            err_path,
        };
        if !copy_materialized_dir(&src_dir, staging_runfiles_dir, "", &mut ctx, 0, true)? {
            return Ok(false);
        }
    }

    let mut manifest_text = String::new();
    for (rlocation, final_target) in &manifest_entries {
        manifest_text.push_str(rlocation);
        manifest_text.push(' ');
        manifest_text.push_str(&final_target.to_string_lossy());
        manifest_text.push('\n');
    }
    fs::write(staging_manifest, manifest_text.as_bytes()).map_err(|source| RepobinError::WriteCacheMetadata {
        path: err_path.to_path_buf(),
        source,
    })?;
    fs::write(staging_runfiles_dir.join("MANIFEST"), manifest_text.as_bytes()).map_err(|source| {
        RepobinError::WriteCacheMetadata {
            path: err_path.to_path_buf(),
            source,
        }
    })?;
    Ok(true)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CollectedInputs {
    pub(crate) witnesses: BTreeMap<String, String>,
    pub(crate) glob_packages: BTreeMap<String, Vec<String>>,
}

/// Normalize a raw `resolve_source_files` vector into a sorted set of
/// repo-relative paths for deterministic pre/post-build closure comparison.
pub(crate) fn normalize_source_closure(repo_root: &Path, source_files: &[PathBuf]) -> Option<BTreeSet<String>> {
    let canonical_repo_root = fs::canonicalize(repo_root).ok();
    let mut closure = BTreeSet::new();
    for source_path in source_files {
        let rel = to_repo_rel_path(repo_root, canonical_repo_root.as_deref(), source_path)?;
        closure.insert(rel);
    }
    Some(closure)
}

pub(crate) fn collect_witnesses_and_globs(
    repo_root: &Path,
    target: &str,
    source_files: &[PathBuf],
) -> Option<CollectedInputs> {
    let canonical_repo_root = fs::canonicalize(repo_root).ok();
    let mut candidate_rel_paths = BTreeSet::new();

    if let Some(pkg) = package_dir_for(target) {
        let pkg_dir = if pkg.is_empty() {
            repo_root.to_path_buf()
        } else {
            repo_root.join(&pkg)
        };
        for name in ["BUILD.bazel", "BUILD", "Cargo.toml"] {
            let candidate = pkg_dir.join(name);
            if candidate.is_file()
                && let Some(rel) = to_repo_rel_path(repo_root, canonical_repo_root.as_deref(), &candidate)
            {
                candidate_rel_paths.insert(rel);
            }
        }
    }

    for source_path in source_files {
        let rel = to_repo_rel_path(repo_root, canonical_repo_root.as_deref(), source_path)?;
        candidate_rel_paths.insert(rel);
    }

    // Also witness `<pkg>/Cargo.toml` for every package whose BUILD file is in
    // the closure (`rules_rs` resolves `all_crate_deps` from member
    // Cargo.toml files), and detect packages whose BUILD file uses `glob(`
    // directly or loads a first-party `.bzl` macro that calls `glob(` /
    // `native.glob(`.
    let any_bzl_globs = candidate_rel_paths.iter().any(|rel| {
        Path::new(rel).extension().and_then(|e| e.to_str()) == Some("bzl")
            && fs::read_to_string(repo_root.join(rel))
                .map(|text| text.contains("glob("))
                .unwrap_or(false)
    });
    let mut extra_cargo_tomls = Vec::new();
    let mut glob_pkg_dirs = BTreeSet::new();
    for rel in &candidate_rel_paths {
        let path = Path::new(rel);
        let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if file_name == "BUILD.bazel" || file_name == "BUILD" {
            let pkg_dir_rel = path.parent().map(slash_path).unwrap_or_default();
            let abs_build = repo_root.join(rel);
            if let Ok(build_text) = fs::read_to_string(&abs_build)
                && (build_text.contains("glob(") || (any_bzl_globs && build_text.contains("load(")))
            {
                glob_pkg_dirs.insert(pkg_dir_rel.clone());
            }
            let cargo_rel = if pkg_dir_rel.is_empty() {
                "Cargo.toml".to_string()
            } else {
                format!("{pkg_dir_rel}/Cargo.toml")
            };
            if repo_root.join(&cargo_rel).is_file() {
                extra_cargo_tomls.push(cargo_rel);
            }
        }
    }
    candidate_rel_paths.extend(extra_cargo_tomls);

    // External repository targets (e.g. `@buildifier_prebuilt//:buildifier`)
    // have no `//...` source files; anchor their entry on the workspace module
    // / repository definition files so `witnesses` is never empty.
    if candidate_rel_paths.is_empty() && target.starts_with('@') {
        for root_file in ["MODULE.bazel", "MODULE.bazel.lock", "WORKSPACE.bazel", "WORKSPACE"] {
            if repo_root.join(root_file).is_file() {
                candidate_rel_paths.insert(root_file.to_string());
            }
        }
    }

    let mut witnesses = BTreeMap::new();
    for rel in candidate_rel_paths {
        if !is_safe_rel_path(&rel) {
            return None;
        }
        let sha = file_sha256(&repo_root.join(&rel))?;
        witnesses.insert(rel, sha);
    }

    let bazelignore = parse_bazelignore(repo_root);
    let mut glob_packages = BTreeMap::new();
    for pkg_dir in glob_pkg_dirs {
        let files = list_package_files(repo_root, &pkg_dir, &bazelignore)?;
        glob_packages.insert(pkg_dir, files);
    }

    Some(CollectedInputs {
        witnesses,
        glob_packages,
    })
}

fn to_repo_rel_path(repo_root: &Path, canonical_repo_root: Option<&Path>, path: &Path) -> Option<String> {
    if !path.is_absolute() {
        let rel = slash_path(path);
        return is_safe_rel_path(&rel).then_some(rel);
    }
    if let Ok(rel) = path.strip_prefix(repo_root) {
        let rel_str = slash_path(rel);
        return is_safe_rel_path(&rel_str).then_some(rel_str);
    }
    let canon_root = canonical_repo_root?;
    let canon_path = fs::canonicalize(path).ok()?;
    let rel = canon_path.strip_prefix(canon_root).ok()?;
    let rel_str = slash_path(rel);
    is_safe_rel_path(&rel_str).then_some(rel_str)
}

fn is_safe_rel_path(rel: &str) -> bool {
    !rel.is_empty()
        && !Path::new(rel).is_absolute()
        && Path::new(rel)
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
}

fn compute_content_key(
    env_key: &str,
    witnesses: &BTreeMap<String, String>,
    glob_packages: &BTreeMap<String, Vec<String>>,
) -> String {
    let mut hasher = Sha256::new();
    update_framed(&mut hasher, "schema", b"repobin-content-v5");
    update_framed(&mut hasher, "env_key", env_key.as_bytes());

    update_framed(&mut hasher, "witness_count", &(witnesses.len() as u64).to_le_bytes());
    for (rel_path, sha) in witnesses {
        update_framed(&mut hasher, "witness_path", rel_path.as_bytes());
        update_framed(&mut hasher, "witness_sha", sha.as_bytes());
    }

    update_framed(
        &mut hasher,
        "glob_pkg_count",
        &(glob_packages.len() as u64).to_le_bytes(),
    );
    for (pkg_dir, files) in glob_packages {
        update_framed(&mut hasher, "glob_pkg_dir", pkg_dir.as_bytes());
        update_framed(&mut hasher, "glob_pkg_file_count", &(files.len() as u64).to_le_bytes());
        for file in files {
            update_framed(&mut hasher, "glob_pkg_file", file.as_bytes());
        }
    }

    hex_digest(hasher)
}

fn stage_cached_binary(
    cache_root: &Path,
    content_key: &str,
    source_exe: &Path,
    has_runfiles: bool,
) -> Result<Option<PathBuf>, RepobinError> {
    let entry_dir = binary_entry_dir(cache_root, content_key);
    let dest = entry_dir.join(CACHED_BIN_NAME);
    if is_executable_file(&dest)
        && (!has_runfiles || runfiles_dir_for(&dest).is_dir())
        && let (Some(existing_sha), Some(source_sha)) = (file_sha256(&dest), file_sha256(source_exe))
        && existing_sha == source_sha
    {
        return Ok(Some(dest));
    }

    let binaries_dir = cache_root.join(BINARIES_SUBDIR);
    fs::create_dir_all(&binaries_dir).map_err(|source| RepobinError::CreateCacheDir {
        path: binaries_dir.clone(),
        source,
    })?;

    // Stage into a brand-new temporary sibling directory and atomically rename
    // into `binaries/<content_key>/`:
    //   - never overwrites an executable in-place (avoids macOS arm64 kernel
    //     vnode code-signing cache SIGKILL and Linux ETXTBSY);
    //   - makes `bin` and its materialized `bin.runfiles/` + `bin.runfiles_manifest`
    //     appear together atomically for lock-free warm lookups.
    let staging_dir = tempfile::Builder::new()
        .prefix(".staging-")
        .tempdir_in(&binaries_dir)
        .map_err(|source| RepobinError::WriteCacheMetadata {
            path: dest.clone(),
            source,
        })?;
    let staged_bin = staging_dir.path().join(CACHED_BIN_NAME);
    fs::copy(source_exe, &staged_bin).map_err(|source| RepobinError::WriteCacheMetadata {
        path: dest.clone(),
        source,
    })?;
    fs::set_permissions(&staged_bin, fs::Permissions::from_mode(0o755)).map_err(|source| {
        RepobinError::WriteCacheMetadata {
            path: dest.clone(),
            source,
        }
    })?;

    if has_runfiles {
        let staging_runfiles_dir = runfiles_dir_for(&staged_bin);
        let staging_manifest = runfiles_manifest_for(&staged_bin);
        let final_runfiles_dir = runfiles_dir_for(&dest);
        if !materialize_runfiles(
            source_exe,
            &staging_runfiles_dir,
            &staging_manifest,
            &final_runfiles_dir,
            &dest,
        )? {
            return Ok(None);
        }
    }

    // Move any pre-existing directory aside before renaming the fresh staging
    // directory into place (rename(2) cannot replace a non-empty directory).
    let stale_dir = if entry_dir.exists() {
        let stale = binaries_dir.join(format!(".stale-{content_key}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&stale);
        fs::rename(&entry_dir, &stale).map_err(|source| RepobinError::WriteCacheMetadata {
            path: dest.clone(),
            source,
        })?;
        Some(stale)
    } else {
        None
    };

    let staging_path = staging_dir.keep();
    if let Err(source) = fs::rename(&staging_path, &entry_dir) {
        let _ = fs::remove_dir_all(&staging_path);
        if let Some(stale) = stale_dir {
            let _ = fs::rename(&stale, &entry_dir);
        }
        return Err(RepobinError::WriteCacheMetadata { path: dest, source });
    }
    if let Some(stale) = stale_dir {
        let _ = fs::remove_dir_all(&stale);
    }

    Ok(Some(dest))
}

fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path)
        .map(|meta| meta.is_file() && (meta.permissions().mode() & 0o111 != 0))
        .unwrap_or(false)
}

fn package_dir_for(target: &str) -> Option<String> {
    let rest = target.strip_prefix("//")?;
    let pkg = match rest.split_once(':') {
        Some((pkg, _)) => pkg,
        None => rest,
    };
    Some(pkg.to_string())
}

fn manifest_path(cache_root: &Path, target: &str) -> PathBuf {
    let mut hasher = Sha256::new();
    hasher.update(target.as_bytes());
    let digest = hasher.finalize();
    let hex: String = digest.iter().take(16).map(|b| format!("{b:02x}")).collect();
    cache_root.join(MANIFESTS_SUBDIR).join(format!("{hex}.json"))
}

fn binary_entry_dir(cache_root: &Path, content_key: &str) -> PathBuf {
    cache_root.join(BINARIES_SUBDIR).join(content_key)
}

fn binary_path(cache_root: &Path, content_key: &str) -> PathBuf {
    binary_entry_dir(cache_root, content_key).join(CACHED_BIN_NAME)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), RepobinError> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let mut tmp = tempfile::Builder::new()
        .prefix(".dispatch-cache-")
        .suffix(".json.tmp")
        .tempfile_in(parent)
        .map_err(|source| RepobinError::WriteCacheMetadata {
            path: path.to_path_buf(),
            source,
        })?;
    tmp.as_file_mut()
        .write_all(bytes)
        .map_err(|source| RepobinError::WriteCacheMetadata {
            path: path.to_path_buf(),
            source,
        })?;
    tmp.as_file_mut()
        .sync_data()
        .map_err(|source| RepobinError::WriteCacheMetadata {
            path: path.to_path_buf(),
            source,
        })?;
    tmp.persist(path).map_err(|err| RepobinError::WriteCacheMetadata {
        path: path.to_path_buf(),
        source: err.error,
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, SystemTime};

    use tempfile::TempDir;

    use crate::build_env::compute_env_key;

    use super::{
        CACHE_VERSION, LookupOutcome, ManifestEntry, ManifestFile, lookup_outcome_in, manifest_path, package_dir_for,
        record_in,
    };

    fn lookup_in(cache_root: &Path, repo_root: &Path, target: &str, env_key: &str) -> Option<PathBuf> {
        match lookup_outcome_in(cache_root, repo_root, target, env_key) {
            LookupOutcome::Hit(bin) => Some(bin),
            LookupOutcome::MissingCachedBinary { .. } | LookupOutcome::Miss => None,
        }
    }

    fn touch(path: &Path, contents: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, contents).unwrap();
    }

    fn bump_mtime(path: &Path) {
        let later = SystemTime::now() + Duration::from_secs(2);
        let file = fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_modified(later).unwrap();
    }

    fn env_key_for(repo_root: &Path, target: &str) -> String {
        compute_env_key(
            CACHE_VERSION,
            repo_root,
            target,
            &["--compilation_mode=opt".to_string()],
            &[],
        )
        .expect("env key")
    }

    #[test]
    fn package_dir_extracts_package_path() {
        assert_eq!(
            package_dir_for("//tools/boss/cli:boss").as_deref(),
            Some("tools/boss/cli")
        );
        assert_eq!(package_dir_for("//tools/boss/cli").as_deref(), Some("tools/boss/cli"));
        assert_eq!(package_dir_for("//:boss").as_deref(), Some(""));
        assert_eq!(package_dir_for("not-a-label"), None);
    }

    #[test]
    fn cold_lookup_returns_none() {
        let temp = TempDir::new().unwrap();
        let cache_root = temp.path().join("cache");
        let repo_root = temp.path().join("repo");
        fs::create_dir_all(&repo_root).unwrap();
        let target = "//tools/boss/cli:boss";
        let env_key = env_key_for(&repo_root, target);
        assert!(lookup_in(&cache_root, &repo_root, target, &env_key).is_none());
    }

    #[test]
    fn warm_hit_serves_cached_binary_even_after_workspace_bazel_bin_removed() {
        let temp = TempDir::new().unwrap();
        let cache_root = temp.path().join("cache");
        let repo_root = temp.path().join("repo");
        let target = "//tools/boss/cli:boss";
        let exe = repo_root.join("bazel-bin/tools/boss/cli/boss");
        let build = repo_root.join("tools/boss/cli/BUILD.bazel");

        touch(&exe, "#!/bin/sh\necho cached\n");
        touch(&build, "rust_binary(...)");

        let env_key = env_key_for(&repo_root, target);
        let staged = record_in(&cache_root, &repo_root, target, &env_key, &exe, &[])
            .expect("record")
            .expect("staged binary");
        assert!(staged.starts_with(&cache_root));

        // Removing the workspace's bazel-bin binary must NOT invalidate the
        // shared cache; removing the cached binary itself MUST miss.
        fs::remove_file(&exe).unwrap();
        let hit = lookup_in(&cache_root, &repo_root, target, &env_key).expect("hit from shared cache");
        assert_eq!(hit, staged);
        assert_eq!(fs::read_to_string(&hit).unwrap(), "#!/bin/sh\necho cached\n");

        fs::remove_file(&staged).unwrap();
        assert!(lookup_in(&cache_root, &repo_root, target, &env_key).is_none());
    }

    #[test]
    fn mtime_only_touch_keeps_hit_while_content_change_invalidates() {
        let temp = TempDir::new().unwrap();
        let cache_root = temp.path().join("cache");
        let repo_root = temp.path().join("repo");
        let target = "//tools/boss/cli:boss";
        let exe = repo_root.join("bazel-bin/tools/boss/cli/boss");
        let build = repo_root.join("tools/boss/cli/BUILD.bazel");
        let src = repo_root.join("tools/boss/cli/src/main.rs");

        touch(&exe, "binary");
        touch(&build, "rust_binary(...)");
        touch(&src, "fn main() {}");

        let env_key = env_key_for(&repo_root, target);
        record_in(
            &cache_root,
            &repo_root,
            target,
            &env_key,
            &exe,
            std::slice::from_ref(&src),
        )
        .expect("record");

        // Advancing mtime without changing bytes (e.g. branch positioning) must still hit.
        bump_mtime(&build);
        bump_mtime(&src);
        assert!(
            lookup_in(&cache_root, &repo_root, target, &env_key).is_some(),
            "content-addressed cache must hit when file bytes are unchanged"
        );

        // Changing source bytes must miss, even when mtime is forcibly restored.
        let recorded_mtime = fs::metadata(&src).unwrap().modified().unwrap();
        fs::write(&src, "fn main() { println!(\"changed\"); }").unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&src)
            .unwrap()
            .set_modified(recorded_mtime)
            .unwrap();
        assert!(
            lookup_in(&cache_root, &repo_root, target, &env_key).is_none(),
            "content change must invalidate even when witness mtime is preserved"
        );
    }

    #[test]
    fn adding_new_file_under_glob_package_invalidates_without_build_edit() {
        let temp = TempDir::new().unwrap();
        let cache_root = temp.path().join("cache");
        let repo_root = temp.path().join("repo");
        let target = "//tools/checkleft:checkleft";
        let exe = repo_root.join("bazel-bin/tools/checkleft/checkleft");
        let build = repo_root.join("tools/checkleft/BUILD.bazel");
        let src = repo_root.join("tools/checkleft/src/main.rs");

        touch(&exe, "binary-v1");
        touch(
            &build,
            "rust_binary(name = \"checkleft\", srcs = glob([\"src/**/*.rs\"]))",
        );
        touch(&src, "fn main() {}");

        let env_key = env_key_for(&repo_root, target);
        record_in(
            &cache_root,
            &repo_root,
            target,
            &env_key,
            &exe,
            std::slice::from_ref(&src),
        )
        .expect("record");
        assert!(lookup_in(&cache_root, &repo_root, target, &env_key).is_some());

        // Add a new file inside the globbed package without editing BUILD.bazel or main.rs.
        touch(&repo_root.join("tools/checkleft/src/extra.rs"), "pub fn extra() {}");
        assert!(
            lookup_in(&cache_root, &repo_root, target, &env_key).is_none(),
            "new file in a glob-using package must invalidate the cache"
        );
    }

    #[test]
    fn workspaces_with_identical_sources_share_one_cached_binary() {
        let temp = TempDir::new().unwrap();
        let cache_root = temp.path().join("cache");
        let target = "//tools/checkleft:checkleft";

        let repo_a = temp.path().join("mono-agent-801");
        let exe_a = repo_a.join("bazel-bin/tools/checkleft/checkleft");
        touch(&exe_a, "checkleft-binary-bytes");
        touch(&repo_a.join("tools/checkleft/BUILD.bazel"), "rust_binary(...)");
        touch(&repo_a.join("tools/checkleft/src/main.rs"), "fn main() {}");
        let src_a = repo_a.join("tools/checkleft/src/main.rs");

        let env_a = env_key_for(&repo_a, target);
        let staged = record_in(&cache_root, &repo_a, target, &env_a, &exe_a, &[src_a])
            .unwrap()
            .unwrap();

        // Second workspace has the same sources and NO bazel-bin directory at all.
        let repo_b = temp.path().join("mono-agent-802");
        touch(&repo_b.join("tools/checkleft/BUILD.bazel"), "rust_binary(...)");
        touch(&repo_b.join("tools/checkleft/src/main.rs"), "fn main() {}");
        let env_b = env_key_for(&repo_b, target);

        let hit_b = lookup_in(&cache_root, &repo_b, target, &env_b).expect("repo_b must hit repo_a's build");
        assert_eq!(hit_b, staged);
        assert_eq!(fs::read_to_string(&hit_b).unwrap(), "checkleft-binary-bytes");
    }

    #[test]
    fn workspaces_with_different_sources_coexist_without_serving_stale_binaries() {
        let temp = TempDir::new().unwrap();
        let cache_root = temp.path().join("cache");
        let target = "//tools/boss/cli:boss";

        let repo_a = temp.path().join("repo-a");
        let exe_a = repo_a.join("bazel-bin/tools/boss/cli/boss");
        touch(&exe_a, "binary-a");
        touch(&repo_a.join("tools/boss/cli/BUILD.bazel"), "rust_binary(name = \"a\")");
        let env_a = env_key_for(&repo_a, target);
        record_in(&cache_root, &repo_a, target, &env_a, &exe_a, &[]).unwrap();

        let repo_b = temp.path().join("repo-b");
        let exe_b = repo_b.join("bazel-bin/tools/boss/cli/boss");
        touch(&exe_b, "binary-b");
        touch(&repo_b.join("tools/boss/cli/BUILD.bazel"), "rust_binary(name = \"b\")");
        let env_b = env_key_for(&repo_b, target);
        assert!(
            lookup_in(&cache_root, &repo_b, target, &env_b).is_none(),
            "repo_b must not false-hit repo_a's binary"
        );
        record_in(&cache_root, &repo_b, target, &env_b, &exe_b, &[]).unwrap();

        let hit_a = lookup_in(&cache_root, &repo_a, target, &env_a).unwrap();
        let hit_b = lookup_in(&cache_root, &repo_b, target, &env_b).unwrap();
        assert_eq!(fs::read_to_string(hit_a).unwrap(), "binary-a");
        assert_eq!(fs::read_to_string(hit_b).unwrap(), "binary-b");
    }

    #[test]
    fn corrupt_or_version_mismatched_manifest_falls_through() {
        let temp = TempDir::new().unwrap();
        let cache_root = temp.path().join("cache");
        let repo_root = temp.path().join("repo");
        let target = "//tools/boss/cli:boss";
        fs::create_dir_all(&repo_root).unwrap();
        let env_key = env_key_for(&repo_root, target);

        let entry = manifest_path(&cache_root, target);
        fs::create_dir_all(entry.parent().unwrap()).unwrap();
        fs::write(&entry, b"not json").unwrap();
        assert!(lookup_in(&cache_root, &repo_root, target, &env_key).is_none());

        let bad = ManifestFile {
            version: CACHE_VERSION + 1,
            target: target.to_string(),
            entries: vec![ManifestEntry {
                env_key: env_key.clone(),
                content_key: "deadbeef".into(),
                witnesses: BTreeMap::from([("BUILD.bazel".into(), "00".into())]),
                glob_packages: BTreeMap::new(),
                has_runfiles: false,
            }],
        };
        fs::write(&entry, serde_json::to_vec(&bad).unwrap()).unwrap();
        assert!(lookup_in(&cache_root, &repo_root, target, &env_key).is_none());
    }

    #[test]
    fn evicted_manifest_entries_delete_unreferenced_cached_binaries() {
        let temp = TempDir::new().unwrap();
        let cache_root = temp.path().join("cache");
        let repo_root = temp.path().join("repo");
        let target = "//tools/checkleft:checkleft";
        let exe = repo_root.join("bazel-bin/tools/checkleft/checkleft");
        let build = repo_root.join("tools/checkleft/BUILD.bazel");
        let src = repo_root.join("tools/checkleft/src/main.rs");

        touch(&exe, "binary");
        touch(&build, "rust_binary(...)");

        let total = super::MAX_MANIFEST_ENTRIES + 5;
        let mut staged_paths = Vec::new();
        for idx in 0..total {
            touch(&src, &format!("fn main() {{ /* rev {idx} */ }}"));
            let env_key = env_key_for(&repo_root, target);
            let staged = record_in(
                &cache_root,
                &repo_root,
                target,
                &env_key,
                &exe,
                std::slice::from_ref(&src),
            )
            .unwrap()
            .unwrap();
            staged_paths.push(staged);
        }

        let bin_dirs: Vec<_> = fs::read_dir(cache_root.join("binaries"))
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        assert_eq!(
            bin_dirs.len(),
            super::MAX_MANIFEST_ENTRIES,
            "evicted binary directories must be pruned to MAX_MANIFEST_ENTRIES"
        );
        for evicted in &staged_paths[..5] {
            assert!(
                !evicted.exists(),
                "evicted binary {} must be deleted",
                evicted.display()
            );
        }
        for retained in &staged_paths[5..] {
            assert!(retained.exists(), "retained binary {} must stay", retained.display());
        }
    }

    #[test]
    fn non_trivial_runfiles_stage_materialized_into_immutable_cache_and_prune() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let temp = TempDir::new().unwrap();
        let cache_root = temp.path().join("cache");
        let repo_root = temp.path().join("repo");
        let target = "//tools/tool:tool";
        let exe = repo_root.join("bazel-bin/tools/tool/tool");
        let build = repo_root.join("tools/tool/BUILD.bazel");
        let manifest = repo_root.join("bazel-bin/tools/tool/tool.runfiles_manifest");
        let repo_mapping = repo_root.join("bazel-bin/tools/tool/repo_mapping");

        touch(&exe, "#!/bin/sh\necho ok\n");
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
        touch(&build, "rust_binary(...)");
        touch(&repo_mapping, "");
        // Trivial manifest: only the executable itself and _repo_mapping (as Bazel emits for all binaries).
        touch(
            &manifest,
            &format!(
                "_main/tools/tool/tool {}\n_repo_mapping {}\n",
                exe.display(),
                repo_mapping.display()
            ),
        );

        let env_key = env_key_for(&repo_root, target);
        let cached = record_in(&cache_root, &repo_root, target, &env_key, &exe, &[])
            .unwrap()
            .expect("trivial runfiles manifest must stage binary");
        assert!(
            cached.starts_with(cache_root.join("binaries")),
            "trivial runfiles target must stage into binaries/"
        );
        assert!(
            !super::runfiles_dir_for(&cached).exists(),
            "trivial runfiles target should not materialize bin.runfiles/"
        );

        // Adding a symlinked data file in runfiles_manifest materializes both the
        // executable and the resolved runfiles tree inside `binaries/<content_key>/`.
        let real_data = repo_root.join("tools/tool/real_data.txt");
        let data_link = repo_root.join("tools/tool/data.txt");
        touch(&real_data, "hello-v1");
        symlink(&real_data, &data_link).unwrap();
        touch(
            &manifest,
            &format!(
                "_main/tools/tool/tool {}\n_main/tools/tool/data.txt {}\n_repo_mapping {}\n",
                exe.display(),
                data_link.display(),
                repo_mapping.display()
            ),
        );
        let staged = record_in(&cache_root, &repo_root, target, &env_key, &exe, &[])
            .unwrap()
            .expect("non-trivial runfiles target must stage into immutable binaries/");
        assert!(
            staged.starts_with(cache_root.join("binaries")),
            "non-trivial runfiles target must stage into binaries/<content_key>/"
        );
        let staged_data = super::runfiles_dir_for(&staged).join("_main/tools/tool/data.txt");
        assert!(
            !fs::symlink_metadata(&staged_data).unwrap().file_type().is_symlink(),
            "staged runfile must be materialized, not a symlink into workspace/output_base"
        );
        assert_eq!(fs::read_to_string(&staged_data).unwrap(), "hello-v1");

        // Rewritten manifest must point at the materialized copy inside binaries/.
        let staged_manifest = fs::read_to_string(super::runfiles_manifest_for(&staged)).unwrap();
        assert!(
            staged_manifest.contains(&format!("_main/tools/tool/data.txt {}", staged_data.display())),
            "staged runfiles_manifest must reference materialized path: {staged_manifest}"
        );

        // Warm lookup serves the immutable staged path and survives deletion of
        // the original output-base binary and runfiles.
        fs::remove_file(&exe).unwrap();
        fs::remove_file(&manifest).unwrap();
        fs::remove_file(&real_data).unwrap();
        assert_eq!(
            lookup_in(&cache_root, &repo_root, target, &env_key),
            Some(staged.clone()),
            "warm lookup for materialized runfiles target must hit without Bazel"
        );
        assert_eq!(fs::read_to_string(&staged_data).unwrap(), "hello-v1");
    }

    #[test]
    fn warm_runfiles_dispatch_survives_concurrent_rebuild_in_shared_output_base() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        use std::process::Command;

        let temp = TempDir::new().unwrap();
        let cache_root = temp.path().join("cache");
        let shared_output_base = temp
            .path()
            .join("bazel-output-base/mono/execroot/_main/bazel-bin/tools/tool");
        let shared_exe = shared_output_base.join("tool");
        let shared_manifest = shared_output_base.join("tool.runfiles_manifest");
        let shared_repo_mapping = shared_output_base.join("repo_mapping");
        let target = "//tools/tool:tool";

        // Workspace A (rev 1) builds into the shared output base.
        let ws_a = temp.path().join("ws-a");
        touch(&ws_a.join("MODULE.bazel"), "module(name = \"mono\")\n");
        touch(
            &ws_a.join("tools/tool/BUILD.bazel"),
            "sh_binary(name = \"tool\", data = [\"data.txt\"]) # rev1\n",
        );
        let data_a = ws_a.join("tools/tool/data.txt");
        touch(&data_a, "payload-rev1");
        let link_in_ob = shared_output_base.join("data_link.txt");
        fs::create_dir_all(&shared_output_base).unwrap();
        symlink(&data_a, &link_in_ob).unwrap();
        touch(&shared_repo_mapping, "");
        touch(
            &shared_exe,
            concat!(
                "#!/bin/sh\n",
                "set -eu\n",
                "dir_val=\"$(cat \"$0.runfiles/_main/tools/tool/data.txt\")\"\n",
                "mf_path=\"$(awk '$1 == \"_main/tools/tool/data.txt\" { print $2 }' \"$0.runfiles_manifest\")\"\n",
                "mf_val=\"$(cat \"$mf_path\")\"\n",
                "printf 'rev1:%s:%s\\n' \"$dir_val\" \"$mf_val\"\n",
            ),
        );
        fs::set_permissions(&shared_exe, fs::Permissions::from_mode(0o755)).unwrap();
        touch(
            &shared_manifest,
            &format!(
                "_main/tools/tool/tool {}\n_main/tools/tool/data.txt {}\n_repo_mapping {}\n",
                shared_exe.display(),
                link_in_ob.display(),
                shared_repo_mapping.display()
            ),
        );

        let env_a = env_key_for(&ws_a, target);
        let staged_a = record_in(&cache_root, &ws_a, target, &env_a, &shared_exe, &[])
            .unwrap()
            .expect("staged rev 1");

        // Warm lookup for ws_a validates and returns the cached path.
        // Pause here — before exec — while ws_b rebuilds rev 2 into the exact
        // same shared output base path.
        let warm_bin_a = lookup_in(&cache_root, &ws_a, target, &env_a).expect("warm hit for ws_a");
        assert_eq!(warm_bin_a, staged_a);

        // Workspace B (rev 2) rebuilds into the same shared_exe and overwrites
        // both the binary and the runfiles symlink/manifest in place.
        let ws_b = temp.path().join("ws-b");
        touch(&ws_b.join("MODULE.bazel"), "module(name = \"mono\")\n");
        touch(
            &ws_b.join("tools/tool/BUILD.bazel"),
            "sh_binary(name = \"tool\", data = [\"data.txt\"]) # rev2\n",
        );
        let data_b = ws_b.join("tools/tool/data.txt");
        touch(&data_b, "payload-rev2");
        fs::remove_file(&link_in_ob).unwrap();
        symlink(&data_b, &link_in_ob).unwrap();
        touch(
            &shared_exe,
            concat!(
                "#!/bin/sh\n",
                "set -eu\n",
                "dir_val=\"$(cat \"$0.runfiles/_main/tools/tool/data.txt\")\"\n",
                "mf_path=\"$(awk '$1 == \"_main/tools/tool/data.txt\" { print $2 }' \"$0.runfiles_manifest\")\"\n",
                "mf_val=\"$(cat \"$mf_path\")\"\n",
                "printf 'rev2:%s:%s\\n' \"$dir_val\" \"$mf_val\"\n",
            ),
        );
        fs::set_permissions(&shared_exe, fs::Permissions::from_mode(0o755)).unwrap();
        touch(
            &shared_manifest,
            &format!(
                "_main/tools/tool/tool {}\n_main/tools/tool/data.txt {}\n_repo_mapping {}\n",
                shared_exe.display(),
                link_in_ob.display(),
                shared_repo_mapping.display()
            ),
        );

        let env_b = env_key_for(&ws_b, target);
        let staged_b = record_in(&cache_root, &ws_b, target, &env_b, &shared_exe, &[])
            .unwrap()
            .expect("staged rev 2");
        assert_ne!(staged_a, staged_b);

        // Now resume ws_a's paused warm dispatch AFTER rev 2 overwrote the
        // shared output base: both the executed binary and its later runfile
        // reads must still belong to rev 1.
        let out_a = Command::new(&warm_bin_a).output().expect("exec rev 1 binary");
        assert!(
            out_a.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&out_a.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&out_a.stdout).trim(),
            "rev1:payload-rev1:payload-rev1"
        );

        // Rev 2's cached binary reads rev 2's materialized runfiles.
        let out_b = Command::new(&staged_b).output().expect("exec rev 2 binary");
        assert!(
            out_b.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&out_b.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&out_b.stdout).trim(),
            "rev2:payload-rev2:payload-rev2"
        );

        // Even after deleting the entire shared output base, rev 1 still runs cleanly.
        fs::remove_dir_all(&shared_output_base).unwrap();
        let out_a_after_rm = Command::new(&warm_bin_a)
            .output()
            .expect("exec rev 1 after output_base rm");
        assert!(out_a_after_rm.status.success());
        assert_eq!(
            String::from_utf8_lossy(&out_a_after_rm.stdout).trim(),
            "rev1:payload-rev1:payload-rev1"
        );
    }

    #[test]
    fn concurrent_repos_same_target_serialize_stage_manifest_and_prune() {
        use std::sync::mpsc;
        use std::thread;

        let temp = TempDir::new().unwrap();
        let cache_root = temp.path().join("cache");
        let target = "//tools/cli:cli";

        let repo_a = temp.path().join("repo-a");
        let exe_a = repo_a.join("bazel-bin/tools/cli/cli");
        touch(&repo_a.join("MODULE.bazel"), "module(name = \"repo_a\")\n");
        touch(&repo_a.join("tools/cli/BUILD.bazel"), "rust_binary(name = \"cli\")\n");
        touch(&repo_a.join("tools/cli/src/main.rs"), "fn main() { /* a */ }\n");
        touch(&exe_a, "binary-repo-a");

        let repo_b = temp.path().join("repo-b");
        let exe_b = repo_b.join("bazel-bin/tools/cli/cli");
        touch(&repo_b.join("MODULE.bazel"), "module(name = \"repo_b\")\n");
        touch(&repo_b.join("tools/cli/BUILD.bazel"), "rust_binary(name = \"cli\")\n");
        touch(&repo_b.join("tools/cli/src/main.rs"), "fn main() { /* b */ }\n");
        touch(&exe_b, "binary-repo-b");

        let env_a = env_key_for(&repo_a, target);
        let env_b = env_key_for(&repo_b, target);
        let inputs_a = super::collect_witnesses_and_globs(&repo_a, target, &[repo_a.join("tools/cli/src/main.rs")])
            .expect("inputs_a");
        let inputs_b = super::collect_witnesses_and_globs(&repo_b, target, &[repo_b.join("tools/cli/src/main.rs")])
            .expect("inputs_b");

        let (staged_tx, staged_rx) = mpsc::channel();
        let cache_a = cache_root.clone();
        let env_a_clone = env_a.clone();
        let thread_a = thread::spawn(move || {
            // Distinct env_keys acquire distinct build locks.
            let _build_lock_a = super::acquire_build_lock(&cache_a, &env_a_clone, target).unwrap();
            super::record_snapshot_in_with_hook(&cache_a, target, &env_a_clone, &exe_a, &inputs_a, move || {
                // Signal repo B right after repo A stages its binary, before A writes its manifest.
                staged_tx.send(()).unwrap();
                thread::sleep(Duration::from_millis(80));
            })
            .unwrap()
            .expect("staged_a")
        });

        let cache_b = cache_root.clone();
        let env_b_clone = env_b.clone();
        let thread_b = thread::spawn(move || {
            let _build_lock_b = super::acquire_build_lock(&cache_b, &env_b_clone, target).unwrap();
            staged_rx.recv().unwrap();
            super::record_snapshot_in(&cache_b, target, &env_b_clone, &exe_b, &inputs_b)
                .unwrap()
                .expect("staged_b")
        });

        let staged_a = thread_a.join().unwrap();
        let staged_b = thread_b.join().unwrap();

        assert!(
            staged_a.exists(),
            "repo B prune must not delete repo A's freshly staged binary"
        );
        assert!(staged_b.exists(), "repo B's staged binary must exist");

        let hit_a = lookup_in(&cache_root, &repo_a, target, &env_a).expect("repo A manifest entry preserved");
        let hit_b = lookup_in(&cache_root, &repo_b, target, &env_b).expect("repo B manifest entry preserved");
        assert_eq!(hit_a, staged_a);
        assert_eq!(hit_b, staged_b);
        assert_eq!(fs::read_to_string(&hit_a).unwrap(), "binary-repo-a");
        assert_eq!(fs::read_to_string(&hit_b).unwrap(), "binary-repo-b");
    }

    #[test]
    fn distinct_env_keys_do_not_block_each_other() {
        use std::sync::mpsc;
        use std::thread;
        use std::time::Duration;

        let temp = TempDir::new().unwrap();
        let cache_root = temp.path().join("cache");
        let _hold = super::acquire_build_lock(&cache_root, "key-a", "//tools/a:a").unwrap();
        let cache_for_b = cache_root.clone();
        let (tx, rx) = mpsc::channel();
        let waiter = thread::spawn(move || {
            let lock_b = super::acquire_build_lock(&cache_for_b, "key-b", "//tools/b:b").unwrap();
            tx.send(()).unwrap();
            lock_b
        });
        rx.recv_timeout(Duration::from_secs(2))
            .expect("distinct env_keys must not share a build lock");
        waiter.join().unwrap();
    }

    #[test]
    fn same_env_key_single_flights() {
        use std::sync::mpsc;
        use std::thread;
        use std::time::{Duration, Instant};

        let temp = TempDir::new().unwrap();
        let cache_root = temp.path().join("cache");
        let hold = super::acquire_build_lock(&cache_root, "key-a", "//tools/a:a").unwrap();
        let cache_for_waiter = cache_root.clone();
        let (started_tx, started_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let waiter = thread::spawn(move || {
            started_tx.send(()).unwrap();
            let started = Instant::now();
            let lock = super::acquire_build_lock(&cache_for_waiter, "key-a", "//tools/a:a").unwrap();
            done_tx.send(started.elapsed()).unwrap();
            lock
        });
        started_rx.recv().unwrap();
        thread::sleep(Duration::from_millis(80));
        drop(hold);
        let waited = done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("same-key waiter must acquire after release");
        assert!(
            waited >= Duration::from_millis(50),
            "same env_key must block; waited {waited:?}"
        );
        waiter.join().unwrap();
    }

    #[test]
    fn bzl_macro_using_native_glob_invalidates_on_new_package_file() {
        let temp = TempDir::new().unwrap();
        let cache_root = temp.path().join("cache");
        let repo_root = temp.path().join("repo");
        let target = "//tools/app:app";
        let exe = repo_root.join("bazel-bin/tools/app/app");
        let build = repo_root.join("tools/app/BUILD.bazel");
        let macro_bzl = repo_root.join("tools/macros/defs.bzl");
        let src = repo_root.join("tools/app/src/main.rs");

        touch(&exe, "binary-v1");
        touch(
            &macro_bzl,
            "def my_rust_bin(name):\n    native.rust_binary(name = name, srcs = native.glob([\"src/**/*.rs\"]))\n",
        );
        touch(
            &build,
            "load(\"//tools/macros:defs.bzl\", \"my_rust_bin\")\nmy_rust_bin(name = \"app\")\n",
        );
        touch(&src, "fn main() {}");

        let env_key = env_key_for(&repo_root, target);
        record_in(
            &cache_root,
            &repo_root,
            target,
            &env_key,
            &exe,
            &[src.clone(), macro_bzl.clone()],
        )
        .unwrap();
        assert!(lookup_in(&cache_root, &repo_root, target, &env_key).is_some());

        touch(&repo_root.join("tools/app/src/extra.rs"), "pub fn extra() {}");
        assert!(
            lookup_in(&cache_root, &repo_root, target, &env_key).is_none(),
            "adding a file in a package whose .bzl macro uses native.glob must invalidate"
        );
    }

    #[test]
    fn lookup_skips_missing_entry_to_hit_later_valid_entry() {
        let temp = TempDir::new().unwrap();
        let cache_root = temp.path().join("cache");
        let repo_root = temp.path().join("repo");
        let target = "//tools/app:app";
        let exe = repo_root.join("bazel-bin/tools/app/app");
        let build = repo_root.join("tools/app/BUILD.bazel");
        let src_a = repo_root.join("tools/app/a.rs");
        let src_b = repo_root.join("tools/app/b.rs");

        touch(&exe, "binary-v1");
        touch(&build, "rust_binary(name = \"app\", srcs = [\"a.rs\", \"b.rs\"])\n");
        touch(&src_a, "fn main() {}");
        touch(&src_b, "pub fn helper() {}");

        let env_key = env_key_for(&repo_root, target);
        // Record two distinct matching entries (different witness closures -> distinct content keys):
        // first recorded (older, later in manifest) stays valid; second recorded (newer, first in manifest)
        // will have its cached binary removed.
        let valid_bin = record_in(
            &cache_root,
            &repo_root,
            target,
            &env_key,
            &exe,
            std::slice::from_ref(&src_a),
        )
        .unwrap()
        .expect("first entry must cache");
        let missing_bin = record_in(&cache_root, &repo_root, target, &env_key, &exe, &[src_a, src_b])
            .unwrap()
            .expect("second entry must cache");
        assert_ne!(valid_bin, missing_bin);

        fs::remove_file(&missing_bin).unwrap();
        assert_eq!(
            lookup_outcome_in(&cache_root, &repo_root, target, &env_key),
            LookupOutcome::Hit(valid_bin.clone()),
            "a later valid matching entry must still hit when an earlier entry's binary is missing"
        );

        fs::remove_file(&valid_bin).unwrap();
        assert_eq!(
            lookup_outcome_in(&cache_root, &repo_root, target, &env_key),
            LookupOutcome::MissingCachedBinary { path: missing_bin },
            "when no later entry hits, lookup must report the first missing cached binary"
        );
    }
}
