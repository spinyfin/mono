//! Background prune of workspaces that stay quarantined, dirty, or
//! probe-failing past a threshold.

use std::path::{Path, PathBuf};

use tempfile::TempDir;

use super::reclaim_tests::ConfigGuard;
use super::support::{
    ENV_MUTEX, ExpectedCommand, FakeRunner, audit_events, head_status_command, head_status_output, jj_status_clean,
    jj_status_dirty, no_processes, release_guard_reusable_command, unpushed_probe_command, with_database_path,
};
use workspace_procs_testing::{StaticProcessTable, fake_process};

use crate::app::gc::{
    POOL_GC_LAST_AT_KEY, POOL_GC_STARTED_AT_KEY, POOL_GC_STUCK_PRUNE_PROGRESS_KEY, maybe_trigger_pool_gc,
};
use crate::app::reset::PRESERVED_UNPUSHED_RELEASE_REASON;
use crate::app::stuck_prune::{has_stuck_prune_candidates, prune_stuck_workspaces};
use crate::metadata::{RepoRecord, WorkspaceCandidate, WorkspaceHealth};
use crate::store::Store;

const NOW: i64 = 1_800_000_000;
const UNHEALTHY_AGE: i64 = 49 * 3_600;
const PROBE_FAIL_AGE: i64 = 7 * 3_600;

fn prune_on() -> (ConfigGuard, std::sync::MutexGuard<'static, ()>) {
    let environment = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let config = ConfigGuard::new(
        "[pool]\n\
         prune-stuck-workspaces = true\n\
         stuck-prune-unhealthy-hours = 48\n\
         stuck-prune-probe-fail-hours = 6\n",
    );
    (config, environment)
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
        &[
            "--ignore-working-copy",
            "-R",
            &source.display().to_string(),
            "workspace",
            "forget",
            workspace_id,
        ],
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

fn reset_to_main(ws: &Path) -> Vec<ExpectedCommand> {
    vec![
        ExpectedCommand::ok(
            ws.to_path_buf(),
            "jj",
            &["git", "remote", "list"],
            "origin\tgit@github.com:spinyfin/mono.git\n",
        ),
        ExpectedCommand::ok(
            ws.to_path_buf(),
            "jj",
            &["bookmark", "set", "main", "-r", "main@origin", "--allow-backwards"],
            "",
        ),
        ExpectedCommand::ok(ws.to_path_buf(), "jj", &["new", "main@origin"], ""),
    ]
}

fn fetch(ws: &Path) -> ExpectedCommand {
    ExpectedCommand::ok(ws.to_path_buf(), "jj", &["git", "fetch"], "")
}

fn status(ws: &Path, output: &str) -> ExpectedCommand {
    ExpectedCommand::ok(ws.to_path_buf(), "jj", &["status", "--no-pager"], output)
}

#[test]
fn quarantined_workspace_that_probes_reusable_is_reset_and_kept() {
    let _config = prune_on();
    let (tempdir, database_path) = with_database_path();
    let (store, workspace_root) = seed_pool(&tempdir, &database_path, &["mono-agent-001"], None);
    mark_quarantined(&store, "mono-agent-001", NOW - UNHEALTHY_AGE);

    let ws = workspace_root.join("mono-agent-001");
    let mut commands = vec![
        status(&ws, jj_status_clean()),
        fetch(&ws),
        release_guard_reusable_command(&ws),
    ];
    commands.extend(reset_to_main(&ws));
    let runner = FakeRunner::new(commands);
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
fn probe_failing_workspace_with_a_clean_tree_is_kept_without_a_reuse_probe() {
    let _config = prune_on();
    let (tempdir, database_path) = with_database_path();
    let (store, workspace_root) = seed_pool(&tempdir, &database_path, &["mono-agent-001"], None);
    store
        .set_workspace_probe_failed_since("mono", "mono-agent-001", NOW - PROBE_FAIL_AGE)
        .expect("stamp");

    let ws = workspace_root.join("mono-agent-001");
    let runner = FakeRunner::new(vec![status(&ws, jj_status_clean())]);
    let report = prune_stuck_workspaces(&runner, &no_processes(), &store, Some(&database_path), NOW);
    runner.assert_exhausted();

    assert_eq!(report.recovered, 1);
    assert!(ws.is_dir());
    assert!(store.probe_failed_since_by_workspace().expect("map").is_empty());
}

#[test]
fn clean_status_with_committed_unpushed_work_keeps_the_quarantine_and_the_workspace() {
    let _config = prune_on();
    let (tempdir, database_path) = with_database_path();
    let (store, workspace_root) = seed_pool(&tempdir, &database_path, &["mono-agent-001"], None);
    mark_quarantined(&store, "mono-agent-001", NOW - UNHEALTHY_AGE);
    // Quarantined by a dirty reclaim, not by the unpushed-work release marker.
    set_last_release_reason(&database_path, "mono-agent-001", "dirty_reclaim_quarantined");

    let ws = workspace_root.join("mono-agent-001");
    let runner = FakeRunner::new(vec![
        status(&ws, jj_status_clean()),
        fetch(&ws),
        head_status_command(
            &ws,
            &head_status_output("abcd1234", true, "boss/exec_local", "boss/exec_local", ""),
        ),
        unpushed_probe_command(&ws, "abcd1234\t6e6b90bc\n"),
    ]);
    let report = prune_stuck_workspaces(&runner, &no_processes(), &store, Some(&database_path), NOW);
    runner.assert_exhausted();

    assert_eq!(report.pruned, 0);
    assert_eq!(report.recovered, 0);
    assert_eq!(report.preserved_unpushed, 1);
    assert!(ws.is_dir());
    let after = store.get_workspace_by_path(&ws).expect("lookup").expect("row");
    assert_eq!(after.health_status, Some(WorkspaceHealth::Quarantined));
    let skipped = audit_events(&tempdir)
        .into_iter()
        .find(|e| e["event"] == "workspace.stuck_prune_skipped")
        .expect("workspace.stuck_prune_skipped");
    assert_eq!(skipped["reason"], "holds_unpushed_work");
}

#[test]
fn reuse_probe_failure_leaves_the_workspace_in_place() {
    let _config = prune_on();
    let (tempdir, database_path) = with_database_path();
    let (store, workspace_root) = seed_pool(&tempdir, &database_path, &["mono-agent-001"], None);
    store
        .update_workspace_health("mono", "mono-agent-001", WorkspaceHealth::Dirty)
        .expect("dirty");
    store
        .set_workspace_unhealthy_since("mono", "mono-agent-001", NOW - UNHEALTHY_AGE)
        .expect("age");

    let ws = workspace_root.join("mono-agent-001");
    // The fetch cannot reach the remote, so nothing proves the tree holds no
    // unpushed work; removing it would be a guess.
    let runner = FakeRunner::new(vec![
        status(&ws, jj_status_dirty()),
        ExpectedCommand::failing(
            ws.clone(),
            "jj",
            &["git", "fetch"],
            "Error: failed to connect to remote",
        ),
    ]);
    let report = prune_stuck_workspaces(&runner, &no_processes(), &store, Some(&database_path), NOW);
    runner.assert_exhausted();

    assert_eq!(report.pruned, 0);
    assert!(ws.is_dir(), "an unverifiable workspace must stay on disk");
    assert_eq!(store.list_workspaces("mono").expect("list").len(), 1);
    let skipped = audit_events(&tempdir)
        .into_iter()
        .find(|e| e["event"] == "workspace.stuck_prune_skipped")
        .expect("workspace.stuck_prune_skipped");
    assert_eq!(skipped["reason"], "recovery_unverified");
}

#[test]
fn dirty_workspace_that_probes_reusable_is_reset_and_recovered() {
    let _config = prune_on();
    let (tempdir, database_path) = with_database_path();
    let (store, workspace_root) = seed_pool(&tempdir, &database_path, &["mono-agent-001"], None);
    store
        .update_workspace_health("mono", "mono-agent-001", WorkspaceHealth::Dirty)
        .expect("dirty");
    store
        .set_workspace_unhealthy_since("mono", "mono-agent-001", NOW - UNHEALTHY_AGE)
        .expect("age");

    let ws = workspace_root.join("mono-agent-001");
    let mut commands = vec![
        status(&ws, jj_status_dirty()),
        fetch(&ws),
        release_guard_reusable_command(&ws),
    ];
    commands.extend(reset_to_main(&ws));
    let runner = FakeRunner::new(commands);
    let report = prune_stuck_workspaces(&runner, &no_processes(), &store, Some(&database_path), NOW);
    runner.assert_exhausted();

    assert_eq!(report.recovered, 1);
    assert!(ws.is_dir());
    let after = store.get_workspace_by_path(&ws).expect("lookup").expect("row");
    assert!(after.health_status.is_none());
}

#[test]
fn uninspectable_dirty_reclaim_quarantine_is_not_removed() {
    let _config = prune_on();
    let (tempdir, database_path) = with_database_path();
    let (store, workspace_root) = seed_pool(&tempdir, &database_path, &["mono-agent-001"], None);
    mark_quarantined(&store, "mono-agent-001", NOW - UNHEALTHY_AGE);
    set_last_release_reason(&database_path, "mono-agent-001", "dirty_reclaim_quarantined");

    let ws = workspace_root.join("mono-agent-001");
    let runner = FakeRunner::new(vec![health_probe_killed(&ws)]);
    let report = prune_stuck_workspaces(&runner, &no_processes(), &store, Some(&database_path), NOW);
    runner.assert_exhausted();

    assert_eq!(report.pruned, 0);
    assert!(ws.is_dir());
    let skipped = audit_events(&tempdir)
        .into_iter()
        .find(|e| e["event"] == "workspace.stuck_prune_skipped")
        .expect("workspace.stuck_prune_skipped");
    assert_eq!(skipped["reason"], "uninspectable_dirty_quarantine");
}

#[test]
fn environment_kill_switch_overrides_the_config_file() {
    let _config = prune_on();
    // SAFETY: test-only; the prune fixture holds the mutex that serialises every
    // test touching the process environment.
    unsafe { std::env::set_var("CUBE_POOL_PRUNE_STUCK", "0") };
    let (tempdir, database_path) = with_database_path();
    let (store, workspace_root) = seed_pool(&tempdir, &database_path, &["mono-agent-001"], None);
    mark_quarantined(&store, "mono-agent-001", NOW - UNHEALTHY_AGE);

    let runner = FakeRunner::new(vec![]);
    let report = prune_stuck_workspaces(&runner, &no_processes(), &store, Some(&database_path), NOW);
    let candidates = has_stuck_prune_candidates(&store, NOW);
    // SAFETY: as above.
    unsafe { std::env::remove_var("CUBE_POOL_PRUNE_STUCK") };
    runner.assert_exhausted();

    assert!(report.skipped_off);
    assert!(workspace_root.join("mono-agent-001").is_dir());
    assert!(!candidates);
}

#[test]
fn leftover_processes_are_killed_before_the_workspace_is_removed() {
    let _config = prune_on();
    let (tempdir, database_path) = with_database_path();
    let source = tempdir.path().join("source/mono");
    let (store, workspace_root) = seed_pool(&tempdir, &database_path, &["mono-agent-001"], Some(source.clone()));
    mark_quarantined(&store, "mono-agent-001", NOW - UNHEALTHY_AGE);

    let ws = workspace_root.join("mono-agent-001");
    let canonical = std::fs::canonicalize(&ws).expect("canonical workspace");
    let table = StaticProcessTable::new(vec![fake_process(40, 1, "tool", canonical.to_str())], 900);
    let runner = FakeRunner::new(vec![
        health_probe_killed(&ws),
        forget_registration(&workspace_root, &source, "mono-agent-001"),
        bazel_root_probe(&source),
    ]);
    let report = prune_stuck_workspaces(&runner, &table, &store, Some(&database_path), NOW);
    runner.assert_exhausted();

    assert_eq!(report.pruned, 1);
    assert!(!table.is_alive(40), "the occupant must be killed first");
    assert!(!table.signals().is_empty());
    assert!(!ws.exists());
}

#[test]
fn a_surviving_occupant_blocks_removal() {
    let _config = prune_on();
    let (tempdir, database_path) = with_database_path();
    let (store, workspace_root) = seed_pool(&tempdir, &database_path, &["mono-agent-001"], None);
    mark_quarantined(&store, "mono-agent-001", NOW - UNHEALTHY_AGE);

    let ws = workspace_root.join("mono-agent-001");
    let canonical = std::fs::canonicalize(&ws).expect("canonical workspace");
    let table = StaticProcessTable::new(vec![fake_process(40, 1, "tool", canonical.to_str())], 900);
    table.immortal(40);
    // No jj commands: removal is refused before recovery is attempted.
    let runner = FakeRunner::new(vec![]);
    let report = prune_stuck_workspaces(&runner, &table, &store, Some(&database_path), NOW);
    runner.assert_exhausted();

    assert_eq!(report.pruned, 0);
    assert!(ws.is_dir());
    assert_eq!(store.list_workspaces("mono").expect("list").len(), 1);
}

#[test]
fn rows_the_pass_always_skips_are_not_backlog() {
    let _config = prune_on();
    let (tempdir, database_path) = with_database_path();
    let (store, workspace_root) = seed_pool(&tempdir, &database_path, &["mono-agent-001", "mono-agent-002"], None);
    mark_quarantined(&store, "mono-agent-001", NOW - UNHEALTHY_AGE);
    set_last_release_reason(&database_path, "mono-agent-001", PRESERVED_UNPUSHED_RELEASE_REASON);
    assert!(
        !has_stuck_prune_candidates(&store, NOW),
        "preserved work is the retention path's"
    );

    mark_quarantined(&store, "mono-agent-002", NOW - UNHEALTHY_AGE);
    assert!(has_stuck_prune_candidates(&store, NOW));
    std::fs::remove_dir_all(workspace_root.join("mono-agent-002")).expect("remove dir");
    assert!(
        !has_stuck_prune_candidates(&store, NOW),
        "a missing directory is never pruned"
    );
}

#[test]
fn stuck_prune_without_progress_falls_back_to_the_daily_interval() {
    let _config = prune_on();
    crate::app::periodic_cleanup::SPAWN_REQUESTS.with(|requests| requests.borrow_mut().clear());
    let (tempdir, database_path) = with_database_path();
    let (mut store, _) = seed_pool(&tempdir, &database_path, &["mono-agent-001"], None);
    let now = crate::app::util::current_epoch_s().expect("clock");
    store
        .set_workspace_probe_failed_since("mono", "mono-agent-001", now - PROBE_FAIL_AGE)
        .expect("stamp");
    store
        .set_pool_metadata_i(POOL_GC_LAST_AT_KEY, now - 10 * 60)
        .expect("last gc");
    store
        .set_pool_metadata_i(POOL_GC_STUCK_PRUNE_PROGRESS_KEY, 0)
        .expect("no progress");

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
        None,
        "a prune pass that acted on nothing must not keep pool GC on the 5-minute loop"
    );
}

#[test]
fn clearing_a_quarantine_also_clears_the_probe_failure_clock() {
    let (tempdir, database_path) = with_database_path();
    let (store, _) = seed_pool(&tempdir, &database_path, &["mono-agent-001"], None);
    mark_quarantined(&store, "mono-agent-001", NOW - UNHEALTHY_AGE);
    store
        .set_workspace_probe_failed_since("mono", "mono-agent-001", NOW - PROBE_FAIL_AGE)
        .expect("stamp");

    assert!(
        store
            .clear_workspace_quarantine("mono", "mono-agent-001")
            .expect("clear")
    );
    assert!(store.probe_failed_since_by_workspace().expect("map").is_empty());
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
