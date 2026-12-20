//! Tests for bazel output-base discovery, root resolution via a live
//! workspace probe, and the orphan sweep — the parts of
//! `crate::app::bazel_output_base` that need the shared `Store`/`FakeRunner`
//! test harness. Pure-logic coverage (hashing, permission-fixing removal)
//! lives inline in that module instead.

use std::path::PathBuf;

use super::support::{ExpectedCommand, FakeRunner, no_processes, with_database_path};

use crate::app::bazel_output_base::{discover_bazel_user_root, hash_workspace_path};
use crate::app::orphan_bazel_bases::{
    OrphanReclaimOptions, reclaim_orphaned_bazel_output_bases, testing::with_output_roots,
};
use crate::metadata::{RepoRecord, WorkspaceCandidate};
use crate::store::Store;

#[test]
fn discover_bazel_user_root_tries_each_candidate_and_reports_none_on_total_failure() {
    let one = PathBuf::from("/nonexistent/one");
    let two = PathBuf::from("/nonexistent/two");
    let runner = FakeRunner::new(vec![
        ExpectedCommand::failing(one.clone(), "bazel", &["info", "output_base"], "no such workspace"),
        ExpectedCommand::failing(two.clone(), "bazel", &["info", "output_base"], "no such workspace"),
    ]);
    let candidates = vec![one, two];
    assert!(discover_bazel_user_root(&runner, &candidates, None).is_none());
    runner.assert_exhausted();
}

#[test]
fn sweep_skips_non_hash_entries_and_removes_orphans() {
    let (_tempdir_db, database_path) = with_database_path();
    let store = Store::open_at(&database_path).expect("open store");

    let root = tempfile::tempdir().expect("root");
    let vanished = root.path().join("vanished-workspace");
    let orphan_hash = hash_workspace_path(&vanished);
    let orphan = root.path().join(&orphan_hash);
    std::fs::create_dir_all(&orphan).expect("orphan dir");
    std::fs::write(orphan.join("DO_NOT_BUILD_HERE"), vanished.display().to_string()).expect("marker");
    std::fs::create_dir_all(root.path().join("install")).expect("install dir");
    std::fs::write(root.path().join("install").join("marker"), b"do-not-touch").expect("marker");

    let _roots = with_output_roots(&[root.path().to_path_buf()]);
    let report = reclaim_orphaned_bazel_output_bases(
        &no_processes(),
        &store,
        &OrphanReclaimOptions {
            database_path: Some(&database_path),
            force: true,
            ..Default::default()
        },
    );

    assert_eq!(report.candidates_examined, 1);
    assert_eq!(report.removed.len(), 1);
    assert!(!orphan.exists());
    assert!(root.path().join("install").join("marker").exists());
}

#[test]
fn sweep_never_removes_a_hash_matching_a_live_workspace() {
    let (_tempdir_db, database_path) = with_database_path();
    let mut store = Store::open_at(&database_path).expect("open store");

    let repo_workspace_root = tempfile::tempdir().expect("repo workspace root");
    let live_path = repo_workspace_root.path().join("mono-agent-001");
    std::fs::create_dir_all(&live_path).expect("live workspace dir");

    store
        .upsert_repo(&RepoRecord {
            repo: "mono".to_string(),
            origin: "git@github.com:spinyfin/mono.git".to_string(),
            main_branch: "main".to_string(),
            workspace_root: repo_workspace_root.path().to_path_buf(),
            workspace_prefix: "mono-agent-".to_string(),
            source: None,
            clone_command: None,
        })
        .expect("upsert repo");
    store
        .sync_workspaces(
            "mono",
            &[WorkspaceCandidate {
                workspace_id: "mono-agent-001".to_string(),
                workspace_path: live_path.clone(),
            }],
        )
        .expect("register live workspace");
    let store = store;

    let root = tempfile::tempdir().expect("root");
    let live_hash = hash_workspace_path(&live_path);
    std::fs::create_dir_all(root.path().join(&live_hash)).expect("live-hashed dir");
    let retired = root.path().join(format!("{live_hash}.cube-removing"));
    let owner = root.path().join(format!("{live_hash}.cube-removing-owner"));
    std::fs::create_dir_all(&retired).unwrap();
    std::fs::write(&owner, live_path.display().to_string()).unwrap();

    let _roots = with_output_roots(&[root.path().to_path_buf()]);
    let report = reclaim_orphaned_bazel_output_bases(
        &no_processes(),
        &store,
        &OrphanReclaimOptions {
            database_path: Some(&database_path),
            force: true,
            ..Default::default()
        },
    );

    assert!(report.removed.is_empty());
    assert!(
        report
            .skipped
            .iter()
            .any(|s| s.reason == "workspace_exists" || s.reason == "workspace_leased"),
        "live workspace bases must be skipped, got {:?}",
        report.skip_counts()
    );
    assert!(root.path().join(&live_hash).exists());
    assert!(retired.exists());
    assert!(owner.exists());
}

#[test]
fn sweep_removes_retired_orphans_and_owner_only_records() {
    let (_db, database) = with_database_path();
    let store = Store::open_at(&database).unwrap();
    let root = tempfile::tempdir().unwrap();
    let hash = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let retired = root.path().join(format!("{hash}.cube-removing"));
    let owner = root.path().join(format!("{hash}.cube-removing-owner"));
    std::fs::create_dir_all(retired.join("external/repo")).unwrap();
    let vanished = root.path().join("vanished-workspace");
    std::fs::write(&owner, format!("{}\n", vanished.display())).unwrap();
    let owner_only_hash = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let owner_only = root.path().join(format!("{owner_only_hash}.cube-removing-owner"));
    let vanished_b = root.path().join("vanished-b");
    std::fs::write(&owner_only, format!("{}\n", vanished_b.display())).unwrap();
    let _roots = with_output_roots(&[root.path().to_path_buf()]);
    let dry = reclaim_orphaned_bazel_output_bases(
        &no_processes(),
        &store,
        &OrphanReclaimOptions {
            database_path: Some(&database),
            dry_run: true,
            force: true,
            ..Default::default()
        },
    );
    assert_eq!(dry.planned.len(), 2);
    assert!(retired.exists());
    assert!(owner.exists());
    let report = reclaim_orphaned_bazel_output_bases(
        &no_processes(),
        &store,
        &OrphanReclaimOptions {
            database_path: Some(&database),
            force: true,
            ..Default::default()
        },
    );
    assert!(report.failed.is_empty());
    assert!(!retired.exists());
    assert!(!owner.exists());
    assert!(!owner_only.exists());
}

#[test]
fn teardown_removes_retired_tree_and_ownership_record() {
    use crate::app::bazel_output_base::{BazelUserRootCache, CleanupOutcome, cleanup_output_base_for_workspace};
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    let hash = hash_workspace_path(&workspace);
    let retired = root.path().join(format!("{hash}.cube-removing"));
    let owner = root.path().join(format!("{hash}.cube-removing-owner"));
    std::fs::create_dir_all(&retired).unwrap();
    std::fs::write(&owner, workspace.display().to_string()).unwrap();
    let probe = root.path().join("source");
    let runner = FakeRunner::new(vec![ExpectedCommand::ok(
        probe.clone(),
        "bazel",
        &["info", "output_base"],
        root.path().join("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa").to_str().unwrap(),
    )]);
    let cache = BazelUserRootCache::new(&runner, vec![probe]);
    assert!(matches!(
        cleanup_output_base_for_workspace(&cache, &workspace),
        CleanupOutcome::Removed(_)
    ));
    assert!(!retired.exists());
    assert!(!owner.exists());
    runner.assert_exhausted();
}
