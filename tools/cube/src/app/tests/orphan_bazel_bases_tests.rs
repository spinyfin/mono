//! Isolated fixture tests for orphaned Bazel output-base reclamation under
//! disk pressure, per-candidate skip-reason reporting, warm-pool preservation,
//! and the runtime off switch.

use std::cell::{Cell, RefCell};
use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use tempfile::TempDir;
use workspace_procs::{LiveProcess, Signal, WorkspaceProcessTable};
use workspace_procs_testing::{StaticProcessTable, fake_process};

use super::reclaim_tests::ConfigGuard;
use super::support::{
    ENV_MUTEX, ExpectedCommand, FakeRunner, audit_events, no_processes, with_database_path, write_setup_yaml,
};

use crate::app::bazel_output_base::hash_workspace_path;
use crate::app::cleanup::{CleanupOptions, CleanupReport, CleanupTrigger, run_cleanup_pass};
use crate::app::disk::testing::{self, AMPLE_TEST_VOLUME, volume_with_free, with_reading, with_readings};
use crate::app::errors::CubeError;
use crate::app::orphan_bazel_bases::{
    FailedOrphanBase, OrphanBazelReclaimReport, OrphanReclaimOptions, expand_scan_roots,
    host_bazel_cache_bases_for_env, reclaim_orphaned_bazel_output_bases, testing::with_output_roots,
};
use crate::app::reclaim::{DiskPressureContext, assert_mint_headroom, relieve_disk_pressure};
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
        &DiskPressureContext {
            runner: &runner,
            process_table: &no_processes(),
            store: &store,
            database_path: Some(&database_path),
        },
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

    let skip_counts = event["output_base_skip_counts"]
        .as_object()
        .expect("output_base_skip_counts");
    assert!(
        skip_counts
            .get("workspace_exists")
            .and_then(|v| v.as_u64())
            .unwrap_or(0)
            >= 2,
        "warm and external bases collapse to workspace_exists counts, got {skip_counts:?}"
    );
    assert_eq!(skip_counts.get("workspace_leased").and_then(|v| v.as_u64()), Some(1));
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
    assert_eq!(reason_for(&unmarked_base), "missing_ownership_marker");
    assert!(
        base_skips
            .iter()
            .all(|s| s["reason"] != "workspace_exists" && s["reason"] != "workspace_leased"),
        "benign skip reasons must not appear in the per-candidate list: {base_skips:?}"
    );

    let ws_counts = event["workspace_skip_counts"]
        .as_object()
        .expect("workspace_skip_counts");
    assert_eq!(
        ws_counts.get("recovered_after_orphan_reclaim").and_then(|v| v.as_u64()),
        Some(2)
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

    let mut bazel_server = fake_process(41, 1, "java", Some("/tmp"));
    bazel_server.argv = vec![
        "bazel(mono-agent-101)".to_string(),
        format!("--output_base={}", base_server.display()),
    ];
    let table = StaticProcessTable::new(
        vec![
            bazel_server,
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
        &DiskPressureContext {
            runner: &runner,
            process_table: &table,
            store: &store,
            database_path: Some(&database_path),
        },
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

    let skip_counts = event["workspace_skip_counts"]
        .as_object()
        .expect("workspace_skip_counts");
    assert_eq!(skip_counts.get("leased").and_then(|v| v.as_u64()), Some(1));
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
    assert_eq!(ws_reason("mono-agent-002"), "cleanup_running");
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
    let base_counts = event["output_base_skip_counts"]
        .as_object()
        .expect("output_base_skip_counts");
    assert_eq!(base_counts.get("workspace_exists").and_then(|v| v.as_u64()), Some(1));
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
    let _env = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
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
        &DiskPressureContext {
            runner: &runner,
            process_table: &no_processes(),
            store: &store,
            database_path: Some(&database_path),
        },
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
    let env_off = EnvVarGuard::set("CUBE_POOL_RECLAIM_ORPHAN_BAZEL_BASES", "0");
    let orphan_report = reclaim_orphaned_bazel_output_bases(
        &no_processes(),
        &store,
        &OrphanReclaimOptions {
            database_path: Some(&database_path),
            volume_paths: std::slice::from_ref(&workspace_root),
            ..Default::default()
        },
    );
    assert!(!orphan_report.enabled);
    assert!(orphan_base.is_dir(), "env off switch must preserve orphan");

    // 3. Dropping the env guard restores the env override, re-enabling reclamation.
    drop(env_off);
    let enabled_report = reclaim_orphaned_bazel_output_bases(
        &no_processes(),
        &store,
        &OrphanReclaimOptions {
            database_path: Some(&database_path),
            volume_paths: std::slice::from_ref(&workspace_root),
            ..Default::default()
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
            volume_paths: &[],
            ..Default::default()
        },
    );
    assert_eq!(report.removed.len(), 1);
    assert!(!retiring.exists());
    assert!(!owner_rec.exists());

    // Also verify the shared classifier spares a non-Cube checkout whose
    // `DO_NOT_BUILD_HERE` points to an existing directory.
    let external = tempdir.path().join("live-non-cube-repo");
    fs::create_dir_all(&external).unwrap();
    let ext_base = create_populated_output_base(&macos_sub, &hash_workspace_path(&external), Some(&external));
    let manual = reclaim_orphaned_bazel_output_bases(
        &no_processes(),
        &store,
        &OrphanReclaimOptions {
            database_path: Some(&database_path),
            force: true,
            ..Default::default()
        },
    );
    assert!(manual.removed.is_empty());
    assert_eq!(manual.skip_counts().get("workspace_exists").copied().unwrap_or(0), 1);
    assert!(ext_base.is_dir());
}

/// RAII guard for setting an env var while `ENV_MUTEX` is already held by the caller.
struct EnvVarGuard {
    key: &'static str,
    prev: Option<OsString>,
}

impl EnvVarGuard {
    fn set(key: &'static str, value: &str) -> Self {
        let prev = std::env::var_os(key);
        // SAFETY: callers hold ENV_MUTEX (directly or via ConfigGuard).
        unsafe { std::env::set_var(key, value) };
        Self { key, prev }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        // SAFETY: callers hold ENV_MUTEX for the lifetime of this guard.
        unsafe {
            match &self.prev {
                Some(prev) => std::env::set_var(self.key, prev),
                None => std::env::remove_var(self.key),
            }
        }
    }
}

#[test]
fn expired_deadline_short_circuits_many_candidates_as_budget_exhausted() {
    let _env = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let (tempdir, database_path) = with_database_path();
    let bazel_root = tempdir.path().join("bazel/_bazel_tester");
    fs::create_dir_all(&bazel_root).unwrap();
    let _roots = with_output_roots(std::slice::from_ref(&bazel_root));

    let workspace_ids: Vec<String> = (0..40).map(|i| format!("mono-agent-{i:03}")).collect();
    let ws_refs: Vec<&str> = workspace_ids.iter().map(String::as_str).collect();
    let (store, workspace_root) = seed_repo(&tempdir, &database_path, &ws_refs, None);

    let mut orphan_bases = Vec::new();
    for i in 0..40 {
        let vanished = workspace_root.join(format!("mono-agent-vanished-{i:03}"));
        let base = create_populated_output_base(&bazel_root, &hash_workspace_path(&vanished), Some(&vanished));
        orphan_bases.push(base);
    }

    let expired = Instant::now().checked_sub(Duration::from_secs(1)).unwrap();
    let start = Instant::now();
    let report = reclaim_orphaned_bazel_output_bases(
        &no_processes(),
        &store,
        &OrphanReclaimOptions {
            database_path: Some(&database_path),
            volume_paths: std::slice::from_ref(&workspace_root),
            deadline: Some(expired),
            ..Default::default()
        },
    );
    let elapsed = start.elapsed();

    assert!(report.deadline_reached);
    assert_eq!(report.candidates_examined, 40);
    assert!(report.removed.is_empty());
    assert_eq!(report.skipped.len(), 40);
    assert!(
        report.skipped.iter().all(|s| s.reason == "budget_exhausted"),
        "expected every candidate to short-circuit as budget_exhausted, got {:?}",
        report.skip_counts()
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "expired deadline pass took unexpectedly long: {elapsed:?}"
    );
    assert!(orphan_bases.iter().all(|b| b.is_dir()));
}

#[test]
fn stale_server_pid_with_recycled_non_bazel_pid_is_reclaimed_and_unknown_cwd_lists_pids() {
    let _env = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let (tempdir, database_path) = with_database_path();
    let bazel_root = tempdir.path().join("bazel/_bazel_tester");
    fs::create_dir_all(&bazel_root).unwrap();
    let _roots = with_output_roots(std::slice::from_ref(&bazel_root));

    let (store, workspace_root) = seed_repo(&tempdir, &database_path, &["mono-agent-001"], None);
    let vanished = workspace_root.join("mono-agent-201");
    let orphan_base = create_populated_output_base(&bazel_root, &hash_workspace_path(&vanished), Some(&vanished));
    fs::write(orphan_base.join("server/server.pid.txt"), "41\n").unwrap();

    // Case 1: PID 41 was recycled by an unrelated non-Bazel process (`zsh`).
    let recycled_table = StaticProcessTable::new(vec![fake_process(41, 1, "zsh", Some("/tmp"))], 900);
    let report = reclaim_orphaned_bazel_output_bases(
        &recycled_table,
        &store,
        &OrphanReclaimOptions {
            database_path: Some(&database_path),
            volume_paths: std::slice::from_ref(&workspace_root),
            ..Default::default()
        },
    );
    assert_eq!(report.removed.len(), 1, "recycled non-Bazel PID must not block reclaim");
    assert!(!orphan_base.exists());

    // Case 2: An unrelated unreadable-cwd process must not disable reclaim.
    let vanished_2 = workspace_root.join("mono-agent-202");
    let orphan_base_2 = create_populated_output_base(&bazel_root, &hash_workspace_path(&vanished_2), Some(&vanished_2));
    let unknown_cwd_table = StaticProcessTable::new(vec![fake_process(77, 1, "mystery_daemon", None)], 900);
    let report_2 = reclaim_orphaned_bazel_output_bases(
        &unknown_cwd_table,
        &store,
        &OrphanReclaimOptions {
            database_path: Some(&database_path),
            volume_paths: std::slice::from_ref(&workspace_root),
            ..Default::default()
        },
    );
    assert_eq!(
        report_2.removed.len(),
        1,
        "one unrelated unknown-cwd pid must not block reclaim"
    );
    assert!(!orphan_base_2.exists());
    assert!(
        report_2
            .unknown_cwd_ignored
            .iter()
            .any(|s| s.contains("77") && s.contains("mystery_daemon")),
        "expected ignored unknown-cwd pid in the report, got {:?}",
        report_2.unknown_cwd_ignored
    );

    // Case 3: An unknown-cwd process that looks like Bazel still fails closed.
    let vanished_3 = workspace_root.join("mono-agent-203");
    let orphan_base_3 = create_populated_output_base(&bazel_root, &hash_workspace_path(&vanished_3), Some(&vanished_3));
    let bazel_unknown = fake_process(88, 1, "bazel", None);
    let bazel_unknown_table = StaticProcessTable::new(vec![bazel_unknown], 900);
    let report_3 = reclaim_orphaned_bazel_output_bases(
        &bazel_unknown_table,
        &store,
        &OrphanReclaimOptions {
            database_path: Some(&database_path),
            volume_paths: std::slice::from_ref(&workspace_root),
            ..Default::default()
        },
    );
    assert!(report_3.removed.is_empty());
    assert!(orphan_base_3.is_dir());
    let skip = report_3
        .skipped
        .iter()
        .find(|s| s.reason == "process_verification_failed");
    let skip = skip.expect("bazel-like unknown cwd must fail closed");
    let detail = skip.detail.as_deref().unwrap_or("");
    assert!(
        detail.contains("88") && detail.contains("bazel"),
        "expected bazel pid in detail, got: {detail}"
    );
}

#[test]
fn process_appearing_under_stripe_lock_aborts_orphan_removal() {
    struct AppearingServerTable {
        snapshots: AtomicUsize,
        output_base: PathBuf,
    }

    impl WorkspaceProcessTable for AppearingServerTable {
        fn list(&self) -> io::Result<Vec<LiveProcess>> {
            Ok(vec![])
        }

        fn snapshot(&self, pid: i32) -> io::Result<LiveProcess> {
            let n = self.snapshots.fetch_add(1, Ordering::SeqCst);
            if pid != 55 || n == 0 {
                return Err(io::Error::new(io::ErrorKind::NotFound, "not found"));
            }
            let mut proc = fake_process(55, 1, "java", Some("/tmp"));
            proc.argv = vec![
                "bazel(mono-agent-301)".to_string(),
                format!("--output_base={}", self.output_base.display()),
            ];
            Ok(proc)
        }

        fn signal(&self, _pid: i32, _signal: Signal) -> io::Result<()> {
            Ok(())
        }

        fn own_pid(&self) -> i32 {
            900
        }
    }

    let _env = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let (tempdir, database_path) = with_database_path();
    let bazel_root = tempdir.path().join("bazel/_bazel_tester");
    fs::create_dir_all(&bazel_root).unwrap();
    let _roots = with_output_roots(std::slice::from_ref(&bazel_root));

    let (store, workspace_root) = seed_repo(&tempdir, &database_path, &["mono-agent-001"], None);
    let vanished = workspace_root.join("mono-agent-301");
    let orphan_base = create_populated_output_base(&bazel_root, &hash_workspace_path(&vanished), Some(&vanished));
    fs::write(orphan_base.join("server/server.pid.txt"), "55\n").unwrap();
    let orphan_canon = fs::canonicalize(&orphan_base).unwrap();

    let table = AppearingServerTable {
        snapshots: AtomicUsize::new(0),
        output_base: orphan_canon,
    };
    let report = reclaim_orphaned_bazel_output_bases(
        &table,
        &store,
        &OrphanReclaimOptions {
            database_path: Some(&database_path),
            volume_paths: std::slice::from_ref(&workspace_root),
            ..Default::default()
        },
    );
    assert!(
        report.removed.is_empty(),
        "server pid file that becomes live under the stripe lock must abort removal"
    );
    assert!(orphan_base.is_dir());
    assert!(
        report.skipped.iter().any(|s| s.reason == "bazel_server_running"),
        "expected bazel_server_running, got {:?}",
        report.skip_counts()
    );
}

#[test]
fn cleanup_report_summary_counts_orphan_removal_failures() {
    let report = CleanupReport::builder()
        .orphan_bazel_bases(
            OrphanBazelReclaimReport::builder()
                .enabled(true)
                .failed(vec![
                    FailedOrphanBase {
                        path: PathBuf::from("/tmp/bazel/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
                        workspace_path: Some(PathBuf::from("/tmp/ws/a")),
                        error: "permission denied".to_string(),
                    },
                    FailedOrphanBase {
                        path: PathBuf::from("/tmp/bazel/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
                        workspace_path: Some(PathBuf::from("/tmp/ws/b")),
                        error: "permission denied".to_string(),
                    },
                ])
                .build(),
        )
        .build();
    let summary = report.summary();
    assert!(
        summary.contains("2 failed"),
        "summary must include orphan removal failures, got: {summary}"
    );
    assert!(
        !summary.contains("0 failed"),
        "summary must not report 0 failed: {summary}"
    );
}

#[test]
fn cleanup_pass_with_workspace_filter_audits_enabled_and_skip_reason() {
    let _env = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let (tempdir, database_path) = with_database_path();
    let bazel_root = tempdir.path().join("bazel/_bazel_tester");
    fs::create_dir_all(&bazel_root).unwrap();
    let _roots = with_output_roots(std::slice::from_ref(&bazel_root));

    let (store, _workspace_root) = seed_repo(&tempdir, &database_path, &["mono-agent-001"], None);
    let (low, _) = floor_and_high_water();
    let _disk = with_reading(volume_with_free(low - 2 * GIB));
    let runner = FakeRunner::new(vec![]);

    let report = run_cleanup_pass(
        &runner,
        &no_processes(),
        &store,
        Some(&database_path),
        &CleanupOptions {
            repo: Some("mono"),
            workspace: Some("mono-agent-001"),
            trigger: CleanupTrigger::Manual,
            dry_run: false,
            deadline: None,
        },
    );
    assert!(report.orphan_bazel_bases.enabled);
    assert_eq!(report.orphan_reclaim_skipped_reason, Some("workspace_filter"));

    let pass_event = audit_events(&tempdir)
        .into_iter()
        .find(|e| e["event"] == "pool.cleanup_pass")
        .expect("pool.cleanup_pass event");
    assert_eq!(pass_event["orphan_reclaim_enabled"], true);
    assert_eq!(pass_event["orphan_reclaim_skipped_reason"], "workspace_filter");
}

#[test]
fn corrupt_owner_record_does_not_mask_intact_marker_in_manual_sweep_and_stray_hex_file_is_ignored() {
    let _env = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let (tempdir, database_path) = with_database_path();
    let bazel_root = tempdir.path().join("bazel/_bazel_tester");
    fs::create_dir_all(&bazel_root).unwrap();
    let _roots = with_output_roots(std::slice::from_ref(&bazel_root));

    let (store, workspace_root) = seed_repo(&tempdir, &database_path, &["mono-agent-001"], None);

    // A corrupt/empty `.cube-removing-owner` must not mask an intact
    // `DO_NOT_BUILD_HERE` pointing to a live non-Cube checkout (and must fail closed).
    let external = tempdir.path().join("live-external-checkout");
    fs::create_dir_all(&external).unwrap();
    let ext_hash = hash_workspace_path(&external);
    let ext_base = create_populated_output_base(&bazel_root, &ext_hash, Some(&external));
    let corrupt_owner = bazel_root.join(format!("{ext_hash}.cube-removing-owner"));
    fs::write(&corrupt_owner, "").unwrap();

    let manual = reclaim_orphaned_bazel_output_bases(
        &no_processes(),
        &store,
        &OrphanReclaimOptions {
            database_path: Some(&database_path),
            force: true,
            ..Default::default()
        },
    );
    assert!(manual.removed.is_empty(), "corrupt owner record must fail closed");
    assert!(
        manual.skipped.iter().any(|s| s.reason == "invalid_ownership_marker"
            || s.reason == "conflicting_ownership_markers"
            || s.reason == "workspace_exists"),
        "corrupt owner record must fail closed, got {:?}",
        manual.skip_counts()
    );
    assert!(ext_base.is_dir(), "intact external output base must survive");

    // A stray regular file with a 32-hex name in the Bazel root must not
    // create a spurious candidate or emit `missing_ownership_marker`.
    let stray_root = tempdir.path().join("bazel-stray/_bazel_tester");
    fs::create_dir_all(&stray_root).unwrap();
    let stray_file = stray_root.join("0123456789abcdef0123456789abcdef");
    fs::write(&stray_file, b"not an output base").unwrap();

    let _stray_roots = with_output_roots(std::slice::from_ref(&stray_root));
    let report = reclaim_orphaned_bazel_output_bases(
        &no_processes(),
        &store,
        &OrphanReclaimOptions {
            database_path: Some(&database_path),
            volume_paths: std::slice::from_ref(&workspace_root),
            ..Default::default()
        },
    );
    assert_eq!(
        report.candidates_examined, 0,
        "regular 32-hex file must not be a candidate"
    );
    assert!(report.skipped.is_empty());
    assert!(report.removed.is_empty());
    assert!(stray_file.is_file());
}

#[test]
fn process_table_is_not_captured_when_every_candidate_is_skipped_before_occupancy() {
    struct PanicOnList;

    impl WorkspaceProcessTable for PanicOnList {
        fn list(&self) -> io::Result<Vec<LiveProcess>> {
            panic!("ProcessView::capture must stay lazy until a candidate needs occupancy checks");
        }

        fn snapshot(&self, _pid: i32) -> io::Result<LiveProcess> {
            Err(io::Error::new(io::ErrorKind::NotFound, "not found"))
        }

        fn signal(&self, _pid: i32, _signal: Signal) -> io::Result<()> {
            Ok(())
        }

        fn own_pid(&self) -> i32 {
            900
        }
    }

    let _env = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let (tempdir, database_path) = with_database_path();
    let bazel_root = tempdir.path().join("bazel/_bazel_tester");
    fs::create_dir_all(&bazel_root).unwrap();
    let _roots = with_output_roots(std::slice::from_ref(&bazel_root));
    let (store, workspace_root) = seed_repo(&tempdir, &database_path, &["mono-agent-001"], None);
    let live = workspace_root.join("mono-agent-001");
    let _base = create_populated_output_base(&bazel_root, &hash_workspace_path(&live), Some(&live));

    let report = reclaim_orphaned_bazel_output_bases(
        &PanicOnList,
        &store,
        &OrphanReclaimOptions {
            database_path: Some(&database_path),
            volume_paths: std::slice::from_ref(&workspace_root),
            ..Default::default()
        },
    );
    assert!(report.removed.is_empty());
    assert_eq!(report.skip_counts().get("workspace_exists").copied(), Some(1));
}

#[test]
fn unreadable_owner_parent_is_workspace_stat_failed_not_an_orphan() {
    let _env = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let (tempdir, database_path) = with_database_path();
    let bazel_root = tempdir.path().join("bazel/_bazel_tester");
    fs::create_dir_all(&bazel_root).unwrap();
    let _roots = with_output_roots(std::slice::from_ref(&bazel_root));
    let (store, workspace_root) = seed_repo(&tempdir, &database_path, &["mono-agent-001"], None);

    let blocked_parent = tempdir.path().join("blocked-parent");
    fs::create_dir_all(&blocked_parent).unwrap();
    let vanished = blocked_parent.join("gone-workspace");
    let orphan_base = create_populated_output_base(&bazel_root, &hash_workspace_path(&vanished), Some(&vanished));
    fs::set_permissions(&blocked_parent, fs::Permissions::from_mode(0o000)).unwrap();
    struct Restore<'a>(&'a Path);
    impl Drop for Restore<'_> {
        fn drop(&mut self) {
            let _ = fs::set_permissions(self.0, fs::Permissions::from_mode(0o755));
        }
    }
    let _restore = Restore(&blocked_parent);

    let report = reclaim_orphaned_bazel_output_bases(
        &no_processes(),
        &store,
        &OrphanReclaimOptions {
            database_path: Some(&database_path),
            volume_paths: std::slice::from_ref(&workspace_root),
            ..Default::default()
        },
    );
    assert!(
        orphan_base.is_dir(),
        "an unreadable owner parent must not be treated as a vanished workspace"
    );
    assert!(
        report.skipped.iter().any(|s| s.reason == "workspace_stat_failed"),
        "expected workspace_stat_failed, got {:?}",
        report.skip_counts()
    );
}

#[test]
fn unreadable_process_identity_is_retried_and_fails_closed() {
    struct RetryTable {
        listed: LiveProcess,
        resolved: Option<LiveProcess>,
    }
    impl WorkspaceProcessTable for RetryTable {
        fn list(&self) -> io::Result<Vec<LiveProcess>> {
            Ok(vec![self.listed.clone()])
        }
        fn snapshot(&self, _: i32) -> io::Result<LiveProcess> {
            self.resolved
                .clone()
                .ok_or_else(|| io::Error::new(io::ErrorKind::PermissionDenied, "unreadable"))
        }
        fn signal(&self, _: i32, _: Signal) -> io::Result<()> {
            unreachable!()
        }
        fn own_pid(&self) -> i32 {
            900
        }
    }
    let _env = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let (tempdir, database_path) = with_database_path();
    let bazel_root = tempdir.path().join("bazel/_bazel_tester");
    fs::create_dir_all(&bazel_root).unwrap();
    let _roots = with_output_roots(std::slice::from_ref(&bazel_root));
    let (store, workspace_root) = seed_repo(&tempdir, &database_path, &[], None);
    let vanished = workspace_root.join("vanished");
    for (command, resolved) in [
        ("uninspectable: permission denied", None),
        ("java", None),
        (
            "uninspectable: permission denied",
            Some(fake_process(77, 1, "mystery_daemon", None)),
        ),
    ] {
        let base = create_populated_output_base(&bazel_root, &hash_workspace_path(&vanished), Some(&vanished));
        let mut listed = fake_process(77, 1, command, None);
        if command != "java" {
            listed.argv.clear();
        }
        let should_remove = resolved.is_some();
        let report = reclaim_orphaned_bazel_output_bases(
            &RetryTable { listed, resolved },
            &store,
            &OrphanReclaimOptions {
                database_path: Some(&database_path),
                ..Default::default()
            },
        );
        assert_eq!(!base.exists(), should_remove);
        if !should_remove {
            assert!(report.skipped.iter().any(|s| s.reason == "process_verification_failed"));
        }
    }
}

#[test]
fn non_server_appearing_under_stripe_lock_aborts_removal() {
    struct AppearingOccupant {
        lists: AtomicUsize,
        cwd: PathBuf,
    }
    impl WorkspaceProcessTable for AppearingOccupant {
        fn list(&self) -> io::Result<Vec<LiveProcess>> {
            if self.lists.fetch_add(1, Ordering::SeqCst) == 0 {
                return Ok(vec![]);
            }
            let mut proc = fake_process(55, 1, "test-binary", None);
            proc.cwd = Some(self.cwd.clone());
            Ok(vec![proc])
        }
        fn snapshot(&self, _: i32) -> io::Result<LiveProcess> {
            unreachable!()
        }
        fn signal(&self, _: i32, _: Signal) -> io::Result<()> {
            unreachable!()
        }
        fn own_pid(&self) -> i32 {
            900
        }
    }
    let _env = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let (tempdir, database_path) = with_database_path();
    let bazel_root = tempdir.path().join("bazel/_bazel_tester");
    fs::create_dir_all(&bazel_root).unwrap();
    let _roots = with_output_roots(std::slice::from_ref(&bazel_root));
    let (store, workspace_root) = seed_repo(&tempdir, &database_path, &[], None);
    let vanished = workspace_root.join("vanished");
    let base = create_populated_output_base(&bazel_root, &hash_workspace_path(&vanished), Some(&vanished));
    let table = AppearingOccupant {
        lists: AtomicUsize::new(0),
        cwd: base.join("external"),
    };
    let report = reclaim_orphaned_bazel_output_bases(
        &table,
        &store,
        &OrphanReclaimOptions {
            database_path: Some(&database_path),
            ..Default::default()
        },
    );
    assert!(base.is_dir());
    assert!(report.skipped.iter().any(|s| s.reason == "active_process"));
}

#[test]
fn failure_and_unknown_cwd_serialization_is_bounded_with_exact_totals() {
    use crate::app::orphan_bazel_bases::SKIP_DETAIL_CAP;
    let total = SKIP_DETAIL_CAP + 9;
    let report = OrphanBazelReclaimReport::builder()
        .failed(
            (0..total)
                .map(|i| FailedOrphanBase {
                    path: PathBuf::from(format!("/base/{i}")),
                    workspace_path: None,
                    error: "permission denied".into(),
                })
                .collect(),
        )
        .unknown_cwd_ignored((0..total).map(|i| format!("pid {i}")).collect())
        .build();
    let lease = crate::app::reclaim::DiskPressureRelief::builder()
        .before(AMPLE_TEST_VOLUME)
        .after(AMPLE_TEST_VOLUME)
        .floor_bytes(0)
        .report(Default::default())
        .orphan_bazel_bases(report.clone())
        .recovered(true)
        .build();
    let lease_json = serde_json::to_value(lease.lease_summary()).unwrap();
    assert_eq!(lease_json["output_base_failures"]["omitted"], 9);
    assert_eq!(lease_json["unknown_cwd_ignored"]["omitted"], 9);
    for payload in [
        serde_json::to_value(report.failures_for_audit()).unwrap(),
        serde_json::to_value(report.unknown_cwd_for_audit()).unwrap(),
    ] {
        assert_eq!(payload["total"], total);
        assert_eq!(payload["omitted"], 9);
        assert_eq!(payload["details"].as_array().unwrap().len(), SKIP_DETAIL_CAP);
        assert!(!payload.to_string().contains(&format!("/base/{}", total - 1)));
    }
}
