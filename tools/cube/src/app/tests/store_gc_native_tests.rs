//! End-to-end verification of native shared-store upkeep (`jj op abandon` +
//! `jj util gc`) against isolated fixtures on every supported jj version
//! (0.26 and 0.46).
use super::*;
use std::cell::RefCell;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::{Child, Command, Output, Stdio};
use std::sync::Mutex;

use crate::app::repo::run_repo_with_process_table;
use crate::app::store_gc::{
    CONCURRENT_RETRY_SECS, Collection, DEFAULT_KEEP, OP_LOG_TEMPLATE, StoreGcOutcome, measure_op_store,
    store_gc_attention, store_gc_due, store_gc_last_at_key,
};
use crate::app::store_gc_quiet::PerStoreQuietInTest;
use crate::app::tests::store_gc_tests::make_pool_gc_due;
use crate::app::tests::support::{EXCLUSIVE_GATE_WAIT, FAKE_CUBE_EXECUTABLE, audit_events};
use crate::cli::Command as CliCommand;
use workspace_procs_testing::{StaticProcessTable, fake_process};

const QUIET_WAIT: Duration = Duration::from_secs(5);

/// Any leftover `cube-rewrite-*` scratch directories in `.jj`. Native upkeep
/// must never create one.
fn scratch_dirs(f: &Fixture) -> Vec<PathBuf> {
    fs::read_dir(f.root.join(".jj"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.file_name().unwrap().to_string_lossy().starts_with("cube-rewrite-"))
        .collect()
}

fn git(f: &Fixture, args: &[&str]) -> Result<String> {
    f.runner.run(&RealCommandRunner::invocation(&f.root, "git", args))
}

fn worker_log(f: &Fixture) -> String {
    if newer_jj() {
        f.jj(&f.ws, &["workspace", "update-stale"]);
    }
    f.jj(&f.ws, &["log", "-r", "all()", "--no-graph", "-T", "description"])
}

/// Real `jj` runner that also records detached `cube repo gc` spawns (without
/// re-executing the test binary) and optionally ages `op log` entries at or
/// below `cut` past `DEFAULT_KEEP`.
struct TriggerRunner<'a> {
    f: &'a Fixture,
    cut: Option<String>,
    spawns: RefCell<Vec<CommandInvocation>>,
}

impl<'a> TriggerRunner<'a> {
    fn new(f: &'a Fixture, cut: Option<String>) -> Self {
        Self {
            f,
            cut,
            spawns: RefCell::new(Vec::new()),
        }
    }
}

impl CommandRunner for TriggerRunner<'_> {
    fn run(&self, invocation: &CommandInvocation) -> Result<String> {
        self.run_with_timeout(invocation, Duration::from_secs(60))
    }

    fn run_with_timeout(&self, invocation: &CommandInvocation, timeout: Duration) -> Result<String> {
        let mut invocation = invocation.clone();
        if invocation.program == "jj" {
            invocation
                .env
                .push(("CUBE_DATA_DIR".into(), self.f._dir.path().display().to_string()));
        }
        let output = self.f.runner.run_with_timeout(&invocation, timeout)?;
        if invocation.args.iter().any(|arg| arg == OP_LOG_TEMPLATE)
            && let Some(cut) = &self.cut
        {
            // Keep the real DAG and age `cut` (and everything older) past the
            // three-day keep window while keeping newer operations within it.
            let now = crate::app::util::current_epoch_s().unwrap();
            let old = now - (DEFAULT_KEEP.as_secs() as i64) - 600;
            let mut seen_cut = false;
            return Ok(output
                .lines()
                .map(|line| {
                    let (id, _) = line.split_once(' ').expect("operation id and timestamp");
                    if id == cut {
                        seen_cut = true;
                    }
                    let ended = if seen_cut { old } else { now };
                    format!("{id} {ended}\n")
                })
                .collect());
        }
        Ok(output)
    }

    fn cube_executable(&self) -> Result<PathBuf> {
        Ok(PathBuf::from(FAKE_CUBE_EXECUTABLE))
    }

    fn spawn_detached(&self, invocation: &CommandInvocation) -> Result<u32> {
        self.spawns.borrow_mut().push(invocation.clone());
        Ok(4242)
    }
}

/// A real stock `jj` command paused in `JJ_EDITOR` after loading the store so
/// the test can deterministically overlap it with `jj util gc`.
struct PausedStockJj {
    child: Option<Child>,
    release: PathBuf,
}

impl PausedStockJj {
    fn start(f: &Fixture, message: &str) -> Self {
        let ready = f._dir.path().join("stock-jj-ready");
        let release = f._dir.path().join("stock-jj-release");
        let editor = f._dir.path().join("stock-jj-editor");
        let _ = fs::remove_file(&ready);
        let _ = fs::remove_file(&release);
        fs::write(
            &editor,
            format!(
                "#!/bin/sh\nprintf '{message}\\n' > \"$1\"\n: > \"$CUBE_TEST_EDITOR_READY\"\nwhile [ ! -e \"$CUBE_TEST_EDITOR_RELEASE\" ]; do sleep 0.01; done\n"
            ),
        )
        .unwrap();
        fs::set_permissions(&editor, fs::Permissions::from_mode(0o700)).unwrap();
        let child = Command::new(&f.runner.binary)
            .args(["--ignore-working-copy", "describe", "-r", "feat"])
            .current_dir(&f.ws)
            .env("JJ_CONFIG", &f.runner.config)
            .env("JJ_EDITOR", &editor)
            .env("CUBE_TEST_EDITOR_READY", &ready)
            .env("CUBE_TEST_EDITOR_RELEASE", &release)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut paused = Self {
            child: Some(child),
            release,
        };
        let started = Instant::now();
        while !ready.exists() {
            if let Some(status) = paused.child.as_mut().unwrap().try_wait().unwrap() {
                let output = paused.child.take().unwrap().wait_with_output().unwrap();
                panic!(
                    "stock jj exited before opening its editor: {status}: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            assert!(started.elapsed() < Duration::from_secs(30), "editor did not start");
            std::thread::sleep(Duration::from_millis(10));
        }
        paused
    }

    fn pid(&self) -> i32 {
        self.child.as_ref().unwrap().id() as i32
    }

    fn publish(mut self) -> Output {
        fs::write(&self.release, b"").unwrap();
        self.child.take().unwrap().wait_with_output().unwrap()
    }
}

impl Drop for PausedStockJj {
    fn drop(&mut self) {
        let _ = fs::write(&self.release, b"");
        if let Some(mut child) = self.child.take() {
            let _ = child.wait();
        }
    }
}

/// Set up a real repo registered in a cube database with an upstream remote
/// and a pooled workspace ready for `cube workspace lease` and `cube repo gc`.
fn registered_fixture(repo_name: &str) -> (Fixture, PathBuf) {
    let f = Fixture::with_ws_path(&format!("pool/{repo_name}-agent-001"));
    let upstream = f._dir.path().join("upstream");
    f.jj(
        f._dir.path(),
        &[
            "git",
            "clone",
            "--colocate",
            f.root.to_str().unwrap(),
            upstream.to_str().unwrap(),
        ],
    );
    f.jj(&f.root, &["git", "remote", "add", "origin", upstream.to_str().unwrap()]);
    f.jj(&f.ws, &["new", "main"]);

    let database = f._dir.path().join("state.db");
    let record = RepoRecord {
        repo: repo_name.into(),
        origin: upstream.display().to_string(),
        main_branch: "main".into(),
        workspace_root: f._dir.path().join("pool"),
        workspace_prefix: format!("{repo_name}-agent-"),
        source: Some(f.root.clone()),
        clone_command: None,
    };
    let store = Store::open_at(&database).unwrap();
    store.upsert_repo(&record).unwrap();
    let binary = fs::canonicalize(std::env::var("BOSS_JJ_BIN").unwrap()).unwrap();
    let under_test = git_utils::jj_compat::detected_version(binary.as_os_str()).unwrap().0;
    store
        .set_pool_metadata_i(
            &crate::app::store_gc_integrity::oldest_client_key(repo_name),
            i64::from(under_test),
        )
        .unwrap();
    (f, database)
}

#[test]
fn grown_store_upkeep_triggered_by_lease_reclaims_disk_and_preserves_work() {
    let _env = crate::app::tests::support::ENV_MUTEX
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _per_store = PerStoreQuietInTest::set(true);
    let (f, database) = registered_fixture("mono");

    // Grow the store with many operations, including worker commits and
    // bookmarks both before and after the three-day keep cut.
    f.jj(&f.ws, &["new", "feat", "-m", "worker pre-cut commit"]);
    fs::write(f.ws.join("pre_cut.txt"), "pre-cut work\n").unwrap();
    f.jj(&f.ws, &["bookmark", "create", "worker-pre-cut", "-r", "@"]);
    for i in 0..45 {
        let target = if i % 2 == 0 { "main" } else { "feat" };
        f.jj(
            &f.ws,
            &[
                "--ignore-working-copy",
                "bookmark",
                "set",
                "churn",
                "--allow-backwards",
                "-r",
                target,
            ],
        );
    }
    let cut = head_id(&f).trim().to_owned();

    // Keep several operations inside the three-day window after the cut.
    f.jj(&f.ws, &["new", "worker-pre-cut", "-m", "worker post-cut commit"]);
    fs::write(f.ws.join("post_cut.txt"), "post-cut work\n").unwrap();
    f.jj(&f.ws, &["bookmark", "create", "worker-post-cut", "-r", "@"]);
    for i in 0..8 {
        let target = if i % 2 == 0 { "main" } else { "feat" };
        f.jj(
            &f.ws,
            &[
                "--ignore-working-copy",
                "bookmark",
                "set",
                "recent-churn",
                "--allow-backwards",
                "-r",
                target,
            ],
        );
    }
    // Reset the pooled workspace to main so the real lease reuses it cleanly.
    f.jj(&f.ws, &["new", "main"]);

    let before = measure_op_store(&f.root);
    assert!(before.operations >= 55, "expected grown store, got {before:?}");

    // Trigger upkeep through the real `cube workspace lease` pool-GC path.
    make_pool_gc_due(&database);
    let trigger_runner = TriggerRunner::new(&f, Some(cut.clone()));
    let leased = run_fixture_workspace(
        Cli::parse_from(["cube", "workspace", "lease", "mono", "--task", "trigger-upkeep"]),
        Some(&database),
        &trigger_runner,
        &no_processes(),
    )
    .expect("lease succeeds and triggers store upkeep");
    assert_eq!(leased.payload["workspace"]["workspace_id"], "mono-agent-001");
    let spawns = trigger_runner.spawns.borrow().clone();
    assert_eq!(spawns.len(), 1, "expected one detached upkeep request: {spawns:?}");
    assert_eq!(spawns[0].args, ["repo", "gc", "mono"]);

    // Execute the exact `cube repo gc mono` command the lease scheduled.
    let cli = Cli::parse_from(std::iter::once("cube").chain(spawns[0].args.iter().map(String::as_str)));
    let CliCommand::Repo { command } = cli.command else {
        panic!("expected repo command");
    };
    let gc_result = run_repo_with_process_table(command, Some(&database), &trigger_runner, None, None, &no_processes())
        .expect("native store upkeep succeeds");

    let report = &gc_result.payload["store_gc"];
    let after = measure_op_store(&f.root);
    eprintln!(
        "native upkeep reclaimed op_store: {} ops / {} views / {} bytes -> {} ops / {} views / {} bytes",
        before.operations, before.views, before.bytes, after.operations, after.views, after.bytes
    );
    assert_eq!(report["collection"], "immediate");
    assert_eq!(report["abandoned_through"], cut);
    assert!(
        after.bytes < before.bytes,
        "op store bytes must shrink: before={before:?}, after={after:?}"
    );
    assert!(
        after.operations < before.operations && after.views < before.views,
        "abandoned operations and views must be deleted: before={before:?}, after={after:?}"
    );
    assert_eq!(
        scratch_dirs(&f),
        Vec::<PathBuf>::new(),
        "native upkeep creates no scratch rewrite directories"
    );
    assert_eq!(crate::app::store_gc::count_op_heads(&f.root).unwrap(), 1);
    assert!(!quarantine_marker_exists(&database));

    // Abandoned cut is gone from `jj op log`, while post-cut history loads.
    let op_ids = f.jj(
        &f.root,
        &[
            "--ignore-working-copy",
            "op",
            "log",
            "--no-graph",
            "-T",
            "id ++ \"\\n\"",
        ],
    );
    assert!(!op_ids.lines().any(|id| id == cut), "cut must be abandoned");
    assert!(op_ids.lines().count() >= 8, "kept window must remain");

    // Both pre-cut and post-cut worker commits, files, and bookmarks survive.
    let all_log = f.jj(
        &f.root,
        &[
            "--ignore-working-copy",
            "log",
            "-r",
            "all()",
            "--no-graph",
            "-T",
            "description ++ \"\\n\"",
        ],
    );
    assert!(all_log.contains("worker pre-cut commit"), "{all_log}");
    assert!(all_log.contains("worker post-cut commit"), "{all_log}");
    assert_eq!(
        f.jj(
            &f.root,
            &[
                "--ignore-working-copy",
                "file",
                "show",
                "pre_cut.txt",
                "-r",
                "worker-pre-cut"
            ]
        ),
        "pre-cut work"
    );
    assert_eq!(
        f.jj(
            &f.root,
            &[
                "--ignore-working-copy",
                "file",
                "show",
                "post_cut.txt",
                "-r",
                "worker-post-cut"
            ]
        ),
        "post-cut work"
    );
    // Store still rebuilds a fresh index and serves secondary workspaces.
    f.jj(&f.root, &["--ignore-working-copy", "debug", "reindex"]);
    if newer_jj() {
        f.jj(&f.ws, &["workspace", "update-stale"]);
    }
    assert!(f.conflicted().is_empty(), "no bookmark conflicts: {}", f.conflicted());
    f.jj(&f.ws, &["status"]);
}

#[test]
fn stock_jj_command_running_during_collection_preserves_repo_and_worker_changes() {
    let (f, database) = native_fixture();
    for i in 0..20 {
        f.jj(&f.ws, &["describe", "-m", &format!("history {i}")]);
    }
    let before = measure_op_store(&f.root);
    let paused = Mutex::new(None::<PausedStockJj>);
    let mut runner = Hooked::new(&f);
    // Start a real stock jj command after `op abandon` has completed, right as
    // `jj util gc --expire now` begins, and keep its transaction open across
    // the collection while another stock jj commits a bookmark update.
    runner.on_gc = Box::new(|f, n| {
        if n == 0 {
            *paused.lock().unwrap() = Some(PausedStockJj::start(f, "concurrent stock jj edit"));
            f.jj(
                &f.ws,
                &[
                    "--ignore-working-copy",
                    "bookmark",
                    "set",
                    "live-during-gc",
                    "--allow-backwards",
                    "-r",
                    "feat",
                ],
            );
        }
        None
    });

    let report = native_collect(&f, &database, &runner).unwrap();
    drop(runner);
    let output = paused
        .into_inner()
        .unwrap()
        .expect("stock jj ran during util gc")
        .publish();
    assert!(
        output.status.success(),
        "stock jj failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(report.collection, Collection::Immediate);
    assert!(
        report.after.bytes < before.bytes,
        "disk was reclaimed despite concurrent stock jj: before={before:?}, after={:?}",
        report.after
    );
    assert_eq!(scratch_dirs(&f), Vec::<PathBuf>::new());

    // Repo loads cleanly, both concurrent edits survived, and no conflicts.
    let op_log = f.jj(
        &f.root,
        &[
            "--ignore-working-copy",
            "op",
            "log",
            "--no-graph",
            "-T",
            "id ++ \"\\n\"",
        ],
    );
    assert!(!op_log.trim().is_empty());
    assert!(
        f.jj(
            &f.root,
            &[
                "--ignore-working-copy",
                "log",
                "-r",
                "feat",
                "--no-graph",
                "-T",
                "description"
            ]
        )
        .contains("concurrent stock jj edit")
    );
    assert!(
        f.jj(&f.root, &["--ignore-working-copy", "bookmark", "list"])
            .contains("live-during-gc")
    );
    f.jj(&f.root, &["--ignore-working-copy", "debug", "reindex"]);
    if newer_jj() {
        f.jj(&f.ws, &["workspace", "update-stale"]);
    }
    assert!(f.conflicted().is_empty(), "no bookmark conflicts: {}", f.conflicted());
    f.jj(&f.ws, &["status"]);
}

#[test]
fn only_jj_on_this_store_or_unreadable_process_skips_and_retries_hourly() {
    let _env = crate::app::tests::support::ENV_MUTEX
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _per_store = PerStoreQuietInTest::set(true);
    let (f, database) = registered_fixture("mono");
    for i in 0..15 {
        f.jj(&f.ws, &["describe", "-m", &format!("busy-test {i}")]);
    }
    let cut = head_id(&f).trim().to_owned();
    f.jj(&f.ws, &["new", "main"]);
    let before = measure_op_store(&f.root);

    let elsewhere = f._dir.path().join("another-store");
    fs::create_dir_all(elsewhere.join(".jj/repo")).unwrap();
    let short = Duration::from_millis(200);

    // 1. A real stock jj running in this store's workspace makes upkeep skip
    // without touching the store, preserving the stock jj command's work.
    let paused = PausedStockJj::start(&f, "stock jj before upkeep");
    let busy_here = StaticProcessTable::new(
        vec![fake_process(paused.pid(), 1, "jj", Some(&f.ws.to_string_lossy()))],
        900,
    );
    let trigger_runner = TriggerRunner::new(&f, Some(cut.clone()));
    let record = Store::open_at(&database).unwrap().get_repo("mono").unwrap().unwrap();
    let skipped = gc_repo_store(
        &trigger_runner,
        Some(&database),
        &record,
        DEFAULT_KEEP,
        short,
        false,
        Some(&busy_here),
    )
    .unwrap();
    let output = paused.publish();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert_eq!(skipped.collection, Collection::Skipped);
    assert_eq!(skipped.abandoned_through, None);
    assert_eq!(scratch_dirs(&f), Vec::<PathBuf>::new());
    assert!(
        f.jj(
            &f.root,
            &[
                "--ignore-working-copy",
                "log",
                "-r",
                "feat",
                "--no-graph",
                "-T",
                "description"
            ]
        )
        .contains("stock jj before upkeep")
    );

    // 2. Uninspectable processes and known jj with unreadable arguments count
    // as busy even when cwd is in another store.
    let uninspectable =
        StaticProcessTable::new(vec![fake_process(10, 1, "uninspectable: permission denied", None)], 900);
    let skipped_uninspectable = gc_repo_store(
        &trigger_runner,
        Some(&database),
        &record,
        DEFAULT_KEEP,
        short,
        false,
        Some(&uninspectable),
    )
    .unwrap();
    assert_eq!(skipped_uninspectable.collection, Collection::Skipped);

    let mut unreadable_args = fake_process(11, 1, "jj", Some(&elsewhere.to_string_lossy()));
    unreadable_args.argv.clear();
    let unreadable_table = StaticProcessTable::new(vec![unreadable_args], 900);
    let skipped_args = gc_repo_store(
        &trigger_runner,
        Some(&database),
        &record,
        DEFAULT_KEEP,
        short,
        false,
        Some(&unreadable_table),
    )
    .unwrap();
    assert_eq!(skipped_args.collection, Collection::Skipped);

    // 3. Through `cube repo gc`, a busy skip records attention and schedules an
    // hourly retry reachable from `cube workspace lease` despite a recent pool
    // GC pass.
    let mut busy_in_this_store = fake_process(12, 1, "jj", Some(&f.ws.to_string_lossy()));
    busy_in_this_store.argv = vec!["jj".into(), "status".into()];
    let busy_cli = StaticProcessTable::new(vec![busy_in_this_store], 900);
    let now = crate::app::util::current_epoch_s().unwrap();
    let store = Store::open_at(&database).unwrap();
    store
        .set_pool_metadata_i(crate::app::gc::POOL_GC_LAST_AT_KEY, now)
        .unwrap();
    let skipped_cli = gc_repo_store(
        &trigger_runner,
        Some(&database),
        &record,
        DEFAULT_KEEP,
        short,
        false,
        Some(&busy_cli),
    )
    .unwrap();
    assert_eq!(skipped_cli.collection, Collection::Skipped);
    // Simulate the hourly retry stamp written by `repo.rs` on Skipped, then
    // verify the pool trigger fires an hour later.
    crate::app::store_gc::record_store_gc_outcome(&store, "mono", StoreGcOutcome::Skipped).unwrap();
    assert_eq!(
        store_gc_attention(&store, &["mono".into()])[0].last_outcome,
        StoreGcOutcome::Skipped
    );
    store
        .set_pool_metadata_i(
            &store_gc_last_at_key("mono"),
            now - crate::app::store_gc::STORE_GC_INTERVAL_SECS + CONCURRENT_RETRY_SECS,
        )
        .unwrap();
    assert!(!store_gc_due(&store, "mono", now));
    assert!(store_gc_due(&store, "mono", now + CONCURRENT_RETRY_SECS));

    // Advance persisted timestamps by an hour while keeping pool GC recent.
    store
        .set_pool_metadata_i(
            &store_gc_last_at_key("mono"),
            now - crate::app::store_gc::STORE_GC_INTERVAL_SECS - 1,
        )
        .unwrap();
    store
        .set_pool_metadata_i(crate::app::gc::POOL_GC_LAST_AT_KEY, now - CONCURRENT_RETRY_SECS)
        .unwrap();
    trigger_runner.spawns.borrow_mut().clear();
    run_fixture_workspace(
        Cli::parse_from(["cube", "workspace", "lease", "mono", "--task", "hourly-retry"]),
        Some(&database),
        &trigger_runner,
        &no_processes(),
    )
    .expect("lease triggers hourly store retry");
    assert_eq!(
        trigger_runner
            .spawns
            .borrow()
            .iter()
            .map(|s| s.args.clone())
            .collect::<Vec<_>>(),
        [vec!["repo", "gc", "mono"]]
    );

    // 4. A jj process with readable arguments working on *another* store does
    // not make this store busy; upkeep succeeds and reclaims disk.
    let mut elsewhere_jj = fake_process(13, 1, "jj", Some(&elsewhere.to_string_lossy()));
    elsewhere_jj.argv = vec!["jj".into(), "status".into()];
    let quiet_here = StaticProcessTable::new(vec![elsewhere_jj], 900);
    let report = gc_repo_store(
        &trigger_runner,
        Some(&database),
        &record,
        DEFAULT_KEEP,
        QUIET_WAIT,
        false,
        Some(&quiet_here),
    )
    .unwrap();
    assert_eq!(report.collection, Collection::Immediate);
    assert!(report.abandoned_through.is_some());
    assert!(report.after.bytes < before.bytes);
}

#[test]
fn collection_removes_the_keep_ref_and_object_of_a_commit_only_abandoned_operations_showed() {
    let (f, database) = native_fixture();
    // A commit a worker made and abandoned: only operations about to be
    // abandoned ever showed it.
    f.jj(&f.ws, &["new", "-m", "doomed"]);
    let doomed = f.jj(&f.ws, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);
    let doomed = doomed.trim();
    f.jj(&f.ws, &["abandon", "@"]);
    let keep_ref = format!("refs/jj/keep/{doomed}");
    let keep_refs = || git(&f, &["for-each-ref", "--format=%(refname)", "refs/jj/keep/"]).unwrap();
    assert!(keep_refs().lines().any(|name| name == keep_ref), "{}", keep_refs());
    // Git spares unreachable objects for two weeks whatever jj asks; this
    // one is older than that.
    let (prefix, suffix) = doomed.split_at(2);
    fs::File::open(f.root.join(".git/objects").join(prefix).join(suffix))
        .unwrap()
        .set_modified(std::time::SystemTime::now() - Duration::from_secs(30 * 24 * 60 * 60))
        .unwrap();

    let report = native_collect(&f, &database, &Hooked::new(&f)).unwrap();
    assert_eq!(report.collection, Collection::Immediate);
    assert!(!keep_refs().lines().any(|name| name == keep_ref), "{}", keep_refs());
    git(&f, &["cat-file", "-e", doomed]).expect_err("the abandoned commit's object is pruned");
    // What the store still shows is all there.
    assert!(worker_log(&f).contains("three"));
    f.jj(&f.root, &["log", "-r", "all()", "--no-graph", "-T", "commit_id"]);
}

#[test]
fn a_gate_another_pass_holds_for_longer_than_this_one_waits_is_reported_busy() {
    let (f, database) = native_fixture();
    let other_pass = JjGate::exclusive(&JjGate::path(f._dir.path()), EXCLUSIVE_GATE_WAIT).unwrap();
    let processes = no_processes();
    let error = gc_repo_store(
        &Hooked::new(&f),
        Some(&database),
        &fixture_record(&f),
        Duration::ZERO,
        Duration::from_millis(100),
        false,
        Some(&processes),
    )
    .unwrap_err();
    drop(other_pass);
    assert!(matches!(error, CubeError::MaintenanceBusy), "{error}");
    let events: Vec<_> = audit_events(&f._dir)
        .into_iter()
        .filter(|row| row["event"] == "repo.store_gc")
        .collect();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["outcome"], "busy", "busy is retried, a failure is surfaced");
    assert_eq!(scratch_dirs(&f), Vec::<PathBuf>::new());
}

#[test]
fn benign_divergent_worker_heads_after_abandon_still_collect_and_preserve_both_writes() {
    let (f, database) = native_fixture();
    for i in 0..20 {
        f.jj(&f.ws, &["describe", "-m", &format!("history {i}")]);
    }
    let before = measure_op_store(&f.root);
    // Right after `op abandon` (during the pre-collection index warm-up),
    // simulate two concurrent stock jj writers that both load the post-abandon
    // head and commit simultaneously, leaving two benign divergent op heads
    // (the common "reconcile divergent operations" pattern on a busy store).
    struct DivergentAfterAbandon<'a> {
        inner: Hooked<'a>,
        injected: Cell<bool>,
    }
    impl CommandRunner for DivergentAfterAbandon<'_> {
        fn run(&self, invocation: &CommandInvocation) -> Result<String> {
            let output = self.inner.run(invocation)?;
            if !self.injected.get() && invocation.args.iter().any(|arg| arg == "root()") {
                self.injected.set(true);
                let anchor = head_id(self.inner.f).trim().to_owned();
                for name in ["worker-a", "worker-b"] {
                    self.inner.f.jj(
                        &self.inner.f.root,
                        &[
                            "--ignore-working-copy",
                            "--at-operation",
                            &anchor,
                            "bookmark",
                            "create",
                            name,
                            "-r",
                            "feat",
                        ],
                    );
                }
                assert_eq!(
                    crate::app::store_gc::count_op_heads(&self.inner.f.root).unwrap(),
                    2,
                    "both concurrent writers produced divergent op heads"
                );
            }
            Ok(output)
        }
    }
    let runner = DivergentAfterAbandon {
        inner: Hooked::new(&f),
        injected: Cell::new(false),
    };
    let report = native_collect(&f, &database, &runner).unwrap();
    assert!(runner.injected.get());
    assert_eq!(report.collection, Collection::Immediate);
    assert!(
        report.after.bytes < before.bytes,
        "collection must still reclaim disk despite benign post-abandon divergent heads: before={before:?}, after={:?}",
        report.after
    );
    let bookmarks = f.jj(&f.root, &["--ignore-working-copy", "bookmark", "list"]);
    assert!(bookmarks.contains("worker-a"), "{bookmarks}");
    assert!(bookmarks.contains("worker-b"), "{bookmarks}");
    f.jj(&f.root, &["--ignore-working-copy", "debug", "reindex"]);
    if newer_jj() {
        f.jj(&f.ws, &["workspace", "update-stale"]);
    }
    assert!(f.conflicted().is_empty(), "no bookmark conflicts: {}", f.conflicted());
}
