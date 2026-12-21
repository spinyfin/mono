//! Transport contention at the command handlers, with an on-disk fixture store.

use super::checkleft_tests::CheckleftEnvGuard;
use super::support::{
    ENV_MUTEX, FakeRunner, head_status_command, head_status_output, seed_mono_repo, unpushed_probe_command,
    with_database_path,
};
use crate::app::dispatch::run_with_dependencies;
use crate::app::errors::{CubeError, Result};
use crate::app::git_transport_lock::{acquire_for_cwd, acquire_if_needed_with, run_locked};
use crate::app::jj::run_jj_within;
use crate::app::pr::pr_push_at;
use crate::app::reset::reset_workspace_guarded;
use crate::app::workspace_ops::{RebaseOpts, rebase_workspace_branch, workspace_push_at};
use crate::cli::{Cli, PrPushArgs};
use crate::command_runner::{CommandInvocation, CommandRunner, RealCommandRunner};
use crate::config::ScopedTestConfigEnv;
use crate::lock::RepoLock;
use clap::Parser;
use std::cell::{Cell, RefCell};
use std::path::Path;
use std::time::{Duration, Instant};

/// Acquire at the first bookmark mutation, after the rebase fetch, so tests
/// reach the publishing call site while another workspace holds the lock.
#[derive(Default, bon::Builder)]
#[builder(on(String, into))]
struct FixtureRunner {
    hold_on_bookmark: bool,
    fetch_timed_out: bool,
    held: RefCell<Option<RepoLock>>,
    pushes: Cell<usize>,
    fetches: Cell<usize>,
    checked_out: Cell<bool>,
    limits: RefCell<Vec<Duration>>,
}

impl CommandRunner for FixtureRunner {
    fn run(&self, inv: &CommandInvocation) -> Result<String> {
        let args: Vec<&str> = inv.args.iter().map(String::as_str).collect();
        if inv.program == "gh" {
            return Ok(if args.get(1).is_some_and(|s| s.contains("/pulls/")) {
                r#"{"state":"open","merged":false,"head":{"repo":{"full_name":"spinyfin/mono"}}}"#.into()
            } else {
                "aabbccddeeff00112233445566778899aabbccdd".into()
            });
        }
        match args.as_slice() {
            ["git", "fetch", ..] => {
                self.fetches.set(self.fetches.get() + 1);
                if self.fetch_timed_out {
                    return Err(CubeError::CommandTimedOut {
                        program: inv.program.clone(),
                        args: inv.args.clone(),
                        timeout_secs: 60,
                    });
                }
            }
            ["git", "push", ..] | ["push", ..] => {
                self.pushes.set(self.pushes.get() + 1);
                return Err(CubeError::InvalidArgument("push subprocess started".into()));
            }
            ["git", "remote", "list"] => return Ok("origin\tgit@github.com:spinyfin/mono.git\n".into()),
            ["bookmark", "set", ..] => {
                if self.hold_on_bookmark && self.held.borrow().is_none() {
                    *self.held.borrow_mut() = acquire_for_cwd(&inv.cwd, inv, None, Duration::from_secs(1))?;
                }
            }
            ["log", ..] => {
                let template = &args[args.iter().position(|arg| *arg == "-T").unwrap() + 1];
                return Ok(
                    if template.contains("if(conflict")
                        || args.iter().any(|arg| arg.starts_with("untracked_remote_bookmarks("))
                    {
                        String::new()
                    } else if *template == "empty" {
                        "false".into()
                    } else if *template == crate::reuse_guard::HEAD_STATUS_TEMPLATE {
                        head_status_output(
                            "aabbccddeeff00112233445566778899aabbccdd",
                            true,
                            "main main@origin",
                            "main",
                            "main@origin",
                        )
                    } else if *template == "description" {
                        "A described commit".into()
                    } else if template.contains("commit_id") {
                        "aabbccddeeff00112233445566778899aabbccdd".into()
                    } else {
                        panic!("unexpected log: {args:?}")
                    },
                );
            }
            ["new", "main@origin"] => self.checked_out.set(true),
            ["status", "--no-pager"] => return Ok("The working copy is clean".into()),
            ["bookmark", "track", ..] | ["git", "export"] | ["rebase", ..] => {}
            _ => panic!("unexpected invocation: {inv:?}"),
        }
        Ok(String::new())
    }
    fn run_with_timeout(&self, inv: &CommandInvocation, timeout: Duration) -> Result<String> {
        self.limits.borrow_mut().push(timeout);
        self.run(inv)
    }
}

fn held_lock(path: &Path) -> RepoLock {
    std::fs::create_dir_all(path.join(".jj/repo")).unwrap();
    let inv = RealCommandRunner::invocation(path, "jj", &["git", "fetch"]);
    acquire_for_cwd(path, &inv, None, Duration::from_secs(1))
        .unwrap()
        .unwrap()
}

#[test]
fn actual_push_handlers_wait_for_transport_lock() {
    let _env_lock = ENV_MUTEX.lock().unwrap();
    let _gate = CheckleftEnvGuard::with_gate_disabled();
    let _wait = ScopedTestConfigEnv::set("CUBE_GIT_TRANSPORT_LOCK_WAIT_SECS", "1");
    for path in ["force", "pr", "rebase", "workspace"] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".jj/repo")).unwrap();
        let runner = FixtureRunner {
            hold_on_bookmark: true,
            ..Default::default()
        };
        let result = match path {
            "force" | "pr" => pr_push_at(
                PrPushArgs {
                    pr: Some(42),
                    branch: Some("boss/exec_test".into()),
                    force_with_lease: path == "force",
                },
                &runner,
                dir.path().to_path_buf(),
            ),
            "rebase" => rebase_workspace_branch(
                &runner,
                None,
                dir.path(),
                "main",
                "origin",
                "spinyfin/mono",
                &RebaseOpts {
                    explicit_bookmark: Some("boss/exec_test".into()),
                    explicit_pr: None,
                    no_push: false,
                },
            ),
            _ => workspace_push_at(
                dir.path().to_path_buf(),
                None,
                &runner,
                Some("boss/exec_test".into()),
                None,
            ),
        };
        let error = result.expect_err("held transport lock must prevent publication");
        assert!(error.to_string().contains("transport lock"), "{path}: {error}");
        assert!(runner.held.borrow().is_some(), "{path} never reached bookmark mutation");
        assert_eq!(runner.pushes.get(), 0, "{path} spawned a push while locked");
    }
}

struct HungPush;
impl CommandRunner for HungPush {
    fn run(&self, _: &CommandInvocation) -> Result<String> {
        panic!("push must have a deadline")
    }
    fn run_with_timeout(&self, inv: &CommandInvocation, timeout: Duration) -> Result<String> {
        let child = RealCommandRunner::invocation(&inv.cwd, "sh", &["-c", "exec sleep 60"]);
        assert_eq!(timeout, Duration::from_secs(5));
        RealCommandRunner.run_with_timeout(&child, timeout)
    }
}

#[test]
fn hung_push_times_out_and_releases_transport_lock() {
    let _timeout = ScopedTestConfigEnv::set("CUBE_PUSH_TIMEOUT_SECS", "5");
    let dir = tempfile::tempdir().unwrap();
    drop(held_lock(dir.path()));
    let inv = RealCommandRunner::invocation(dir.path(), "git", &["push", "--force-with-lease", "origin", "head"]);
    let start = Instant::now();
    assert!(matches!(
        run_locked(&HungPush, &inv),
        Err(CubeError::CommandTimedOut { .. })
    ));
    assert!(start.elapsed() < Duration::from_secs(10));
    assert!(
        acquire_for_cwd(dir.path(), &inv, None, Duration::ZERO)
            .unwrap()
            .is_some()
    );
}

#[test]
fn lease_uses_cached_upstream_after_its_own_lock_wait() {
    let _wait = ScopedTestConfigEnv::set("CUBE_GIT_TRANSPORT_LOCK_WAIT_LEASE_SECS", "1");
    let (dir, database) = with_database_path();
    let root = dir.path().join("workspaces");
    let workspace = root.join("mono-agent-001");
    let _held = held_lock(&workspace);
    seed_mono_repo(&root, &database);
    let runner = FixtureRunner::default();
    let start = Instant::now();
    let result = run_with_dependencies(
        Cli::parse_from(["cube", "workspace", "lease", "mono", "--task", "contention-test"]),
        Some(&database),
        &runner,
    )
    .unwrap();
    assert!(result.payload["workspace"]["lease_id"].is_string());
    assert!(runner.checked_out.get());
    assert_eq!(runner.fetches.get(), 0);
    assert!(start.elapsed() >= Duration::from_secs(1));
    assert!(start.elapsed() < Duration::from_secs(10));
    assert!(audit_text(dir.path()).contains("workspace.lease_reset_cached_upstream"));
}

#[test]
fn release_deadline_includes_lock_wait_and_leaves_cleanup_margin() {
    let (dir, database) = with_database_path();
    let root = dir.path().join("workspaces");
    let workspace = root.join("mono-agent-001");
    drop(held_lock(&workspace));
    seed_mono_repo(&root, &database);
    let leased = run_with_dependencies(
        Cli::parse_from(["cube", "workspace", "lease", "mono", "--task", "release-contention"]),
        Some(&database),
        &FixtureRunner::default(),
    )
    .unwrap();
    let lease = leased.payload["workspace"]["lease_id"].as_str().unwrap();
    let _held = held_lock(&workspace);
    let runner = FixtureRunner::default();
    let start = Instant::now();
    let outcome = run_with_dependencies(
        Cli::parse_from(["cube", "workspace", "release", "--lease", lease, "--force-reset"]),
        Some(&database),
        &runner,
    )
    .unwrap();
    assert_eq!(outcome.payload["reset_failed"], false);
    let events = audit_text(dir.path());
    assert!(events.contains("lease.released"));
    assert!(events.contains("\"reset_used_cached_upstream\":true"));
    assert!(events.contains("workspace.git_transport_lock_wait"));
    assert!(events.contains("\"acquired\":false"));
    assert!(runner.checked_out.get());
    assert_eq!(runner.fetches.get(), 0);
    assert!(start.elapsed() < Duration::from_secs(25));
    assert!(runner.limits.borrow().iter().all(|d| *d <= Duration::from_secs(11)));
}

#[test]
fn cached_lease_reset_still_refuses_reclaimed_unpushed_work() {
    let _wait = ScopedTestConfigEnv::set("CUBE_GIT_TRANSPORT_LOCK_WAIT_LEASE_SECS", "1");
    let dir = tempfile::tempdir().unwrap();
    let _held = held_lock(dir.path());
    let runner = FakeRunner::new(vec![
        head_status_command(dir.path(), &head_status_output("worker-change", false, "", "", "")),
        unpushed_probe_command(dir.path(), "worker-change unpublished work\n"),
    ]);
    let prior = crate::store::ExpiredLease {
        workspace_id: "workspace".into(),
        lease_id: "expired-lease".into(),
        holder: Some("worker".into()),
        task: None,
        leased_at_epoch_s: None,
        lease_expires_at_epoch_s: None,
    };
    let result = reset_workspace_guarded(&runner, None, dir.path(), "main", Some(&prior));
    assert!(
        matches!(result, Err(CubeError::LeaseExpiredWorkspaceDirty { .. })),
        "{result:?}"
    );
    runner.assert_exhausted();
}

fn audit_text(root: &Path) -> String {
    std::fs::read_dir(root.join("audit"))
        .unwrap()
        .map(|file| std::fs::read_to_string(file.unwrap().path()).unwrap())
        .collect()
}

#[test]
fn uncontended_acquisition_does_not_emit_lock_wait_event() {
    let (dir, database) = with_database_path();
    let workspace = dir.path().join("workspace");
    drop(held_lock(&workspace));
    let inv = RealCommandRunner::invocation(&workspace, "jj", &["git", "fetch"]);
    let held = acquire_if_needed_with(&inv, None, Some(&database), None).unwrap();
    let err = acquire_if_needed_with(&inv, None, Some(&database), Some(Duration::ZERO))
        .err()
        .unwrap();
    assert!(matches!(err, CubeError::GitTransportLockTimeout { .. }));
    drop(held);
    let events = audit_text(dir.path());
    assert_eq!(events.matches("workspace.git_transport_lock_wait").count(), 1);
    assert!(events.contains("\"acquired\":false"));
}

#[test]
fn lease_leader_fetch_timeout_falls_back_to_cached_upstream() {
    let _backoff = ScopedTestConfigEnv::set("CUBE_NETWORK_RETRY_BACKOFF_MS", "0");
    let (dir, database) = with_database_path();
    let root = dir.path().join("workspaces");
    let workspace = root.join("mono-agent-001");
    drop(held_lock(&workspace));
    seed_mono_repo(&root, &database);
    let runner = FixtureRunner {
        fetch_timed_out: true,
        ..Default::default()
    };
    let result = run_with_dependencies(
        Cli::parse_from(["cube", "workspace", "lease", "mono", "--task", "leader-timeout-test"]),
        Some(&database),
        &runner,
    )
    .unwrap();
    assert!(result.payload["workspace"]["lease_id"].is_string());
    assert!(runner.fetches.get() >= 1);
    assert!(runner.checked_out.get());
    assert!(audit_text(dir.path()).contains("workspace.lease_reset_cached_upstream"));
}

struct HungStaleRecoveryRunner;
impl CommandRunner for HungStaleRecoveryRunner {
    fn run(&self, inv: &CommandInvocation) -> Result<String> {
        panic!("release recovery must run with a deadline: {inv:?}")
    }
    fn run_with_timeout(&self, inv: &CommandInvocation, timeout: Duration) -> Result<String> {
        let args: Vec<&str> = inv.args.iter().map(String::as_str).collect();
        match args.as_slice() {
            ["git", "fetch"] => Err(CubeError::CommandFailed {
                program: inv.program.clone(),
                args: inv.args.clone(),
                status: Some(1),
                stderr: "Error: The working copy is stale (not updated since operation abc123)".into(),
            }),
            ["workspace", "update-stale"] => {
                assert!(
                    timeout <= Duration::from_secs(15),
                    "expected release fetch deadline, got {timeout:?}"
                );
                let child = RealCommandRunner::invocation(&inv.cwd, "sh", &["-c", "exec sleep 60"]);
                RealCommandRunner
                    .run_with_timeout(&child, timeout)
                    .map_err(|err| match err {
                        CubeError::CommandTimedOut { timeout_secs, .. } => CubeError::CommandTimedOut {
                            program: inv.program.clone(),
                            args: inv.args.clone(),
                            timeout_secs,
                        },
                        other => other,
                    })
            }
            _ => panic!("unexpected invocation: {inv:?}"),
        }
    }
}

#[test]
fn release_bounds_hung_stale_recovery_to_release_deadline() {
    let _fallback_off = ScopedTestConfigEnv::set("CUBE_RELEASE_CACHED_UPSTREAM_FALLBACK", "0");
    let _backoff = ScopedTestConfigEnv::set("CUBE_NETWORK_RETRY_BACKOFF_MS", "0");
    let (dir, database) = with_database_path();
    let root = dir.path().join("workspaces");
    let workspace = root.join("mono-agent-001");
    drop(held_lock(&workspace));
    seed_mono_repo(&root, &database);
    let leased = run_with_dependencies(
        Cli::parse_from(["cube", "workspace", "lease", "mono", "--task", "stale-recovery-bound"]),
        Some(&database),
        &FixtureRunner::default(),
    )
    .unwrap();
    let lease = leased.payload["workspace"]["lease_id"].as_str().unwrap();

    let start = Instant::now();
    let outcome = run_with_dependencies(
        Cli::parse_from(["cube", "workspace", "release", "--lease", lease, "--force-reset"]),
        Some(&database),
        &HungStaleRecoveryRunner,
    )
    .unwrap();
    assert!(start.elapsed() < Duration::from_secs(20));
    assert_eq!(outcome.payload["reset_failed"], true);
    assert_eq!(outcome.payload["reset_failure"]["step"], "fetch");
    assert_eq!(outcome.payload["reset_failure"]["command"], "jj workspace update-stale");
    assert_eq!(outcome.payload["reset_failure"]["outcome"], "timeout");
    assert_eq!(outcome.payload["reset_failure"]["timed_out"], true);
    assert!(audit_text(dir.path()).contains("lease.released"));
}

struct BudgetExhaustingRecoveryRunner {
    initial_stderr: &'static str,
    delay: Duration,
    recovery_called: Cell<bool>,
}
impl CommandRunner for BudgetExhaustingRecoveryRunner {
    fn run(&self, inv: &CommandInvocation) -> Result<String> {
        panic!("recovery must not use unbounded run(): {inv:?}")
    }
    fn run_with_timeout(&self, inv: &CommandInvocation, _timeout: Duration) -> Result<String> {
        let args: Vec<&str> = inv.args.iter().map(String::as_str).collect();
        if matches!(
            args.as_slice(),
            ["workspace", "update-stale"] | ["git", "init", "--colocate"]
        ) {
            self.recovery_called.set(true);
            return Ok(String::new());
        }
        std::thread::sleep(self.delay);
        Err(CubeError::CommandFailed {
            program: inv.program.clone(),
            args: inv.args.clone(),
            status: Some(1),
            stderr: self.initial_stderr.into(),
        })
    }
}

#[test]
fn recovery_subprocesses_return_deadline_exceeded_when_budget_is_gone() {
    for (stderr, create_git, expected_args) in [
        (
            "Error: The working copy is stale (not updated since operation abc123)",
            false,
            vec!["workspace".to_string(), "update-stale".to_string()],
        ),
        (
            "Error: There is no jj repo in \".\"",
            true,
            vec!["git".to_string(), "init".to_string(), "--colocate".to_string()],
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        if create_git {
            std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        }
        let runner = BudgetExhaustingRecoveryRunner {
            initial_stderr: stderr,
            delay: Duration::from_millis(250),
            recovery_called: Cell::new(false),
        };
        let inv = RealCommandRunner::invocation(dir.path(), "jj", &["status"]);
        let deadline = Some(Instant::now() + Duration::from_millis(1150));
        let err = run_jj_within(&runner, None, &inv, deadline).unwrap_err();
        assert!(
            matches!(err, CubeError::DeadlineExceeded { ref args, .. } if args == &expected_args),
            "unexpected error for {expected_args:?}: {err:?}"
        );
        assert!(!runner.recovery_called.get());
    }
}

#[test]
fn contended_deadline_exit_records_lock_wait_event() {
    let (dir, database) = with_database_path();
    let workspace = dir.path().join("workspace");
    let _held = held_lock(&workspace);
    let inv = RealCommandRunner::invocation(&workspace, "jj", &["git", "fetch"]);

    // Already-expired deadline before trying the lock is not contended.
    let err = acquire_if_needed_with(
        &inv,
        Some(Instant::now()),
        Some(&database),
        Some(Duration::from_secs(300)),
    )
    .err()
    .unwrap();
    assert!(matches!(err, CubeError::DeadlineExceeded { .. }));
    assert!(!dir.path().join("audit").exists());

    // Deadline expiring after contention records the lock-wait event.
    let deadline = Some(Instant::now() + Duration::from_millis(1150));
    let err = acquire_if_needed_with(&inv, deadline, Some(&database), Some(Duration::from_secs(300)))
        .err()
        .unwrap();
    assert!(matches!(err, CubeError::DeadlineExceeded { .. }));
    let events = audit_text(dir.path());
    assert_eq!(events.matches("workspace.git_transport_lock_wait").count(), 1);
    assert!(events.contains("\"acquired\":false"));
}
