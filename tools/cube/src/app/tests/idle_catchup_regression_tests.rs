use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::Parser;

use crate::app::dispatch::run_with_dependencies;
use crate::app::errors::{CubeError, Result};
use crate::app::idle_catchup::{CatchupOptions, run_pass};
use crate::app::lease_scan::{ProbeTimeoutGate, maybe_record_probe_timeout, probe_backoff_secs};
use crate::app::stuck_prune::has_stuck_prune_candidates;
use crate::app::util::current_epoch_s;
use crate::cli::Cli;
use crate::command_runner::{CommandInvocation, CommandRunner};
use crate::metadata::WorkspaceCandidate;
use crate::store::Store;

use super::support::{
    ENV_MUTEX, ExpectedCommand, FakeRunner, audit_events, jj_status_clean, lease_runner_for, no_processes,
    seed_mono_repo, with_database_path,
};

fn seed(root: &Path, database: &Path, ids: &[&str]) -> Store {
    seed_mono_repo(root, database);
    let candidates: Vec<_> = ids
        .iter()
        .map(|id| {
            let path = root.join(id);
            std::fs::create_dir_all(path.join(".jj")).unwrap();
            WorkspaceCandidate {
                workspace_id: (*id).into(),
                workspace_path: path,
            }
        })
        .collect();
    let mut store = Store::open_at(database).unwrap();
    store.sync_workspaces("mono", &candidates).unwrap();
    store
}

#[test]
fn successful_catchup_removes_probe_failure_prune_eligibility() {
    let _env = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let (dir, database) = with_database_path();
    let root = dir.path().join("workspaces");
    let id = "mono-agent-001";
    let store = seed(&root, &database, &[id]);
    let now = current_epoch_s().unwrap();
    store
        .record_workspace_probe_failure("mono", id, now - 7 * 3_600)
        .unwrap();
    store.record_workspace_probe_timeout("mono", id, now).unwrap();
    assert!(has_stuck_prune_candidates(&store, now));
    let runner = FakeRunner::new(vec![ExpectedCommand::ok(
        root.join(id),
        "jj",
        &["status", "--no-pager"],
        jj_status_clean(),
    )]);
    let report = run_pass(
        &runner,
        &no_processes(),
        &store,
        Some(&database),
        &CatchupOptions::builder().stagger(Duration::ZERO).build(),
    )
    .unwrap();
    runner.assert_exhausted();
    assert_eq!(report.caught_up, 1);
    assert!(store.probe_failed_since_by_workspace().unwrap().is_empty());
    assert!(!has_stuck_prune_candidates(&store, now + 7 * 3_600));
}

#[test]
fn preferred_workspace_held_by_catchup_has_a_payload_and_audit_reason() {
    let _env = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let (dir, database) = with_database_path();
    let root = dir.path().join("workspaces");
    let store = seed(&root, &database, &["mono-agent-001", "mono-agent-002"]);
    assert!(
        store
            .begin_catchup_reservation("mono", "mono-agent-001", current_epoch_s().unwrap(), 0)
            .unwrap()
    );
    let runner = lease_runner_for(&root.join("mono-agent-002"), "fresh002");
    let result = run_with_dependencies(
        Cli::parse_from([
            "cube",
            "workspace",
            "lease",
            "mono",
            "--task",
            "resume",
            "--prefer",
            "mono-agent-001",
        ]),
        Some(&database),
        &runner,
    )
    .unwrap();
    runner.assert_exhausted();
    assert_eq!(result.payload["workspace"]["workspace_id"], "mono-agent-002");
    assert_eq!(
        result.payload["preferred_workspace_skipped"]["workspace_id"],
        "mono-agent-001"
    );
    assert_eq!(
        result.payload["preferred_workspace_skipped"]["reason"],
        "catchup_in_progress"
    );
    assert!(
        audit_events(&dir)
            .iter()
            .any(|e| e["event"] == "workspace.preferred_skipped"
                && e["workspace_id"] == "mono-agent-001"
                && e["reason"] == "catchup_in_progress")
    );
}

struct TimeoutDuringPass {
    database: PathBuf,
    first: PathBuf,
    commands: FakeRunner,
}

impl CommandRunner for TimeoutDuringPass {
    fn run(&self, invocation: &CommandInvocation) -> Result<String> {
        if invocation.cwd == self.first {
            let store = Store::open_at(&self.database)?;
            store.record_workspace_probe_backoff("mono", "mono-agent-003", current_epoch_s()?, probe_backoff_secs)?;
            store.record_workspace_probe_timeout("mono", "mono-agent-003", current_epoch_s()?)?;
        }
        self.commands.run(invocation)
    }
}

#[test]
fn new_urgent_timeout_preempts_routine_backlog_during_the_pass() {
    let _env = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let (dir, database) = with_database_path();
    let root = dir.path().join("workspaces");
    let store = seed(
        &root,
        &database,
        &["mono-agent-001", "mono-agent-002", "mono-agent-003"],
    );
    let now = current_epoch_s().unwrap();
    store
        .set_workspace_last_activity("mono", "mono-agent-001", now - 7_200)
        .unwrap();
    store
        .set_workspace_last_activity("mono", "mono-agent-002", now - 3_600)
        .unwrap();
    store
        .set_workspace_last_activity("mono", "mono-agent-003", now)
        .unwrap();
    let runner = TimeoutDuringPass {
        database: database.clone(),
        first: root.join("mono-agent-001"),
        commands: FakeRunner::new(
            ["mono-agent-001", "mono-agent-003", "mono-agent-002"]
                .iter()
                .map(|id| ExpectedCommand::ok(root.join(id), "jj", &["status", "--no-pager"], jj_status_clean()))
                .collect(),
        ),
    };
    let report = run_pass(
        &runner,
        &no_processes(),
        &store,
        Some(&database),
        &CatchupOptions::builder().stagger(Duration::ZERO).build(),
    )
    .unwrap();
    runner.commands.assert_exhausted();
    assert_eq!(report.caught_up, 3);
    assert_eq!(report.cleared_probe_backoff, 1);
}

#[test]
fn urgent_marker_never_changes_the_lease_backoff_schedule() {
    let _env = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let (dir, database) = with_database_path();
    let root = dir.path().join("workspaces");
    let store = seed(&root, &database, &["mono-agent-001"]);
    let id = "mono-agent-001";
    let error = CubeError::CommandTimedOut {
        program: "jj".into(),
        args: vec!["status".into()],
        timeout_secs: 3,
    };
    for (enabled, full_budget) in [(false, true), (true, false), (true, true)] {
        store.clear_workspace_probe_backoff("mono", id).unwrap();
        for attempt in 1..=10 {
            store
                .record_workspace_probe_backoff("mono", id, 100, probe_backoff_secs)
                .unwrap();
            assert_eq!(
                maybe_record_probe_timeout(
                    &store,
                    Some(&database),
                    "mono",
                    id,
                    100,
                    ProbeTimeoutGate {
                        enabled,
                        granted_full_budget: full_budget
                    },
                    &error
                )
                .unwrap(),
                enabled && full_budget
            );
            let row = store.get_workspace_by_path(&root.join(id)).unwrap().unwrap();
            assert_eq!(row.probe_failures, attempt);
            assert_eq!(row.probe_backoff_until_epoch_s, Some(100 + probe_backoff_secs(attempt)));
        }
    }
    store.clear_workspace_probe_backoff("mono", id).unwrap();
    assert!(
        maybe_record_probe_timeout(
            &store,
            Some(&database),
            "mono",
            id,
            200,
            ProbeTimeoutGate {
                enabled: true,
                granted_full_budget: true
            },
            &error
        )
        .unwrap()
    );
    let row = store.get_workspace_by_path(&root.join(id)).unwrap().unwrap();
    assert_eq!(row.probe_failures, 0);
    assert_eq!(
        row.probe_backoff_until_epoch_s, None,
        "urgent catch-up works with lease backoff disabled"
    );
    assert!(store.list_idle_catchup_candidates(Some("mono"), 200, 0).unwrap()[0].is_urgent());
}
