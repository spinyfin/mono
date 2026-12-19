//! A registered repo whose shared source store does not exist: upkeep skips
//! it, it is reported once as "repo source missing" rather than as a failed
//! upkeep run, and `cube repo remove` deregisters it once its leases are
//! stale.

use std::path::{Path, PathBuf};

use clap::Parser;

use super::support::{FakeRunner, audit_events, no_processes, seed_mono_repo, with_database_path};
use crate::app::dispatch::run_with_dependencies;
use crate::app::errors::CubeError;
use crate::app::store_gc::{store_gc_failures_key, store_gc_last_at_key, store_gc_outcome_key};
use crate::cli::Cli;
use crate::metadata::{RepoRecord, WorkspaceCandidate, WorkspaceState};
use crate::store::Store;

const GHOST: &str = "ghost";

/// Register `ghost` with a source store path that was never created, plus one
/// workspace row, as a run against the wrong cube database would leave it.
fn seed_ghost_repo(root: &Path, database_path: &Path) -> PathBuf {
    let workspace_root = root.join("workspaces");
    let source = root.join("repos").join(GHOST);
    let mut store = Store::open_at(database_path).expect("store");
    store
        .upsert_repo(&RepoRecord {
            repo: GHOST.to_owned(),
            origin: "git@example.com:ghost.git".to_owned(),
            main_branch: "main".to_owned(),
            workspace_root: workspace_root.clone(),
            workspace_prefix: "ghost-agent-".to_owned(),
            source: Some(source.clone()),
            clone_command: None,
        })
        .expect("seed ghost repo");
    store
        .sync_workspaces(
            GHOST,
            &[WorkspaceCandidate {
                workspace_id: "ghost-agent-001".to_owned(),
                workspace_path: workspace_root.join("ghost-agent-001"),
            }],
        )
        .expect("seed ghost workspace");
    assert!(!source.exists(), "the ghost's store must not exist");
    source
}

fn lease_ghost_workspace(database_path: &Path, lease_id: &str, expires_at: i64) {
    Store::open_at(database_path)
        .unwrap()
        .claim_workspace(
            GHOST,
            "someone@localhost:1",
            "a task",
            lease_id,
            100,
            Some(expires_at),
            None,
        )
        .unwrap()
        .expect("the ghost workspace was free");
}

fn now() -> i64 {
    crate::app::util::current_epoch_s().unwrap()
}

fn run(args: &[&str], database_path: &Path) -> crate::app::errors::Result<crate::app::errors::RunResult> {
    run_with_dependencies(Cli::parse_from(args), Some(database_path), &FakeRunner::default())
}

#[test]
fn repo_gc_on_a_missing_store_says_so_and_does_not_count_as_an_upkeep_failure() {
    let (tempdir, database_path) = with_database_path();
    let source = seed_ghost_repo(tempdir.path(), &database_path);
    {
        let store = Store::open_at(&database_path).unwrap();
        store.set_pool_metadata_i(&store_gc_failures_key(GHOST), 3).unwrap();
        store.set_pool_metadata_i(&store_gc_outcome_key(GHOST), 2).unwrap();
    }

    let err = run(&["cube", "repo", "gc", GHOST], &database_path).expect_err("nothing to maintain");

    let CubeError::InvalidArgument(message) = &err else {
        panic!("expected an invalid-argument error, got {err:?}");
    };
    assert!(message.contains("repo source missing"), "{message}");
    assert!(message.contains(&source.display().to_string()), "{message}");
    assert!(message.contains("cube repo remove ghost"), "{message}");
    assert!(
        message.contains("cube repo ensure --origin git@example.com:ghost.git"),
        "{message}"
    );
    let store = Store::open_at(&database_path).unwrap();
    assert_eq!(
        store.get_pool_metadata_i(&store_gc_failures_key(GHOST)).unwrap(),
        Some(3),
        "a missing store must not extend the upkeep failure streak"
    );
    let events = audit_events(&tempdir);
    assert!(
        events
            .iter()
            .any(|e| e["event"] == "repo.store_gc" && e["outcome"] == "source_missing"),
        "{events:?}"
    );
}

#[test]
fn workspace_list_reports_a_missing_store_once_and_not_as_an_upkeep_failure() {
    let (tempdir, database_path) = with_database_path();
    seed_ghost_repo(tempdir.path(), &database_path);
    seed_mono_repo(&tempdir.path().join("workspaces"), &database_path);
    {
        let store = Store::open_at(&database_path).unwrap();
        for repo in [GHOST, "mono"] {
            store.set_pool_metadata_i(&store_gc_failures_key(repo), 39).unwrap();
            store.set_pool_metadata_i(&store_gc_outcome_key(repo), 2).unwrap();
        }
    }

    let result = run(&["cube", "workspace", "list"], &database_path).expect("list");

    let missing = result.payload["repo_source_missing"].as_array().expect("array");
    assert_eq!(missing.len(), 1, "{missing:?}");
    assert_eq!(missing[0]["repo"], GHOST);
    let upkeep: Vec<_> = result.payload["store_gc_attention"]
        .as_array()
        .expect("array")
        .iter()
        .map(|a| a["repo"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(upkeep, ["mono"], "a real upkeep failure is still reported");
    assert_eq!(result.message.matches("Repo source missing: `ghost`").count(), 1);
    assert!(!result.message.contains("Store upkeep: ghost"), "{}", result.message);
    assert!(
        result
            .message
            .contains("cube repo ensure --origin git@example.com:ghost.git")
    );
    assert!(result.message.contains("cube repo remove ghost"));
    assert!(result.message.contains("Store upkeep: mono"), "{}", result.message);
}

#[test]
fn the_periodic_pass_starts_no_upkeep_for_a_missing_store() {
    let (tempdir, database_path) = with_database_path();
    seed_ghost_repo(tempdir.path(), &database_path);
    seed_mono_repo(&tempdir.path().join("workspaces"), &database_path);
    let now = now();
    let mut store = Store::open_at(&database_path).unwrap();
    store
        .set_pool_metadata_i(crate::app::gc::POOL_GC_LAST_AT_KEY, now - 25 * 60 * 60)
        .unwrap();
    store
        .set_pool_metadata_i(crate::app::gc::POOL_GC_STARTED_AT_KEY, 0)
        .unwrap();

    let runner = FakeRunner::failing_every_command();
    crate::app::gc::maybe_trigger_pool_gc_with_spawner(
        &runner,
        &no_processes(),
        &mut store,
        Some(&database_path),
        now,
        &|_| Ok(()),
    )
    .unwrap();

    let started: Vec<_> = runner.detached_spawns().into_iter().map(|s| s.args).collect();
    assert_eq!(
        started,
        [["repo", "gc", "mono"]],
        "only the repo with a store is maintained"
    );
}

#[test]
fn a_stale_stamp_on_a_missing_store_does_not_defeat_the_recent_pool_gc_skip() {
    let (tempdir, database_path) = with_database_path();
    seed_ghost_repo(tempdir.path(), &database_path);
    let now = now();
    let mut store = Store::open_at(&database_path).unwrap();
    store
        .set_pool_metadata_i(&store_gc_last_at_key(GHOST), now - 25 * 60 * 60)
        .unwrap();
    store
        .set_pool_metadata_i(crate::app::gc::POOL_GC_LAST_AT_KEY, now - 60 * 60)
        .unwrap();
    store
        .set_pool_metadata_i(crate::app::gc::POOL_GC_STARTED_AT_KEY, 0)
        .unwrap();

    let runner = FakeRunner::failing_every_command();
    crate::app::gc::maybe_trigger_pool_gc_with_spawner(
        &runner,
        &no_processes(),
        &mut store,
        Some(&database_path),
        now,
        &|_| Ok(()),
    )
    .unwrap();

    assert!(
        runner.detached_spawns().is_empty(),
        "a missing store has nothing to spawn: {:?}",
        runner.detached_spawns()
    );
    assert_eq!(
        store.get_pool_metadata_i(crate::app::gc::POOL_GC_LAST_AT_KEY).unwrap(),
        Some(now - 60 * 60),
        "a stale stamp the spawn loop never advances must not re-run the full pass"
    );
    assert_eq!(
        store
            .get_pool_metadata_i(crate::app::gc::POOL_GC_STARTED_AT_KEY)
            .unwrap(),
        Some(0)
    );
}

#[test]
fn repo_remove_deregisters_a_missing_store_and_clears_its_expired_lease() {
    let (tempdir, database_path) = with_database_path();
    seed_ghost_repo(tempdir.path(), &database_path);
    lease_ghost_workspace(&database_path, "stale-lease", now() - 60);

    let result = run(&["cube", "repo", "remove", GHOST], &database_path).expect("remove without --force");

    assert_eq!(result.payload["removed"], true);
    assert_eq!(result.payload["forced"], false);
    assert_eq!(result.payload["source_missing"], true);
    assert_eq!(result.payload["expired_leases"], serde_json::json!(["stale-lease"]));
    let store = Store::open_at(&database_path).unwrap();
    assert!(store.get_repo(GHOST).unwrap().is_none());
    assert!(store.list_workspaces(GHOST).unwrap().is_empty());
    assert!(
        store
            .get_pool_metadata_i(&store_gc_failures_key(GHOST))
            .unwrap()
            .is_none()
    );
    let events = audit_events(&tempdir);
    assert!(
        events
            .iter()
            .any(|e| e["event"] == "lease.expired" && e["lease_id"] == "stale-lease"),
        "{events:?}"
    );
}

#[test]
fn repo_remove_still_refuses_a_live_lease_on_a_missing_store() {
    let (tempdir, database_path) = with_database_path();
    seed_ghost_repo(tempdir.path(), &database_path);
    lease_ghost_workspace(&database_path, "live-lease", now() + 60 * 60);

    let err = run(&["cube", "repo", "remove", GHOST], &database_path).expect_err("a live lease blocks removal");

    assert!(
        matches!(&err, CubeError::InvalidArgument(m) if m.contains("ghost-agent-001")),
        "{err:?}"
    );
    let store = Store::open_at(&database_path).unwrap();
    assert!(store.get_repo(GHOST).unwrap().is_some());
    let workspaces = store.list_workspaces(GHOST).unwrap();
    assert_eq!(workspaces[0].state, WorkspaceState::Leased);
}

#[test]
fn repo_remove_keeps_expired_leases_live_when_the_store_exists() {
    let (tempdir, database_path) = with_database_path();
    let source = seed_ghost_repo(tempdir.path(), &database_path);
    std::fs::create_dir_all(source.join(".jj/repo")).unwrap();
    lease_ghost_workspace(&database_path, "expired-lease", now() - 60);

    let err = run(&["cube", "repo", "remove", GHOST], &database_path).expect_err("needs --force");

    assert!(matches!(&err, CubeError::InvalidArgument(_)), "{err:?}");
    let store = Store::open_at(&database_path).unwrap();
    assert_eq!(store.list_workspaces(GHOST).unwrap()[0].state, WorkspaceState::Leased);
}

#[test]
fn empty_source_directory_is_reported_and_expired_leases_can_be_removed() {
    let (tempdir, database_path) = with_database_path();
    let source = seed_ghost_repo(tempdir.path(), &database_path);
    std::fs::create_dir_all(&source).unwrap();
    std::fs::create_dir_all(tempdir.path().join("workspaces/ghost-agent-001")).unwrap();
    lease_ghost_workspace(&database_path, "stale-lease", now() - 60);

    let err = run(&["cube", "repo", "gc", GHOST], &database_path).unwrap_err();
    assert!(matches!(err, CubeError::InvalidArgument(ref m) if m.contains("repo source missing")));
    let listed = run(&["cube", "workspace", "list"], &database_path).unwrap();
    assert_eq!(listed.payload["repo_source_missing"][0]["repo"], GHOST);
    let removed = run(&["cube", "repo", "remove", GHOST], &database_path).unwrap();
    assert_eq!(removed.payload["expired_leases"], serde_json::json!(["stale-lease"]));
    assert!(
        Store::open_at(&database_path)
            .unwrap()
            .get_repo(GHOST)
            .unwrap()
            .is_none()
    );
}

#[test]
fn present_but_damaged_jj_directory_remains_an_upkeep_failure() {
    let (tempdir, database_path) = with_database_path();
    let source = seed_ghost_repo(tempdir.path(), &database_path);
    std::fs::create_dir_all(source.join(".jj")).unwrap();
    let store = Store::open_at(&database_path).unwrap();
    store.set_pool_metadata_i(&store_gc_failures_key(GHOST), 3).unwrap();
    store.set_pool_metadata_i(&store_gc_outcome_key(GHOST), 2).unwrap();
    std::fs::create_dir_all(tempdir.path().join("workspaces/ghost-agent-001")).unwrap();
    lease_ghost_workspace(&database_path, "stale-lease", now() - 60);

    let listed = run(&["cube", "workspace", "list"], &database_path).unwrap();
    assert!(listed.payload["repo_source_missing"].as_array().unwrap().is_empty());
    assert!(listed.message.contains("Store upkeep: ghost"));
    assert!(run(&["cube", "repo", "remove", GHOST], &database_path).is_err());
    assert_eq!(store.list_workspaces(GHOST).unwrap()[0].state, WorkspaceState::Leased);
}
