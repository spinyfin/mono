use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use fs4::fs_std::FileExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::app::RepobinError;
use crate::build_env::{file_sha256, hex_digest, list_package_files, parse_bazelignore, slash_path, update_framed};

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
const BUILD_LOCK_FILE: &str = "build.lock";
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
}

#[derive(Debug)]
pub struct BuildLock {
    _file: File,
}

/// Acquire an exclusive cross-process lock covering cold-miss Bazel builds and
/// repobin's shared dedicated output base.
pub fn acquire_build_lock(cache_root: &Path) -> Result<BuildLock, RepobinError> {
    let locks_dir = cache_root.join(LOCKS_SUBDIR);
    fs::create_dir_all(&locks_dir).map_err(|source| RepobinError::CreateCacheDir {
        path: locks_dir.clone(),
        source,
    })?;
    let lock_path = locks_dir.join(BUILD_LOCK_FILE);
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|source| RepobinError::OpenCacheLock {
            path: lock_path.clone(),
            source,
        })?;
    FileExt::lock_exclusive(&file).map_err(|source| RepobinError::AcquireCacheLock {
        path: lock_path,
        source,
    })?;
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

        let bin = binary_path(cache_root, &entry.content_key);
        if !is_executable_file(&bin) {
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

        return Some(bin);
    }

    None
}

pub fn record_in(
    cache_root: &Path,
    repo_root: &Path,
    target: &str,
    env_key: &str,
    executable_path: &Path,
    source_files: &[PathBuf],
) -> Result<Option<PathBuf>, RepobinError> {
    if !executable_path.is_file() {
        return Ok(None);
    }

    let Some(CollectedInputs {
        witnesses,
        glob_packages,
    }) = collect_witnesses_and_globs(repo_root, target, source_files)
    else {
        return Ok(None);
    };
    if witnesses.is_empty() {
        return Ok(None);
    }

    let content_key = compute_content_key(env_key, &witnesses, &glob_packages);
    let cached_bin = stage_cached_binary(cache_root, &content_key, executable_path)?;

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
            witnesses,
            glob_packages,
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

    Ok(Some(cached_bin))
}

struct CollectedInputs {
    witnesses: BTreeMap<String, String>,
    glob_packages: BTreeMap<String, Vec<String>>,
}

fn collect_witnesses_and_globs(repo_root: &Path, target: &str, source_files: &[PathBuf]) -> Option<CollectedInputs> {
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
    // Cargo.toml files), and detect packages whose BUILD file uses `glob(`.
    let mut extra_cargo_tomls = Vec::new();
    let mut glob_pkg_dirs = BTreeSet::new();
    for rel in &candidate_rel_paths {
        let path = Path::new(rel);
        let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if file_name == "BUILD.bazel" || file_name == "BUILD" {
            let pkg_dir_rel = path.parent().map(slash_path).unwrap_or_default();
            let abs_build = repo_root.join(rel);
            if let Ok(build_text) = fs::read_to_string(&abs_build)
                && build_text.contains("glob(")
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
            }],
        };
        fs::write(&entry, serde_json::to_vec(&bad).unwrap()).unwrap();
        assert!(lookup_in(&cache_root, &repo_root, target, &env_key).is_none());
    }
}
