//! The registration reconcile against a real jj store (the retire-on-removal
//! command sequence is pinned by the remove and reconcile tests).

use std::path::{Path, PathBuf};

use tempfile::TempDir;

use crate::command_runner::{CommandRunner, RealCommandRunner};
use crate::metadata::{RepoRecord, WorkspaceCandidate};
use crate::store::Store;

use crate::app::jj_registrations::reconcile_jj_registrations;

use super::pr_bookmarks_tests::DeclaredJj;
use super::support::{audit_events, with_database_path};

struct Pool {
    dir: TempDir,
    database_path: PathBuf,
    source: PathBuf,
    workspace_root: PathBuf,
    runner: DeclaredJj,
}

impl Pool {
    fn new() -> Self {
        let (dir, database_path) = with_database_path();
        let config = dir.path().join("jj-config.toml");
        std::fs::write(
            &config,
            "[user]\nname = \"Cube Test\"\nemail = \"cube@example.invalid\"\n",
        )
        .unwrap();
        let binary = std::fs::canonicalize(std::env::var("BOSS_JJ_BIN").expect("Bazel must declare the jj binary"))
            .expect("declared jj binary exists");
        let source = dir.path().join("source");
        let workspace_root = dir.path().join("workspaces");
        std::fs::create_dir_all(&workspace_root).unwrap();
        let pool = Self {
            dir,
            database_path,
            source,
            workspace_root,
            runner: DeclaredJj { binary, config },
        };
        pool.jj(
            pool.dir.path(),
            &["git", "init", "--colocate", pool.source.to_str().unwrap()],
        );
        std::fs::write(pool.source.join("a.txt"), "a\n").unwrap();
        pool.jj(&pool.source, &["describe", "-m", "base"]);
        pool.jj(&pool.source, &["bookmark", "create", "main", "-r", "@"]);
        pool.jj(&pool.source, &["new", "main"]);
        pool.store()
            .upsert_repo(&RepoRecord {
                repo: "mono".to_string(),
                origin: "git@github.com:spinyfin/mono.git".to_string(),
                main_branch: "main".to_string(),
                workspace_root: pool.workspace_root.clone(),
                workspace_prefix: "mono-agent-".to_string(),
                source: Some(pool.source.clone()),
                clone_command: None,
            })
            .unwrap();
        pool
    }

    fn store(&self) -> Store {
        Store::open_at(&self.database_path).unwrap()
    }

    fn jj(&self, cwd: &Path, args: &[&str]) -> String {
        self.runner
            .run(&RealCommandRunner::invocation(cwd, "jj", args))
            .unwrap_or_else(|e| panic!("jj {args:?} in {}: {e}", cwd.display()))
    }

    fn add_workspace(&self, path: &Path) {
        let name = path.file_name().unwrap().to_str().unwrap();
        self.jj(
            &self.source,
            &["workspace", "add", path.to_str().unwrap(), "--name", name, "-r", "main"],
        );
    }

    fn registrations(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .jj(&self.source, &["--ignore-working-copy", "workspace", "list"])
            .lines()
            .filter_map(|line| line.split_once(": ").map(|(name, _)| name.to_string()))
            .collect();
        names.sort();
        names
    }
}

#[test]
fn reconcile_salvages_then_forgets_only_registrations_cube_does_not_know() {
    let _env = super::support::ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let pool = Pool::new();
    let known = pool.workspace_root.join("mono-agent-001");
    let undiscovered = pool.workspace_root.join("mono-agent-002");
    let stale = pool.workspace_root.join("mono-agent-091");
    let stale_with_work = pool.dir.path().join("board-baseline");
    for path in [&known, &undiscovered, &stale, &stale_with_work] {
        pool.add_workspace(path);
    }
    std::fs::write(stale_with_work.join("work.txt"), "keep me\n").unwrap();
    pool.jj(&stale_with_work, &["describe", "-m", "unpublished work"]);
    std::fs::remove_dir_all(&stale).unwrap();
    std::fs::remove_dir_all(&stale_with_work).unwrap();
    // A registry row is what makes a workspace cube's, directory or not.
    pool.store()
        .sync_workspaces(
            "mono",
            &[WorkspaceCandidate {
                workspace_id: "mono-agent-001".to_string(),
                workspace_path: known.clone(),
            }],
        )
        .unwrap();
    std::fs::remove_dir_all(&known).unwrap();

    let forgotten = reconcile_jj_registrations(&pool.runner, &pool.store(), Some(&pool.database_path), None);

    assert_eq!(forgotten, 2);
    assert_eq!(pool.registrations(), ["default", "mono-agent-001", "mono-agent-002"]);
    let events = audit_events(&pool.dir);
    let salvaged: Vec<(&str, Option<&str>)> = events
        .iter()
        .filter(|event| event["event"] == "workspace.jj_registration_forgotten")
        .map(|event| (event["workspace_id"].as_str().unwrap(), event["salvaged_to"].as_str()))
        .collect();
    let record = salvaged
        .iter()
        .find(|(id, _)| *id == "board-baseline")
        .and_then(|(_, path)| *path)
        .expect("the unpublished work was salvaged");
    let patches: String = std::fs::read_dir(Path::new(record).join("patches"))
        .unwrap()
        .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap())
        .collect();
    assert!(patches.contains("+keep me"), "{patches}");
    assert!(
        salvaged.contains(&("mono-agent-091", None)),
        "nothing to salvage for the empty one: {salvaged:?}"
    );
}

#[test]
fn reconcile_keeps_quarantine_removing_and_busy_registrations() {
    let _env = super::support::ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let pool = Pool::new();
    for (id, held_dir) in [
        ("mono-agent-010", ".quarantine-mono-agent-010-old"),
        ("mono-agent-011", ".removing-mono-agent-011"),
    ] {
        let path = pool.workspace_root.join(id);
        pool.add_workspace(&path);
        std::fs::rename(&path, pool.workspace_root.join(held_dir)).unwrap();
    }
    let busy = pool.workspace_root.join("mono-agent-012");
    pool.add_workspace(&busy);
    std::fs::remove_dir_all(&busy).unwrap();
    let lock =
        crate::lock::RepoLock::acquire(&crate::app::util::repo_lock_path("mono", Some(&pool.database_path)).unwrap())
            .unwrap();
    assert_eq!(
        reconcile_jj_registrations(&pool.runner, &pool.store(), Some(&pool.database_path), None),
        0
    );
    drop(lock);
    assert_eq!(
        reconcile_jj_registrations(&pool.runner, &pool.store(), Some(&pool.database_path), None),
        1
    );
    assert_eq!(pool.registrations(), ["default", "mono-agent-010", "mono-agent-011"]);
}

#[test]
fn reconcile_keeps_failed_and_over_limit_salvage_and_custom_primary() {
    let _env = super::support::ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    use super::support::{ExpectedCommand, FakeRunner, retire_probe_and_forget_commands};
    let pool = Pool::new();
    let list = || {
        ExpectedCommand::ok(
            pool.source.clone(),
            "jj",
            &["--ignore-working-copy", "workspace", "list"],
            "source-checkout: abc
mono-agent-099: def
",
        )
    };
    let primary = || {
        ExpectedCommand::ok(
            pool.source.clone(),
            "jj",
            &[
                "--ignore-working-copy",
                "log",
                "--no-graph",
                "-r",
                "@",
                "-T",
                "working_copies",
            ],
            "source-checkout@",
        )
    };
    for over_limit in [false, true] {
        let mut probe = retire_probe_and_forget_commands(&pool.workspace_root, "mono-agent-099").remove(0);
        probe.cwd = pool.source.clone();
        probe.result = if over_limit {
            Ok((0..=crate::app::salvage::SALVAGE_COMMIT_LIMIT)
                .map(|n| format!("change{n}\tcommit{n}\twork\n"))
                .collect())
        } else {
            Err(crate::app::errors::CubeError::InvalidArgument(
                "salvage read failed".into(),
            ))
        };
        let runner = FakeRunner::new(vec![list(), primary(), probe]);
        assert_eq!(
            reconcile_jj_registrations(&runner, &pool.store(), Some(&pool.database_path), None),
            0
        );
        runner.assert_exhausted();
    }
}

#[test]
fn sync_retires_deleted_free_row_before_pruning() {
    let _env = super::support::ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let pool = Pool::new();
    let path = pool.workspace_root.join("mono-agent-099");
    pool.add_workspace(&path);
    std::fs::write(path.join("work.txt"), "free workspace work\n").unwrap();
    pool.jj(&path, &["describe", "-m", "free work"]);
    let mut store = pool.store();
    store
        .sync_workspaces(
            "mono",
            &[WorkspaceCandidate {
                workspace_id: "mono-agent-099".into(),
                workspace_path: path.clone(),
            }],
        )
        .unwrap();
    std::fs::remove_dir_all(&path).unwrap();
    let _lock =
        crate::lock::RepoLock::acquire(&crate::app::util::repo_lock_path("mono", Some(&pool.database_path)).unwrap())
            .unwrap();
    crate::app::provision::sync_workspaces(&pool.runner, &mut store, Some(&pool.database_path), "mono", &[]).unwrap();
    assert_eq!(pool.registrations(), ["default"]);
    assert!(store.list_workspaces("mono").unwrap().is_empty());
    let salvaged = crate::app::salvage::list_salvage_records(Some(&pool.database_path), Some("mono"), None).unwrap();
    assert!(
        salvaged
            .iter()
            .any(|record| record.manifest.commits.iter().any(|c| c.description == "free work"))
    );
}

#[test]
fn mint_skips_highest_registration_kept_for_recovery() {
    let _env = super::support::ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let pool = Pool::new();
    let path = pool.workspace_root.join("mono-agent-099");
    pool.add_workspace(&path);
    std::fs::remove_dir_all(&path).unwrap();
    let repo = pool.store().get_repo("mono").unwrap().unwrap();
    let candidate =
        crate::app::provision::auto_create_workspace(&pool.runner, Some(&pool.database_path), &repo, &[], &mut None)
            .unwrap();
    assert_eq!(candidate.workspace_id, "mono-agent-100");
    assert!(pool.registrations().iter().any(|id| id == "mono-agent-099"));
}

#[test]
fn repo_purge_retires_directory_without_registry_row() {
    let _env = super::support::ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    use clap::Parser;
    let pool = Pool::new();
    let path = pool.workspace_root.join("mono-agent-099");
    pool.add_workspace(&path);
    std::fs::write(path.join("work.txt"), "orphan work\n").unwrap();
    pool.jj(&path, &["describe", "-m", "orphan work"]);
    crate::app::dispatch::run_with_dependencies(
        crate::cli::Cli::parse_from(["cube", "repo", "remove", "mono", "--purge-workspaces"]),
        Some(&pool.database_path),
        &pool.runner,
    )
    .unwrap();
    assert_eq!(pool.registrations(), ["default"]);
    assert!(pool.store().get_repo("mono").unwrap().is_none());
    let salvaged = crate::app::salvage::list_salvage_records(Some(&pool.database_path), Some("mono"), None).unwrap();
    assert!(
        salvaged
            .iter()
            .any(|record| record.manifest.commits.iter().any(|c| c.description == "orphan work"))
    );
}

#[test]
fn disabled_reconcile_never_reads_or_forgets_registrations() {
    let _config = super::reclaim_tests::ConfigGuard::new("[pool]\nreconcile-jj-workspaces = false\n");
    let pool = Pool::new();
    let runner = super::support::FakeRunner::default();
    assert_eq!(
        reconcile_jj_registrations(&runner, &pool.store(), Some(&pool.database_path), None),
        0
    );
    runner.assert_exhausted();
}

#[test]
fn lookup_keeps_missing_registration_while_repo_busy_or_lease_active() {
    let _env = super::support::ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let pool = Pool::new();
    let path = pool.workspace_root.join("mono-agent-099");
    pool.add_workspace(&path);
    let mut store = pool.store();
    store
        .sync_workspaces(
            "mono",
            &[WorkspaceCandidate {
                workspace_id: "mono-agent-099".into(),
                workspace_path: path.clone(),
            }],
        )
        .unwrap();
    std::fs::remove_dir_all(&path).unwrap();
    let lock =
        crate::lock::RepoLock::acquire(&crate::app::util::repo_lock_path("mono", Some(&pool.database_path)).unwrap())
            .unwrap();
    let runner = super::support::FakeRunner::default();
    assert!(
        crate::app::provision::find_workspace_record(&runner, &mut store, Some(&pool.database_path), &path,)
            .unwrap()
            .is_none()
    );
    assert!(store.get_workspace_by_path(&path).unwrap().is_some());
    drop(lock);
    store
        .claim_workspace("mono", "worker", "work", "lease", 1, None, None)
        .unwrap()
        .unwrap();
    assert!(
        crate::app::provision::find_workspace_record(&runner, &mut store, Some(&pool.database_path), &path,)
            .unwrap()
            .is_none()
    );
    runner.assert_exhausted();
    assert!(store.get_workspace_by_path(&path).unwrap().is_some());
    assert!(pool.registrations().contains(&"mono-agent-099".to_string()));
}

#[test]
fn expired_retirement_deadline_keeps_registration_without_starting_commands() {
    let _env = super::support::ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let pool = Pool::new();
    let path = pool.workspace_root.join("mono-agent-099");
    pool.add_workspace(&path);
    std::fs::remove_dir_all(&path).unwrap();
    let _lock =
        crate::lock::RepoLock::acquire(&crate::app::util::repo_lock_path("mono", Some(&pool.database_path)).unwrap())
            .unwrap();
    let runner = super::support::FakeRunner::default();
    let record = crate::app::jj_registrations::unregistered_record("mono", "mono-agent-099", path);
    assert!(!crate::app::jj_registrations::retire_registration_within(
        &runner,
        &pool.store(),
        Some(&pool.database_path),
        &record,
        std::time::Instant::now(),
    ));
    runner.assert_exhausted();
    assert!(pool.registrations().contains(&"mono-agent-099".to_string()));
}

#[test]
fn repo_purge_can_retry_failed_orphan_retirement() {
    use crate::command_runner::CommandInvocation;
    use clap::Parser;
    struct FailSalvage<'a>(&'a DeclaredJj);
    impl CommandRunner for FailSalvage<'_> {
        fn run(&self, invocation: &CommandInvocation) -> crate::app::errors::Result<String> {
            if invocation.args.iter().any(|arg| arg.contains("\"mono-agent-099\"@")) {
                return Err(crate::app::errors::CubeError::InvalidArgument(
                    "salvage unavailable".into(),
                ));
            }
            self.0.run(invocation)
        }
    }
    let _env = super::support::ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let pool = Pool::new();
    for id in ["mono-agent-098", "mono-agent-099"] {
        pool.add_workspace(&pool.workspace_root.join(id));
    }
    let command = || crate::cli::Cli::parse_from(["cube", "repo", "remove", "mono", "--purge-workspaces"]);
    let first =
        crate::app::dispatch::run_with_dependencies(command(), Some(&pool.database_path), &FailSalvage(&pool.runner))
            .unwrap();
    assert_eq!(first.payload["removed"], false);
    assert_eq!(
        first.payload["kept_registrations"],
        serde_json::json!(["mono-agent-099"])
    );
    assert!(pool.store().get_repo("mono").unwrap().is_some());
    let rows = pool.store().list_workspaces("mono").unwrap();
    assert_eq!(
        rows.iter().map(|row| row.workspace_id.as_str()).collect::<Vec<_>>(),
        ["mono-agent-099"]
    );
    let second =
        crate::app::dispatch::run_with_dependencies(command(), Some(&pool.database_path), &pool.runner).unwrap();
    assert_eq!(second.payload["removed"], true);
    assert_eq!(pool.registrations(), ["default"]);
}

#[test]
fn repo_purge_succeeds_when_registration_already_forgotten_or_never_created() {
    use clap::Parser;
    let _env = super::support::ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let pool = Pool::new();

    // Already-forgotten workspace with a registry row.
    let forgotten_path = pool.workspace_root.join("mono-agent-098");
    pool.add_workspace(&forgotten_path);
    pool.jj(
        &pool.source,
        &["--ignore-working-copy", "workspace", "forget", "mono-agent-098"],
    );
    // Broken-empty husk never attached to the shared jj store.
    let husk_path = pool.workspace_root.join("mono-agent-099");
    std::fs::create_dir_all(&husk_path).unwrap();

    pool.store()
        .sync_workspaces(
            "mono",
            &[
                WorkspaceCandidate {
                    workspace_id: "mono-agent-098".into(),
                    workspace_path: forgotten_path.clone(),
                },
                WorkspaceCandidate {
                    workspace_id: "mono-agent-099".into(),
                    workspace_path: husk_path.clone(),
                },
            ],
        )
        .unwrap();

    let result = crate::app::dispatch::run_with_dependencies(
        crate::cli::Cli::parse_from(["cube", "repo", "remove", "mono", "--purge-workspaces"]),
        Some(&pool.database_path),
        &pool.runner,
    )
    .unwrap();
    assert_eq!(result.payload["removed"], true);
    assert_eq!(result.payload["kept_registrations"], serde_json::json!([]));
    assert!(pool.store().get_repo("mono").unwrap().is_none());
    assert_eq!(pool.registrations(), ["default"]);
}

#[test]
fn repo_purge_fails_closed_when_listing_store_fails() {
    use crate::command_runner::CommandInvocation;
    use clap::Parser;
    struct FailList;
    impl CommandRunner for FailList {
        fn run(&self, invocation: &CommandInvocation) -> crate::app::errors::Result<String> {
            if invocation.args.windows(2).any(|w| w == ["workspace", "list"]) {
                return Err(crate::app::errors::CubeError::InvalidArgument(
                    "store unavailable".into(),
                ));
            }
            panic!("unexpected command: {invocation:?}");
        }
    }
    let _env = super::support::ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let pool = Pool::new();
    let path = pool.workspace_root.join("mono-agent-099");
    pool.add_workspace(&path);

    let result = crate::app::dispatch::run_with_dependencies(
        crate::cli::Cli::parse_from(["cube", "repo", "remove", "mono", "--purge-workspaces"]),
        Some(&pool.database_path),
        &FailList,
    )
    .unwrap();
    assert_eq!(result.payload["removed"], false);
    assert_eq!(
        result.payload["kept_registrations"],
        serde_json::json!(["mono-agent-099"])
    );
    assert!(pool.store().get_repo("mono").unwrap().is_some());
}

#[test]
fn find_workspace_record_uses_fast_path_and_skips_unrelated_busy_repo() {
    let _env = super::support::ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let pool = Pool::new();
    let mut store = pool.store();
    // Second repo sharing the exact same workspace_root (the default layout).
    store
        .upsert_repo(&RepoRecord {
            repo: "alpha".to_string(),
            origin: "git@github.com:spinyfin/alpha.git".to_string(),
            main_branch: "main".to_string(),
            workspace_root: pool.workspace_root.clone(),
            workspace_prefix: "alpha-agent-".to_string(),
            source: None,
            clone_command: None,
        })
        .unwrap();

    let registered = pool.workspace_root.join("mono-agent-001");
    std::fs::create_dir_all(registered.join(".jj")).unwrap();
    store
        .sync_workspaces(
            "mono",
            &[WorkspaceCandidate {
                workspace_id: "mono-agent-001".into(),
                workspace_path: registered.clone(),
            }],
        )
        .unwrap();

    // Fast path: existing registered workspace succeeds without acquiring any
    // repo lock or spawning any subprocess.
    let alpha_lock =
        crate::lock::RepoLock::acquire(&crate::app::util::repo_lock_path("alpha", Some(&pool.database_path)).unwrap())
            .unwrap();
    let mono_lock =
        crate::lock::RepoLock::acquire(&crate::app::util::repo_lock_path("mono", Some(&pool.database_path)).unwrap())
            .unwrap();
    let runner = super::support::FakeRunner::default();
    let found =
        crate::app::provision::find_workspace_record(&runner, &mut store, Some(&pool.database_path), &registered)
            .unwrap()
            .expect("registered workspace should hit read-only fast path");
    assert_eq!(found.workspace_id, "mono-agent-001");
    runner.assert_exhausted();
    drop(mono_lock);

    // Multi-repo fallback: `alpha` is still locked (and sorts before `mono`),
    // yet an undiscovered `mono` workspace must still be discovered.
    let undiscovered = pool.workspace_root.join("mono-agent-002");
    std::fs::create_dir_all(undiscovered.join(".jj")).unwrap();
    let found =
        crate::app::provision::find_workspace_record(&runner, &mut store, Some(&pool.database_path), &undiscovered)
            .unwrap()
            .expect("busy unrelated repo must not block mono discovery");
    assert_eq!(found.workspace_id, "mono-agent-002");
    runner.assert_exhausted();
    drop(alpha_lock);
}

#[test]
fn reconcile_salvages_manual_workspaces_with_slash_and_metacharacters() {
    let _env = super::support::ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let pool = Pool::new();

    for (name, dir_name, file, msg) in [
        ("feat/foo", "manual-slash", "slash.txt", "slash work"),
        ("my:ws name", "manual-meta", "meta.txt", "metachar work"),
    ] {
        let path = pool.dir.path().join(dir_name);
        pool.jj(
            &pool.source,
            &["workspace", "add", path.to_str().unwrap(), "--name", name, "-r", "main"],
        );
        std::fs::write(path.join(file), format!("{msg}\n")).unwrap();
        pool.jj(&path, &["describe", "-m", msg]);
        std::fs::remove_dir_all(&path).unwrap();
    }

    let forgotten = reconcile_jj_registrations(&pool.runner, &pool.store(), Some(&pool.database_path), None);
    assert_eq!(forgotten, 2);
    assert_eq!(pool.registrations(), ["default"]);

    let records = crate::app::salvage::list_salvage_records(Some(&pool.database_path), Some("mono"), None).unwrap();
    let ids: Vec<&str> = records.iter().map(|r| r.manifest.workspace_id.as_str()).collect();
    assert!(ids.contains(&"feat/foo"), "missing feat/foo in {ids:?}");
    assert!(ids.contains(&"my:ws name"), "missing my:ws name in {ids:?}");

    let repo_salvage_dir = crate::app::salvage::salvage_dir(Some(&pool.database_path))
        .unwrap()
        .join("mono");
    for record in &records {
        assert_eq!(
            record.path.parent(),
            Some(repo_salvage_dir.as_path()),
            "salvage record must sit directly under salvage/<repo>/: {}",
            record.path.display()
        );
    }

    // Past the 1-hour partial-debris grace period, well within the 30-day TTL:
    // orphan GC must keep both records intact.
    let two_hours_later = crate::app::util::current_epoch_s().unwrap() + 7200;
    assert_eq!(
        crate::app::salvage::gc_aged_salvage_records(Some(&pool.database_path), two_hours_later),
        0
    );
    let after_gc = crate::app::salvage::list_salvage_records(Some(&pool.database_path), Some("mono"), None).unwrap();
    assert_eq!(after_gc.len(), 2);
}

#[test]
fn failed_forget_discards_salvage_record() {
    use crate::command_runner::CommandInvocation;
    struct FailForget<'a>(&'a DeclaredJj);
    impl CommandRunner for FailForget<'_> {
        fn run(&self, invocation: &CommandInvocation) -> crate::app::errors::Result<String> {
            if invocation.args.windows(2).any(|w| w == ["workspace", "forget"]) {
                return Err(crate::app::errors::CubeError::InvalidArgument(
                    "forget timed out".into(),
                ));
            }
            self.0.run(invocation)
        }
    }
    let _env = super::support::ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let pool = Pool::new();
    let path = pool.dir.path().join("stale-with-work");
    pool.add_workspace(&path);
    std::fs::write(path.join("work.txt"), "do not duplicate\n").unwrap();
    pool.jj(&path, &["describe", "-m", "unpublished"]);
    std::fs::remove_dir_all(&path).unwrap();

    let forgotten = reconcile_jj_registrations(
        &FailForget(&pool.runner),
        &pool.store(),
        Some(&pool.database_path),
        None,
    );
    assert_eq!(forgotten, 0);
    assert!(pool.registrations().contains(&"stale-with-work".to_string()));
    let records = crate::app::salvage::list_salvage_records(Some(&pool.database_path), Some("mono"), None).unwrap();
    assert!(
        records.is_empty(),
        "failed forget must discard the salvage record instead of leaking copies"
    );
}

#[test]
fn registered_workspace_ids_respects_kill_switch_and_degrades_on_error() {
    let pool = Pool::new();
    let repo = pool.store().get_repo("mono").unwrap().unwrap();

    {
        let _config = super::reclaim_tests::ConfigGuard::new("[pool]\nreconcile-jj-workspaces = false\n");
        let runner = super::support::FakeRunner::default();
        let ids =
            crate::app::jj_registrations::registered_workspace_ids(&runner, Some(&pool.database_path), &repo).unwrap();
        assert!(ids.is_empty());
        runner.assert_exhausted();
    }

    let _env = super::support::ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let runner = super::support::FakeRunner::new(vec![super::support::ExpectedCommand::failing(
        pool.source.clone(),
        "jj",
        &["--ignore-working-copy", "workspace", "list"],
        "store busy",
    )]);
    let ids =
        crate::app::jj_registrations::registered_workspace_ids(&runner, Some(&pool.database_path), &repo).unwrap();
    assert!(ids.is_empty());
    runner.assert_exhausted();
}
