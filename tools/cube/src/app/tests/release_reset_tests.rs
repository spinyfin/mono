//! Tests for structured release reset failure diagnostics (`lease.released`
//! `reset_failure`), root-cause fixes for release reset failures, and runtime
//! off switches.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use boss_engine_test_git::jj::JjRepo;
use clap::Parser;

use super::support::{
    ExpectedCommand, FakeRunner, head_status_command, head_status_output, lease_runner_for,
    release_guard_reusable_command, seed_mono_repo, unpushed_probe_command, with_database_path,
};
use crate::app::dispatch::run_with_dependencies;
use crate::app::errors::{CubeError, Result};
use crate::app::git_transport_lock::{acquire_for_cwd, acquire_if_needed, run_locked};
use crate::app::jj::{run_jj_network, run_jj_push};
use crate::app::reset::{ResetFailureReason, ResetStep, reset_workspace_on_release};
use crate::cli::Cli;
use crate::command_runner::{CommandInvocation, CommandRunner, RealCommandRunner};
use crate::config::ScopedTestConfigEnv;
use crate::metadata::{WorkspaceHealth, WorkspaceState};
use crate::store::{Store, WorkspaceListFilter};

fn lease_workspace_for_release(workspace_path: &Path, database_path: &Path) -> String {
    let runner = lease_runner_for(workspace_path, "abc1234");
    let result = run_with_dependencies(
        Cli::parse_from(["cube", "workspace", "lease", "mono", "--task", "reset-audit-test"]),
        Some(database_path),
        &runner,
    )
    .expect("lease");
    runner.assert_exhausted();
    result.payload["workspace"]["lease_id"]
        .as_str()
        .expect("lease id")
        .to_string()
}

fn read_audit_events(tempdir_root: &Path) -> Vec<serde_json::Value> {
    let audit_dir = tempdir_root.join("audit");
    let mut files: Vec<PathBuf> = std::fs::read_dir(&audit_dir)
        .expect("audit dir")
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .collect();
    files.sort();
    files
        .into_iter()
        .flat_map(|file| {
            std::fs::read_to_string(file)
                .expect("read audit log")
                .lines()
                .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("valid audit json"))
                .collect::<Vec<_>>()
        })
        .collect()
}

fn latest_release_event(tempdir_root: &Path) -> serde_json::Value {
    read_audit_events(tempdir_root)
        .into_iter()
        .rev()
        .find(|e| e["event"] == "lease.released")
        .expect("expected a lease.released audit event")
}

fn workspace_row(database_path: &Path, workspace_id: &str) -> crate::metadata::WorkspaceRecord {
    Store::open_at(database_path)
        .expect("store")
        .list_workspaces_filtered(&WorkspaceListFilter {
            repo: Some("mono"),
            workspace_id: Some(workspace_id),
            ..Default::default()
        })
        .expect("list")
        .into_iter()
        .next()
        .expect("workspace record")
}

#[test]
fn injected_fetch_exit_failure_records_structured_reason_in_release_event() {
    let (tempdir, database_path) = with_database_path();
    let workspace_root = tempdir.path().join("workspaces");
    let workspace_path = workspace_root.join("mono-agent-001");
    std::fs::create_dir_all(workspace_path.join(".jj")).expect("workspace dir");
    seed_mono_repo(&workspace_root, &database_path);
    let lease_id = lease_workspace_for_release(&workspace_path, &database_path);

    let stderr = "Error: Git process failed:\nfatal: remote error: access denied to spinyfin/mono";
    let release_runner = FakeRunner::new(vec![ExpectedCommand {
        cwd: workspace_path.clone(),
        program: "jj".to_string(),
        args: vec!["git".to_string(), "fetch".to_string()],
        result: Err(CubeError::CommandFailed {
            program: "jj".to_string(),
            args: vec!["git".to_string(), "fetch".to_string()],
            status: Some(128),
            stderr: stderr.to_string(),
        }),
        creates_dir: None,
        duration: Duration::ZERO,
    }]);

    let result = run_with_dependencies(
        Cli::parse_from(["cube", "workspace", "release", "--lease", &lease_id]),
        Some(&database_path),
        &release_runner,
    )
    .expect("release degrades cleanly");
    release_runner.assert_exhausted();

    assert_eq!(result.payload["reset_failed"], true);
    assert_eq!(result.payload["reset_failure"]["step"], "fetch");
    assert_eq!(result.payload["reset_failure"]["command"], "jj git fetch");
    assert_eq!(result.payload["reset_failure"]["outcome"], "exit");
    assert_eq!(result.payload["reset_failure"]["exit_code"], 128);
    assert_eq!(result.payload["reset_failure"]["timed_out"], false);
    assert_eq!(result.payload["reset_failure"]["stderr_excerpt"], stderr);
    assert!(
        result.message.contains("reset failed at fetch") && result.message.contains("marked dirty"),
        "unexpected message: {}",
        result.message
    );

    let released = latest_release_event(tempdir.path());
    assert_eq!(released["reset_failed"], true);
    assert_eq!(released["reason"], "reset_failed:fetch");
    assert_eq!(released["reset_failure"]["step"], "fetch");
    assert_eq!(released["reset_failure"]["command"], "jj git fetch");
    assert_eq!(released["reset_failure"]["outcome"], "exit");
    assert_eq!(released["reset_failure"]["exit_code"], 128);
    assert_eq!(released["reset_failure"]["timed_out"], false);
    assert_eq!(released["reset_failure"]["stderr_excerpt"], stderr);

    let row = workspace_row(&database_path, "mono-agent-001");
    assert_eq!(row.state, WorkspaceState::Free);
    assert_eq!(row.health_status, Some(WorkspaceHealth::Dirty));
    assert_eq!(row.last_release_reason.as_deref(), Some("reset_failed:fetch"));
}

#[test]
fn injected_fetch_timeout_records_timeout_fields_when_fallback_disabled() {
    let _fallback_off = ScopedTestConfigEnv::set("CUBE_RELEASE_CACHED_UPSTREAM_FALLBACK", "0");

    let (tempdir, database_path) = with_database_path();
    let workspace_root = tempdir.path().join("workspaces");
    let workspace_path = workspace_root.join("mono-agent-001");
    std::fs::create_dir_all(workspace_path.join(".jj")).expect("workspace dir");
    seed_mono_repo(&workspace_root, &database_path);
    let lease_id = lease_workspace_for_release(&workspace_path, &database_path);

    let timed_out_cmd = || ExpectedCommand {
        cwd: workspace_path.clone(),
        program: "jj".to_string(),
        args: vec!["git".to_string(), "fetch".to_string()],
        result: Err(CubeError::CommandTimedOut {
            program: "jj".to_string(),
            args: vec!["git".to_string(), "fetch".to_string()],
            timeout_secs: 120,
        }),
        creates_dir: None,
        duration: Duration::ZERO,
    };
    // Initial attempt + 2 network retries.
    let release_runner = FakeRunner::new(vec![timed_out_cmd(), timed_out_cmd(), timed_out_cmd()]);

    let result = run_with_dependencies(
        Cli::parse_from(["cube", "workspace", "release", "--lease", &lease_id, "--force-reset"]),
        Some(&database_path),
        &release_runner,
    )
    .expect("release degrades cleanly on fetch timeout");
    release_runner.assert_exhausted();

    let released = latest_release_event(tempdir.path());
    assert_eq!(released["reset_failed"], true);
    assert_eq!(released["reset_failure"]["step"], "fetch");
    assert_eq!(released["reset_failure"]["command"], "jj git fetch");
    assert_eq!(released["reset_failure"]["outcome"], "timeout");
    assert_eq!(released["reset_failure"]["timed_out"], true);
    assert_eq!(released["reset_failure"]["timeout_secs"], 120);
    assert!(released["reset_failure"]["exit_code"].is_null());
    assert_eq!(result.payload["reset_failure"]["timeout_secs"], 120);
    assert_eq!(
        workspace_row(&database_path, "mono-agent-001").health_status,
        Some(WorkspaceHealth::Dirty)
    );
}

#[test]
fn injected_post_fetch_failures_attribute_unpushed_probe_fast_forward_and_checkout_steps() {
    // 1. unpushed_probe failure
    {
        let (tempdir, database_path) = with_database_path();
        let workspace_root = tempdir.path().join("workspaces");
        let workspace_path = workspace_root.join("mono-agent-001");
        std::fs::create_dir_all(workspace_path.join(".jj")).expect("workspace dir");
        seed_mono_repo(&workspace_root, &database_path);
        let lease_id = lease_workspace_for_release(&workspace_path, &database_path);

        let mut probe_fail = unpushed_probe_command(&workspace_path, "");
        probe_fail.result = Err(CubeError::CommandFailed {
            program: "jj".to_string(),
            args: probe_fail.args.clone(),
            status: Some(255),
            stderr: "Internal error: Failed to open working_copy.lock: No space left on device".to_string(),
        });
        let runner = FakeRunner::new(vec![
            ExpectedCommand::ok(workspace_path.clone(), "jj", &["git", "fetch"], ""),
            head_status_command(&workspace_path, &head_status_output("wip1", false, "", "", "")),
            probe_fail,
        ]);
        run_with_dependencies(
            Cli::parse_from(["cube", "workspace", "release", "--lease", &lease_id]),
            Some(&database_path),
            &runner,
        )
        .expect("release degrades cleanly");
        runner.assert_exhausted();

        let released = latest_release_event(tempdir.path());
        assert_eq!(released["reset_failure"]["step"], "unpushed_probe");
        assert_eq!(released["reset_failure"]["exit_code"], 255);
        assert!(
            released["reset_failure"]["stderr_excerpt"]
                .as_str()
                .unwrap()
                .contains("No space left on device")
        );
        assert_eq!(
            workspace_row(&database_path, "mono-agent-001").health_status,
            Some(WorkspaceHealth::Dirty)
        );
    }

    // 2. fast_forward_main failure
    {
        let (tempdir, database_path) = with_database_path();
        let workspace_root = tempdir.path().join("workspaces");
        let workspace_path = workspace_root.join("mono-agent-001");
        std::fs::create_dir_all(workspace_path.join(".jj")).expect("workspace dir");
        seed_mono_repo(&workspace_root, &database_path);
        let lease_id = lease_workspace_for_release(&workspace_path, &database_path);

        let bookmark_args = vec![
            "bookmark".to_string(),
            "set".to_string(),
            "main".to_string(),
            "-r".to_string(),
            "main@origin".to_string(),
            "--allow-backwards".to_string(),
        ];
        let runner = FakeRunner::new(vec![
            ExpectedCommand::ok(workspace_path.clone(), "jj", &["git", "fetch"], ""),
            release_guard_reusable_command(&workspace_path),
            ExpectedCommand::ok(
                workspace_path.clone(),
                "jj",
                &["git", "remote", "list"],
                "origin\tgit@github.com:spinyfin/mono.git\n",
            ),
            ExpectedCommand {
                cwd: workspace_path.clone(),
                program: "jj".to_string(),
                args: bookmark_args.clone(),
                result: Err(CubeError::CommandFailed {
                    program: "jj".to_string(),
                    args: bookmark_args,
                    status: Some(255),
                    stderr: "Internal error: The lock for the packed-ref file could not be obtained".to_string(),
                }),
                creates_dir: None,
                duration: Duration::ZERO,
            },
        ]);
        run_with_dependencies(
            Cli::parse_from(["cube", "workspace", "release", "--lease", &lease_id]),
            Some(&database_path),
            &runner,
        )
        .expect("release degrades cleanly");
        runner.assert_exhausted();

        let released = latest_release_event(tempdir.path());
        assert_eq!(released["reset_failure"]["step"], "fast_forward_main");
        assert_eq!(
            released["reset_failure"]["command"],
            "jj bookmark set main -r main@origin --allow-backwards"
        );
        assert_eq!(released["reset_failure"]["exit_code"], 255);
        assert_eq!(
            workspace_row(&database_path, "mono-agent-001").health_status,
            Some(WorkspaceHealth::Dirty)
        );
    }

    // 3. checkout_main (`jj new main@origin`) failure
    {
        let (tempdir, database_path) = with_database_path();
        let workspace_root = tempdir.path().join("workspaces");
        let workspace_path = workspace_root.join("mono-agent-001");
        std::fs::create_dir_all(workspace_path.join(".jj")).expect("workspace dir");
        seed_mono_repo(&workspace_root, &database_path);
        let lease_id = lease_workspace_for_release(&workspace_path, &database_path);

        let new_args = vec!["new".to_string(), "main@origin".to_string()];
        let runner = FakeRunner::new(vec![
            ExpectedCommand::ok(workspace_path.clone(), "jj", &["git", "fetch"], ""),
            ExpectedCommand::ok(
                workspace_path.clone(),
                "jj",
                &["git", "remote", "list"],
                "origin\tgit@github.com:spinyfin/mono.git\n",
            ),
            ExpectedCommand::ok(
                workspace_path.clone(),
                "jj",
                &["bookmark", "set", "main", "-r", "main@origin", "--allow-backwards"],
                "",
            ),
            ExpectedCommand {
                cwd: workspace_path.clone(),
                program: "jj".to_string(),
                args: new_args.clone(),
                result: Err(CubeError::CommandFailed {
                    program: "jj".to_string(),
                    args: new_args,
                    status: Some(255),
                    stderr: "Internal error: Failed to check out commit 71f896d51a4".to_string(),
                }),
                creates_dir: None,
                duration: Duration::ZERO,
            },
        ]);
        run_with_dependencies(
            Cli::parse_from(["cube", "workspace", "release", "--lease", &lease_id, "--force-reset"]),
            Some(&database_path),
            &runner,
        )
        .expect("release degrades cleanly");
        runner.assert_exhausted();

        let released = latest_release_event(tempdir.path());
        assert_eq!(released["reset_failure"]["step"], "checkout_main");
        assert_eq!(released["reset_failure"]["command"], "jj new main@origin");
        assert_eq!(released["reset_failure"]["exit_code"], 255);
        assert_eq!(
            released["reset_failure"]["stderr_excerpt"],
            "Internal error: Failed to check out commit 71f896d51a4"
        );
        assert_eq!(
            workspace_row(&database_path, "mono-agent-001").health_status,
            Some(WorkspaceHealth::Dirty)
        );
    }
}

/// Recording runner that captures `retry_backoff` delays without wall-clock sleeps.
struct BackoffRecordingRunner {
    expectations: RefCell<VecDeque<Result<String>>>,
    backoffs: RefCell<Vec<Duration>>,
}

impl BackoffRecordingRunner {
    fn new(results: Vec<Result<String>>) -> Self {
        Self {
            expectations: RefCell::new(results.into()),
            backoffs: RefCell::new(Vec::new()),
        }
    }
}

impl CommandRunner for BackoffRecordingRunner {
    fn run(&self, _invocation: &CommandInvocation) -> Result<String> {
        self.expectations
            .borrow_mut()
            .pop_front()
            .expect("unexpected invocation")
    }

    fn retry_backoff(&self, delay: Duration) {
        self.backoffs.borrow_mut().push(delay);
    }
}

/// Root-cause regression test (#2): a stale working copy whose `update-stale`
/// succeeds, followed by a transient libssh2 banner error and a DNS blip, must
/// NOT mis-wrap the post-recovery network error in `StaleRecoveryFailed`; it
/// must classify both transient signatures, request calibrated backoff (`2s`,
/// `6s`), recover cleanly, and honour `CUBE_NETWORK_RETRY_BACKOFF_MS=0`.
#[test]
fn post_update_stale_transient_ssh_and_dns_errors_recover_with_backoff_and_honour_off_switch() {
    let (tempdir, database_path) = with_database_path();
    let workspace_root = tempdir.path().join("workspaces");
    let workspace_path = workspace_root.join("mono-agent-001");
    std::fs::create_dir_all(workspace_path.join(".jj")).expect("workspace dir");
    seed_mono_repo(&workspace_root, &database_path);
    let lease_id = lease_workspace_for_release(&workspace_path, &database_path);

    let runner = BackoffRecordingRunner::new(vec![
        // 1. Initial `jj git fetch`: working copy is stale.
        Err(CubeError::CommandFailed {
            program: "jj".to_string(),
            args: vec!["git".to_string(), "fetch".to_string()],
            status: Some(255),
            stderr: "Error: The working copy is stale (not updated since operation abc123).".to_string(),
        }),
        // 2. `jj workspace update-stale`: succeeds.
        Ok("Working copy now at: abc1234".to_string()),
        // 3. Post-`update-stale` retry of `jj git fetch`: fails with libssh2 banner error.
        Err(CubeError::CommandFailed {
            program: "jj".to_string(),
            args: vec!["git".to_string(), "fetch".to_string()],
            status: Some(1),
            stderr: "Error: failed to start SSH session: Failed getting banner; class=Ssh (23)".to_string(),
        }),
        // 4. Network retry 1: fails with macOS DNS blip.
        Err(CubeError::CommandFailed {
            program: "jj".to_string(),
            args: vec!["git".to_string(), "fetch".to_string()],
            status: Some(1),
            stderr: "ssh: Could not resolve hostname github.com: nodename nor servname provided, or not known"
                .to_string(),
        }),
        // 5. Network retry 2: succeeds!
        Ok(String::new()),
        // 6..8. `remote list`, `bookmark set`, `jj new main@origin`.
        Ok("origin\tgit@github.com:spinyfin/mono.git\n".to_string()),
        Ok(String::new()),
        Ok(String::new()),
    ]);

    let result = run_with_dependencies(
        Cli::parse_from(["cube", "workspace", "release", "--lease", &lease_id, "--force-reset"]),
        Some(&database_path),
        &runner,
    )
    .expect("release succeeds after recovery");

    assert_eq!(result.payload["reset_failed"], false);
    assert_eq!(workspace_row(&database_path, "mono-agent-001").health_status, None);
    assert_eq!(
        *runner.backoffs.borrow(),
        vec![Duration::from_secs(2), Duration::from_secs(6)],
        "expected calibrated 2s then 6s backoff"
    );

    // Off switch: CUBE_NETWORK_RETRY_BACKOFF_MS=0 disables retry delay.
    let _zero_backoff = ScopedTestConfigEnv::set("CUBE_NETWORK_RETRY_BACKOFF_MS", "0");
    let fetch_inv = RealCommandRunner::invocation(&workspace_path, "jj", &["git", "fetch"]);
    let no_delay_runner = BackoffRecordingRunner::new(vec![
        Err(CubeError::CommandFailed {
            program: "jj".to_string(),
            args: vec!["git".to_string(), "fetch".to_string()],
            status: Some(1),
            stderr: "ssh: connect to host github.com port 22: No route to host".to_string(),
        }),
        Ok(String::new()),
    ]);
    run_jj_network(&no_delay_runner, Some(&database_path), &fetch_inv).expect("retry ok");
    assert_eq!(*no_delay_runner.backoffs.borrow(), vec![Duration::ZERO]);
}

/// Root-cause regression test (#3): during a persistent transient DNS outage
/// on release, cube resets cleanly onto cached `<main>@<upstream>` when `@` is
/// locally proven reusable or `--force-reset` is passed, fails closed (marking
/// dirty with structured `fetch` reason) when `@` holds unverified non-empty
/// work, and honours `CUBE_RELEASE_CACHED_UPSTREAM_FALLBACK=0`.
#[test]
fn release_cached_upstream_fallback_resets_when_safe_fails_closed_when_unverified_and_honours_off_switch() {
    let _zero_backoff = ScopedTestConfigEnv::set("CUBE_NETWORK_RETRY_BACKOFF_MS", "0");

    let dns_fail = |ws: &Path| ExpectedCommand {
        cwd: ws.to_path_buf(),
        program: "jj".to_string(),
        args: vec!["git".to_string(), "fetch".to_string()],
        result: Err(CubeError::CommandFailed {
            program: "jj".to_string(),
            args: vec!["git".to_string(), "fetch".to_string()],
            status: Some(1),
            stderr: "ssh: Could not resolve hostname github.com: nodename nor servname provided, or not known"
                .to_string(),
        }),
        creates_dir: None,
        duration: Duration::ZERO,
    };

    // Case A: default (no --force-reset), `@` is empty on main -> locally
    // proven reusable -> resets cleanly onto cached `main@origin`!
    {
        let (tempdir, database_path) = with_database_path();
        let workspace_root = tempdir.path().join("workspaces");
        let workspace_path = workspace_root.join("mono-agent-001");
        std::fs::create_dir_all(workspace_path.join(".jj")).expect("workspace dir");
        seed_mono_repo(&workspace_root, &database_path);
        let lease_id = lease_workspace_for_release(&workspace_path, &database_path);

        let runner = FakeRunner::new(vec![
            dns_fail(&workspace_path),
            dns_fail(&workspace_path),
            dns_fail(&workspace_path),
            release_guard_reusable_command(&workspace_path),
            ExpectedCommand::ok(
                workspace_path.clone(),
                "jj",
                &["git", "remote", "list"],
                "origin\tgit@github.com:spinyfin/mono.git\n",
            ),
            ExpectedCommand::ok(
                workspace_path.clone(),
                "jj",
                &["bookmark", "set", "main", "-r", "main@origin", "--allow-backwards"],
                "",
            ),
            ExpectedCommand::ok(workspace_path.clone(), "jj", &["new", "main@origin"], ""),
        ]);
        let result = run_with_dependencies(
            Cli::parse_from(["cube", "workspace", "release", "--lease", &lease_id]),
            Some(&database_path),
            &runner,
        )
        .expect("release falls back to cached main@origin");
        runner.assert_exhausted();

        assert_eq!(result.payload["reset_failed"], false);
        assert_eq!(workspace_row(&database_path, "mono-agent-001").health_status, None);
        let released = latest_release_event(tempdir.path());
        assert_eq!(released["reset_failed"], false);
        assert_eq!(released["reset_used_cached_upstream"], true);
        assert!(
            read_audit_events(tempdir.path())
                .iter()
                .any(|e| e["event"] == "workspace.release_reset_cached_upstream")
        );
    }

    // Case B: default (no --force-reset), `@` is non-empty and not covered by
    // any locally known remote bookmark -> fails closed and marks dirty!
    {
        let (tempdir, database_path) = with_database_path();
        let workspace_root = tempdir.path().join("workspaces");
        let workspace_path = workspace_root.join("mono-agent-001");
        std::fs::create_dir_all(workspace_path.join(".jj")).expect("workspace dir");
        seed_mono_repo(&workspace_root, &database_path);
        let lease_id = lease_workspace_for_release(&workspace_path, &database_path);

        // Notice NO `jj new main@origin` expectation: FakeRunner proves the
        // working copy is left untouched when local state cannot prove reuse.
        let runner = FakeRunner::new(vec![
            dns_fail(&workspace_path),
            dns_fail(&workspace_path),
            dns_fail(&workspace_path),
            head_status_command(&workspace_path, &head_status_output("wip9", false, "", "", "")),
            unpushed_probe_command(&workspace_path, "wip9\t1234abcd\n"),
        ]);
        let result = run_with_dependencies(
            Cli::parse_from(["cube", "workspace", "release", "--lease", &lease_id]),
            Some(&database_path),
            &runner,
        )
        .expect("release fails closed and marks dirty");
        runner.assert_exhausted();

        assert_eq!(result.payload["reset_failed"], true);
        assert_eq!(result.payload["reset_failure"]["step"], "fetch");
        assert_eq!(
            workspace_row(&database_path, "mono-agent-001").health_status,
            Some(WorkspaceHealth::Dirty)
        );
        let released = latest_release_event(tempdir.path());
        assert_eq!(released["reset_failed"], true);
        assert_eq!(released["reset_failure"]["step"], "fetch");
    }

    // Case C: off switch `CUBE_RELEASE_CACHED_UPSTREAM_FALLBACK=0` disables the
    // cached-upstream fallback even under `--force-reset`.
    {
        let _off = ScopedTestConfigEnv::set("CUBE_RELEASE_CACHED_UPSTREAM_FALLBACK", "0");
        let (tempdir, database_path) = with_database_path();
        let workspace_root = tempdir.path().join("workspaces");
        let workspace_path = workspace_root.join("mono-agent-001");
        std::fs::create_dir_all(workspace_path.join(".jj")).expect("workspace dir");
        seed_mono_repo(&workspace_root, &database_path);
        let lease_id = lease_workspace_for_release(&workspace_path, &database_path);

        let runner = FakeRunner::new(vec![
            dns_fail(&workspace_path),
            dns_fail(&workspace_path),
            dns_fail(&workspace_path),
        ]);
        let result = run_with_dependencies(
            Cli::parse_from(["cube", "workspace", "release", "--lease", &lease_id, "--force-reset"]),
            Some(&database_path),
            &runner,
        )
        .expect("release degrades to dirty when fallback is off");
        runner.assert_exhausted();

        assert_eq!(result.payload["reset_failed"], true);
        assert_eq!(
            workspace_row(&database_path, "mono-agent-001").health_status,
            Some(WorkspaceHealth::Dirty)
        );
        let released = latest_release_event(tempdir.path());
        assert_eq!(released["reset_failed"], true);
        assert_eq!(released["reset_failure"]["step"], "fetch");
    }
}

fn git_cmd(cwd: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .env("GIT_AUTHOR_NAME", "Cube Test")
        .env("GIT_AUTHOR_EMAIL", "cube@example.invalid")
        .env("GIT_COMMITTER_NAME", "Cube Test")
        .env("GIT_COMMITTER_EMAIL", "cube@example.invalid")
        .stdin(std::process::Stdio::null())
        .output()
        .expect("git runs");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

struct ColocatedJjRunner {
    binary: PathBuf,
    config: PathBuf,
    data_dir: PathBuf,
}

impl CommandRunner for ColocatedJjRunner {
    fn run(&self, invocation: &CommandInvocation) -> Result<String> {
        self.run_with_timeout(invocation, Duration::from_secs(60))
    }

    fn run_with_timeout(&self, invocation: &CommandInvocation, timeout: Duration) -> Result<String> {
        let mut inv = invocation.clone();
        if inv.program == "jj" {
            inv.program = self.binary.display().to_string();
            inv.env.push(("JJ_CONFIG".into(), self.config.display().to_string()));
            inv.env
                .push(("CUBE_DATA_DIR".into(), self.data_dir.display().to_string()));
        }
        RealCommandRunner.run_with_timeout(&inv, timeout)
    }
}

/// Root-cause regression test (#1): concurrent `jj git fetch`,
/// `jj git fetch --remote origin` (distinct fetch shape, as in `local-rebase`),
/// and `jj git push` (as in `cube pr create/update`) against one shared
/// colocated `.git` store while upstream `main` and `boss/exec_*` branches
/// advance must serialize through `cube-git-transport.lock` with zero
/// `cannot lock ref` failures — and `CUBE_SERIALIZE_GIT_TRANSPORT=0` must
/// switch the lock off.
#[test]
fn concurrent_fetches_and_pushes_on_colocated_shared_store_succeed_and_honour_off_switch() {
    let dir = tempfile::tempdir().expect("tempdir");
    let data_dir = dir.path().join("cube-data");
    std::fs::create_dir_all(&data_dir).unwrap();

    // Build a bare upstream with `main` and an active `boss/exec_1` branch.
    let upstream = dir.path().join("upstream.git");
    git_cmd(dir.path(), &["init", "-q", "--bare", upstream.to_str().unwrap()]);
    git_cmd(&upstream, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    let empty_tree = git_cmd(&upstream, &["mktree"]);
    let c0 = git_cmd(&upstream, &["commit-tree", &empty_tree, "-m", "initial"]);
    git_cmd(&upstream, &["update-ref", "refs/heads/main", &c0]);
    git_cmd(&upstream, &["update-ref", "refs/heads/boss/exec_1", &c0]);

    // Build a colocated shared source repo (`.git` + `.jj`, matching `mono`!)
    // plus 4 secondary workspaces sharing that store.
    let source = dir.path().join("source");
    std::fs::create_dir_all(&source).unwrap();
    git_cmd(
        dir.path(),
        &["clone", "-q", upstream.to_str().unwrap(), source.to_str().unwrap()],
    );
    git_cmd(&source, &["config", "maintenance.auto", "false"]);
    git_cmd(&source, &["config", "gc.auto", "0"]);

    // Add a 120ms delay in git-upload-pack so concurrent fetches widen the
    // pre-fetch-read -> post-fetch-ref-CAS window that triggered 159 failures.
    let slow_upload = dir.path().join("slow-upload-pack.sh");
    std::fs::write(&slow_upload, "#!/bin/sh\nsleep 0.12\nexec git-upload-pack \"$@\"\n").unwrap();
    std::fs::set_permissions(&slow_upload, std::fs::Permissions::from_mode(0o755)).unwrap();
    git_cmd(
        &source,
        &["config", "remote.origin.uploadpack", slow_upload.to_str().unwrap()],
    );

    let binary = PathBuf::from(JjRepo::binary());
    let jj_config = dir.path().join("jj-config.toml");
    let mut cfg_text = String::from("[user]\nname = \"Cube Test\"\nemail = \"cube@example.invalid\"\n");
    if git_utils::jj_compat::detected_version(binary.as_os_str()).unwrap().0 < 30 {
        cfg_text.push_str("[git]\nsubprocess = true\n");
    }
    std::fs::write(&jj_config, cfg_text).unwrap();

    let runner = ColocatedJjRunner {
        binary: binary.clone(),
        config: jj_config.clone(),
        data_dir,
    };
    runner
        .run(&RealCommandRunner::invocation(
            &source,
            "jj",
            &["git", "init", "--colocate"],
        ))
        .expect("colocate init");
    runner
        .run(&RealCommandRunner::invocation(&source, "jj", &["git", "fetch"]))
        .expect("initial fetch");

    let mut workspaces = Vec::new();
    for i in 0..4 {
        let ws = dir.path().join(format!("ws-{i}"));
        runner
            .run(&RealCommandRunner::invocation(
                &source,
                "jj",
                &[
                    "workspace",
                    "add",
                    ws.to_str().unwrap(),
                    "--name",
                    &format!("ws-{i}"),
                    "-r",
                    "main@origin",
                ],
            ))
            .expect("workspace add");
        workspaces.push(ws);
    }

    // Prepare a local commit + bookmark in ws-3 to push via `run_jj_push`
    // concurrently with fetches from ws-0..ws-2 while upstream advances!
    std::fs::write(workspaces[3].join("pushed.txt"), "worker output\n").unwrap();
    runner
        .run(&RealCommandRunner::invocation(
            &workspaces[3],
            "jj",
            &["describe", "-m", "worker commit"],
        ))
        .expect("describe");
    runner
        .run(&RealCommandRunner::invocation(
            &workspaces[3],
            "jj",
            &["bookmark", "set", "boss/exec_push", "-r", "@"],
        ))
        .expect("bookmark set");

    let c1 = git_cmd(
        &upstream,
        &["commit-tree", &empty_tree, "-p", &c0, "-m", "advance-main-1"],
    );
    git_cmd(&upstream, &["update-ref", "refs/heads/main", &c1]);
    git_cmd(&upstream, &["update-ref", "refs/heads/boss/exec_1", &c1]);

    std::thread::scope(|scope| {
        let f0 = scope.spawn(|| {
            let inv = RealCommandRunner::invocation(&workspaces[0], "jj", &["git", "fetch"]);
            run_jj_network(&runner, None, &inv)
        });
        let f1 = scope.spawn(|| {
            // Distinct fetch args (`--remote origin`), matching `workspace local-rebase`.
            let inv = RealCommandRunner::invocation(&workspaces[1], "jj", &["git", "fetch", "--remote", "origin"]);
            run_jj_network(&runner, None, &inv)
        });
        let f2 = scope.spawn(|| {
            let inv = RealCommandRunner::invocation(&workspaces[2], "jj", &["git", "fetch"]);
            run_jj_network(&runner, None, &inv)
        });
        let p3 = scope.spawn(|| {
            let inv = RealCommandRunner::invocation(
                &workspaces[3],
                "jj",
                &[
                    "git",
                    "push",
                    "-b",
                    "boss/exec_push",
                    "--remote",
                    "origin",
                    "--allow-new",
                    "--ignore-working-copy",
                ],
            );
            run_jj_push(&runner, &inv)
        });

        f0.join().unwrap().expect("ws-0 fetch must succeed");
        f1.join().unwrap().expect("ws-1 --remote origin fetch must succeed");
        f2.join().unwrap().expect("ws-2 fetch must succeed");
        p3.join().unwrap().expect("ws-3 push must succeed");
    });

    // Deadline enforcement while lock is held: a time-budgeted probe with <1s
    // remaining declines cleanly with `DeadlineExceeded` instead of overrunning.
    let fetch_inv = RealCommandRunner::invocation(&workspaces[0], "jj", &["git", "fetch"]);
    let held = acquire_for_cwd(&workspaces[0], &fetch_inv, None, Duration::from_secs(5))
        .expect("acquire")
        .expect("real store lock");
    let expired = acquire_for_cwd(
        &workspaces[1],
        &fetch_inv,
        Some(Instant::now() + Duration::from_millis(200)),
        Duration::from_secs(5),
    );
    assert!(
        matches!(expired, Err(CubeError::DeadlineExceeded { .. })),
        "expected DeadlineExceeded when <1s budget remains"
    );

    // Off switch: CUBE_SERIALIZE_GIT_TRANSPORT=0 bypasses lock acquisition
    // immediately even while `held` still holds `cube-git-transport.lock`.
    let _off = ScopedTestConfigEnv::set("CUBE_SERIALIZE_GIT_TRANSPORT", "0");
    let bypassed = acquire_if_needed(&fetch_inv, Some(Instant::now() + Duration::from_secs(2)))
        .expect("off switch must bypass held lock");
    assert!(bypassed.is_none());
    drop(held);
}

struct CountingRunner {
    runs: std::sync::atomic::AtomicUsize,
}

impl CommandRunner for CountingRunner {
    fn run(&self, _invocation: &CommandInvocation) -> Result<String> {
        self.runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(String::new())
    }
}

/// The four cube push paths (`pr push` force-with-lease, `pr push` jj,
/// `workspace rebase`, `workspace push`) go through [`run_locked`] and must
/// wait for `cube-git-transport.lock` before spawning the push subprocess.
#[test]
fn cube_push_paths_wait_for_held_transport_lock() {
    let dir = tempfile::tempdir().expect("tempdir");
    let data_dir = dir.path().join("cube-data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let upstream = dir.path().join("upstream.git");
    git_cmd(dir.path(), &["init", "-q", "--bare", upstream.to_str().unwrap()]);
    git_cmd(&upstream, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    let empty_tree = git_cmd(&upstream, &["mktree"]);
    let c0 = git_cmd(&upstream, &["commit-tree", &empty_tree, "-m", "initial"]);
    git_cmd(&upstream, &["update-ref", "refs/heads/main", &c0]);
    let source = dir.path().join("source");
    git_cmd(
        dir.path(),
        &["clone", "-q", upstream.to_str().unwrap(), source.to_str().unwrap()],
    );
    let binary = PathBuf::from(JjRepo::binary());
    let jj_config = dir.path().join("jj-config.toml");
    let mut cfg_text = String::from("[user]\nname = \"Cube Test\"\nemail = \"cube@example.invalid\"\n");
    if git_utils::jj_compat::detected_version(binary.as_os_str()).unwrap().0 < 30 {
        cfg_text.push_str("[git]\nsubprocess = true\n");
    }
    std::fs::write(&jj_config, cfg_text).unwrap();
    let runner = ColocatedJjRunner {
        binary,
        config: jj_config,
        data_dir,
    };
    runner
        .run(&RealCommandRunner::invocation(
            &source,
            "jj",
            &["git", "init", "--colocate"],
        ))
        .expect("colocate init");

    let _wait = ScopedTestConfigEnv::set("CUBE_GIT_TRANSPORT_LOCK_WAIT_SECS", "1");
    let fetch_inv = RealCommandRunner::invocation(&source, "jj", &["git", "fetch"]);
    let held = acquire_for_cwd(&source, &fetch_inv, None, Duration::from_secs(5))
        .expect("acquire")
        .expect("real store lock");

    let shapes = [
        RealCommandRunner::invocation(&source, "git", &["push", "--force-with-lease", "origin", "main"]),
        RealCommandRunner::invocation(&source, "jj", &["git", "push", "-b", "main", "--remote", "origin"]),
        RealCommandRunner::invocation(
            &source,
            "jj",
            &["git", "push", "-b", "boss/exec_push", "--remote", "origin"],
        ),
        RealCommandRunner::invocation(&source, "jj", &["git", "push", "-b", "head", "--remote", "origin"]),
    ];
    let counting = CountingRunner {
        runs: std::sync::atomic::AtomicUsize::new(0),
    };
    for inv in &shapes {
        let err = run_locked(&counting, inv).expect_err("held lock must block push");
        assert!(
            matches!(err, CubeError::GitTransportLockTimeout { wait_secs: 1, .. }),
            "expected GitTransportLockTimeout for {:?}, got {err:?}",
            inv.args
        );
    }
    assert_eq!(
        counting.runs.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "push subprocess must not start while the lock is held"
    );
    drop(held);
}

#[test]
fn injected_lock_wait_timeout_falls_back_when_safe_and_records_command_and_wait() {
    let (tempdir, database_path) = with_database_path();
    let workspace_root = tempdir.path().join("workspaces");
    let workspace_path = workspace_root.join("mono-agent-001");
    std::fs::create_dir_all(workspace_path.join(".jj")).expect("workspace dir");
    seed_mono_repo(&workspace_root, &database_path);
    let lease_id = lease_workspace_for_release(&workspace_path, &database_path);

    let lock_timeout = || ExpectedCommand {
        cwd: workspace_path.clone(),
        program: "jj".to_string(),
        args: vec!["git".to_string(), "fetch".to_string()],
        result: Err(CubeError::GitTransportLockTimeout {
            program: "jj".to_string(),
            args: vec!["git".to_string(), "fetch".to_string()],
            path: workspace_path.join("cube-git-transport.lock"),
            wait_secs: 1,
        }),
        creates_dir: None,
        duration: Duration::ZERO,
    };

    // force-reset: lock-wait timeout is eligible for cached-upstream fallback.
    let runner = FakeRunner::new(vec![
        lock_timeout(),
        ExpectedCommand::ok(
            workspace_path.clone(),
            "jj",
            &["git", "remote", "list"],
            "origin\tgit@github.com:spinyfin/mono.git\n",
        ),
        ExpectedCommand::ok(
            workspace_path.clone(),
            "jj",
            &["bookmark", "set", "main", "-r", "main@origin", "--allow-backwards"],
            "",
        ),
        ExpectedCommand::ok(workspace_path.clone(), "jj", &["new", "main@origin"], ""),
    ]);
    let result = run_with_dependencies(
        Cli::parse_from(["cube", "workspace", "release", "--lease", &lease_id, "--force-reset"]),
        Some(&database_path),
        &runner,
    )
    .expect("release falls back after lock wait timeout");
    runner.assert_exhausted();
    assert_eq!(result.payload["reset_failed"], false);
    let released = latest_release_event(tempdir.path());
    assert_eq!(released["reset_used_cached_upstream"], true);

    let reason = ResetFailureReason::from_step_and_error(
        ResetStep::Fetch,
        &CubeError::GitTransportLockTimeout {
            program: "jj".to_string(),
            args: vec!["git".to_string(), "fetch".to_string()],
            path: workspace_path.join("cube-git-transport.lock"),
            wait_secs: 1,
        },
    );
    assert_eq!(reason.command.as_deref(), Some("jj git fetch"));
    assert_eq!(reason.outcome, "timeout");
    assert!(reason.timed_out);
    assert_eq!(reason.timeout_secs, Some(1));
}

#[test]
fn injected_update_stale_timeout_records_command_and_timeout() {
    let _fallback_off = ScopedTestConfigEnv::set("CUBE_RELEASE_CACHED_UPSTREAM_FALLBACK", "0");
    let (tempdir, database_path) = with_database_path();
    let workspace_root = tempdir.path().join("workspaces");
    let workspace_path = workspace_root.join("mono-agent-001");
    std::fs::create_dir_all(workspace_path.join(".jj")).expect("workspace dir");
    seed_mono_repo(&workspace_root, &database_path);
    let lease_id = lease_workspace_for_release(&workspace_path, &database_path);

    let runner = FakeRunner::new(vec![
        ExpectedCommand::stale(workspace_path.clone(), "jj", &["git", "fetch"]),
        ExpectedCommand {
            cwd: workspace_path.clone(),
            program: "jj".to_string(),
            args: vec!["workspace".to_string(), "update-stale".to_string()],
            result: Err(CubeError::CommandTimedOut {
                program: "jj".to_string(),
                args: vec!["workspace".to_string(), "update-stale".to_string()],
                timeout_secs: 120,
            }),
            creates_dir: None,
            duration: Duration::ZERO,
        },
    ]);
    let result = run_with_dependencies(
        Cli::parse_from(["cube", "workspace", "release", "--lease", &lease_id, "--force-reset"]),
        Some(&database_path),
        &runner,
    )
    .expect("release degrades on update-stale timeout");
    runner.assert_exhausted();
    let released = latest_release_event(tempdir.path());
    assert_eq!(released["reset_failed"], true);
    assert_eq!(released["reset_failure"]["step"], "fetch");
    assert_eq!(released["reset_failure"]["command"], "jj workspace update-stale");
    assert_eq!(released["reset_failure"]["outcome"], "timeout");
    assert_eq!(released["reset_failure"]["timed_out"], true);
    assert_eq!(released["reset_failure"]["timeout_secs"], 120);
    assert_eq!(result.payload["reset_failure"]["command"], "jj workspace update-stale");
}

#[test]
fn injected_retry_still_stale_records_retried_command() {
    let _fallback_off = ScopedTestConfigEnv::set("CUBE_RELEASE_CACHED_UPSTREAM_FALLBACK", "0");
    let (tempdir, database_path) = with_database_path();
    let workspace_root = tempdir.path().join("workspaces");
    let workspace_path = workspace_root.join("mono-agent-001");
    std::fs::create_dir_all(workspace_path.join(".jj")).expect("workspace dir");
    seed_mono_repo(&workspace_root, &database_path);
    let lease_id = lease_workspace_for_release(&workspace_path, &database_path);

    let runner = FakeRunner::new(vec![
        ExpectedCommand::stale(workspace_path.clone(), "jj", &["git", "fetch"]),
        ExpectedCommand::ok(
            workspace_path.clone(),
            "jj",
            &["workspace", "update-stale"],
            "Working copy now at: abc1234",
        ),
        ExpectedCommand::stale(workspace_path.clone(), "jj", &["git", "fetch"]),
    ]);
    let result = run_with_dependencies(
        Cli::parse_from(["cube", "workspace", "release", "--lease", &lease_id, "--force-reset"]),
        Some(&database_path),
        &runner,
    )
    .expect("release degrades when retry stays stale");
    runner.assert_exhausted();
    let released = latest_release_event(tempdir.path());
    assert_eq!(released["reset_failed"], true);
    assert_eq!(released["reset_failure"]["step"], "fetch");
    assert_eq!(released["reset_failure"]["command"], "jj git fetch");
    assert_eq!(released["reset_failure"]["outcome"], "exit");
    assert_eq!(released["reset_failure"]["timed_out"], false);
    assert_eq!(result.payload["reset_failure"]["command"], "jj git fetch");
}

#[test]
fn expanded_network_retry_off_wraps_post_update_stale_errors() {
    let _legacy = ScopedTestConfigEnv::set("CUBE_EXPANDED_NETWORK_RETRY", "0");
    let _fallback_off = ScopedTestConfigEnv::set("CUBE_RELEASE_CACHED_UPSTREAM_FALLBACK", "0");
    let (tempdir, database_path) = with_database_path();
    let workspace_root = tempdir.path().join("workspaces");
    let workspace_path = workspace_root.join("mono-agent-001");
    std::fs::create_dir_all(workspace_path.join(".jj")).expect("workspace dir");
    seed_mono_repo(&workspace_root, &database_path);
    let lease_id = lease_workspace_for_release(&workspace_path, &database_path);

    let runner = FakeRunner::new(vec![
        ExpectedCommand::stale(workspace_path.clone(), "jj", &["git", "fetch"]),
        ExpectedCommand::ok(
            workspace_path.clone(),
            "jj",
            &["workspace", "update-stale"],
            "Working copy now at: abc1234",
        ),
        ExpectedCommand {
            cwd: workspace_path.clone(),
            program: "jj".to_string(),
            args: vec!["git".to_string(), "fetch".to_string()],
            result: Err(CubeError::CommandFailed {
                program: "jj".to_string(),
                args: vec!["git".to_string(), "fetch".to_string()],
                status: Some(1),
                stderr: "Error: failed to start SSH session: Failed getting banner; class=Ssh (23)".to_string(),
            }),
            creates_dir: None,
            duration: Duration::ZERO,
        },
    ]);
    let _result = run_with_dependencies(
        Cli::parse_from(["cube", "workspace", "release", "--lease", &lease_id, "--force-reset"]),
        Some(&database_path),
        &runner,
    )
    .expect("release degrades when wrapping is restored");
    runner.assert_exhausted();
    let released = latest_release_event(tempdir.path());
    assert_eq!(released["reset_failed"], true);
    assert_eq!(released["reset_failure"]["step"], "fetch");
    // Wrapped: no network retry, so the banner error is recorded via StaleRecoveryFailed.
    assert_eq!(released["reset_failure"]["command"], "jj git fetch");
    assert_eq!(released["reset_failure"]["outcome"], "exit");
}

#[test]
fn release_lock_wait_timeout_on_real_store_falls_back_when_force_reset() {
    let dir = tempfile::tempdir().expect("tempdir");
    let data_dir = dir.path().join("cube-data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let upstream = dir.path().join("upstream.git");
    git_cmd(dir.path(), &["init", "-q", "--bare", upstream.to_str().unwrap()]);
    git_cmd(&upstream, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    let empty_tree = git_cmd(&upstream, &["mktree"]);
    let c0 = git_cmd(&upstream, &["commit-tree", &empty_tree, "-m", "initial"]);
    git_cmd(&upstream, &["update-ref", "refs/heads/main", &c0]);
    let source = dir.path().join("source");
    git_cmd(
        dir.path(),
        &["clone", "-q", upstream.to_str().unwrap(), source.to_str().unwrap()],
    );
    let binary = PathBuf::from(JjRepo::binary());
    let jj_config = dir.path().join("jj-config.toml");
    let mut cfg_text = String::from("[user]\nname = \"Cube Test\"\nemail = \"cube@example.invalid\"\n");
    if git_utils::jj_compat::detected_version(binary.as_os_str()).unwrap().0 < 30 {
        cfg_text.push_str("[git]\nsubprocess = true\n");
    }
    std::fs::write(&jj_config, cfg_text).unwrap();
    let runner = ColocatedJjRunner {
        binary,
        config: jj_config,
        data_dir,
    };
    runner
        .run(&RealCommandRunner::invocation(
            &source,
            "jj",
            &["git", "init", "--colocate"],
        ))
        .expect("colocate init");
    runner
        .run(&RealCommandRunner::invocation(
            &source,
            "jj",
            &["bookmark", "set", "main", "-r", "@", "--allow-backwards"],
        ))
        .ok();

    let _wait = ScopedTestConfigEnv::set("CUBE_GIT_TRANSPORT_LOCK_WAIT_SECS", "1");
    let fetch_inv = RealCommandRunner::invocation(&source, "jj", &["git", "fetch"]);
    let held = acquire_for_cwd(&source, &fetch_inv, None, Duration::from_secs(5))
        .expect("acquire")
        .expect("real store lock");

    let outcome = reset_workspace_on_release(&runner, None, &source, "main", true);
    drop(held);
    match outcome {
        Ok(crate::app::reset::ReleaseResetOutcome::ResetCachedUpstream) => {}
        other => panic!("expected cached-upstream fallback after lock wait timeout, got {other:?}"),
    }
}
