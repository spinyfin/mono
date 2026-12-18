//! Isolated fixture tests for orphaned Bazel output-base reclamation under
//! disk pressure, per-candidate skip-reason reporting, warm-pool preservation,
//! and the runtime off switch.

use std::cell::{Cell, RefCell};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use tempfile::TempDir;
use workspace_procs_testing::{StaticProcessTable, fake_process};

use super::reclaim_tests::ConfigGuard;
use super::support::{
    ENV_MUTEX, ExpectedCommand, FakeRunner, audit_events, no_processes, with_database_path, write_setup_yaml,
};

use crate::app::bazel_output_base::{hash_workspace_path, sweep_orphaned_output_bases};
use crate::app::cleanup::{CleanupOptions, CleanupTrigger, run_cleanup_pass};
use crate::app::disk::testing::{self, AMPLE_TEST_VOLUME, volume_with_free, with_reading, with_readings};
use crate::app::errors::CubeError;
use crate::app::orphan_bazel_bases::{
    OrphanReclaimOptions, expand_scan_roots, host_bazel_cache_bases_for_env, reclaim_orphaned_bazel_output_bases,
    testing::with_output_roots,
};
use crate::app::reclaim::{assert_mint_headroom, relieve_disk_pressure};
use crate::command_runner::{CommandInvocation, CommandRunner};
use crate::config::PoolConfig;
use crate::metadata::{RepoRecord, WorkspaceCandidate, WorkspaceHealth};
use crate::store::Store;

const GIB: u64 = 1024 * 1024 * 1024;
const NOW: i64 = 1_800_000_000;

fn floor_and_high_water() -> (u64, u64) {
    let pool = PoolConfig::default();
    (
        pool.free_space_floor_bytes(AMPLE_TEST_VOLUME.total_bytes),
        pool.cleanup_high_water_bytes(AMPLE_TEST_VOLUME.total_bytes),
    )
}

/// Materialize a realistic Bazel output base under `root/<hash>` with
/// read-only (`0o555`) output subdirectories and optional `DO_NOT_BUILD_HERE`
/// content.
fn create_populated_output_base(root: &Path, hash: &str, owner: Option<&Path>) -> PathBuf {
    let base = root.join(hash);
    let nested = base.join("execroot/_main/bazel-out/darwin_arm64-fastbuild/bin/pkg");
    fs::create_dir_all(&nested).expect("create nested output dir");
    fs::create_dir_all(base.join("server")).expect("create server dir");
    fs::write(nested.join("artifact.o"), vec![b'x'; 2048]).expect("write artifact");
    if let Some(owner) = owner {
        fs::write(base.join("DO_NOT_BUILD_HERE"), owner.display().to_string()).expect("write ownership marker");
    }
    for ro in [
        nested.as_path(),
        nested.parent().unwrap(),
        nested.parent().unwrap().parent().unwrap(),
    ] {
        fs::set_permissions(ro, fs::Permissions::from_mode(0o555)).expect("chmod read-only");
    }
    base
}

fn seed_repo(
    tempdir: &TempDir,
    database_path: &Path,
    workspace_ids: &[&str],
    source: Option<PathBuf>,
) -> (Store, PathBuf) {
    let workspace_root = tempdir.path().join("workspaces");
    fs::create_dir_all(&workspace_root).expect("workspace root");
    let mut candidates = Vec::new();
    for id in workspace_ids {
        let path = workspace_root.join(id);
        fs::create_dir_all(path.join(".jj")).expect("workspace .jj");
        candidates.push(WorkspaceCandidate {
            workspace_id: (*id).to_string(),
            workspace_path: path,
        });
    }
    let mut store = Store::open_at(database_path).expect("open store");
    store
        .upsert_repo(&RepoRecord {
            repo: "mono".to_string(),
            origin: "git@github.com:spinyfin/mono.git".to_string(),
            main_branch: "main".to_string(),
            workspace_root: workspace_root.clone(),
            workspace_prefix: "mono-agent-".to_string(),
            source,
            clone_command: None,
        })
        .expect("upsert repo");
    store.sync_workspaces("mono", &candidates).expect("sync workspaces");
    (store, workspace_root)
}

#[test]
fn disk_pressure_reclaims_orphaned_bases_across_macos_and_xdg_roots_and_spares_warm_workspaces() {
    let (tempdir, database_path) = with_database_path();
    let fake_home = tempdir.path().join("fake-home");
    let macos_bazel_parent = fake_home.join("Library/Caches/bazel");
    let macos_user_root = macos_bazel_parent.join("_bazel_tester");
    let xdg_bazel_parent = fake_home.join(".cache/bazel");
    let xdg_user_root = xdg_bazel_parent.join("_bazel_tester");
    fs::create_dir_all(&macos_user_root).unwrap();
    fs::create_dir_all(&xdg_user_root).unwrap();

    // Shared Bazel trees inside `_bazel_<user>/` that must never be touched.
    fs::create_dir_all(macos_user_root.join("install/abc")).unwrap();
    fs::write(macos_user_root.join("install/abc/A-server.jar"), b"jar").unwrap();
    fs::create_dir_all(macos_user_root.join("cache/repos/v1")).unwrap();
    fs::write(macos_user_root.join("cache/repos/v1/archive.tar"), b"tar").unwrap();

    let config_toml = format!(
        "[pool]\nbuild-artifact-dirs = [\"target\"]\nbazel-output-roots = [\"{}\", \"{}\"]\n",
        macos_bazel_parent.display(),
        xdg_bazel_parent.display(),
    );
    let _config = ConfigGuard::new(&config_toml);

    let source = tempdir.path().join("repos/mono");
    fs::create_dir_all(source.join(".jj")).unwrap();
    let (mut store, workspace_root) = seed_repo(
        &tempdir,
        &database_path,
        &["mono-agent-001", "mono-agent-002"],
        Some(source),
    );
    let warm_free_ws = workspace_root.join("mono-agent-001");
    let leased_ws = workspace_root.join("mono-agent-002");
    // Give the warm free workspace an in-tree `target/` as well so we can
    // prove orphan reclamation recovers pressure before touching live caches.
    fs::create_dir_all(warm_free_ws.join("target/debug")).unwrap();
    fs::write(warm_free_ws.join("target/debug/bin"), b"warm").unwrap();

    store
        .claim_specific_workspace("mono", "mono-agent-002", "worker", "task", "lease-2", NOW, None)
        .unwrap()
        .unwrap();

    // Non-Cube checkout on the same host (not in Cube's database).
    let external_checkout = tempdir.path().join("developer-checkout");
    fs::create_dir_all(&external_checkout).unwrap();

    // Three vanished workspaces whose output bases sit across both hierarchies:
    // 1. ~/Library/Caches/bazel/_bazel_tester/<hash>
    // 2. ~/.cache/bazel/_bazel_tester/<hash>
    // 3. ~/.cache/bazel/<hash> (direct --output_user_root layout)
    let vanished_1 = workspace_root.join("mono-agent-091");
    let vanished_2 = workspace_root.join("mono-agent-092");
    let vanished_3 = workspace_root.join("mono-agent-093");
    let orphan_1 = create_populated_output_base(&macos_user_root, &hash_workspace_path(&vanished_1), Some(&vanished_1));
    let orphan_2 = create_populated_output_base(&xdg_user_root, &hash_workspace_path(&vanished_2), Some(&vanished_2));
    let orphan_3 =
        create_populated_output_base(&xdg_bazel_parent, &hash_workspace_path(&vanished_3), Some(&vanished_3));

    // Bases that must NOT be removed:
    let warm_free_base = create_populated_output_base(
        &macos_user_root,
        &hash_workspace_path(&warm_free_ws),
        Some(&warm_free_ws),
    );
    let leased_base =
        create_populated_output_base(&macos_user_root, &hash_workspace_path(&leased_ws), Some(&leased_ws));
    let external_base = create_populated_output_base(
        &xdg_user_root,
        &hash_workspace_path(&external_checkout),
        Some(&external_checkout),
    );
    let unmarked_base = create_populated_output_base(&xdg_user_root, "ffffffffffffffffffffffffffffffff", None);

    let (floor, _) = floor_and_high_water();
    // Initial probe is 6 GiB below the floor; each removed orphan recovers 3 GiB,
    // lifting available space 3 GiB above the floor after the 3 orphans are gone.
    let _disk = with_readings(&[
        volume_with_free(floor - 6 * GIB),
        volume_with_free(floor - 6 * GIB),
        volume_with_free(floor - 3 * GIB),
        volume_with_free(floor - 3 * GIB),
        volume_with_free(floor),
        volume_with_free(floor),
        volume_with_free(floor + 3 * GIB),
    ]);

    // No subprocesses at all should be spawned (neither `bazel info` nor `jj file list`).
    let runner = FakeRunner::new(vec![]);
    let relief = relieve_disk_pressure(
        &runner,
        &no_processes(),
        &store,
        Some(&database_path),
        "mono",
        &workspace_root,
        NOW,
        None,
    )
    .expect("volume started below floor");
    runner.assert_exhausted();

    assert!(relief.recovered, "orphan reclamation cleared the floor");
    assert_eq!(relief.orphan_bazel_bases.removed.len(), 3);
    assert!(!orphan_1.exists(), "macOS _bazel_<user> orphan must be removed");
    assert!(!orphan_2.exists(), "XDG _bazel_<user> orphan must be removed");
    assert!(!orphan_3.exists(), "direct .cache/bazel orphan must be removed");

    // Warm, leased, external, unmarked, and shared trees all survive untouched.
    assert!(warm_free_base.is_dir(), "warm free workspace base must survive");
    assert!(leased_base.is_dir(), "leased workspace base must survive");
    assert!(external_base.is_dir(), "non-Cube checkout base must survive");
    assert!(unmarked_base.is_dir(), "unmarked directory must not be removed");
    assert!(macos_user_root.join("install/abc/A-server.jar").is_file());
    assert!(macos_user_root.join("cache/repos/v1/archive.tar").is_file());
    assert!(
        warm_free_ws.join("target/debug/bin").is_file(),
        "live workspace in-tree cache is also spared once orphans clear the floor"
    );

    assert_mint_headroom("mono", &workspace_root).expect("minting is unblocked after recovery");

    let event = audit_events(&tempdir)
        .into_iter()
        .find(|e| e["event"] == "pool.disk_pressure")
        .expect("pool.disk_pressure event");
    assert_eq!(event["recovered"], true);
    assert_eq!(event["orphan_reclaim_enabled"], true);
    assert_eq!(event["orphan_output_bases_removed"], 3);
    assert_eq!(event["workspaces_compacted"], 0);

    let base_skips = event["output_base_skips"].as_array().expect("output_base_skips");
    let reason_for = |target: &Path| -> String {
        let canon = fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());
        base_skips
            .iter()
            .find(|s| Path::new(s["path"].as_str().unwrap()) == canon)
            .unwrap_or_else(|| panic!("missing skip entry for {}; got {base_skips:?}", canon.display()))["reason"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert_eq!(reason_for(&warm_free_base), "workspace_exists");
    assert_eq!(reason_for(&leased_base), "workspace_leased");
    assert_eq!(reason_for(&external_base), "workspace_exists");
    assert_eq!(reason_for(&unmarked_base), "missing_ownership_marker");

    let ws_skips = event["workspace_skips"].as_array().expect("workspace_skips");
    assert_eq!(ws_skips.len(), 2);
    assert!(
        ws_skips.iter().all(|s| s["reason"] == "recovered_after_orphan_reclaim"),
        "expected recovered_after_orphan_reclaim, got {ws_skips:?}"
    );
}

#[test]
fn disk_pressure_reports_per_candidate_skip_reasons_when_nothing_can_be_reclaimed() {
    let (tempdir, database_path) = with_database_path();
    let bazel_root = tempdir.path().join("bazel/_bazel_tester");
    fs::create_dir_all(&bazel_root).unwrap();

    let config_toml = format!(
        "[pool]\nbuild-artifact-dirs = [\"target\"]\nbazel-output-roots = [\"{}\"]\n",
        bazel_root.display(),
    );
    let _config = ConfigGuard::new(&config_toml);

    let (mut store, workspace_root) = seed_repo(
        &tempdir,
        &database_path,
        &[
            "mono-agent-001",
            "mono-agent-002",
            "mono-agent-003",
            "mono-agent-004",
            "mono-agent-005",
        ],
        None,
    );
    // 001: leased
    store
        .claim_specific_workspace("mono", "mono-agent-001", "worker", "t", "l1", NOW, None)
        .unwrap()
        .unwrap();
    // 002: withheld by a cleanup mark
    assert!(store.begin_workspace_cleanup("mono", "mono-agent-002", NOW, 0).unwrap());
    // 003: Bazel-only free workspace (no `target/` directory at all)
    // 004: `target` is a symlink (e.g. build symlink, never followed)
    let symlink_dest = tempdir.path().join("outside-cache");
    fs::create_dir_all(&symlink_dest).unwrap();
    std::os::unix::fs::symlink(&symlink_dest, workspace_root.join("mono-agent-004/target")).unwrap();
    // 005: `target/` contains a tracked file
    fs::create_dir_all(workspace_root.join("mono-agent-005/target")).unwrap();
    fs::write(workspace_root.join("mono-agent-005/target/tracked.rs"), b"fn f() {}").unwrap();

    // Candidate output bases that all must be declined for distinct reasons:
    let existing_ws = workspace_root.join("mono-agent-003");
    let base_existing =
        create_populated_output_base(&bazel_root, &hash_workspace_path(&existing_ws), Some(&existing_ws));

    let vanished_server_ws = workspace_root.join("mono-agent-101");
    let base_server = create_populated_output_base(
        &bazel_root,
        &hash_workspace_path(&vanished_server_ws),
        Some(&vanished_server_ws),
    );
    fs::write(base_server.join("server/server.pid.txt"), "41\n").unwrap();

    let vanished_occupied_ws = workspace_root.join("mono-agent-102");
    let base_occupied = create_populated_output_base(
        &bazel_root,
        &hash_workspace_path(&vanished_occupied_ws),
        Some(&vanished_occupied_ws),
    );
    let occupied_canon = fs::canonicalize(&base_occupied).unwrap();

    let staging_ws = workspace_root.join("mono-agent-103");
    fs::create_dir_all(workspace_root.join(".incoming-mono-agent-103")).unwrap();
    let base_staging = create_populated_output_base(&bazel_root, &hash_workspace_path(&staging_ws), Some(&staging_ws));

    let removing_ws = workspace_root.join("mono-agent-104");
    fs::create_dir_all(workspace_root.join(".removing-mono-agent-104")).unwrap();
    let base_removing =
        create_populated_output_base(&bazel_root, &hash_workspace_path(&removing_ws), Some(&removing_ws));

    let table = StaticProcessTable::new(
        vec![
            fake_process(41, 1, "java", Some("/tmp")),
            fake_process(42, 1, "test_runner", occupied_canon.to_str()),
        ],
        900,
    );

    let (floor, _) = floor_and_high_water();
    let _disk = with_reading(volume_with_free(floor - 4 * GIB));

    let runner = FakeRunner::new(vec![ExpectedCommand::ok(
        workspace_root.join("mono-agent-005"),
        "jj",
        &["--ignore-working-copy", "file", "list", "-r", "@", "target"],
        "target/tracked.rs\n",
    )]);
    let relief = relieve_disk_pressure(
        &runner,
        &table,
        &store,
        Some(&database_path),
        "mono",
        &workspace_root,
        NOW,
        None,
    )
    .expect("volume is below floor");
    runner.assert_exhausted();

    // Forbidden: silently reporting success when nothing cleared the floor.
    assert!(!relief.recovered);
    assert!(relief.orphan_bazel_bases.removed.is_empty());
    assert_eq!(relief.report.workspaces_compacted, 0);
    for dir in [
        &base_existing,
        &base_server,
        &base_occupied,
        &base_staging,
        &base_removing,
    ] {
        assert!(dir.is_dir(), "{} must be preserved", dir.display());
    }

    let event = audit_events(&tempdir)
        .into_iter()
        .find(|e| e["event"] == "pool.disk_pressure")
        .expect("pool.disk_pressure event");
    assert_eq!(event["recovered"], false);
    assert_eq!(event["orphan_output_bases_removed"], 0);
    assert_eq!(event["workspaces_compacted"], 0);

    let ws_reason = |id: &str| -> String {
        event["workspace_skips"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["workspace_id"] == id)
            .unwrap_or_else(|| panic!("missing workspace skip for {id}"))["reason"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert_eq!(ws_reason("mono-agent-001"), "leased");
    assert_eq!(ws_reason("mono-agent-002"), "cleanup_marked");
    assert_eq!(ws_reason("mono-agent-003"), "no_artifact_dirs");
    assert_eq!(ws_reason("mono-agent-004"), "symlink_artifact_dir");
    assert_eq!(ws_reason("mono-agent-005"), "tracked_by_jj");

    let base_reason = |target: &Path| -> String {
        let canon = fs::canonicalize(target).unwrap();
        event["output_base_skips"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| Path::new(s["path"].as_str().unwrap()) == canon)
            .unwrap_or_else(|| panic!("missing base skip for {}", canon.display()))["reason"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert_eq!(base_reason(&base_existing), "workspace_exists");
    assert_eq!(base_reason(&base_server), "bazel_server_running");
    assert_eq!(base_reason(&base_occupied), "active_process");
    assert_eq!(base_reason(&base_staging), "workspace_staging");
    assert_eq!(base_reason(&base_removing), "workspace_removing");
}

struct RecordingCleanupRunner {
    cleaned: RefCell<Vec<String>>,
    free: Cell<u64>,
    freed_per_workspace: u64,
}

impl CommandRunner for RecordingCleanupRunner {
    fn run(&self, invocation: &CommandInvocation) -> Result<String, CubeError> {
        let name = invocation.cwd.file_name().unwrap().to_string_lossy().to_string();
        self.cleaned.borrow_mut().push(name);
        self.free.set(self.free.get() + self.freed_per_workspace);
        std::mem::forget(testing::with_reading(volume_with_free(self.free.get())));
        Ok("removed workspace base".to_string())
    }
}

#[test]
fn cleanup_pass_reclaims_orphans_before_sacrificing_warm_healthy_workspaces() {
    let (tempdir, database_path) = with_database_path();
    let bazel_root = tempdir.path().join("bazel/_bazel_tester");
    fs::create_dir_all(&bazel_root).unwrap();
    let _roots = with_output_roots(std::slice::from_ref(&bazel_root));

    let (store, workspace_root) = seed_repo(
        &tempdir,
        &database_path,
        &["mono-agent-001", "mono-agent-002", "mono-agent-003"],
        None,
    );
    for (idx, id) in ["mono-agent-001", "mono-agent-002", "mono-agent-003"]
        .iter()
        .enumerate()
    {
        write_setup_yaml(
            &workspace_root.join(id),
            "version: 1\ncleanup:\n  command: ./clean-ws\n",
        );
        store
            .set_workspace_last_activity("mono", id, (idx as i64 + 1) * 100)
            .unwrap();
    }
    store
        .update_workspace_health("mono", "mono-agent-003", WorkspaceHealth::Dirty)
        .unwrap();

    let warm_1 = workspace_root.join("mono-agent-001");
    let warm_1_base = create_populated_output_base(&bazel_root, &hash_workspace_path(&warm_1), Some(&warm_1));
    let vanished = workspace_root.join("mono-agent-077");
    let orphan_base = create_populated_output_base(&bazel_root, &hash_workspace_path(&vanished), Some(&vanished));

    let (low, _) = floor_and_high_water();
    // Scenario 1: volume starts 2 GiB below low-water; removing the orphan
    // frees 5 GiB (above low-water), so ZERO warm healthy workspaces are cleaned.
    let _disk = with_readings(&[
        volume_with_free(low - 2 * GIB), // pressure check on repo root
        volume_with_free(low - 2 * GIB), // before orphan removal
        volume_with_free(low + 3 * GIB), // after orphan removal (and subsequent probes)
    ]);
    let runner = RecordingCleanupRunner {
        cleaned: RefCell::new(Vec::new()),
        free: Cell::new(low + 3 * GIB),
        freed_per_workspace: 10 * GIB,
    };
    let report = run_cleanup_pass(
        &runner,
        &no_processes(),
        &store,
        Some(&database_path),
        &CleanupOptions {
            repo: None,
            workspace: None,
            trigger: CleanupTrigger::Periodic,
            dry_run: false,
            deadline: None,
        },
    );

    assert!(!orphan_base.exists(), "orphan base must be reclaimed first");
    assert!(warm_1_base.is_dir(), "warm healthy workspace base must survive");
    assert!(
        runner.cleaned.borrow().is_empty(),
        "no live healthy workspace cleanup should run once orphans restore low-water"
    );
    assert_eq!(report.orphan_bazel_bases.removed.len(), 1);
    assert!(report.made_progress());
    assert!(
        report
            .skipped_workspaces
            .iter()
            .any(|s| s.workspace_id == "mono-agent-001" && s.reason == "above_low_water")
    );
    assert!(
        report
            .skipped_workspaces
            .iter()
            .any(|s| s.workspace_id == "mono-agent-003" && s.reason == "unhealthy_dirty")
    );

    let pass_event = audit_events(&tempdir)
        .into_iter()
        .find(|e| e["event"] == "pool.cleanup_pass")
        .expect("pool.cleanup_pass event");
    assert_eq!(pass_event["orphan_output_bases_removed"], 1);
    assert_eq!(pass_event["workspaces_cleaned"], 0);
}

#[test]
fn off_switch_disables_orphan_reclamation_via_config_and_env_without_faking_recovery() {
    let (tempdir, database_path) = with_database_path();
    let bazel_root = tempdir.path().join("bazel/_bazel_tester");
    fs::create_dir_all(&bazel_root).unwrap();

    // 1. Disabled in cube.toml: orphan survives and recovered stays false.
    let config_off = format!(
        "[pool]\nreclaim-orphan-bazel-bases = false\nbazel-output-roots = [\"{}\"]\n",
        bazel_root.display(),
    );
    let config_guard = ConfigGuard::new(&config_off);

    let (store, workspace_root) = seed_repo(&tempdir, &database_path, &["mono-agent-001"], None);
    let vanished = workspace_root.join("mono-agent-088");
    let orphan_base = create_populated_output_base(&bazel_root, &hash_workspace_path(&vanished), Some(&vanished));

    let (floor, _) = floor_and_high_water();
    let _disk = with_reading(volume_with_free(floor - 3 * GIB));

    let runner = FakeRunner::new(vec![]);
    let relief = relieve_disk_pressure(
        &runner,
        &no_processes(),
        &store,
        Some(&database_path),
        "mono",
        &workspace_root,
        NOW,
        None,
    )
    .expect("below floor");
    runner.assert_exhausted();

    assert!(orphan_base.is_dir(), "off switch in cube.toml must preserve orphan");
    assert!(!relief.orphan_bazel_bases.enabled);
    assert!(!relief.recovered, "off switch must never silently report recovery");

    // 2. Env var override `CUBE_POOL_RECLAIM_ORPHAN_BAZEL_BASES=0` also disables
    //    even when cube.toml leaves it enabled.
    drop(config_guard);
    let config_on = format!("[pool]\nbazel-output-roots = [\"{}\"]\n", bazel_root.display());
    let _config_on = ConfigGuard::new(&config_on);
    // SAFETY: ConfigGuard already holds ENV_MUTEX.
    unsafe { std::env::set_var("CUBE_POOL_RECLAIM_ORPHAN_BAZEL_BASES", "0") };
    let orphan_report = reclaim_orphaned_bazel_output_bases(
        &no_processes(),
        &store,
        &OrphanReclaimOptions {
            database_path: Some(&database_path),
            volume_path: Some(&workspace_root),
            dry_run: false,
            deadline: None,
        },
    );
    assert!(!orphan_report.enabled);
    assert!(orphan_base.is_dir(), "env off switch must preserve orphan");

    // 3. Removing the env override re-enables reclamation and removes the orphan.
    unsafe { std::env::remove_var("CUBE_POOL_RECLAIM_ORPHAN_BAZEL_BASES") };
    let enabled_report = reclaim_orphaned_bazel_output_bases(
        &no_processes(),
        &store,
        &OrphanReclaimOptions {
            database_path: Some(&database_path),
            volume_path: Some(&workspace_root),
            dry_run: false,
            deadline: None,
        },
    );
    assert!(enabled_report.enabled);
    assert_eq!(enabled_report.removed.len(), 1);
    assert!(!orphan_base.exists());
}

#[test]
fn interrupted_retirement_and_host_cache_root_discovery_handle_all_layouts() {
    let _env = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let (tempdir, database_path) = with_database_path();
    let store = Store::open_at(&database_path).unwrap();

    // Verify host root discovery expands ~/Library/Caches/bazel/_bazel_*,
    // ~/.cache/bazel/_bazel_*, $XDG_CACHE_HOME/bazel/_bazel_*, and ~/.bazelrc
    // `startup --output_user_root=...`.
    let home = tempdir.path().join("home");
    let xdg = tempdir.path().join("xdg-cache");
    let macos_sub = home.join("Library/Caches/bazel/_bazel_dev");
    let dot_cache_sub = home.join(".cache/bazel/_bazel_dev");
    let xdg_sub = xdg.join("bazel/_bazel_dev");
    let rc_custom = home.join("custom-bazel-root");
    for d in [&macos_sub, &dot_cache_sub, &xdg_sub, &rc_custom] {
        fs::create_dir_all(d).unwrap();
    }
    fs::write(
        home.join(".bazelrc"),
        "startup --output_user_root=~/custom-bazel-root\n",
    )
    .unwrap();

    let seeds = host_bazel_cache_bases_for_env(Some(&home), Some(&xdg));
    let expanded = expand_scan_roots(seeds);
    for expected in [&macos_sub, &dot_cache_sub, &xdg_sub, &rc_custom] {
        let canon = fs::canonicalize(expected).unwrap();
        assert!(
            expanded.contains(&canon),
            "expected {} in expanded roots {expanded:?}",
            canon.display()
        );
    }

    // Verify an interrupted `.cube-removing` + `.cube-removing-owner` whose
    // internal `DO_NOT_BUILD_HERE` was already unlinked is finished cleanly.
    let vanished = tempdir.path().join("workspaces/mono-agent-404");
    let hash = hash_workspace_path(&vanished);
    let retiring = macos_sub.join(format!("{hash}.cube-removing"));
    let owner_rec = macos_sub.join(format!("{hash}.cube-removing-owner"));
    fs::create_dir_all(retiring.join("external/crate")).unwrap();
    fs::set_permissions(retiring.join("external/crate"), fs::Permissions::from_mode(0o555)).unwrap();
    fs::write(&owner_rec, format!("{}\n", vanished.display())).unwrap();

    let _roots = with_output_roots(std::slice::from_ref(&macos_sub));
    let report = reclaim_orphaned_bazel_output_bases(
        &no_processes(),
        &store,
        &OrphanReclaimOptions {
            database_path: Some(&database_path),
            volume_path: None,
            dry_run: false,
            deadline: None,
        },
    );
    assert_eq!(report.removed.len(), 1);
    assert!(!retiring.exists());
    assert!(!owner_rec.exists());

    // Also verify manual `sweep_orphaned_output_bases` spares a non-Cube
    // checkout whose `DO_NOT_BUILD_HERE` points to an existing directory.
    let external = tempdir.path().join("live-non-cube-repo");
    fs::create_dir_all(&external).unwrap();
    let ext_base = create_populated_output_base(&macos_sub, &hash_workspace_path(&external), Some(&external));
    let manual = sweep_orphaned_output_bases(&store, &macos_sub, false);
    assert!(manual.removed.is_empty());
    assert_eq!(manual.skipped_now_live, 1);
    assert!(ext_base.is_dir());
}
