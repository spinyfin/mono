use clap::Parser;

use crate::app::dispatch::run_with_dependencies;
use crate::app::errors::CubeError;
use crate::app::lease_scan::{PROBE_BACKOFF_INITIAL_SECS, free_health_cursor_key};
use crate::config::DEFAULT_PROBE_BACKOFF_INITIAL_SECS;
use crate::app::util::pin_clock;
use crate::cli::Cli;
use crate::metadata::WorkspaceCandidate;
use crate::store::{Store, WorkspaceListFilter};

use super::support::{
    ENV_MUTEX, ExpectedCommand, FakeRunner, audit_events, jj_status_clean, lease_runner_for, seed_mono_repo,
    with_database_path,
};

fn timeout_status(workspace_path: &std::path::Path) -> ExpectedCommand {
    ExpectedCommand {
        cwd: workspace_path.to_path_buf(),
        program: "jj".to_string(),
        args: vec!["status".to_string(), "--no-pager".to_string()],
        result: Err(CubeError::CommandTimedOut {
            program: "jj".to_string(),
            args: vec!["status".to_string(), "--no-pager".to_string()],
            timeout_secs: 3,
        }),
        creates_dir: None,
        duration: std::time::Duration::ZERO,
    }
}

fn reset_commands(workspace_path: &std::path::Path, head: &str) -> Vec<ExpectedCommand> {
    vec![
        ExpectedCommand::ok(workspace_path.to_path_buf(), "jj", &["git", "fetch"], ""),
        ExpectedCommand::ok(
            workspace_path.to_path_buf(),
            "jj",
            &["git", "remote", "list"],
            "origin\tgit@github.com:spinyfin/mono.git\n",
        ),
        ExpectedCommand::ok(
            workspace_path.to_path_buf(),
            "jj",
            &["bookmark", "set", "main", "-r", "main@origin", "--allow-backwards"],
            "",
        ),
        ExpectedCommand::ok(workspace_path.to_path_buf(), "jj", &["new", "main@origin"], ""),
        ExpectedCommand::ok(
            workspace_path.to_path_buf(),
            "jj",
            &["log", "--no-graph", "-r", "@", "-T", "commit_id.short()"],
            head,
        ),
    ]
}

fn auto_create_commands(workspace_root: &std::path::Path, new_id: &str, head: &str) -> Vec<ExpectedCommand> {
    let new_path = workspace_root.join(new_id);
    let staging = workspace_root.join(format!(".incoming-{new_id}"));
    let mut commands = vec![ExpectedCommand::workspace_add_mono(workspace_root, &staging)];
    commands.extend(reset_commands(&new_path, head));
    commands
}

fn seed_free_workspaces(workspace_root: &std::path::Path, database_path: &std::path::Path, ids: &[&str]) {
    let candidates: Vec<WorkspaceCandidate> = ids
        .iter()
        .map(|id| {
            let path = workspace_root.join(id);
            std::fs::create_dir_all(path.join(".jj")).expect("workspace dir");
            WorkspaceCandidate {
                workspace_id: (*id).to_string(),
                workspace_path: path,
            }
        })
        .collect();
    let mut store = Store::open_at(database_path).expect("store");
    store.sync_workspaces("mono", &candidates).expect("sync");
}

struct EnvGuard {
    saved: Vec<(String, Option<std::ffi::OsString>)>,
}

impl EnvGuard {
    fn set(pairs: &[(&str, Option<&str>)]) -> Self {
        let mut saved = Vec::with_capacity(pairs.len());
        for (key, value) in pairs {
            saved.push(((*key).to_string(), std::env::var_os(key)));
            // SAFETY: callers hold `ENV_MUTEX`.
            unsafe {
                match value {
                    Some(v) => std::env::set_var(key, v),
                    None => std::env::remove_var(key),
                }
            }
        }
        Self { saved }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, prev) in self.saved.drain(..).rev() {
            // SAFETY: callers hold `ENV_MUTEX`.
            unsafe {
                match prev {
                    Some(v) => std::env::set_var(&key, v),
                    None => std::env::remove_var(&key),
                }
            }
        }
    }
}

#[test]
fn first_n_timed_out_workspaces_are_backed_off_and_subsequent_leases_reuse_healthy_ones() {
    let _env_lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let (tempdir, database_path) = with_database_path();
    let workspace_root = tempdir.path().join("workspaces");
    seed_mono_repo(&workspace_root, &database_path);
    seed_free_workspaces(
        &workspace_root,
        &database_path,
        &["mono-agent-001", "mono-agent-002", "mono-agent-003", "mono-agent-004"],
    );

    let now = 1_750_000_000;
    let _clock = pin_clock(now);

    // Lease 1: 001 and 002 time out; 003 is healthy and gets reused.
    let mut first_cmds = vec![
        timeout_status(&workspace_root.join("mono-agent-001")),
        timeout_status(&workspace_root.join("mono-agent-002")),
        ExpectedCommand::ok(
            workspace_root.join("mono-agent-003"),
            "jj",
            &["status", "--no-pager"],
            jj_status_clean(),
        ),
    ];
    first_cmds.extend(reset_commands(&workspace_root.join("mono-agent-003"), "ok003"));
    let first_runner = FakeRunner::new(first_cmds);

    let first = run_with_dependencies(
        Cli::parse_from(["cube", "workspace", "lease", "mono", "--task", "first"]),
        Some(&database_path),
        &first_runner,
    )
    .expect("first lease should reuse mono-agent-003");
    first_runner.assert_exhausted();

    assert_eq!(first.payload["workspace"]["workspace_id"], "mono-agent-003");
    assert_eq!(first.payload["health_scan"]["probed"], 3);
    assert_eq!(first.payload["health_scan"]["probe_backed_off"], 0);

    // Both timed-out workspaces must be recorded in the registry with initial backoff.
    let store = Store::open_at(&database_path).expect("store");
    for stuck_id in ["mono-agent-001", "mono-agent-002"] {
        let row = store
            .list_workspaces_filtered(&WorkspaceListFilter {
                repo: Some("mono"),
                workspace_id: Some(stuck_id),
                ..Default::default()
            })
            .unwrap()
            .into_iter()
            .next()
            .unwrap();
        assert_eq!(row.probe_failures, 1, "{stuck_id} probe_failures");
        // Shared skip-until is the later of lease-probe (5m) and
        // idle-catch-up timeout (10m) so neither schedule expires early.
        let first_skip_secs = PROBE_BACKOFF_INITIAL_SECS.max(DEFAULT_PROBE_BACKOFF_INITIAL_SECS as i64);
        assert_eq!(
            row.probe_backoff_until_epoch_s,
            Some(now + first_skip_secs),
            "{stuck_id} backoff deadline"
        );
    }

    // Audit log keeps the probe error events with backoff details.
    let events = audit_events(&tempdir);
    let error_events: Vec<_> = events
        .iter()
        .filter(|e| e["event"] == "workspace.health_check_error")
        .collect();
    assert_eq!(error_events.len(), 2);
    assert_eq!(error_events[0]["probe_failures"], 1);
    assert_eq!(
        error_events[0]["probe_backoff_until_epoch_s"],
        now + PROBE_BACKOFF_INITIAL_SECS
    );

    // Lease 2 (10 seconds later): skips 001 and 002 without probing them,
    // landing straight on 004 in one probe.
    drop(_clock);
    let _clock2 = pin_clock(now + 10);
    let second_runner = lease_runner_for(&workspace_root.join("mono-agent-004"), "ok004");
    let second = run_with_dependencies(
        Cli::parse_from(["cube", "workspace", "lease", "mono", "--task", "second"]),
        Some(&database_path),
        &second_runner,
    )
    .expect("second lease should skip backed-off workspaces and reuse mono-agent-004");
    second_runner.assert_exhausted();

    assert_eq!(second.payload["workspace"]["workspace_id"], "mono-agent-004");
    assert_eq!(second.payload["health_scan"]["probed"], 1);
    assert_eq!(second.payload["health_scan"]["probe_backed_off"], 2);
}

#[test]
fn probe_backoff_escalates_exponentially_and_reports_skip_reason_in_audit_and_list() {
    let _env_lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let (tempdir, database_path) = with_database_path();
    let workspace_root = tempdir.path().join("workspaces");
    seed_mono_repo(&workspace_root, &database_path);
    seed_free_workspaces(&workspace_root, &database_path, &["mono-agent-001"]);

    let t0 = 1_760_000_000;
    {
        let _clock = pin_clock(t0);
        let mut cmds = vec![timeout_status(&workspace_root.join("mono-agent-001"))];
        cmds.extend(auto_create_commands(&workspace_root, "mono-agent-002", "fresh002"));
        let runner = FakeRunner::new(cmds);
        let result = run_with_dependencies(
            Cli::parse_from(["cube", "workspace", "lease", "mono", "--task", "timeout-1"]),
            Some(&database_path),
            &runner,
        )
        .expect("lease 1");
        runner.assert_exhausted();
        assert_eq!(result.payload["workspace"]["workspace_id"], "mono-agent-002");
    }

    // While backed off, lease 2 skips 001 (0 probes) and provisions 003,
    // recording reason="probe_backoff" in workspace.provisioned_no_eligible_free.
    {
        let _clock = pin_clock(t0 + 60);
        let runner = FakeRunner::new(auto_create_commands(&workspace_root, "mono-agent-003", "fresh003"));
        let result = run_with_dependencies(
            Cli::parse_from(["cube", "workspace", "lease", "mono", "--task", "skipped-during-backoff"]),
            Some(&database_path),
            &runner,
        )
        .expect("lease 2");
        runner.assert_exhausted();
        assert_eq!(result.payload["workspace"]["workspace_id"], "mono-agent-003");
        assert_eq!(result.payload["health_scan"]["probed"], 0);
        assert_eq!(result.payload["health_scan"]["probe_backed_off"], 1);

        let events = audit_events(&tempdir);
        let provision = events
            .iter()
            .rev()
            .find(|e| e["event"] == "workspace.provisioned_no_eligible_free")
            .expect("provision event");
        let reasons = provision["free_workspaces"].as_array().expect("free_workspaces");
        assert!(
            reasons
                .iter()
                .any(|entry| entry["workspace_id"] == "mono-agent-001" && entry["reason"] == "probe_backoff"),
            "backed-off skip reason must stay visible in audit log: {reasons:?}"
        );

        // `cube workspace list` also surfaces the backoff.
        let list_runner = FakeRunner::default();
        let listed = run_with_dependencies(
            Cli::parse_from(["cube", "workspace", "list", "--repo", "mono"]),
            Some(&database_path),
            &list_runner,
        )
        .expect("list");
        assert_eq!(listed.payload["retention"]["probe_backed_off"], 1);
        assert_eq!(listed.payload["retention"]["effective_free"], 0);
        assert!(
            listed.message.contains("probe failed (1x)"),
            "list should show backoff detail: {}",
            listed.message
        );
    }

    // Once the longer of the two first-backoff schedules expires (lease-probe
    // 5m vs idle-catch-up timeout 10m), 001 is probed again. A second timeout
    // keeps the later of the two doubled deadlines.
    let first_skip_secs = PROBE_BACKOFF_INITIAL_SECS.max(DEFAULT_PROBE_BACKOFF_INITIAL_SECS as i64);
    let t1 = t0 + first_skip_secs;
    {
        let _clock = pin_clock(t1);
        let mut cmds = vec![timeout_status(&workspace_root.join("mono-agent-001"))];
        cmds.extend(auto_create_commands(&workspace_root, "mono-agent-004", "fresh004"));
        let runner = FakeRunner::new(cmds);
        run_with_dependencies(
            Cli::parse_from(["cube", "workspace", "lease", "mono", "--task", "timeout-2"]),
            Some(&database_path),
            &runner,
        )
        .expect("lease 3");
        runner.assert_exhausted();

        let store = Store::open_at(&database_path).expect("store");
        let row = store
            .list_workspaces_filtered(&WorkspaceListFilter {
                repo: Some("mono"),
                workspace_id: Some("mono-agent-001"),
                ..Default::default()
            })
            .unwrap()
            .into_iter()
            .next()
            .unwrap();
        assert_eq!(row.probe_failures, 2);
        let second_skip_secs =
            (2 * PROBE_BACKOFF_INITIAL_SECS).max(2 * DEFAULT_PROBE_BACKOFF_INITIAL_SECS as i64);
        assert_eq!(row.probe_backoff_until_epoch_s, Some(t1 + second_skip_secs));
    }

    // Once that doubled backoff expires and 001 responds clean, it is reused
    // and backoff state is cleared.
    let t2 = t1 + (2 * PROBE_BACKOFF_INITIAL_SECS).max(2 * DEFAULT_PROBE_BACKOFF_INITIAL_SECS as i64);
    {
        let _clock = pin_clock(t2);
        let runner = lease_runner_for(&workspace_root.join("mono-agent-001"), "recovered001");
        let result = run_with_dependencies(
            Cli::parse_from(["cube", "workspace", "lease", "mono", "--task", "recovered"]),
            Some(&database_path),
            &runner,
        )
        .expect("lease 4");
        runner.assert_exhausted();
        assert_eq!(result.payload["workspace"]["workspace_id"], "mono-agent-001");
        assert_eq!(result.payload["workspace"]["probe_failures"], 0);
        assert!(result.payload["workspace"]["probe_backoff_until_epoch_s"].is_null());
    }
}

#[test]
fn reconcile_clears_probe_backoff_when_workspace_becomes_healthy() {
    let _env_lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let (tempdir, database_path) = with_database_path();
    let workspace_root = tempdir.path().join("workspaces");
    seed_mono_repo(&workspace_root, &database_path);
    seed_free_workspaces(&workspace_root, &database_path, &["mono-agent-001"]);

    let now = 1_760_100_000;
    let _clock = pin_clock(now);
    {
        let store = Store::open_at(&database_path).expect("store");
        store
            .set_workspace_probe_backoff("mono", "mono-agent-001", 3, Some(now + 1_200))
            .expect("seed backoff");
    }

    let reconcile_runner = FakeRunner::new(vec![ExpectedCommand::ok(
        workspace_root.join("mono-agent-001"),
        "jj",
        &["status", "--no-pager"],
        jj_status_clean(),
    )]);
    let reconciled = run_with_dependencies(
        Cli::parse_from(["cube", "workspace", "reconcile", "--repo", "mono"]),
        Some(&database_path),
        &reconcile_runner,
    )
    .expect("reconcile");
    reconcile_runner.assert_exhausted();

    assert_eq!(reconciled.payload["promoted_to_clean"].as_array().unwrap().len(), 1);
    assert_eq!(
        reconciled.payload["promoted_to_clean"][0]["prior_health"],
        "probe_backoff"
    );

    // Lease immediately reuses mono-agent-001 without waiting for the old backoff.
    let lease_runner = lease_runner_for(&workspace_root.join("mono-agent-001"), "after-reconcile");
    let leased = run_with_dependencies(
        Cli::parse_from(["cube", "workspace", "lease", "mono", "--task", "post-reconcile"]),
        Some(&database_path),
        &lease_runner,
    )
    .expect("lease");
    lease_runner.assert_exhausted();
    assert_eq!(leased.payload["workspace"]["workspace_id"], "mono-agent-001");
}

#[test]
fn lease_prefers_most_recently_released_healthy_workspace_first() {
    let _env_lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let (tempdir, database_path) = with_database_path();
    let workspace_root = tempdir.path().join("workspaces");
    seed_mono_repo(&workspace_root, &database_path);
    seed_free_workspaces(
        &workspace_root,
        &database_path,
        &["mono-agent-001", "mono-agent-002", "mono-agent-003"],
    );

    {
        let store = Store::open_at(&database_path).expect("store");
        store
            .set_workspace_last_activity("mono", "mono-agent-001", 100)
            .unwrap();
        // mono-agent-002 left at None (never leased).
        store
            .set_workspace_last_activity("mono", "mono-agent-003", 500)
            .unwrap();
    }

    // 003 (activity 500) comes first, ahead of 001 (100) and 002 (None).
    let runner1 = lease_runner_for(&workspace_root.join("mono-agent-003"), "mru003");
    let res1 = run_with_dependencies(
        Cli::parse_from(["cube", "workspace", "lease", "mono", "--task", "mru-1"]),
        Some(&database_path),
        &runner1,
    )
    .expect("lease 1");
    runner1.assert_exhausted();
    assert_eq!(res1.payload["workspace"]["workspace_id"], "mono-agent-003");

    // Next lease prefers 001 (100) ahead of 002 (None).
    let runner2 = lease_runner_for(&workspace_root.join("mono-agent-001"), "mru001");
    let res2 = run_with_dependencies(
        Cli::parse_from(["cube", "workspace", "lease", "mono", "--task", "mru-2"]),
        Some(&database_path),
        &runner2,
    )
    .expect("lease 2");
    runner2.assert_exhausted();
    assert_eq!(res2.payload["workspace"]["workspace_id"], "mono-agent-001");
}

#[test]
fn persisted_rotation_cursor_breaks_ties_across_equal_activity_workspaces() {
    let _env_lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let (tempdir, database_path) = with_database_path();
    let workspace_root = tempdir.path().join("workspaces");
    seed_mono_repo(&workspace_root, &database_path);
    seed_free_workspaces(
        &workspace_root,
        &database_path,
        &["mono-agent-001", "mono-agent-002", "mono-agent-003"],
    );

    let tie_ts = 1_760_200_000;
    let _clock = pin_clock(tie_ts);
    {
        let store = Store::open_at(&database_path).expect("store");
        for id in ["mono-agent-001", "mono-agent-002", "mono-agent-003"] {
            store.set_workspace_last_activity("mono", id, tie_ts).unwrap();
        }
    }

    let mut picked = Vec::new();
    for (idx, expected_id) in ["mono-agent-001", "mono-agent-002", "mono-agent-003"]
        .into_iter()
        .enumerate()
    {
        let runner = lease_runner_for(&workspace_root.join(expected_id), &format!("tie{idx}"));
        let res = run_with_dependencies(
            Cli::parse_from(["cube", "workspace", "lease", "mono", "--task", &format!("tie-{idx}")]),
            Some(&database_path),
            &runner,
        )
        .expect("lease");
        runner.assert_exhausted();
        let ws_id = res.payload["workspace"]["workspace_id"].as_str().unwrap().to_string();
        let lease_id = res.payload["workspace"]["lease_id"].as_str().unwrap().to_string();
        assert_eq!(ws_id, expected_id);
        picked.push(ws_id.clone());

        // Release and re-pin activity to tie_ts (same-second tie) so all three
        // remain in the same tie group for the next lease.
        let store = Store::open_at(&database_path).expect("store");
        store.force_release_lease(&lease_id, Some("done")).expect("release");
        store.set_workspace_last_activity("mono", &ws_id, tie_ts).unwrap();
        assert_eq!(
            store.get_pool_metadata_i(&free_health_cursor_key("mono")).unwrap(),
            Some((idx + 1) as i64)
        );
    }

    assert_eq!(picked, vec!["mono-agent-001", "mono-agent-002", "mono-agent-003"]);
}

#[test]
fn off_switches_restore_legacy_fixed_order_and_unbacked_off_probing() {
    let _env_lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let _env = EnvGuard::set(&[
        ("CUBE_POOL_LEASE_PROBE_BACKOFF", Some("0")),
        ("CUBE_POOL_LEASE_MRU_ORDERING", Some("0")),
    ]);

    let (tempdir, database_path) = with_database_path();
    let workspace_root = tempdir.path().join("workspaces");
    seed_mono_repo(&workspace_root, &database_path);
    seed_free_workspaces(&workspace_root, &database_path, &["mono-agent-001", "mono-agent-002"]);

    let now = 1_760_300_000;
    let _clock = pin_clock(now);
    {
        let store = Store::open_at(&database_path).expect("store");
        // 002 is much newer than 001, AND 001 has a pre-existing backoff in DB.
        store
            .set_workspace_last_activity("mono", "mono-agent-001", 100)
            .unwrap();
        store
            .set_workspace_last_activity("mono", "mono-agent-002", 900)
            .unwrap();
        store
            .set_workspace_probe_backoff("mono", "mono-agent-001", 2, Some(now + 600))
            .unwrap();
    }

    // With both switches off:
    // - 001 is STILL probed first (fixed workspace_id order, ignoring MRU and ignoring DB backoff)
    // - when 001 times out, its probe_failures count is NOT incremented
    // - 002 is then probed and claimed
    let mut cmds = vec![
        timeout_status(&workspace_root.join("mono-agent-001")),
        ExpectedCommand::ok(
            workspace_root.join("mono-agent-002"),
            "jj",
            &["status", "--no-pager"],
            jj_status_clean(),
        ),
    ];
    cmds.extend(reset_commands(&workspace_root.join("mono-agent-002"), "legacy002"));
    let runner = FakeRunner::new(cmds);

    let result = run_with_dependencies(
        Cli::parse_from(["cube", "workspace", "lease", "mono", "--task", "off-switch"]),
        Some(&database_path),
        &runner,
    )
    .expect("lease");
    runner.assert_exhausted();

    assert_eq!(result.payload["workspace"]["workspace_id"], "mono-agent-002");
    assert_eq!(result.payload["health_scan"]["probed"], 2);
    assert_eq!(result.payload["health_scan"]["probe_backed_off"], 0);

    let store = Store::open_at(&database_path).expect("store");
    let row001 = store
        .list_workspaces_filtered(&WorkspaceListFilter {
            repo: Some("mono"),
            workspace_id: Some("mono-agent-001"),
            ..Default::default()
        })
        .unwrap()
        .into_iter()
        .next()
        .unwrap();
    assert_eq!(
        row001.probe_failures, 2,
        "backoff off switch must not record new probe failures"
    );
    assert_eq!(
        store.get_pool_metadata_i(&free_health_cursor_key("mono")).unwrap(),
        None,
        "mru off switch must not advance free_health_cursor"
    );
}

#[test]
fn stale_recovery_failure_records_probe_backoff_for_next_lease() {
    let _env_lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let (tempdir, database_path) = with_database_path();
    let workspace_root = tempdir.path().join("workspaces");
    seed_mono_repo(&workspace_root, &database_path);
    seed_free_workspaces(
        &workspace_root,
        &database_path,
        &["mono-agent-001", "mono-agent-002", "mono-agent-003"],
    );

    let now = 1_760_400_000;
    let _clock = pin_clock(now);

    let ws1 = workspace_root.join("mono-agent-001");
    let mut cmds = vec![
        ExpectedCommand::stale(ws1.clone(), "jj", &["status", "--no-pager"]),
        ExpectedCommand {
            cwd: ws1,
            program: "jj".to_string(),
            args: vec!["workspace".to_string(), "update-stale".to_string()],
            result: Err(CubeError::CommandFailed {
                program: "jj".to_string(),
                args: vec!["workspace".to_string(), "update-stale".to_string()],
                status: Some(1),
                stderr: "Error: workspace operation failed".to_string(),
            }),
            creates_dir: None,
            duration: std::time::Duration::ZERO,
        },
        ExpectedCommand::ok(
            workspace_root.join("mono-agent-002"),
            "jj",
            &["status", "--no-pager"],
            jj_status_clean(),
        ),
    ];
    cmds.extend(reset_commands(&workspace_root.join("mono-agent-002"), "ok002"));
    let runner1 = FakeRunner::new(cmds);
    let res1 = run_with_dependencies(
        Cli::parse_from(["cube", "workspace", "lease", "mono", "--task", "stale-1"]),
        Some(&database_path),
        &runner1,
    )
    .expect("lease 1");
    runner1.assert_exhausted();
    assert_eq!(res1.payload["workspace"]["workspace_id"], "mono-agent-002");

    // Next lease skips 001 (backed off after stale_recovery_failed) and picks 003.
    let runner2 = lease_runner_for(&workspace_root.join("mono-agent-003"), "ok003");
    let res2 = run_with_dependencies(
        Cli::parse_from(["cube", "workspace", "lease", "mono", "--task", "stale-2"]),
        Some(&database_path),
        &runner2,
    )
    .expect("lease 2");
    runner2.assert_exhausted();
    assert_eq!(res2.payload["workspace"]["workspace_id"], "mono-agent-003");
    assert_eq!(res2.payload["health_scan"]["probe_backed_off"], 1);
    assert_eq!(res2.payload["health_scan"]["probed"], 1);
}

#[test]
fn config_file_off_switches_restore_legacy_behaviour() {
    let _env_lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let cfg_dir = tempfile::tempdir().expect("cfg dir");
    std::fs::write(
        cfg_dir.path().join("cube.toml"),
        "[pool]\nlease-probe-backoff = false\nlease-mru-ordering = false\n",
    )
    .expect("write cube.toml");
    let cfg_dir_str = cfg_dir.path().display().to_string();
    let _env = EnvGuard::set(&[
        ("CUBE_CONFIG_DIR", Some(&cfg_dir_str)),
        ("CUBE_POOL_LEASE_PROBE_BACKOFF", None),
        ("CUBE_POOL_LEASE_MRU_ORDERING", None),
    ]);

    let (tempdir, database_path) = with_database_path();
    let workspace_root = tempdir.path().join("workspaces");
    seed_mono_repo(&workspace_root, &database_path);
    seed_free_workspaces(&workspace_root, &database_path, &["mono-agent-001", "mono-agent-002"]);

    {
        let store = Store::open_at(&database_path).expect("store");
        store
            .set_workspace_last_activity("mono", "mono-agent-001", 100)
            .unwrap();
        store
            .set_workspace_last_activity("mono", "mono-agent-002", 900)
            .unwrap();
    }

    // Legacy fixed order picks 001 despite 002 having more recent activity.
    let runner = lease_runner_for(&workspace_root.join("mono-agent-001"), "cfg001");
    let res = run_with_dependencies(
        Cli::parse_from(["cube", "workspace", "lease", "mono", "--task", "cfg-off"]),
        Some(&database_path),
        &runner,
    )
    .expect("lease");
    runner.assert_exhausted();
    assert_eq!(res.payload["workspace"]["workspace_id"], "mono-agent-001");
}

#[test]
fn stale_recovery_deadline_exceeded_does_not_record_probe_backoff() {
    let _env_lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let (_tempdir, database_path) = with_database_path();
    let workspace_root = _tempdir.path().join("workspaces");
    seed_mono_repo(&workspace_root, &database_path);
    seed_free_workspaces(&workspace_root, &database_path, &["mono-agent-001"]);

    let ws1 = workspace_root.join("mono-agent-001");
    let mut cmds = vec![
        ExpectedCommand::stale(ws1.clone(), "jj", &["status", "--no-pager"]),
        ExpectedCommand {
            cwd: ws1,
            program: "jj".to_string(),
            args: vec!["workspace".to_string(), "update-stale".to_string()],
            result: Err(CubeError::DeadlineExceeded {
                program: "jj".to_string(),
                args: vec!["workspace".to_string(), "update-stale".to_string()],
            }),
            creates_dir: None,
            duration: std::time::Duration::ZERO,
        },
    ];
    cmds.extend(auto_create_commands(&workspace_root, "mono-agent-002", "fresh002"));
    let runner = FakeRunner::new(cmds);
    let result = run_with_dependencies(
        Cli::parse_from(["cube", "workspace", "lease", "mono", "--task", "stale-deadline"]),
        Some(&database_path),
        &runner,
    )
    .expect("lease");
    runner.assert_exhausted();
    assert_eq!(result.payload["workspace"]["workspace_id"], "mono-agent-002");

    let row = Store::open_at(&database_path)
        .expect("store")
        .list_workspaces_filtered(&WorkspaceListFilter {
            repo: Some("mono"),
            workspace_id: Some("mono-agent-001"),
            ..Default::default()
        })
        .unwrap()
        .into_iter()
        .next()
        .unwrap();
    assert_eq!(row.probe_failures, 0, "DeadlineExceeded must not record probe backoff");
    assert!(row.probe_backoff_until_epoch_s.is_none());
}

#[test]
fn stale_recovery_followup_deadline_exceeded_does_not_record_probe_backoff() {
    let _env_lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let (_tempdir, database_path) = with_database_path();
    let workspace_root = _tempdir.path().join("workspaces");
    seed_mono_repo(&workspace_root, &database_path);
    seed_free_workspaces(&workspace_root, &database_path, &["mono-agent-001"]);

    let ws1 = workspace_root.join("mono-agent-001");
    let mut cmds = vec![
        ExpectedCommand::stale(ws1.clone(), "jj", &["status", "--no-pager"]),
        ExpectedCommand::ok(ws1.clone(), "jj", &["workspace", "update-stale"], ""),
        ExpectedCommand {
            cwd: ws1,
            program: "jj".to_string(),
            args: vec!["status".to_string(), "--no-pager".to_string()],
            result: Err(CubeError::DeadlineExceeded {
                program: "jj".to_string(),
                args: vec!["status".to_string(), "--no-pager".to_string()],
            }),
            creates_dir: None,
            duration: std::time::Duration::ZERO,
        },
    ];
    cmds.extend(auto_create_commands(&workspace_root, "mono-agent-002", "fresh002"));
    let runner = FakeRunner::new(cmds);
    let result = run_with_dependencies(
        Cli::parse_from([
            "cube",
            "workspace",
            "lease",
            "mono",
            "--task",
            "stale-followup-deadline",
        ]),
        Some(&database_path),
        &runner,
    )
    .expect("lease");
    runner.assert_exhausted();
    assert_eq!(result.payload["workspace"]["workspace_id"], "mono-agent-002");

    let row = Store::open_at(&database_path)
        .expect("store")
        .list_workspaces_filtered(&WorkspaceListFilter {
            repo: Some("mono"),
            workspace_id: Some("mono-agent-001"),
            ..Default::default()
        })
        .unwrap()
        .into_iter()
        .next()
        .unwrap();
    assert_eq!(
        row.probe_failures, 0,
        "DeadlineExceeded after update-stale must not record probe backoff"
    );
    assert!(row.probe_backoff_until_epoch_s.is_none());
}
