//! Background prune of workspaces that stay quarantined, dirty, or
//! probe-failing past a threshold.

use std::path::{Path, PathBuf};

use tempfile::TempDir;

use super::reclaim_tests::ConfigGuard;
use super::support::{ExpectedCommand, FakeRunner, audit_events, jj_status_clean, no_processes, with_database_path};

use crate::app::gc::{POOL_GC_LAST_AT_KEY, POOL_GC_STARTED_AT_KEY, maybe_trigger_pool_gc};
use crate::app::reset::PRESERVED_UNPUSHED_RELEASE_REASON;
use crate::app::stuck_prune::{has_stuck_prune_candidates, prune_stuck_workspaces};
use crate::metadata::{RepoRecord, WorkspaceCandidate, WorkspaceHealth};
use crate::store::Store;

const NOW: i64 = 1_800_000_000;
const UNHEALTHY_AGE: i64 = 49 * 3_600;
const PROBE_FAIL_AGE: i64 = 7 * 3_600;

fn prune_on() -> ConfigGuard {
    ConfigGuard::new(
        "[pool]\n\
         prune-stuck-workspaces = true\n\
         stuck-prune-unhealthy-hours = 48\n\
         stuck-prune-probe-fail-hours = 6\n",
    )
}

fn seed_pool(tempdir: &TempDir, database_path: &Path, ids: &[&str], source: Option<PathBuf>) -> (Store, PathBuf) {
    let workspace_root = tempdir.path().join("workspaces");
    let mut candidates = Vec::new();
    for id in ids {
        let path = workspace_root.join(id);
        std::fs::create_dir_all(path.join(".jj")).expect("workspace dir");
        candidates.push(WorkspaceCandidate {
            workspace_id: (*id).to_string(),
            workspace_path: path,
        });
    }
    if let Some(source) = &source {
        std::fs::create_dir_all(source.join(".jj")).expect("canonical source");
    }
    let mut store = Store::open_at(database_path).expect("store");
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
        .expect("repo");
    store.sync_workspaces("mono", &candidates).expect("sync");
    (store, workspace_root)
}

fn mark_quarantined(store: &Store, id: &str, since: i64) {
    store
        .update_workspace_health("mono", id, WorkspaceHealth::Quarantined)
        .expect("quarantine");
    store
        .set_workspace_unhealthy_since("mono", id, since)
        .expect("age quarantine");
}

fn set_last_release_reason(database_path: &Path, id: &str, reason: &str) {
    let conn = rusqlite::Connection::open(database_path).expect("sqlite open");
    let updated = conn
        .execute(
            "UPDATE workspaces SET last_release_reason = ?1 WHERE workspace_id = ?2",
            rusqlite::params![reason, id],
        )
        .expect("set last_release_reason");
    assert_eq!(updated, 1);
}

fn forget_registration(workspace_root: &Path, source: &Path, workspace_id: &str) -> ExpectedCommand {
    ExpectedCommand::ok(
        workspace_root.to_path_buf(),
        "jj",
        &["-R", &source.display().to_string(), "workspace", "forget", workspace_id],
        "",
    )
}

fn bazel_root_probe(source: &Path) -> ExpectedCommand {
    ExpectedCommand::ok(
        source.to_path_buf(),
        "bazel",
        &["info", "output_base"],
        "/fake-bazel-cache/_bazel_testuser/deadbeefdeadbeefdeadbeefdeadbeef",
    )
}

fn health_probe_killed(ws: &Path) -> ExpectedCommand {
    ExpectedCommand::failing(
        ws.to_path_buf(),
        "jj",
        &["status", "--no-pager"],
        "command `jj status --no-pager` did not complete within 2s and was killed",
    )
}

#[test]
fn stuck_quarantined_workspace_past_threshold_is_pruned_with_reason() {
    let _config = prune_on();
    let (tempdir, database_path) = with_database_path();
    let source = tempdir.path().join("source/mono");
    let (store, workspace_root) = seed_pool(&tempdir, &database_path, &["mono-agent-001"], Some(source.clone()));
    mark_quarantined(&store, "mono-agent-001", NOW - UNHEALTHY_AGE);

    let ws = workspace_root.join("mono-agent-001");
    let runner = FakeRunner::new(vec![
        health_probe_killed(&ws),
        forget_registration(&workspace_root, &source, "mono-agent-001"),
        bazel_root_probe(&source),
    ]);
    let report = prune_stuck_workspaces(&runner, &no_processes(), &store, Some(&database_path), NOW);
    runner.assert_exhausted();

    assert_eq!(report.pruned, 1);
    assert_eq!(report.preserved_unpushed, 0);
    assert!(!ws.exists(), "the stuck workspace must be gone from disk");
    assert!(
        store.list_workspaces("mono").expect("list").is_empty(),
        "the registry row must be forgotten"
    );

    let pruned = audit_events(&tempdir)
        .into_iter()
        .find(|e| e["event"] == "workspace.stuck_pruned")
        .expect("workspace.stuck_pruned");
    assert_eq!(pruned["workspace_id"], "mono-agent-001");
    assert_eq!(pruned["reason"], "quarantined");
    assert_eq!(pruned["age_secs"], UNHEALTHY_AGE);
}

#[test]
fn stuck_probe_failing_workspace_past_threshold_is_pruned() {
    let _config = prune_on();
    let (tempdir, database_path) = with_database_path();
    let source = tempdir.path().join("source/mono");
    let (store, workspace_root) = seed_pool(&tempdir, &database_path, &["mono-agent-978"], Some(source.clone()));
    store
        .set_workspace_probe_failed_since("mono", "mono-agent-978", NOW - PROBE_FAIL_AGE)
        .expect("stamp probe fail");

    let ws = workspace_root.join("mono-agent-978");
    let runner = FakeRunner::new(vec![
        health_probe_killed(&ws),
        forget_registration(&workspace_root, &source, "mono-agent-978"),
        bazel_root_probe(&source),
    ]);
    let report = prune_stuck_workspaces(&runner, &no_processes(), &store, Some(&database_path), NOW);
    runner.assert_exhausted();

    assert_eq!(report.pruned, 1);
    assert!(!ws.exists());
    let pruned = audit_events(&tempdir)
        .into_iter()
        .find(|e| e["event"] == "workspace.stuck_pruned")
        .expect("workspace.stuck_pruned");
    assert_eq!(pruned["reason"], "probe_failing");
    assert_eq!(pruned["age_secs"], PROBE_FAIL_AGE);
}

#[test]
fn unpushed_work_preserved_is_not_destroyed() {
    let _config = prune_on();
    let (tempdir, database_path) = with_database_path();
    let (store, workspace_root) = seed_pool(&tempdir, &database_path, &["mono-agent-001"], None);
    mark_quarantined(&store, "mono-agent-001", NOW - UNHEALTHY_AGE);
    set_last_release_reason(&database_path, "mono-agent-001", PRESERVED_UNPUSHED_RELEASE_REASON);

    let ws = workspace_root.join("mono-agent-001");
    // No commands: the marker is enough to skip before recovery or removal.
    let runner = FakeRunner::new(vec![]);
    let report = prune_stuck_workspaces(&runner, &no_processes(), &store, Some(&database_path), NOW);
    runner.assert_exhausted();

    assert_eq!(report.pruned, 0);
    assert_eq!(report.preserved_unpushed, 1);
    assert!(ws.is_dir(), "a workspace holding unpushed work must stay on disk");
    assert_eq!(store.list_workspaces("mono").expect("list").len(), 1);

    let skipped = audit_events(&tempdir)
        .into_iter()
        .find(|e| e["event"] == "workspace.stuck_prune_skipped")
        .expect("workspace.stuck_prune_skipped");
    assert_eq!(skipped["reason"], "unpushed_work_preserved");
    assert_eq!(skipped["stuck_kind"], "quarantined");
}

#[test]
fn healthy_idle_workspace_is_untouched() {
    let _config = prune_on();
    let (tempdir, database_path) = with_database_path();
    let (store, workspace_root) = seed_pool(&tempdir, &database_path, &["mono-agent-001"], None);
    let ws = workspace_root.join("mono-agent-001");

    let runner = FakeRunner::new(vec![]);
    let report = prune_stuck_workspaces(&runner, &no_processes(), &store, Some(&database_path), NOW);
    runner.assert_exhausted();

    assert_eq!(report.pruned, 0);
    assert_eq!(report.recovered, 0);
    assert!(ws.is_dir());
    assert_eq!(store.list_workspaces("mono").expect("list").len(), 1);
    assert!(
        !has_stuck_prune_candidates(&store, NOW),
        "a clean idle workspace is not a prune candidate"
    );
}

#[test]
fn recently_quarantined_workspace_is_not_pruned() {
    let _config = prune_on();
    let (tempdir, database_path) = with_database_path();
    let (store, workspace_root) = seed_pool(&tempdir, &database_path, &["mono-agent-001"], None);
    mark_quarantined(&store, "mono-agent-001", NOW - 12 * 3_600);

    let runner = FakeRunner::new(vec![]);
    let report = prune_stuck_workspaces(&runner, &no_processes(), &store, Some(&database_path), NOW);
    runner.assert_exhausted();

    assert_eq!(report.pruned, 0);
    assert!(workspace_root.join("mono-agent-001").is_dir());
    assert!(!has_stuck_prune_candidates(&store, NOW));
}

#[test]
fn leased_workspace_is_never_pruned() {
    let _config = prune_on();
    let (tempdir, database_path) = with_database_path();
    let (mut store, workspace_root) = seed_pool(&tempdir, &database_path, &["mono-agent-001"], None);
    mark_quarantined(&store, "mono-agent-001", NOW - UNHEALTHY_AGE);
    store
        .claim_specific_workspace("mono", "mono-agent-001", "boss", "task", "lease-1", NOW, None)
        .expect("claim")
        .expect("claimed");

    let runner = FakeRunner::new(vec![]);
    let report = prune_stuck_workspaces(&runner, &no_processes(), &store, Some(&database_path), NOW);
    runner.assert_exhausted();

    assert_eq!(report.pruned, 0);
    assert!(workspace_root.join("mono-agent-001").is_dir());
    assert!(!has_stuck_prune_candidates(&store, NOW));
}

#[test]
fn kill_switch_skips_the_pass() {
    let _config = ConfigGuard::new("[pool]\nprune-stuck-workspaces = false\n");
    let (tempdir, database_path) = with_database_path();
    let (store, workspace_root) = seed_pool(&tempdir, &database_path, &["mono-agent-001"], None);
    mark_quarantined(&store, "mono-agent-001", NOW - UNHEALTHY_AGE);

    let runner = FakeRunner::new(vec![]);
    let report = prune_stuck_workspaces(&runner, &no_processes(), &store, Some(&database_path), NOW);
    runner.assert_exhausted();

    assert!(report.skipped_off);
    assert_eq!(report.pruned, 0);
    assert!(workspace_root.join("mono-agent-001").is_dir());
    assert!(!has_stuck_prune_candidates(&store, NOW));
}

#[test]
fn recovery_that_finds_a_clean_tree_keeps_the_workspace() {
    let _config = prune_on();
    let (tempdir, database_path) = with_database_path();
    let (store, workspace_root) = seed_pool(&tempdir, &database_path, &["mono-agent-001"], None);
    mark_quarantined(&store, "mono-agent-001", NOW - UNHEALTHY_AGE);

    let ws = workspace_root.join("mono-agent-001");
    let runner = FakeRunner::new(vec![ExpectedCommand::ok(
        ws.clone(),
        "jj",
        &["status", "--no-pager"],
        jj_status_clean(),
    )]);
    let report = prune_stuck_workspaces(&runner, &no_processes(), &store, Some(&database_path), NOW);
    runner.assert_exhausted();

    assert_eq!(report.pruned, 0);
    assert_eq!(report.recovered, 1);
    assert!(ws.is_dir());
    let after = store.get_workspace_by_path(&ws).expect("lookup").expect("row");
    assert!(after.health_status.is_none(), "stale quarantined cache is dropped");

    let recovered = audit_events(&tempdir)
        .into_iter()
        .find(|e| e["event"] == "workspace.stuck_prune_recovered")
        .expect("workspace.stuck_prune_recovered");
    assert_eq!(recovered["stuck_kind"], "quarantined");
}

#[test]
fn probe_failure_clock_keeps_the_first_stamp() {
    let (tempdir, database_path) = with_database_path();
    let (store, _) = seed_pool(&tempdir, &database_path, &["mono-agent-001"], None);
    store
        .record_workspace_probe_failure("mono", "mono-agent-001", 100)
        .expect("first stamp");
    store
        .record_workspace_probe_failure("mono", "mono-agent-001", 200)
        .expect("second stamp");
    let map = store.probe_failed_since_by_workspace().expect("map");
    assert_eq!(map.get(&("mono".to_string(), "mono-agent-001".to_string())), Some(&100));
}

#[test]
fn stuck_prune_candidates_retriggers_pool_gc_before_24h() {
    let _config = prune_on();
    crate::app::periodic_cleanup::SPAWN_REQUESTS.with(|requests| requests.borrow_mut().clear());
    let (tempdir, database_path) = with_database_path();
    let (mut store, _) = seed_pool(&tempdir, &database_path, &["mono-agent-001"], None);
    // The background pass reads the real clock when it decides to spawn
    // periodic-cleanup, so the probe-fail stamp has to be in that epoch.
    let now = crate::app::util::current_epoch_s().expect("clock");
    store
        .set_workspace_probe_failed_since("mono", "mono-agent-001", now - PROBE_FAIL_AGE)
        .expect("stamp");
    store
        .set_pool_metadata_i(POOL_GC_LAST_AT_KEY, now - 10 * 60)
        .expect("stamp last gc");

    maybe_trigger_pool_gc(
        &FakeRunner::failing_every_command(),
        &no_processes(),
        &mut store,
        Some(&database_path),
        now,
    )
    .expect("trigger");

    assert_eq!(
        store.get_pool_metadata_i(POOL_GC_STARTED_AT_KEY).unwrap(),
        Some(now),
        "a stuck-prune candidate must retry after 5 minutes, not wait a day"
    );
    crate::app::periodic_cleanup::SPAWN_REQUESTS.with(|requests| {
        assert_eq!(
            *requests.borrow(),
            vec![Some(database_path.clone())],
            "the lease-path pass must spawn periodic-cleanup rather than prune inline"
        );
    });
}
