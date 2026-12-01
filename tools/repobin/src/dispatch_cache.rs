use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::app::RepobinError;
use crate::build_env::{
    file_sha256, hex_digest, list_package_files, parse_bazelignore, repo_identity, slash_path, update_framed,
};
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
struct InPlaceExecutable {
    path: PathBuf,
    sha256: String,
    runfiles_digest: String,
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
    /// When present, the target has non-trivial sibling `.runfiles` and runs
    /// in place from this verified executable path (e.g. inside repobin's
    /// dedicated output base) instead of being copied to `binaries/`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    in_place_executable: Option<InPlaceExecutable>,
}

#[derive(Debug)]
pub struct BuildLock {
    _file: File,
}

/// Acquire an exclusive per-repository cross-process lock covering cold-miss
/// Bazel builds and repobin's dedicated output base for that repository.
pub fn acquire_build_lock(cache_root: &Path, repo_root: &Path, target: &str) -> Result<BuildLock, RepobinError> {
    let locks_dir = cache_root.join(LOCKS_SUBDIR);
    let repo_id = repo_identity(repo_root);
    let lock_file_name = format!("build-{repo_id}.lock");
    let label = format!("build of {target}");
    let file = lock_exclusive_file(&locks_dir, &lock_file_name, Some(&label))?;
    Ok(BuildLock { _file: file })
}

pub fn lookup_in(cache_root: &Path, repo_root: &Path, target: &str, env_key: &str) -> Option<PathBuf> {
    let manifest_file_path = manifest_path(cache_root, target);
    let raw = fs::read(&manifest_file_path).ok()?;
    let manifest: ManifestFile = serde_json::from_slice(&raw).ok()?;

    if manifest.version != CACHE_VERSION || manifest.target != target {
        return None;
    }

    let bazelignore = parse_bazelignore(repo_root);
    let mut sha_memo: HashMap<String, Option<String>> = HashMap::new();
    let mut glob_memo: HashMap<String, Option<Vec<String>>> = HashMap::new();

    for entry in &manifest.entries {
        if entry.env_key != env_key || entry.witnesses.is_empty() {
            continue;
        }

        let bin = if let Some(in_place) = &entry.in_place_executable {
            if !is_executable_file(&in_place.path)
                || file_sha256(&in_place.path).as_deref() != Some(in_place.sha256.as_str())
                || compute_runfiles_digest(&in_place.path).as_deref() != Some(in_place.runfiles_digest.as_str())
            {
                continue;
            }
            in_place.path.clone()
        } else {
            let bin = binary_path(cache_root, &entry.content_key);
            if !is_executable_file(&bin) {
                continue;
            }
            bin
        };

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

        return Some(bin);
    }

    None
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
/// entries are recorded as verified in-place manifest entries (checking both
/// the executable SHA-256 and the runfiles digest on lookup) so warm runs skip
/// Bazel while keeping their runfiles intact.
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

    let in_place_executable = if has_non_trivial_runfiles(executable_path) {
        let Some(exe_sha) = file_sha256(executable_path) else {
            return Ok(None);
        };
        let Some(runfiles_digest) = compute_runfiles_digest(executable_path) else {
            return Ok(None);
        };
        Some(InPlaceExecutable {
            path: executable_path.to_path_buf(),
            sha256: exe_sha,
            runfiles_digest,
        })
    } else {
        None
    };

    let content_key = compute_content_key(env_key, &inputs.witnesses, &inputs.glob_packages);
    let _index_lock = lock_exclusive_file(&cache_root.join(LOCKS_SUBDIR), CACHE_INDEX_LOCK_FILE, None)?;

    let resolved_bin = if in_place_executable.is_some() {
        executable_path.to_path_buf()
    } else {
        stage_cached_binary(cache_root, &content_key, executable_path)?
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
            in_place_executable,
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

    Ok(Some(resolved_bin))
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
                if item.in_place_executable.is_none() {
                    referenced.insert(item.content_key);
                }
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

/// Compute a deterministic SHA-256 over the runfiles backing `executable_path`
/// (preferring `<exe>.runfiles_manifest`, falling back to `<exe>.runfiles/`).
/// Returns `None` if a referenced runfile is missing or unreadable so warm
/// lookups fall back to Bazel instead of serving a broken or stale runfiles tree.
fn compute_runfiles_digest(executable_path: &Path) -> Option<String> {
    let mut manifest_os = OsString::from(executable_path.as_os_str());
    manifest_os.push(".runfiles_manifest");
    let manifest_path = PathBuf::from(manifest_os);
    if let Ok(contents) = fs::read_to_string(&manifest_path) {
        let mut entries: Vec<(String, String)> = Vec::new();
        for raw_line in contents.lines() {
            let line = raw_line.trim();
            if line.is_empty() {
                continue;
            }
            let (rlocation, target) = match line.split_once(' ') {
                Some((k, v)) => (k.to_string(), v.trim().to_string()),
                None => (line.to_string(), String::new()),
            };
            entries.push((rlocation, target));
        }
        entries.sort();

        let mut hasher = Sha256::new();
        update_framed(&mut hasher, "runfiles_kind", b"manifest");
        update_framed(&mut hasher, "count", &(entries.len() as u64).to_le_bytes());
        for (rlocation, target) in entries {
            update_framed(&mut hasher, "rlocation", rlocation.as_bytes());
            if target.is_empty() {
                update_framed(&mut hasher, "empty_target", b"");
            } else {
                let sha = file_sha256(Path::new(&target))?;
                update_framed(&mut hasher, "target_sha", sha.as_bytes());
            }
        }
        return Some(hex_digest(hasher));
    }

    let mut runfiles_os = OsString::from(executable_path.as_os_str());
    runfiles_os.push(".runfiles");
    let runfiles_dir = PathBuf::from(runfiles_os);
    if !runfiles_dir.is_dir() {
        return None;
    }

    let mut files = BTreeMap::new();
    collect_runfiles_dir_hashes(&runfiles_dir, &runfiles_dir, &mut files)?;
    let mut hasher = Sha256::new();
    update_framed(&mut hasher, "runfiles_kind", b"tree");
    update_framed(&mut hasher, "count", &(files.len() as u64).to_le_bytes());
    for (rel, sha) in files {
        update_framed(&mut hasher, "rel", rel.as_bytes());
        update_framed(&mut hasher, "sha", sha.as_bytes());
    }
    Some(hex_digest(hasher))
}

fn collect_runfiles_dir_hashes(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) -> Option<()> {
    let entries = fs::read_dir(dir).ok()?;
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        let meta = fs::symlink_metadata(&path).ok()?;
        if meta.file_type().is_dir() {
            collect_runfiles_dir_hashes(root, &path, out)?;
        } else {
            let rel = path.strip_prefix(root).ok()?;
            let sha = file_sha256(&path)?;
            out.insert(slash_path(rel), sha);
        }
    }
    Some(())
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
    // the closure (`crate_universe` resolves `all_crate_deps` from member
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

fn stage_cached_binary(cache_root: &Path, content_key: &str, source_exe: &Path) -> Result<PathBuf, RepobinError> {
    let dest = binary_path(cache_root, content_key);
    if is_executable_file(&dest)
        && let (Some(existing_sha), Some(source_sha)) = (file_sha256(&dest), file_sha256(source_exe))
        && existing_sha == source_sha
    {
        return Ok(dest);
    }

    let parent = dest.parent().expect("binary path has parent");
    fs::create_dir_all(parent).map_err(|source| RepobinError::CreateCacheDir {
        path: parent.to_path_buf(),
        source,
    })?;

    // Always write into a brand-new temporary inode and atomically rename into
    // place: overwriting an executable in-place corrupts macOS arm64 kernel
    // vnode code-signing caches (SIGKILL) and fails with ETXTBSY on Linux if
    // another process is concurrently executing the binary.
    let tmp = tempfile::Builder::new()
        .prefix(".repobin-bin-")
        .suffix(".tmp")
        .tempfile_in(parent)
        .map_err(|source| RepobinError::WriteCacheMetadata {
            path: dest.clone(),
            source,
        })?;
    let tmp_path = tmp.into_temp_path();
    fs::copy(source_exe, &tmp_path).map_err(|source| RepobinError::WriteCacheMetadata {
        path: dest.clone(),
        source,
    })?;
    fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o755)).map_err(|source| {
        RepobinError::WriteCacheMetadata {
            path: dest.clone(),
            source,
        }
    })?;
    tmp_path
        .persist(&dest)
        .map_err(|err| RepobinError::WriteCacheMetadata {
            path: dest.clone(),
            source: err.error,
        })?;

    Ok(dest)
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

fn binary_path(cache_root: &Path, content_key: &str) -> PathBuf {
    cache_root.join(BINARIES_SUBDIR).join(content_key).join(CACHED_BIN_NAME)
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
    use std::path::Path;
    use std::time::{Duration, SystemTime};

    use tempfile::TempDir;

    use crate::build_env::compute_env_key;

    use super::{CACHE_VERSION, ManifestEntry, ManifestFile, lookup_in, manifest_path, package_dir_for, record_in};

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
                in_place_executable: None,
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
    fn non_trivial_runfiles_cache_in_place_and_invalidate_on_binary_or_runfile_change() {
        use std::os::unix::fs::PermissionsExt;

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

        // Adding an actual data file in runfiles_manifest caches an in-place manifest
        // entry pointing at `exe` (not copied into `binaries/`) so warm runs skip Bazel.
        let data_file = repo_root.join("tools/tool/data.txt");
        touch(&data_file, "hello-v1");
        touch(
            &manifest,
            &format!(
                "_main/tools/tool/tool {}\n_main/tools/tool/data.txt {}\n_repo_mapping {}\n",
                exe.display(),
                data_file.display(),
                repo_mapping.display()
            ),
        );
        let in_place = record_in(&cache_root, &repo_root, target, &env_key, &exe, &[])
            .unwrap()
            .expect("non-trivial runfiles target must record in-place manifest entry");
        assert_eq!(
            in_place, exe,
            "non-trivial runfiles target must execute in place rather than copying into binaries/"
        );
        assert_eq!(
            lookup_in(&cache_root, &repo_root, target, &env_key),
            Some(exe.clone()),
            "warm lookup for intact in-place runfiles target must hit without Bazel"
        );

        // Mutating a runfile on disk (e.g. another branch overwriting the dedicated
        // output base) must invalidate the in-place hit even if `exe` bytes are unchanged.
        touch(&data_file, "hello-v2");
        assert!(
            lookup_in(&cache_root, &repo_root, target, &env_key).is_none(),
            "changed runfile content must invalidate in-place runfiles hit"
        );

        // Restoring data_file restores hit; overwriting `exe` must also invalidate.
        touch(&data_file, "hello-v1");
        assert_eq!(lookup_in(&cache_root, &repo_root, target, &env_key), Some(exe.clone()));
        touch(&exe, "#!/bin/sh\necho overwritten\n");
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            lookup_in(&cache_root, &repo_root, target, &env_key).is_none(),
            "overwritten in-place binary must invalidate cache hit"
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
        let repo_a_clone = repo_a.clone();
        let env_a_clone = env_a.clone();
        let thread_a = thread::spawn(move || {
            // Different repo identities acquire distinct per-repo build locks.
            let _build_lock_a = super::acquire_build_lock(&cache_a, &repo_a_clone, target).unwrap();
            super::record_snapshot_in_with_hook(&cache_a, target, &env_a_clone, &exe_a, &inputs_a, move || {
                // Signal repo B right after repo A stages its binary, before A writes its manifest.
                staged_tx.send(()).unwrap();
                thread::sleep(Duration::from_millis(80));
            })
            .unwrap()
            .expect("staged_a")
        });

        let cache_b = cache_root.clone();
        let repo_b_clone = repo_b.clone();
        let env_b_clone = env_b.clone();
        let thread_b = thread::spawn(move || {
            let _build_lock_b = super::acquire_build_lock(&cache_b, &repo_b_clone, target).unwrap();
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
}
