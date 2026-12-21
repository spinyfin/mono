//! Automatic discovery and reclamation of orphaned Bazel output bases.
//!
//! Bazel places each workspace's private output tree outside the workspace at
//! `<output_user_root>/<md5(workspace_path)>` and writes the owning workspace's
//! absolute path into `<output_base>/DO_NOT_BUILD_HERE`. On macOS hosts where
//! both native macOS Bazel (`~/Library/Caches/bazel/_bazel_<user>/`) and
//! XDG/custom-root invocations (`~/.cache/bazel/_bazel_<user>/` or
//! `~/.cache/bazel/`) have run, orphaned trees accumulate in both hierarchies
//! whenever workspace directories disappear without a matching output-base
//! removal.
//!
//! `cube workspace reclaim-bazel-bases` uses this same classifier: it probes a
//! single root via `bazel info output_base` and passes that root in
//! [`OrphanReclaimOptions::scan_roots`] with an empty volume filter. Automatic
//! reclamation under disk pressure additionally must:
//! - run without spawning a cold `bazel` server subprocess on the lease path;
//! - scan every configured or standard per-user Bazel cache root on the
//!   pressured volume;
//! - prove ownership from `DO_NOT_BUILD_HERE` (or `.cube-removing-owner` for an
//!   interrupted retirement) so non-Cube checkouts on the same host are never
//!   mistaken for orphans;
//! - spare every existing workspace's warm output base (leased, free,
//!   unhealthy, staged, or external to Cube), any base with a live Bazel server
//!   or occupant process, and shared `install/` or `cache/` trees;
//! - record an explicit per-candidate reason whenever it declines to remove an
//!   output base.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use bazel_support::{is_output_base_dir_name, logical_bazelrc_lines, shell_split};
use workspace_procs::{LiveProcess, WorkspaceProcessTable, bazel as bazel_procs, current_euid};

use crate::config::PoolConfig;
use crate::lock::RepoLock;
use crate::metadata::{WorkspaceRecord, WorkspaceState};
use crate::store::{Store, WorkspaceListFilter};
use crate::{audit, config};

use crate::app::bazel_output_base::{hash_workspace_path, remove_output_base, remove_owner_record};
use crate::app::disk::{DiskSpace, human_bytes};
use crate::app::errors::{CubeError, Result};
use crate::app::util::orphan_bazel_lock_path;

const MAX_BAZELRC_IMPORT_DEPTH: usize = 8;
const ANCESTRY_WALK_DEPTH: usize = 64;
/// Cap on per-candidate skip arrays written to audit events and command
/// JSON. High-volume benign reasons are collapsed to counts; anything past
/// this cap is replaced with a `truncated` marker.
pub(super) const SKIP_DETAIL_CAP: usize = 32;
/// Measured `ProcessView::capture` / `SystemWorkspaceProcessTable::list` on a
/// development host (2026-12-20): 7 ms for 629 processes of the same uid
/// (cwd + argv per pid on macOS; three runs 6.4–7.1 ms via the same
/// `proc_listpids` / `proc_pidinfo` / `KERN_PROCARGS2` syscalls). Padded to
/// 500 ms so a loaded host still has time to snapshot before the lease
/// deadline.
const PROCESS_VIEW_CAPTURE_BUDGET: Duration = Duration::from_millis(500);
/// Skip starting another output-base removal when remaining lease budget is
/// below this floor. This only avoids starting at the end of the budget;
/// removal is synchronous and a single removal can still exceed the deadline.
/// The floor is a scheduling heuristic, not a measured removal-time bound.
const ORPHAN_REMOVAL_BUDGET_FLOOR: Duration = Duration::from_secs(2);

#[derive(Default, bon::Builder)]
pub(super) struct OrphanReclaimOptions<'a> {
    pub(super) database_path: Option<&'a Path>,
    /// When non-empty, only output bases sitting on the same filesystem volume
    /// as at least one path in `volume_paths` are reclaimed; bases on other
    /// volumes are skipped with `different_volume`.
    #[builder(default = const { &[] })]
    pub(super) volume_paths: &'a [PathBuf],
    #[builder(default)]
    pub(super) dry_run: bool,
    pub(super) deadline: Option<Instant>,
    /// When set, scan these directories instead of discovering host cache
    /// roots. Used by `cube workspace reclaim-bazel-bases` after a `bazel info`
    /// probe, and by tests.
    pub(super) scan_roots: Option<&'a [PathBuf]>,
    /// When true, run even if `[pool] reclaim-orphan-bazel-bases` is off.
    /// `cube workspace reclaim-bazel-bases` always sets this; lease and cleanup
    /// honour the kill switch.
    #[builder(default)]
    pub(super) force: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(super) struct PlannedOrphanBase {
    pub(super) path: PathBuf,
    pub(super) workspace_path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(super) struct RemovedOrphanBase {
    pub(super) path: PathBuf,
    pub(super) workspace_path: PathBuf,
    pub(super) available_delta_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(super) struct SkippedOutputBase {
    pub(super) path: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) workspace_path: Option<PathBuf>,
    pub(super) reason: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(super) struct FailedOrphanBase {
    pub(super) path: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) workspace_path: Option<PathBuf>,
    pub(super) error: String,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, bon::Builder)]
#[builder(on(String, into))]
pub(super) struct OrphanBazelReclaimReport {
    #[builder(default)]
    pub(super) enabled: bool,
    #[builder(default)]
    pub(super) roots_scanned: Vec<PathBuf>,
    #[builder(default)]
    pub(super) candidates_examined: usize,
    #[builder(default)]
    pub(super) planned: Vec<PlannedOrphanBase>,
    #[builder(default)]
    pub(super) removed: Vec<RemovedOrphanBase>,
    #[builder(default)]
    pub(super) skipped: Vec<SkippedOutputBase>,
    #[builder(default)]
    pub(super) failed: Vec<FailedOrphanBase>,
    #[builder(default)]
    pub(super) available_delta_bytes: u64,
    #[builder(default)]
    pub(super) deadline_reached: bool,
    /// Unrelated processes whose cwd could not be read, recorded in the report
    /// without failing the whole reclaim pass.
    #[builder(default)]
    pub(super) unknown_cwd_ignored: Vec<String>,
}

impl OrphanBazelReclaimReport {
    pub(super) fn failures_for_audit(&self) -> BoundedDetails<FailedOrphanBase> {
        BoundedDetails::new(&self.failed)
    }

    pub(super) fn unknown_cwd_for_audit(&self) -> BoundedDetails<String> {
        BoundedDetails::new(&self.unknown_cwd_ignored)
    }

    pub(super) fn skip_counts(&self) -> BTreeMap<&'static str, usize> {
        let mut counts = BTreeMap::new();
        for skipped in &self.skipped {
            *counts.entry(skipped.reason).or_insert(0) += 1;
        }
        counts
    }

    /// Per-candidate skips kept for audit/JSON: actionable reasons only, capped,
    /// with high-volume benign reasons (`workspace_exists`, `workspace_leased`)
    /// collapsed to [`Self::skip_counts`].
    pub(super) fn skips_for_audit(&self) -> Vec<SkippedOutputBase> {
        cap_skip_details(
            self.skipped
                .iter()
                .filter(|s| !is_high_volume_output_base_skip(s.reason))
                .cloned(),
            |reason, omitted| SkippedOutputBase {
                path: PathBuf::new(),
                workspace_path: None,
                reason,
                detail: Some(format!("{omitted} more omitted")),
            },
        )
    }
}

pub(super) fn is_high_volume_output_base_skip(reason: &str) -> bool {
    matches!(reason, "workspace_exists" | "workspace_leased")
}

pub(super) fn is_high_volume_workspace_skip(reason: &str) -> bool {
    matches!(
        reason,
        "leased" | "high_water_reached" | "within_idle_window" | "above_low_water" | "recovered_after_orphan_reclaim"
    )
}

/// Bounded details with exact totals, shared by audit and command JSON.
#[derive(Debug, Clone, serde::Serialize)]
pub(super) struct BoundedDetails<T> {
    pub(super) total: usize,
    pub(super) omitted: usize,
    pub(super) details: Vec<T>,
}

impl<T: Clone> BoundedDetails<T> {
    pub(super) fn new(items: &[T]) -> Self {
        Self {
            total: items.len(),
            omitted: items.len().saturating_sub(SKIP_DETAIL_CAP),
            details: items.iter().take(SKIP_DETAIL_CAP).cloned().collect(),
        }
    }
}

pub(super) fn cap_skip_details<T>(
    items: impl IntoIterator<Item = T>,
    truncated: impl FnOnce(&'static str, usize) -> T,
) -> Vec<T> {
    let mut out = Vec::new();
    let mut omitted = 0usize;
    for item in items {
        if out.len() < SKIP_DETAIL_CAP {
            out.push(item);
        } else {
            omitted += 1;
        }
    }
    if omitted > 0 {
        out.push(truncated("truncated", omitted));
    }
    out
}

/// Resolve existing ancestor symlinks (for example `/tmp` -> `/private/tmp` on
/// macOS) even when the leaf directory itself has already been deleted.
pub(super) fn normalize_existing_ancestors(path: &Path) -> PathBuf {
    if !path.is_absolute() {
        return path.to_path_buf();
    }
    if let Ok(canonical) = fs::canonicalize(path) {
        return canonical;
    }
    // Fast path when there are no `..` components: walk upward from the leaf
    // until an existing ancestor canonicalizes, then reattach the missing suffix.
    if !path.components().any(|c| matches!(c, Component::ParentDir)) {
        let mut suffix = Vec::new();
        let mut cur = path;
        while let Some(name) = cur.file_name() {
            suffix.push(name.to_os_string());
            let Some(parent) = cur.parent() else {
                break;
            };
            if let Ok(mut canonical) = fs::canonicalize(parent) {
                for part in suffix.into_iter().rev() {
                    canonical.push(part);
                }
                return canonical;
            }
            cur = parent;
        }
    }
    let mut normalized = PathBuf::from("/");
    for part in path.components() {
        match part {
            Component::ParentDir => {
                normalized.pop();
            }
            Component::Normal(name) => normalized.push(name),
            _ => {}
        }
        if let Ok(canonical) = fs::canonicalize(&normalized) {
            normalized = canonical;
        }
    }
    normalized
}

/// Read the workspace path recorded in an output base's `DO_NOT_BUILD_HERE`
/// marker (or `.cube-removing-owner` record), without following symlinks on the
/// marker file itself.
pub(super) fn read_regular_marker_path(marker: &Path) -> std::result::Result<Option<PathBuf>, &'static str> {
    let meta = match fs::symlink_metadata(marker) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("invalid_ownership_marker"),
    };
    if !meta.file_type().is_file() {
        return Err("invalid_ownership_marker");
    }
    let raw = fs::read_to_string(marker).map_err(|_| "invalid_ownership_marker")?;
    let first_line = raw.lines().next().unwrap_or("").trim_end_matches(['\r', '\n']);
    if first_line.trim().is_empty() {
        return Err("invalid_ownership_marker");
    }
    let owner = PathBuf::from(first_line);
    if !owner.is_absolute() {
        return Err("invalid_ownership_marker");
    }
    Ok(Some(owner))
}

/// Default Bazel cache parent directories for `home` and `xdg_cache_home`,
/// covering both macOS (`~/Library/Caches/bazel`) and XDG/Linux
/// (`$XDG_CACHE_HOME/bazel` and `~/.cache/bazel`), plus any explicit
/// `startup --output_user_root` configured in `~/.bazelrc`.
pub(super) fn host_bazel_cache_bases_for_env(home: Option<&Path>, xdg_cache_home: Option<&Path>) -> Vec<PathBuf> {
    let mut bases = Vec::new();
    if let Some(home) = home.filter(|p| !p.as_os_str().is_empty()) {
        bases.push(home.join("Library/Caches/bazel"));
        if let Some(xdg) = xdg_cache_home.filter(|p| !p.as_os_str().is_empty()) {
            bases.push(xdg.join("bazel"));
        }
        bases.push(home.join(".cache/bazel"));
        for rc_root in bazelrc_output_user_roots(&home.join(".bazelrc"), home, 0) {
            bases.push(rc_root);
        }
    } else if let Some(xdg) = xdg_cache_home.filter(|p| !p.as_os_str().is_empty()) {
        bases.push(xdg.join("bazel"));
    }
    bases
}

fn bazelrc_output_user_roots(rc: &Path, home: &Path, depth: usize) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let Ok(text) = fs::read_to_string(rc) else {
        return roots;
    };
    let Ok(lines) = logical_bazelrc_lines(&text) else {
        return roots;
    };
    for (_, line) in lines {
        let Ok(tokens) = shell_split(&line) else {
            continue;
        };
        let mut iter = tokens.iter().map(String::as_str);
        match iter.next() {
            Some("import" | "try-import") if depth < MAX_BAZELRC_IMPORT_DEPTH => {
                if let Some(nested) = iter.next().and_then(|raw| expand_home_path(raw, home)) {
                    roots.extend(bazelrc_output_user_roots(&nested, home, depth + 1));
                }
            }
            Some("startup") => {
                while let Some(token) = iter.next() {
                    let value = if let Some(v) = token.strip_prefix("--output_user_root=") {
                        Some(v)
                    } else if token == "--output_user_root" {
                        iter.next()
                    } else {
                        None
                    };
                    if let Some(root) = value.and_then(|raw| expand_home_path(raw, home)) {
                        roots.push(root);
                    }
                }
            }
            _ => {}
        }
    }
    roots
}

fn expand_home_path(raw: &str, home: &Path) -> Option<PathBuf> {
    if raw.is_empty() || raw.starts_with("%workspace%") {
        return None;
    }
    let path = if raw == "~" {
        home.to_path_buf()
    } else if let Some(rest) = raw.strip_prefix("~/") {
        home.join(rest)
    } else {
        PathBuf::from(raw)
    };
    path.is_absolute().then_some(path)
}

/// Expand seed Bazel directories into concrete scan roots: each existing seed
/// directory itself (for `--output_user_root=<dir>` layouts) plus any
/// `_bazel_*` child directories inside it (for default `<cache>/bazel/_bazel_<user>`
/// layouts), deduplicated by canonical path.
pub(super) fn expand_scan_roots(seeds: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    let mut seen = BTreeSet::new();
    let mut roots = Vec::new();
    let mut push_dir = |dir: PathBuf| {
        if !dir.is_dir() {
            return;
        }
        let canonical = fs::canonicalize(&dir).unwrap_or(dir);
        if seen.insert(canonical.clone()) {
            roots.push(canonical);
        }
    };

    for seed in seeds {
        if !seed.is_dir() {
            continue;
        }
        let subdirs: Vec<PathBuf> = fs::read_dir(&seed)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name();
                let name = name.to_str()?;
                if name.starts_with("_bazel_") && entry.path().is_dir() {
                    Some(entry.path())
                } else {
                    None
                }
            })
            .collect();
        for subdir in subdirs {
            push_dir(subdir);
        }
        push_dir(seed);
    }
    roots
}

fn discover_scan_roots(pool: &PoolConfig, store: &Store) -> Vec<PathBuf> {
    #[cfg(test)]
    if let Some(injected) = testing::injected_roots() {
        return expand_scan_roots(injected);
    }
    if let Some(configured) = pool.configured_bazel_output_roots() {
        return expand_scan_roots(configured);
    }
    #[cfg(test)]
    {
        // Under cfg(test), never fall back to the host user's real Bazel cache
        // directories when a test did not configure fixture roots.
        let _ = store;
        Vec::new()
    }
    #[cfg(not(test))]
    {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let xdg = std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from);
        let mut seeds = host_bazel_cache_bases_for_env(home.as_deref(), xdg.as_deref());
        for ws in store
            .list_workspaces_filtered(&WorkspaceListFilter::default())
            .unwrap_or_default()
        {
            if let Some(base) = bazel_procs::output_base_from_symlink(&ws.workspace_path)
                && let Some(parent) = base.parent()
            {
                seeds.push(parent.to_path_buf());
            }
        }
        expand_scan_roots(seeds)
    }
}

#[derive(Default)]
struct CandidateEntry {
    base_dir: Option<PathBuf>,
    removing_dir: Option<PathBuf>,
    owner_file: Option<PathBuf>,
    invalid_reason: Option<&'static str>,
}

impl CandidateEntry {
    fn primary_path(&self, root: &Path, hash: &str) -> PathBuf {
        self.base_dir
            .clone()
            .or_else(|| self.removing_dir.clone())
            .or_else(|| self.owner_file.clone())
            .unwrap_or_else(|| root.join(hash))
    }
}

struct RegistryView {
    by_norm_path: HashMap<PathBuf, WorkspaceRecord>,
    by_hash: HashMap<String, WorkspaceRecord>,
    cleanup_marked: HashSet<(String, String)>,
    repo_sources_norm: HashSet<PathBuf>,
    repo_source_hashes: HashSet<String>,
}

impl RegistryView {
    fn capture(store: &Store) -> Self {
        let mut by_norm_path = HashMap::new();
        let mut by_hash = HashMap::new();
        for record in store
            .list_workspaces_filtered(&WorkspaceListFilter::default())
            .unwrap_or_default()
        {
            let norm = normalize_existing_ancestors(&record.workspace_path);
            by_hash.insert(hash_workspace_path(&record.workspace_path), record.clone());
            by_hash.insert(hash_workspace_path(&norm), record.clone());
            by_norm_path.insert(norm, record);
        }
        let cleanup_marked = store
            .list_workspace_cleanup_states(None)
            .unwrap_or_default()
            .into_iter()
            .filter(|s| s.status.is_some())
            .map(|s| (s.repo, s.workspace_id))
            .collect();
        let mut repo_sources_norm = HashSet::new();
        let mut repo_source_hashes = HashSet::new();
        for repo in store.list_repos().unwrap_or_default() {
            if let Some(source) = repo.source {
                let norm = normalize_existing_ancestors(&source);
                repo_source_hashes.insert(hash_workspace_path(&source));
                repo_source_hashes.insert(hash_workspace_path(&norm));
                repo_sources_norm.insert(norm);
            }
        }
        Self {
            by_norm_path,
            by_hash,
            cleanup_marked,
            repo_sources_norm,
            repo_source_hashes,
        }
    }

    fn lookup(&self, hash: &str, owner_norm: Option<&Path>) -> Option<&WorkspaceRecord> {
        owner_norm
            .and_then(|p| self.by_norm_path.get(p))
            .or_else(|| self.by_hash.get(hash))
    }

    fn is_cleanup_marked(&self, record: &WorkspaceRecord) -> bool {
        self.cleanup_marked
            .contains(&(record.repo.clone(), record.workspace_id.clone()))
    }
}

struct BazelServerPaths {
    output_base_norm: Option<PathBuf>,
    workspace_dir_norm: Option<PathBuf>,
}

struct NormalizedProcess {
    pid: i32,
    command: String,
    cwd_norm: Option<PathBuf>,
    bazel_server: Option<BazelServerPaths>,
}

#[derive(Clone)]
struct UnknownCwdProcess {
    pid: i32,
    command: String,
    could_be_bazel: bool,
}

struct ProcessView<'a> {
    table: &'a dyn WorkspaceProcessTable,
    processes: std::result::Result<Vec<NormalizedProcess>, String>,
    unknown_cwd: Vec<UnknownCwdProcess>,
}

impl<'a> ProcessView<'a> {
    fn capture(table: &'a dyn WorkspaceProcessTable) -> Self {
        match table.list() {
            Ok(raw_processes) => {
                let by_pid: HashMap<i32, &LiveProcess> = raw_processes.iter().map(|p| (p.pid, p)).collect();
                let protected_pids = own_ancestry(table.own_pid(), &by_pid);
                let mut unknown_cwd = Vec::new();
                let mut processes = Vec::with_capacity(raw_processes.len());
                for listed in &raw_processes {
                    if listed.pid <= 1 || protected_pids.contains(&listed.pid) {
                        continue;
                    }
                    let refreshed;
                    let proc = if process_identity_unreadable(listed)
                        || (listed.cwd.is_none() && process_could_be_bazel(listed))
                    {
                        match table.snapshot(listed.pid) {
                            Ok(proc) => {
                                refreshed = proc;
                                &refreshed
                            }
                            Err(err) if err.kind() == io::ErrorKind::NotFound || err.raw_os_error() == Some(3) => {
                                continue;
                            }
                            Err(_) => listed,
                        }
                    } else {
                        listed
                    };
                    if proc.pid <= 1 || protected_pids.contains(&proc.pid) {
                        continue;
                    }
                    if proc.cwd.is_none() || process_identity_unreadable(proc) {
                        unknown_cwd.push(UnknownCwdProcess {
                            pid: proc.pid,
                            command: proc.command.clone(),
                            could_be_bazel: process_could_be_bazel(proc),
                        });
                    }
                    let cwd_norm = proc.cwd.as_deref().map(normalize_existing_ancestors);
                    let bazel_server = bazel_procs::is_bazel_server(proc).then(|| BazelServerPaths {
                        output_base_norm: bazel_procs::server_output_base(proc)
                            .map(|p| normalize_existing_ancestors(&p)),
                        workspace_dir_norm: bazel_procs::server_workspace_directory(proc)
                            .map(|p| normalize_existing_ancestors(&p)),
                    });
                    processes.push(NormalizedProcess {
                        pid: proc.pid,
                        command: proc.command.clone(),
                        cwd_norm,
                        bazel_server,
                    });
                }
                Self {
                    table,
                    processes: Ok(processes),
                    unknown_cwd,
                }
            }
            Err(err) => Self {
                table,
                processes: Err(err.to_string()),
                unknown_cwd: Vec::new(),
            },
        }
    }

    fn unknown_cwd_detail(entries: &[UnknownCwdProcess]) -> Option<String> {
        if entries.is_empty() {
            return None;
        }
        const MAX_LISTED: usize = 10;
        let listed: Vec<String> = entries
            .iter()
            .take(MAX_LISTED)
            .map(|p| format!("{} ({})", p.pid, p.command))
            .collect();
        let extra = entries.len().saturating_sub(listed.len());
        if extra > 0 {
            Some(format!(
                "unverified process identity or working directory for pids: {} (+{extra} more)",
                listed.join(", ")
            ))
        } else {
            Some(format!(
                "unverified process identity or working directory for pids: {}",
                listed.join(", ")
            ))
        }
    }

    fn ignored_unknown_cwd_labels(&self) -> Vec<String> {
        self.unknown_cwd
            .iter()
            .filter(|p| !p.could_be_bazel)
            .map(|p| format!("{} ({})", p.pid, p.command))
            .collect()
    }

    fn check_candidate(
        &self,
        entry: &CandidateEntry,
        owner_norm: &Path,
    ) -> std::result::Result<(), (&'static str, Option<String>)> {
        let processes = match &self.processes {
            Ok(list) => list,
            Err(err) => return Err(("process_verification_failed", Some(err.clone()))),
        };
        let blocking_unknown: Vec<UnknownCwdProcess> =
            self.unknown_cwd.iter().filter(|p| p.could_be_bazel).cloned().collect();
        if let Some(detail) = Self::unknown_cwd_detail(&blocking_unknown) {
            return Err(("process_verification_failed", Some(detail)));
        }

        let mut base_paths = Vec::new();
        if let Some(base) = &entry.base_dir {
            base_paths.push(normalize_existing_ancestors(base));
        }
        if let Some(removing) = &entry.removing_dir {
            base_paths.push(normalize_existing_ancestors(removing));
        }

        check_server_pid_files(self.table, entry, &base_paths, owner_norm)?;

        for proc in processes {
            let inside_base = proc
                .cwd_norm
                .as_ref()
                .is_some_and(|cwd| base_paths.iter().any(|base| cwd.starts_with(base)));

            if let Some(server) = &proc.bazel_server {
                let matches_output_base = server.output_base_norm.as_ref().is_some_and(|p| base_paths.contains(p));
                let matches_workspace = server.workspace_dir_norm.as_ref().is_some_and(|ws| ws == owner_norm);
                if matches_output_base || matches_workspace || inside_base {
                    return Err(("bazel_server_running", Some(format!("server pid {}", proc.pid))));
                }
            } else if inside_base {
                return Err(("active_process", Some(format!("pid {} ({})", proc.pid, proc.command))));
            }
        }

        Ok(())
    }
}

fn check_server_pid_files(
    table: &dyn WorkspaceProcessTable,
    entry: &CandidateEntry,
    base_paths: &[PathBuf],
    owner_norm: &Path,
) -> std::result::Result<(), (&'static str, Option<String>)> {
    // Check `server/server.pid.txt` in either tree, verifying the live
    // process is actually a Bazel server (or unreadable, failing closed) so a
    // recycled PID does not block reclamation indefinitely.
    for dir in entry.base_dir.iter().chain(entry.removing_dir.iter()) {
        let pid_file = dir.join("server/server.pid.txt");
        if let Ok(meta) = fs::symlink_metadata(&pid_file)
            && meta.file_type().is_file()
            && let Ok(raw) = fs::read_to_string(&pid_file)
            && let Ok(pid) = raw.trim().parse::<i32>()
            && pid > 1
        {
            match table.snapshot(pid) {
                Ok(proc) => {
                    if pid_file_process_is_live_server(&proc, base_paths, owner_norm) {
                        return Err(("bazel_server_running", Some(format!("server pid {pid}"))));
                    }
                }
                // ENOENT or ESRCH (3 on macOS and Linux) means the recorded process exited.
                Err(err) if err.kind() == io::ErrorKind::NotFound || err.raw_os_error() == Some(3) => {}
                Err(err) => {
                    return Err((
                        "process_verification_failed",
                        Some(format!("cannot inspect server pid {pid}: {err}")),
                    ));
                }
            }
        }
    }
    Ok(())
}

fn process_identity_unreadable(proc: &LiveProcess) -> bool {
    proc.command.starts_with("uninspectable:")
        || proc.argv.is_empty()
        || (Path::new(&proc.command).file_name().is_some_and(|n| n == "java") && proc.argv.len() <= 1)
}

fn process_could_be_bazel(proc: &LiveProcess) -> bool {
    if process_identity_unreadable(proc) || bazel_procs::is_bazel_server(proc) {
        return true;
    }
    let mut names = std::iter::once(proc.command.as_str()).chain(proc.argv.iter().map(String::as_str));
    names.any(|s| {
        let file = Path::new(s).file_name().and_then(|n| n.to_str()).unwrap_or(s);
        let lower = file.to_ascii_lowercase();
        lower == "bazel"
            || lower == "bazelisk"
            || lower.starts_with("bazel(")
            || lower.starts_with("bazel-")
            || s.contains("A-server.jar")
    })
}

fn pid_file_process_is_live_server(proc: &LiveProcess, base_paths: &[PathBuf], owner_norm: &Path) -> bool {
    // Fail closed when the OS did not let us inspect the process's argv or cwd.
    if proc.argv.is_empty() || proc.cwd.is_none() {
        return true;
    }
    if !bazel_procs::is_bazel_server(proc) {
        return false;
    }
    let output_base = bazel_procs::server_output_base(proc).map(|p| normalize_existing_ancestors(&p));
    let workspace_dir = bazel_procs::server_workspace_directory(proc).map(|p| normalize_existing_ancestors(&p));
    let cwd_in_base = proc
        .cwd
        .as_deref()
        .map(normalize_existing_ancestors)
        .is_some_and(|cwd| base_paths.iter().any(|base| cwd.starts_with(base)));
    output_base.as_ref().is_some_and(|p| base_paths.contains(p))
        || workspace_dir.as_ref().is_some_and(|ws| ws == owner_norm)
        || cwd_in_base
        || (output_base.is_none() && workspace_dir.is_none())
}

fn own_ancestry(own_pid: i32, by_pid: &HashMap<i32, &LiveProcess>) -> HashSet<i32> {
    let mut chain = HashSet::new();
    let mut current = own_pid;
    for _ in 0..ANCESTRY_WALK_DEPTH {
        if current <= 0 || !chain.insert(current) {
            break;
        }
        match by_pid.get(&current) {
            Some(proc) => current = proc.ppid,
            None => break,
        }
    }
    chain
}

fn volume_id(path: &Path) -> Option<u64> {
    fs::metadata(path).ok().map(|m| m.dev())
}

fn remaining_budget(deadline: Option<Instant>) -> Option<Duration> {
    Some(deadline?.saturating_duration_since(Instant::now()))
}

/// Reclaim Bazel output bases whose workspace directory no longer exists.
///
/// Honouring `[pool] reclaim-orphan-bazel-bases` /
/// `CUBE_POOL_RECLAIM_ORPHAN_BAZEL_BASES`: when switched off, returns
/// immediately with `enabled: false` and touches nothing on disk.
pub(super) fn reclaim_orphaned_bazel_output_bases(
    process_table: &dyn WorkspaceProcessTable,
    store: &Store,
    opts: &OrphanReclaimOptions<'_>,
) -> OrphanBazelReclaimReport {
    let pool = config::load_config().unwrap_or_default().pool;
    if !opts.force && !pool.reclaim_orphan_bazel_bases() {
        return OrphanBazelReclaimReport::builder().enabled(false).build();
    }

    let roots = match opts.scan_roots {
        Some(explicit) => expand_scan_roots(explicit.iter().cloned()),
        None => discover_scan_roots(&pool, store),
    };
    let mut report = OrphanBazelReclaimReport::builder()
        .enabled(true)
        .roots_scanned(roots.clone())
        .build();
    if roots.is_empty() {
        return report;
    }

    let target_volumes: Option<HashSet<u64>> = if opts.volume_paths.is_empty() {
        None
    } else {
        let devs: HashSet<u64> = opts.volume_paths.iter().filter_map(|p| volume_id(p)).collect();
        (!devs.is_empty()).then_some(devs)
    };
    let registry = RegistryView::capture(store);
    let mut process_view: Option<ProcessView<'_>> = None;
    let euid = current_euid();

    for root in &roots {
        let root_same_volume = match (&target_volumes, volume_id(root)) {
            (Some(want), Some(have)) => want.contains(&have),
            _ => true,
        };
        let candidates = match collect_root_candidates(root) {
            Ok(c) => c,
            Err(err) => {
                eprintln!(
                    "cube: orphan bazel base cleanup: failed to read {}: {err}",
                    root.display()
                );
                continue;
            }
        };

        for (hash, entry) in candidates {
            report.candidates_examined += 1;
            let display_path = entry.primary_path(root, &hash);

            if !opts.dry_run && opts.deadline.is_some_and(|d| Instant::now() >= d) {
                report.deadline_reached = true;
                report.skipped.push(SkippedOutputBase {
                    path: display_path,
                    workspace_path: None,
                    reason: "budget_exhausted",
                    detail: None,
                });
                continue;
            }

            if !root_same_volume {
                report.skipped.push(SkippedOutputBase {
                    path: display_path,
                    workspace_path: None,
                    reason: "different_volume",
                    detail: None,
                });
                continue;
            }

            if let Some(reason) = entry.invalid_reason {
                report.skipped.push(SkippedOutputBase {
                    path: display_path,
                    workspace_path: None,
                    reason,
                    detail: None,
                });
                continue;
            }

            if fs::symlink_metadata(&display_path).is_ok_and(|m| m.uid() != euid) {
                report.skipped.push(SkippedOutputBase {
                    path: display_path,
                    workspace_path: None,
                    reason: "foreign_uid",
                    detail: None,
                });
                continue;
            }

            let owner_path = match resolve_candidate_owner(&entry) {
                Ok(Some(owner)) => owner,
                Ok(None) => {
                    let reason = match registry.lookup(&hash, None) {
                        Some(rec) if rec.state == WorkspaceState::Leased => "workspace_leased",
                        Some(rec) if registry.is_cleanup_marked(rec) => "cleanup_marked",
                        Some(rec) if rec.workspace_path.exists() => "workspace_exists",
                        _ if registry.repo_source_hashes.contains(&hash) => "workspace_exists",
                        _ => "missing_ownership_marker",
                    };
                    report.skipped.push(SkippedOutputBase {
                        path: display_path,
                        workspace_path: registry.lookup(&hash, None).map(|r| r.workspace_path.clone()),
                        reason,
                        detail: None,
                    });
                    continue;
                }
                Err(reason) => {
                    report.skipped.push(SkippedOutputBase {
                        path: display_path,
                        workspace_path: None,
                        reason,
                        detail: None,
                    });
                    continue;
                }
            };

            let owner_norm = normalize_existing_ancestors(&owner_path);
            if let Some(reason) = live_workspace_skip_reason(&registry, &hash, &owner_path, &owner_norm) {
                report.skipped.push(SkippedOutputBase {
                    path: display_path,
                    workspace_path: Some(owner_path),
                    reason,
                    detail: None,
                });
                continue;
            }

            if remaining_budget(opts.deadline).is_some_and(|left| left < PROCESS_VIEW_CAPTURE_BUDGET)
                && process_view.is_none()
            {
                report.deadline_reached = true;
                report.skipped.push(SkippedOutputBase {
                    path: display_path,
                    workspace_path: Some(owner_path),
                    reason: "budget_exhausted",
                    detail: None,
                });
                continue;
            }
            let view = process_view.get_or_insert_with(|| {
                let captured = ProcessView::capture(process_table);
                report.unknown_cwd_ignored = captured.ignored_unknown_cwd_labels();
                captured
            });
            if let Err((reason, detail)) = view.check_candidate(&entry, &owner_norm) {
                report.skipped.push(SkippedOutputBase {
                    path: display_path,
                    workspace_path: Some(owner_path),
                    reason,
                    detail,
                });
                continue;
            }

            if opts.dry_run {
                report.planned.push(PlannedOrphanBase {
                    path: display_path,
                    workspace_path: owner_path,
                });
                continue;
            }

            if remaining_budget(opts.deadline).is_some_and(|left| left < ORPHAN_REMOVAL_BUDGET_FLOOR) {
                report.deadline_reached = true;
                report.skipped.push(SkippedOutputBase {
                    path: display_path,
                    workspace_path: Some(owner_path),
                    reason: "budget_exhausted",
                    detail: None,
                });
                continue;
            }

            let lock_guard = match orphan_bazel_lock_path(&hash, opts.database_path)
                .and_then(|lock_path| RepoLock::try_acquire(&lock_path))
            {
                Ok(Some(lock)) => lock,
                Ok(None) => {
                    report.skipped.push(SkippedOutputBase {
                        path: display_path,
                        workspace_path: Some(owner_path),
                        reason: "removal_in_progress",
                        detail: None,
                    });
                    continue;
                }
                Err(err) => {
                    report.skipped.push(SkippedOutputBase {
                        path: display_path,
                        workspace_path: Some(owner_path),
                        reason: "lock_failed",
                        detail: Some(err.to_string()),
                    });
                    continue;
                }
            };

            // Re-verify registry and live process occupancy under the stripe
            // lock so a concurrent provision, newly started Bazel server, or
            // sibling pass that just finished is never raced.
            let fresh_registry = RegistryView::capture(store);
            if let Some(reason) = live_workspace_skip_reason(&fresh_registry, &hash, &owner_path, &owner_norm) {
                drop(lock_guard);
                report.skipped.push(SkippedOutputBase {
                    path: display_path,
                    workspace_path: Some(owner_path),
                    reason,
                    detail: None,
                });
                continue;
            }
            // Refresh all occupancy under the stripe lock, including non-server
            // processes that entered an output tree after the lazy capture.
            if remaining_budget(opts.deadline).is_some_and(|left| left < PROCESS_VIEW_CAPTURE_BUDGET) {
                report.deadline_reached = true;
                report.skipped.push(SkippedOutputBase {
                    path: display_path,
                    workspace_path: Some(owner_path),
                    reason: "budget_exhausted",
                    detail: None,
                });
                continue;
            }
            let fresh_view = ProcessView::capture(process_table);
            let occupancy = fresh_view.check_candidate(&entry, &owner_norm);
            let verification = if remaining_budget(opts.deadline).is_some_and(|left| left < ORPHAN_REMOVAL_BUDGET_FLOOR)
            {
                report.deadline_reached = true;
                Err(("budget_exhausted", None))
            } else {
                occupancy
            };
            if let Err((reason, detail)) = verification {
                drop(lock_guard);
                report.skipped.push(SkippedOutputBase {
                    path: display_path,
                    workspace_path: Some(owner_path),
                    reason,
                    detail,
                });
                continue;
            }

            let probe_target = if opts.volume_paths.len() == 1 {
                opts.volume_paths[0].as_path()
            } else {
                root.as_path()
            };
            let before = DiskSpace::probe(probe_target).ok();
            let removal = retire_and_remove_orphan(root, &hash, &owner_path);
            drop(lock_guard);

            match removal {
                Ok(true) => {
                    let freed = before
                        .zip(DiskSpace::probe(probe_target).ok())
                        .map(|(b, a)| a.available_bytes.saturating_sub(b.available_bytes))
                        .unwrap_or(0);
                    report.available_delta_bytes = report.available_delta_bytes.saturating_add(freed);
                    eprintln!(
                        "cube: reclaimed orphaned Bazel output base {} (vanished workspace {}, {})",
                        display_path.display(),
                        owner_path.display(),
                        human_bytes(freed),
                    );
                    audit!(
                        opts.database_path,
                        "workspace.bazel_orphan_output_base_removed",
                        path = display_path.display().to_string(),
                        workspace_path = owner_path.display().to_string(),
                        available_delta_bytes = freed,
                    );
                    report.removed.push(RemovedOrphanBase {
                        path: display_path,
                        workspace_path: owner_path,
                        available_delta_bytes: freed,
                    });
                }
                Ok(false) => {
                    // Another pass finished removing it before we took the lock.
                }
                Err(err) => {
                    let message = err.to_string();
                    eprintln!(
                        "warning: cube failed to remove orphaned Bazel output base {}: {message}",
                        display_path.display()
                    );
                    audit!(
                        opts.database_path,
                        "workspace.bazel_orphan_output_base_remove_failed",
                        path = display_path.display().to_string(),
                        workspace_path = owner_path.display().to_string(),
                        error = message,
                    );
                    report.skipped.push(SkippedOutputBase {
                        path: display_path.clone(),
                        workspace_path: Some(owner_path.clone()),
                        reason: "remove_failed",
                        detail: Some(message.clone()),
                    });
                    report.failed.push(FailedOrphanBase {
                        path: display_path,
                        workspace_path: Some(owner_path),
                        error: message,
                    });
                }
            }
        }
    }

    report
}

fn collect_root_candidates(root: &Path) -> io::Result<BTreeMap<String, CandidateEntry>> {
    let mut map: BTreeMap<String, CandidateEntry> = BTreeMap::new();
    for dir_entry in fs::read_dir(root)? {
        let dir_entry = dir_entry?;
        let file_name = dir_entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        let (hash, kind) = if let Some(h) = name.strip_suffix(".cube-removing-owner") {
            (h, EntryKind::OwnerRecord)
        } else if let Some(h) = name.strip_suffix(".cube-removing") {
            (h, EntryKind::RemovingDir)
        } else {
            (name, EntryKind::BaseDir)
        };
        if !is_output_base_dir_name(hash) {
            continue;
        }
        let Ok(ft) = dir_entry.file_type() else {
            continue;
        };
        let path = dir_entry.path();
        if ft.is_symlink() {
            let entry = map.entry(hash.to_string()).or_default();
            entry.invalid_reason = Some("symlink_entry");
            match kind {
                EntryKind::BaseDir => entry.base_dir = Some(path),
                EntryKind::RemovingDir => entry.removing_dir = Some(path),
                EntryKind::OwnerRecord => entry.owner_file = Some(path),
            }
            continue;
        }
        match kind {
            EntryKind::BaseDir if ft.is_dir() => {
                map.entry(hash.to_string()).or_default().base_dir = Some(path);
            }
            EntryKind::RemovingDir if ft.is_dir() => {
                map.entry(hash.to_string()).or_default().removing_dir = Some(path);
            }
            EntryKind::OwnerRecord if ft.is_file() => {
                map.entry(hash.to_string()).or_default().owner_file = Some(path);
            }
            EntryKind::OwnerRecord => {
                let entry = map.entry(hash.to_string()).or_default();
                entry.owner_file = Some(path);
                entry.invalid_reason = Some("invalid_ownership_marker");
            }
            EntryKind::BaseDir | EntryKind::RemovingDir => {}
        }
    }
    Ok(map)
}

#[derive(Clone, Copy)]
enum EntryKind {
    BaseDir,
    RemovingDir,
    OwnerRecord,
}

fn resolve_candidate_owner(entry: &CandidateEntry) -> std::result::Result<Option<PathBuf>, &'static str> {
    let mut recorded: Vec<PathBuf> = Vec::new();
    if let Some(owner_file) = &entry.owner_file
        && let Some(path) = read_regular_marker_path(owner_file)?
    {
        recorded.push(path);
    }
    if let Some(base_dir) = &entry.base_dir
        && let Some(path) = read_regular_marker_path(&base_dir.join("DO_NOT_BUILD_HERE"))?
    {
        recorded.push(path);
    }
    if let Some(removing_dir) = &entry.removing_dir
        && let Some(path) = read_regular_marker_path(&removing_dir.join("DO_NOT_BUILD_HERE"))?
    {
        recorded.push(path);
    }

    let Some(first) = recorded.first().cloned() else {
        return Ok(None);
    };
    let first_norm = normalize_existing_ancestors(&first);
    for other in &recorded[1..] {
        if normalize_existing_ancestors(other) != first_norm {
            return Err("conflicting_ownership_markers");
        }
    }
    Ok(Some(first))
}

fn live_workspace_skip_reason(
    registry: &RegistryView,
    hash: &str,
    owner_path: &Path,
    owner_norm: &Path,
) -> Option<&'static str> {
    if let Some(record) = registry.lookup(hash, Some(owner_norm)) {
        if record.state == WorkspaceState::Leased {
            return Some("workspace_leased");
        }
        if registry.is_cleanup_marked(record) {
            return Some("cleanup_marked");
        }
    }
    if registry.repo_sources_norm.contains(owner_norm) {
        return Some("workspace_exists");
    }
    match owner_workspace_presence(owner_path, owner_norm) {
        OwnerPresence::Present => return Some("workspace_exists"),
        OwnerPresence::StatFailed => return Some("workspace_stat_failed"),
        OwnerPresence::Absent => {}
    }
    for candidate_ws in [owner_path, owner_norm] {
        if let (Some(parent), Some(name)) = (candidate_ws.parent(), candidate_ws.file_name().and_then(|n| n.to_str())) {
            if fs::symlink_metadata(parent.join(format!(".incoming-{name}"))).is_ok() {
                return Some("workspace_staging");
            }
            if fs::symlink_metadata(parent.join(format!(".removing-{name}"))).is_ok() {
                return Some("workspace_removing");
            }
        }
    }
    None
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OwnerPresence {
    Present,
    Absent,
    StatFailed,
}

/// Existence of a recorded owner workspace. Only `ErrorKind::NotFound` is
/// treated as absence, and only when the nearest existing ancestor is readable
/// and is not a vanished mount point (for example `/Volumes/<disk>` after
/// eject). Any other error, including EACCES/EIO on an unmounted parent, is
/// `StatFailed` so a warm output base is never reclaimed.
fn owner_workspace_presence(owner_path: &Path, owner_norm: &Path) -> OwnerPresence {
    match classify_path_presence(owner_path) {
        OwnerPresence::Present => OwnerPresence::Present,
        OwnerPresence::StatFailed => OwnerPresence::StatFailed,
        OwnerPresence::Absent if owner_norm == owner_path => OwnerPresence::Absent,
        OwnerPresence::Absent => classify_path_presence(owner_norm),
    }
}

fn classify_path_presence(path: &Path) -> OwnerPresence {
    classify_path_presence_with_mounts(path, &ancestor_implies_missing_mount)
}

fn classify_path_presence_with_mounts(path: &Path, missing_mount: &dyn Fn(&Path, &Path) -> bool) -> OwnerPresence {
    match fs::symlink_metadata(path) {
        Ok(_) => OwnerPresence::Present,
        Err(err) if err.kind() != io::ErrorKind::NotFound => OwnerPresence::StatFailed,
        Err(_) => match nearest_existing_readable_ancestor(path) {
            Ok(ancestor) if missing_mount(path, &ancestor) => OwnerPresence::StatFailed,
            Ok(_) => OwnerPresence::Absent,
            Err(_) => OwnerPresence::StatFailed,
        },
    }
}

fn nearest_existing_readable_ancestor(path: &Path) -> io::Result<PathBuf> {
    let mut cur = path;
    loop {
        let Some(parent) = cur.parent() else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "owner path has no existing ancestor",
            ));
        };
        match fs::symlink_metadata(parent) {
            Ok(_) => match fs::read_dir(parent) {
                Ok(_) => return Ok(parent.to_path_buf()),
                Err(err) => return Err(err),
            },
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                if parent == Path::new("/") || parent.as_os_str().is_empty() {
                    return Err(err);
                }
                cur = parent;
            }
            Err(err) => return Err(err),
        }
    }
}

fn ancestor_implies_missing_mount(missing: &Path, ancestor: &Path) -> bool {
    ancestor_implies_missing_mount_with(missing, ancestor, &is_mount_parent, &is_unix_mount_point)
}

fn ancestor_implies_missing_mount_with(
    missing: &Path,
    ancestor: &Path,
    mount_parent: &dyn Fn(&Path) -> bool,
    mount_point: &dyn Fn(&Path) -> bool,
) -> bool {
    mount_point(ancestor) || (ancestor.ancestors().any(mount_parent) && missing.starts_with(ancestor))
}

fn is_unix_mount_point(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    let Some(parent) = path.parent() else {
        return false;
    };
    let Ok(parent_meta) = fs::metadata(parent) else {
        return false;
    };
    meta.dev() != parent_meta.dev()
}

fn is_mount_parent(path: &Path) -> bool {
    matches!(
        path.to_str(),
        Some("/Volumes") | Some("/mnt") | Some("/media") | Some("/net") | Some("/run/media")
    ) || path.parent().is_some_and(|parent| parent == Path::new("/run/media"))
}

fn retire_and_remove_orphan(root: &Path, hash: &str, owner_path: &Path) -> Result<bool> {
    let base_path = root.join(hash);
    let removing_path = root.join(format!("{hash}.cube-removing"));
    let owner_record_path = root.join(format!("{hash}.cube-removing-owner"));

    for path in [&base_path, &removing_path, &owner_record_path] {
        if let Ok(meta) = fs::symlink_metadata(path)
            && meta.file_type().is_symlink()
        {
            return Err(CubeError::BazelOutputBaseRemove {
                path: path.clone(),
                source: io::Error::new(io::ErrorKind::InvalidData, "refusing to remove symlinked output base"),
            });
        }
    }

    let base_meta = fs::symlink_metadata(&base_path).ok();
    let removing_meta = fs::symlink_metadata(&removing_path).ok();
    let owner_meta = fs::symlink_metadata(&owner_record_path).ok();
    if let Some(meta) = &base_meta
        && !meta.file_type().is_dir()
    {
        return Err(CubeError::BazelOutputBaseRemove {
            path: base_path,
            source: io::Error::new(
                io::ErrorKind::InvalidData,
                "refusing to remove non-directory output base",
            ),
        });
    }
    if let Some(meta) = &removing_meta
        && !meta.file_type().is_dir()
    {
        return Err(CubeError::BazelOutputBaseRemove {
            path: removing_path,
            source: io::Error::new(
                io::ErrorKind::InvalidData,
                "refusing to remove non-directory output base",
            ),
        });
    }
    let base_exists = base_meta.is_some();
    let removing_exists = removing_meta.is_some();
    let owner_exists = owner_meta.is_some();
    if !base_exists && !removing_exists && !owner_exists {
        return Ok(false);
    }

    if (base_exists || removing_exists) && !owner_exists {
        write_owner_record_atomic(root, hash, &owner_record_path, owner_path)?;
    }

    if base_exists {
        if removing_exists {
            remove_output_base(&removing_path)?;
        }
        fs::rename(&base_path, &removing_path).map_err(|source| CubeError::BazelOutputBaseRemove {
            path: base_path,
            source,
        })?;
    }

    let tree_removed = remove_output_base(&removing_path)?;
    let owner_removed = remove_owner_record(&owner_record_path)?;
    Ok(base_exists || tree_removed || owner_removed)
}

fn write_owner_record_atomic(root: &Path, hash: &str, destination: &Path, owner_path: &Path) -> Result<()> {
    let tmp = root.join(format!(".cube-owner-{hash}-{}.tmp", std::process::id()));
    let body = format!("{}\n", owner_path.display());
    if let Err(source) = fs::write(&tmp, body) {
        let _ = fs::remove_file(&tmp);
        return Err(CubeError::BazelOutputBaseRemove {
            path: destination.to_path_buf(),
            source,
        });
    }
    if let Err(source) = fs::rename(&tmp, destination) {
        let _ = fs::remove_file(&tmp);
        return Err(CubeError::BazelOutputBaseRemove {
            path: destination.to_path_buf(),
            source,
        });
    }
    Ok(())
}

#[cfg(test)]
pub(super) mod testing {
    use std::cell::RefCell;
    use std::path::PathBuf;

    thread_local! {
        static ROOTS: RefCell<Option<Vec<PathBuf>>> = const { RefCell::new(None) };
    }

    pub(super) fn injected_roots() -> Option<Vec<PathBuf>> {
        ROOTS.with(|r| r.borrow().clone())
    }

    #[must_use = "injected Bazel output roots are restored when this guard drops"]
    pub(in crate::app) struct OutputRootsGuard(Option<Vec<PathBuf>>);

    impl Drop for OutputRootsGuard {
        fn drop(&mut self) {
            ROOTS.with(|r| *r.borrow_mut() = self.0.take());
        }
    }

    pub(in crate::app) fn with_output_roots(roots: &[PathBuf]) -> OutputRootsGuard {
        let prev = ROOTS.with(|r| r.borrow_mut().replace(roots.to_vec()));
        OutputRootsGuard(prev)
    }
}

#[cfg(test)]
mod owner_presence_tests {
    use super::*;

    #[test]
    fn retained_mount_directory_is_ambiguous() {
        let temp = tempfile::tempdir().unwrap();
        let mounts = temp.path().join("mnt");
        let disk = mounts.join("disk");
        fs::create_dir_all(&disk).unwrap();
        let presence = classify_path_presence_with_mounts(&disk.join("repo"), &|missing, ancestor| {
            ancestor_implies_missing_mount_with(missing, ancestor, &|p| p == mounts, &|_| false)
        });
        assert!(presence == OwnerPresence::StatFailed);
    }

    #[test]
    fn dangling_symlink_parent_is_ambiguous() {
        let temp = tempfile::tempdir().unwrap();
        let link = temp.path().join("ext-link");
        std::os::unix::fs::symlink(temp.path().join("unmounted"), &link).unwrap();
        assert!(classify_path_presence(&link.join("ws")) == OwnerPresence::StatFailed);
    }
}
