//! Tests for background op-log catch-up of idle free workspaces and pre-lease
//! probe-timeout backoff.

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use clap::Parser;
use tempfile::TempDir;

use crate::app::dispatch::run_with_dependencies;
use crate::app::idle_catchup::{
    CatchupOptions, DEFAULT_CATCHUP_CMD_TIMEOUT, IDLE_CATCHUP_LAST_AT_KEY, IDLE_CATCHUP_SPAWNED_AT_KEY, SPAWN_REQUESTS,
    maybe_trigger, maybe_trigger_with_spawner, run_pass, single_store_op_head,
};
use crate::app::test_fs::copy_tree;
use crate::app::util::current_epoch_s;
use crate::cli::Cli;
use crate::command_runner::{CommandInvocation, CommandRunner, RealCommandRunner};
use crate::config;
use crate::metadata::{RepoRecord, WorkspaceCandidate};
use crate::store::{CleanupStatus, Store};

use super::support::{
    ENV_MUTEX, ExpectedCommand, FakeRunner, audit_events, jj_status_clean, jj_status_dirty, lease_runner_for,
    no_processes, seed_mono_repo, with_database_path,
};

fn record_timeout(store: &Store, id: &str, now: i64) {
    store
        .record_workspace_probe_backoff("mono", id, now, crate::app::lease_scan::probe_backoff_secs)
        .unwrap();
    assert!(store.record_workspace_probe_timeout("mono", id, now).unwrap());
}

/// Real-`jj` runner using Bazel's declared `BOSS_JJ_BIN` with per-fixture
/// `JJ_CONFIG` and `CUBE_DATA_DIR` so `JjGate` never contends with parallel
/// store-GC exclusivity tests.
#[derive(Clone)]
struct IsolatedRealJj {
    binary: PathBuf,
    config: PathBuf,
    data_dir: PathBuf,
}

impl IsolatedRealJj {
    fn prepare(&self, invocation: &CommandInvocation) -> CommandInvocation {
        let mut invocation = invocation.clone();
        if invocation.program == "jj" {
            invocation.program = self.binary.display().to_string();
            invocation
                .env
                .push(("JJ_CONFIG".to_string(), self.config.display().to_string()));
            invocation
                .env
                .push(("CUBE_DATA_DIR".to_string(), self.data_dir.display().to_string()));
            invocation
                .env
                .push(("GIT_CONFIG_NOSYSTEM".to_string(), "1".to_string()));
            invocation
                .env
                .push(("GIT_CONFIG_GLOBAL".to_string(), "/dev/null".to_string()));
        }
        invocation
    }
}

impl CommandRunner for IsolatedRealJj {
    fn run(&self, invocation: &CommandInvocation) -> crate::app::errors::Result<String> {
        RealCommandRunner.run(&self.prepare(invocation))
    }

    fn run_with_timeout(
        &self,
        invocation: &CommandInvocation,
        timeout: Duration,
    ) -> crate::app::errors::Result<String> {
        RealCommandRunner.run_with_timeout(&self.prepare(invocation), timeout)
    }
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct RealPool {
    dir: TempDir,
    database_path: PathBuf,
    upstream: PathBuf,
    source: PathBuf,
    workspace_root: PathBuf,
    runner: IsolatedRealJj,
}

impl RealPool {
    fn new() -> Self {
        let (dir, database_path) = with_database_path();
        let config = dir.path().join("jj-config.toml");
        std::fs::write(
            &config,
            "[user]\nname = \"Cube Test\"\nemail = \"cube@example.invalid\"\n",
        )
        .unwrap();
        let binary = std::fs::canonicalize(std::env::var("BOSS_JJ_BIN").expect("Bazel must declare BOSS_JJ_BIN"))
            .expect("declared jj binary exists");
        let upstream = dir.path().join("upstream");
        let source = dir.path().join("source");
        let workspace_root = dir.path().join("workspaces");
        std::fs::create_dir_all(&workspace_root).unwrap();
        let runner = IsolatedRealJj {
            binary,
            config,
            data_dir: dir.path().to_path_buf(),
        };
        let pool = Self::builder()
            .dir(dir)
            .database_path(database_path)
            .upstream(upstream)
            .source(source)
            .workspace_root(workspace_root)
            .runner(runner)
            .build();
        pool.jj(
            pool.dir.path(),
            &["git", "init", "--colocate", pool.upstream.to_str().unwrap()],
        );
        std::fs::write(pool.upstream.join("a.txt"), "base\n").unwrap();
        pool.jj(&pool.upstream, &["describe", "-m", "base"]);
        pool.jj(&pool.upstream, &["bookmark", "create", "main", "-r", "@"]);
        pool.jj(&pool.upstream, &["new", "-m", "feature"]);
        std::fs::write(pool.upstream.join("b.txt"), "feat\n").unwrap();
        pool.jj(&pool.upstream, &["bookmark", "create", "feat", "-r", "@"]);
        pool.jj(&pool.upstream, &["new", "main"]);

        pool.jj(
            pool.dir.path(),
            &[
                "git",
                "clone",
                "--colocate",
                pool.upstream.to_str().unwrap(),
                pool.source.to_str().unwrap(),
            ],
        );
        pool.store()
            .upsert_repo(&RepoRecord {
                repo: "mono".to_string(),
                origin: pool.upstream.display().to_string(),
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

    fn add_pool_workspace(&self, id: &str) -> PathBuf {
        let path = self.workspace_root.join(id);
        self.jj(
            &self.source,
            &["workspace", "add", path.to_str().unwrap(), "--name", id, "-r", "main"],
        );
        // Exclude `.warm-bazel-marker` via `.git/info/exclude` in the shared
        // store so an untracked warm-cache sentinel keeps the working copy
        // clean just like gitignored Bazel symlinks do.
        let exclude = self.source.join(".git/info/exclude");
        if let Some(parent) = exclude.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&exclude, ".warm-bazel-marker\n").unwrap();

        let mut store = self.store();
        let mut existing: Vec<WorkspaceCandidate> = store
            .list_workspaces("mono")
            .unwrap()
            .into_iter()
            .map(|r| WorkspaceCandidate {
                workspace_id: r.workspace_id,
                workspace_path: r.workspace_path,
            })
            .collect();
        existing.push(WorkspaceCandidate {
            workspace_id: id.to_string(),
            workspace_path: path.clone(),
        });
        store.sync_workspaces("mono", &existing).unwrap();
        path
    }
}

/// Extract the recorded operation ID bytes from `.jj/working_copy/checkout`
/// (field 1 in jj's Checkout protobuf: tag `0x0a`, varint length `0x40` for
/// 64-byte Blake2b operation IDs).
fn checkout_operation_bytes(workspace_path: &Path) -> Vec<u8> {
    std::fs::read(workspace_path.join(".jj/working_copy/checkout")).expect("checkout file")
}

#[test]
fn real_jj_stale_idle_workspace_is_caught_up_in_place_and_becomes_leasable_fast() {
    let _env = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let pool = RealPool::new();
    let ws1 = pool.add_pool_workspace("mono-agent-001");
    let ws2 = pool.add_pool_workspace("mono-agent-002");

    // Plant a warm-cache sentinel and record the workspace directory inode to
    // prove maintenance catches the workspace up in place rather than deleting
    // or recreating it.
    let warm_marker = ws1.join(".warm-bazel-marker");
    std::fs::write(&warm_marker, "warm-output-base-handle").unwrap();
    let ws1_inode_before = std::fs::metadata(&ws1).unwrap().ino();
    let checkout_before = checkout_operation_bytes(&ws1);

    // Advance the shared store's operation log behind `ws1`'s back, then
    // abandon earlier operations so `ws1`'s recorded working-copy operation is
    // no longer at the head (and on jj > 0.26 is diverged/sibling of the new
    // head, requiring `jj workspace update-stale`).
    let cut = pool
        .jj(
            &pool.source,
            &[
                "--ignore-working-copy",
                "op",
                "log",
                "--no-graph",
                "-n",
                "1",
                "-T",
                "id",
            ],
        )
        .trim()
        .to_string();
    for i in 0..24 {
        let rev = if i % 2 == 0 { "main" } else { "feat@origin" };
        pool.jj(
            &pool.source,
            &[
                "--ignore-working-copy",
                "bookmark",
                "set",
                "churn",
                "--allow-backwards",
                "-r",
                rev,
            ],
        );
    }
    pool.jj(
        &pool.source,
        &["--ignore-working-copy", "op", "abandon", &format!("..{cut}")],
    );
    // Keep `ws2` fresh so it can serve leases while `ws1` is backed off.
    let _ = pool.runner.run(&RealCommandRunner::invocation(
        &ws2,
        "jj",
        &["workspace", "update-stale"],
    ));
    pool.jj(&ws2, &["status", "--no-pager"]);

    let now = current_epoch_s().unwrap();
    {
        let store = pool.store();
        store
            .set_workspace_last_activity("mono", "mono-agent-001", now - 7_200)
            .unwrap();
        record_timeout(&store, "mono-agent-001", now - 10);
    }

    // While `ws1` carries an active probe-timeout backoff record, a lease skips
    // `ws1` immediately (`probe_backoff`) without paying catch-up cost and
    // hands out `ws2`.
    let first_lease = run_with_dependencies(
        Cli::parse_from(["cube", "workspace", "lease", "mono", "--task", "skip backed off"]),
        Some(&pool.database_path),
        &pool.runner,
    )
    .expect("lease should skip backed-off ws1 and take ws2");
    assert_eq!(first_lease.payload["workspace"]["workspace_id"], "mono-agent-002");
    assert_eq!(first_lease.payload["health_scan"]["probe_backoff_skips"], 1);
    assert_eq!(first_lease.payload["health_check"][0]["workspace_id"], "mono-agent-001");
    assert_eq!(first_lease.payload["health_check"][0]["reason"], "probe_backoff");

    // Background maintenance brings `ws1` current and clears its probe backoff.
    let report = run_pass(
        &pool.runner,
        &no_processes(),
        &pool.store(),
        Some(&pool.database_path),
        &CatchupOptions::builder()
            .min_idle_secs(1_800)
            .stagger(Duration::ZERO)
            .build(),
    )
    .expect("catch-up pass");
    assert_eq!(report.caught_up, 1, "report: {report:?}");
    assert_eq!(report.cleared_probe_backoff, 1);
    assert_eq!(report.failed, 0);
    assert!(
        pool.store()
            .get_workspace_probe_timeout("mono", "mono-agent-001")
            .unwrap()
            .is_none(),
        "successful catch-up must clear probe backoff"
    );
    assert_ne!(
        checkout_operation_bytes(&ws1),
        checkout_before,
        "working copy checkout record must advance to the current op log"
    );
    assert_eq!(
        std::fs::metadata(&ws1).unwrap().ino(),
        ws1_inode_before,
        "workspace directory must be caught up in place, never deleted or recreated"
    );
    assert_eq!(
        std::fs::read_to_string(&warm_marker).unwrap(),
        "warm-output-base-handle",
        "warm build marker must survive catch-up intact"
    );

    // A second pass with no new shared-store operations skips spawning `jj`
    // altogether (`unchanged_op_head`).
    let store_after = pool.store();
    store_after
        .set_workspace_last_activity("mono", "mono-agent-001", now - 10_000)
        .unwrap();
    let second_pass = run_pass(
        &FakeRunner::failing_every_command(),
        &no_processes(),
        &store_after,
        Some(&pool.database_path),
        &CatchupOptions::builder()
            .min_idle_secs(0)
            .stagger(Duration::ZERO)
            .build(),
    )
    .expect("quiet-store pass");
    assert_eq!(second_pass.unchanged_op_head, 1);
    assert_eq!(second_pass.caught_up, 0);

    // Now `ws1` is current and un-backed-off (`ws2` is still leased), so the
    // next lease claims `ws1` fast with its warm marker preserved.
    let lease_started = Instant::now();
    let second_lease = run_with_dependencies(
        Cli::parse_from(["cube", "workspace", "lease", "mono", "--task", "reuse caught-up ws1"]),
        Some(&pool.database_path),
        &pool.runner,
    )
    .expect("caught-up ws1 should lease cleanly");
    let lease_elapsed = lease_started.elapsed();
    assert_eq!(second_lease.payload["workspace"]["workspace_id"], "mono-agent-001");
    assert_eq!(second_lease.payload["health_scan"]["probed"], 1);
    assert_eq!(second_lease.payload["health_scan"]["probe_backoff_skips"], 0);
    assert_eq!(second_lease.payload["health_check"][0]["health"], "clean");
    assert!(
        lease_elapsed < Duration::from_secs(3),
        "post-catchup lease took {lease_elapsed:?}, expected fast reuse"
    );
    assert_eq!(
        std::fs::read_to_string(&warm_marker).unwrap(),
        "warm-output-base-handle"
    );
}

#[test]
fn scale_fixture_measures_catchup_and_makes_16800_op_stale_workspace_probe_fast() {
    let cut_env = std::env::var("CUBE_GC_STORE_CUT").unwrap_or_default();
    if cut_env.is_empty() {
        // The jj 0.46 twin sets CUBE_GC_STORE_CUT="" intentionally so only one
        // test target unpacks the 153k-file archive; real-jj behaviour on 0.46
        // is covered by `real_jj_stale_idle_workspace_is_caught_up_in_place_and_becomes_leasable_fast`.
        return;
    }

    let _env = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let (dir, database_path) = with_database_path();
    let fixture_root = Path::new(&cut_env).parent().expect("fixture root");
    for rel in ["root", "upstream", "pool/mono-agent-001"] {
        copy_tree(&fixture_root.join(rel), &dir.path().join(rel)).unwrap();
    }
    let root = dir.path().join("root");
    let upstream = dir.path().join("upstream");
    let workspace_root = dir.path().join("pool");
    let ws1 = workspace_root.join("mono-agent-001");
    std::fs::write(ws1.join(".jj/repo"), root.join(".jj/repo").to_str().unwrap()).unwrap();

    let config_path = dir.path().join("jj-config.toml");
    std::fs::write(
        &config_path,
        "[user]\nname = \"Cube Test\"\nemail = \"cube@example.invalid\"\n",
    )
    .unwrap();
    let binary = std::fs::canonicalize(std::env::var("BOSS_JJ_BIN").unwrap()).unwrap();
    let runner = IsolatedRealJj {
        binary,
        config: config_path,
        data_dir: dir.path().to_path_buf(),
    };
    assert!(
        single_store_op_head(&ws1).is_some(),
        "scale fixture merges its 8 writer heads into 1 head while ws1 lags 16,800 ops behind"
    );
    let checkout_before = checkout_operation_bytes(&ws1);

    let mut store = Store::open_at(&database_path).unwrap();
    store
        .upsert_repo(&RepoRecord {
            repo: "mono".to_string(),
            origin: upstream.display().to_string(),
            main_branch: "main".to_string(),
            workspace_root: workspace_root.clone(),
            workspace_prefix: "mono-agent-".to_string(),
            source: Some(root.clone()),
            clone_command: None,
        })
        .unwrap();
    store
        .sync_workspaces(
            "mono",
            &[WorkspaceCandidate {
                workspace_id: "mono-agent-001".to_string(),
                workspace_path: ws1.clone(),
            }],
        )
        .unwrap();
    let now = current_epoch_s().unwrap();
    store
        .set_workspace_last_activity("mono", "mono-agent-001", now - 86_400)
        .unwrap();

    // Before catch-up: the store has a single merged op head while
    // `mono-agent-001` sits 16,800 ops behind it.
    let catchup_started = Instant::now();
    let report = run_pass(
        &runner,
        &no_processes(),
        &store,
        Some(&database_path),
        &CatchupOptions::builder()
            .min_idle_secs(1_800)
            .stagger(Duration::ZERO)
            .build(),
    )
    .expect("16.8k-op catch-up pass");
    let catchup_elapsed = catchup_started.elapsed();
    assert_eq!(report.caught_up, 1);
    assert_ne!(
        checkout_operation_bytes(&ws1),
        checkout_before,
        "working copy checkout must advance across the 16,800-op history"
    );
    assert!(single_store_op_head(&ws1).is_some());

    // Measure post-catch-up `jj status --no-pager` probe latency and full lease.
    let probe_started = Instant::now();
    let health = crate::app::health::check_workspace_health_within(
        &runner,
        Some(&database_path),
        &ws1,
        Some(Instant::now() + Duration::from_secs(3)),
        Duration::from_secs(3),
    )
    .expect("post-catchup 3s probe");
    let probe_elapsed = probe_started.elapsed();
    assert!(matches!(health, crate::app::health::WorkspaceHealthOutcome::Clean));
    eprintln!(
        "scale_fixture_timing: jj026_catchup_ms={} post_catchup_probe_ms={}",
        catchup_elapsed.as_millis(),
        probe_elapsed.as_millis(),
    );
    assert!(
        probe_elapsed < Duration::from_secs(2),
        "post-catchup probe took {probe_elapsed:?} (catchup took {catchup_elapsed:?})"
    );

    // Also measure post-`op abandon` catch-up under `CUBE_NEWER_JJ_BIN`
    // (jj 0.32 in `cube_lib_test`; jj 0.46 sibling-operation `update-stale`
    // recovery is covered by `real_jj_stale_idle_workspace_is_caught_up_in_place_and_becomes_leasable_fast`
    // in `cube_lib_jj_046_test`).
    let cut = std::fs::read_to_string(&cut_env).unwrap().trim().to_string();
    runner
        .run(&RealCommandRunner::invocation(
            &root,
            "jj",
            &["--ignore-working-copy", "op", "abandon", &format!("..{cut}")],
        ))
        .unwrap();
    let newer_binary = std::fs::canonicalize(std::env::var("CUBE_NEWER_JJ_BIN").unwrap()).unwrap();
    let newer_runner = IsolatedRealJj {
        binary: newer_binary,
        ..runner.clone()
    };
    record_timeout(&store, "mono-agent-001", now - 5);
    let div_started = Instant::now();
    let div_report = run_pass(
        &newer_runner,
        &no_processes(),
        &store,
        Some(&database_path),
        &CatchupOptions::builder()
            .min_idle_secs(1_800)
            .stagger(Duration::ZERO)
            .build(),
    )
    .expect("post-abandon 16.8k-op catch-up pass");
    let div_elapsed = div_started.elapsed();
    assert_eq!(div_report.caught_up, 1);
    assert_eq!(div_report.cleared_probe_backoff, 1);

    let post_div_started = Instant::now();
    let post_div_health = crate::app::health::check_workspace_health_within(
        &newer_runner,
        Some(&database_path),
        &ws1,
        Some(Instant::now() + Duration::from_secs(3)),
        Duration::from_secs(3),
    )
    .expect("post-abandon-catchup 3s probe");
    let post_div_elapsed = post_div_started.elapsed();
    assert!(matches!(
        post_div_health,
        crate::app::health::WorkspaceHealthOutcome::Clean
    ));
    eprintln!(
        "scale_fixture_timing: jj032_post_abandon_catchup_ms={} post_abandon_probe_ms={}",
        div_elapsed.as_millis(),
        post_div_elapsed.as_millis(),
    );
}

#[test]
fn lease_probe_timeout_records_backoff_wakes_background_catchup_and_clears_when_caught_up() {
    let _env = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let now = current_epoch_s().unwrap();
    let _clock = crate::app::util::pin_clock(now);
    SPAWN_REQUESTS.with(|r| r.borrow_mut().clear());

    let (tempdir, database_path) = with_database_path();
    let workspace_root = tempdir.path().join("workspaces");
    let ws1 = workspace_root.join("mono-agent-001");
    let ws2 = workspace_root.join("mono-agent-002");
    let ws3 = workspace_root.join("mono-agent-003");
    for ws in [&ws1, &ws2, &ws3] {
        std::fs::create_dir_all(ws.join(".jj")).unwrap();
    }
    seed_mono_repo(&workspace_root, &database_path);
    {
        let mut store = Store::open_at(&database_path).unwrap();
        store
            .sync_workspaces(
                "mono",
                &[
                    WorkspaceCandidate {
                        workspace_id: "mono-agent-001".into(),
                        workspace_path: ws1.clone(),
                    },
                    WorkspaceCandidate {
                        workspace_id: "mono-agent-002".into(),
                        workspace_path: ws2.clone(),
                    },
                    WorkspaceCandidate {
                        workspace_id: "mono-agent-003".into(),
                        workspace_path: ws3.clone(),
                    },
                ],
            )
            .unwrap();
    }

    // Lease 1: `ws1` times out its 3s health probe -> Cube records probe
    // backoff on `ws1`, immediately takes `ws2` in the same scan, and wakes
    // detached background catch-up after dropping the repo lock.
    let first_runner = lease_runner_for(&ws2, "head002").preceded_by(vec![
        ExpectedCommand::ok(ws1.clone(), "jj", &["status", "--no-pager"], jj_status_clean())
            .taking(Duration::from_secs(30)),
    ]);
    let first = run_with_dependencies(
        Cli::parse_from(["cube", "workspace", "lease", "mono", "--task", "first lease"]),
        Some(&database_path),
        &first_runner,
    )
    .expect("first lease");
    first_runner.assert_exhausted();
    assert_eq!(first.payload["workspace"]["workspace_id"], "mono-agent-002");

    let store = Store::open_at(&database_path).unwrap();
    let timed_out_at = store
        .get_workspace_probe_timeout("mono", "mono-agent-001")
        .unwrap()
        .expect("probe timeout must record backoff");
    let row = store
        .list_workspaces_filtered(&crate::store::WorkspaceListFilter {
            repo: Some("mono"),
            workspace_id: Some("mono-agent-001"),
            ..Default::default()
        })
        .unwrap()
        .remove(0);
    assert_eq!(row.probe_failures, 1);
    assert_eq!(timed_out_at, now);
    assert_eq!(row.probe_backoff_until_epoch_s, Some(now + 300));

    let spawned = SPAWN_REQUESTS.with(|r| r.borrow().clone());
    assert_eq!(
        spawned,
        vec![Some(database_path.clone())],
        "a fresh probe timeout must trigger a detached catch-up spawn"
    );

    // Lease 2: arrives immediately while `ws1` is still backed off (`ws2` is
    // leased). It must NOT probe `ws1` again — `FakeRunner` has expectations
    // only for `ws3`, so any probe of `ws1` would panic — and completes fast.
    let second_runner = lease_runner_for(&ws3, "head003");
    let second_started = Instant::now();
    let second = run_with_dependencies(
        Cli::parse_from(["cube", "workspace", "lease", "mono", "--task", "second lease"]),
        Some(&database_path),
        &second_runner,
    )
    .expect("second lease");
    second_runner.assert_exhausted();
    assert!(second_started.elapsed() < Duration::from_secs(1));
    assert_eq!(second.payload["workspace"]["workspace_id"], "mono-agent-003");
    assert_eq!(second.payload["health_scan"]["probed"], 1);
    assert_eq!(second.payload["health_scan"]["probe_backoff_skips"], 1);
    assert_eq!(second.payload["health_check"][0]["workspace_id"], "mono-agent-001");
    assert_eq!(second.payload["health_check"][0]["reason"], "probe_backoff");

    // Background catch-up runs with the generous 10-minute command timeout (no
    // tight 3s lease deadline), brings `ws1` current, and clears its backoff.
    let catchup_runner = FakeRunner::new(vec![ExpectedCommand::ok(
        ws1.clone(),
        "jj",
        &["status", "--no-pager"],
        jj_status_clean(),
    )]);
    let report = run_pass(
        &catchup_runner,
        &no_processes(),
        &store,
        Some(&database_path),
        &CatchupOptions::builder().stagger(Duration::ZERO).build(),
    )
    .expect("catchup pass");
    catchup_runner.assert_exhausted();
    assert_eq!(catchup_runner.observed_timeouts(), vec![DEFAULT_CATCHUP_CMD_TIMEOUT]);
    assert_eq!(report.caught_up, 1);
    assert_eq!(report.cleared_probe_backoff, 1);
    assert!(
        store
            .get_workspace_probe_timeout("mono", "mono-agent-001")
            .unwrap()
            .is_none()
    );

    // Lease 3: `ws1` is immediately eligible again and leased on the first probe.
    let third_runner = lease_runner_for(&ws1, "head001");
    let third = run_with_dependencies(
        Cli::parse_from(["cube", "workspace", "lease", "mono", "--task", "third lease"]),
        Some(&database_path),
        &third_runner,
    )
    .expect("third lease");
    third_runner.assert_exhausted();
    assert_eq!(third.payload["workspace"]["workspace_id"], "mono-agent-001");
    assert_eq!(third.payload["health_scan"]["probe_backoff_skips"], 0);
}

#[test]
fn catchup_pass_orders_urgent_then_stalest_staggers_between_workspaces_and_reserves_cleanly() {
    let _env = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let (tempdir, database_path) = with_database_path();
    let workspace_root = tempdir.path().join("workspaces");
    let ws1 = workspace_root.join("mono-agent-001");
    let ws2 = workspace_root.join("mono-agent-002");
    let ws3 = workspace_root.join("mono-agent-003");
    for ws in [&ws1, &ws2, &ws3] {
        std::fs::create_dir_all(ws.join(".jj")).unwrap();
    }
    seed_mono_repo(&workspace_root, &database_path);
    let now = current_epoch_s().unwrap();
    let mut store = Store::open_at(&database_path).unwrap();
    store
        .sync_workspaces(
            "mono",
            &[
                WorkspaceCandidate {
                    workspace_id: "mono-agent-001".into(),
                    workspace_path: ws1.clone(),
                },
                WorkspaceCandidate {
                    workspace_id: "mono-agent-002".into(),
                    workspace_path: ws2.clone(),
                },
                WorkspaceCandidate {
                    workspace_id: "mono-agent-003".into(),
                    workspace_path: ws3.clone(),
                },
            ],
        )
        .unwrap();
    // ws1: idle 1h; ws2: idle 3h (stalest routine); ws3: idle 10m but has
    // urgent probe-timeout backoff! Expected catch-up order: ws3 -> ws2 -> ws1.
    store
        .set_workspace_last_activity("mono", "mono-agent-001", now - 3_600)
        .unwrap();
    store
        .set_workspace_last_activity("mono", "mono-agent-002", now - 10_800)
        .unwrap();
    store
        .set_workspace_last_activity("mono", "mono-agent-003", now - 600)
        .unwrap();
    record_timeout(&store, "mono-agent-003", now - 5);

    // Also verify a failed repo-cleanup mark is never clobbered by catch-up.
    let ws4 = workspace_root.join("mono-agent-004");
    std::fs::create_dir_all(ws4.join(".jj")).unwrap();
    store
        .sync_workspaces(
            "mono",
            &[
                WorkspaceCandidate {
                    workspace_id: "mono-agent-001".into(),
                    workspace_path: ws1.clone(),
                },
                WorkspaceCandidate {
                    workspace_id: "mono-agent-002".into(),
                    workspace_path: ws2.clone(),
                },
                WorkspaceCandidate {
                    workspace_id: "mono-agent-003".into(),
                    workspace_path: ws3.clone(),
                },
                WorkspaceCandidate {
                    workspace_id: "mono-agent-004".into(),
                    workspace_path: ws4.clone(),
                },
            ],
        )
        .unwrap();
    assert!(store.begin_workspace_cleanup("mono", "mono-agent-004", 10, 0).unwrap());
    store
        .finish_workspace_cleanup("mono", "mono-agent-004", crate::store::CleanupResult::Failed, 10, 10)
        .unwrap();

    let runner = FakeRunner::new(vec![
        // ws3 is urgent and diverged -> update-stale + retry status
        ExpectedCommand::op_diverged(ws3.clone(), "jj", &["status", "--no-pager"]),
        ExpectedCommand::ok(ws3.clone(), "jj", &["workspace", "update-stale"], ""),
        ExpectedCommand::ok(ws3.clone(), "jj", &["status", "--no-pager"], jj_status_clean()),
        // ws2 is stalest routine (3h idle)
        ExpectedCommand::ok(ws2.clone(), "jj", &["status", "--no-pager"], jj_status_clean()),
        // ws1 is next routine (1h idle)
        ExpectedCommand::ok(ws1.clone(), "jj", &["status", "--no-pager"], jj_status_clean()),
    ]);

    let started = Instant::now();
    let report = run_pass(
        &runner,
        &no_processes(),
        &store,
        Some(&database_path),
        &CatchupOptions::builder()
            .min_idle_secs(1_800)
            .stagger(Duration::from_millis(60))
            .build(),
    )
    .expect("staggered pass");
    let elapsed = started.elapsed();
    runner.assert_exhausted();

    assert_eq!(report.caught_up, 3);
    assert_eq!(report.stale_recovered, 1);
    assert_eq!(report.cleared_probe_backoff, 1);
    assert!(
        elapsed >= Duration::from_millis(110),
        "3 workspaces with 60ms inter-workspace stagger must take >= 120ms, took {elapsed:?}"
    );
    assert_eq!(
        store.get_workspace_cleanup_status("mono", "mono-agent-004").unwrap(),
        Some(CleanupStatus::Failed),
        "failed repo-cleanup mark on ws4 must remain untouched"
    );
    for id in ["mono-agent-001", "mono-agent-002", "mono-agent-003"] {
        assert_eq!(
            store.get_workspace_cleanup_status("mono", id).unwrap(),
            None,
            "reservation mark on {id} must be released after catch-up"
        );
    }

    let events = audit_events(&tempdir);
    let catchup_events: Vec<_> = events
        .iter()
        .filter(|e| e["event"] == "workspace.idle_catchup")
        .collect();
    assert_eq!(catchup_events.len(), 3);
    assert_eq!(catchup_events[0]["workspace_id"], "mono-agent-003");
    assert_eq!(catchup_events[0]["cleared_probe_backoff"], true);
    assert_eq!(catchup_events[1]["workspace_id"], "mono-agent-002");
    assert_eq!(catchup_events[2]["workspace_id"], "mono-agent-001");
}

#[test]
fn detached_periodic_catchup_binary_runs_at_low_priority_and_does_not_delay_leases() {
    let _env = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let pool = RealPool::new();
    let ws1 = pool.add_pool_workspace("mono-agent-001");
    let now = current_epoch_s().unwrap();
    {
        let store = pool.store();
        store
            .set_workspace_last_activity("mono", "mono-agent-001", now - 7_200)
            .unwrap();
        record_timeout(&store, "mono-agent-001", now - 5);
        store.set_pool_metadata_i(IDLE_CATCHUP_LAST_AT_KEY, 0).unwrap();
        store.set_pool_metadata_i(IDLE_CATCHUP_SPAWNED_AT_KEY, 0).unwrap();
    }
    pool.jj(&pool.source, &["--ignore-working-copy", "describe", "-m", "advance op"]);

    let jj_dir = pool.runner.binary.parent().unwrap();
    // Create a temp bin dir holding a `jj` symlink to `BOSS_JJ_BIN` so the
    // spawned `CUBE_TEST_BIN periodic-catchup` child resolves the declared jj.
    let bin_dir = pool.dir.path().join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    std::os::unix::fs::symlink(&pool.runner.binary, bin_dir.join("jj")).unwrap();
    let inherited_path = std::env::var("PATH").unwrap_or_default();
    let child_path = format!("{}:{}:{}", bin_dir.display(), jj_dir.display(), inherited_path);

    let slow_jj = bin_dir.join("jj");
    std::fs::remove_file(&slow_jj).ok();
    std::fs::write(
        &slow_jj,
        format!(
            "#!/bin/sh\nreal={}\ncase \" $* \" in\n*\" status \"*) sleep 20 ;;\nesac\nexec \"$real\" \"$@\"\n",
            pool.runner.binary.display()
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&slow_jj).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&slow_jj, perms).unwrap();
    }

    let log = pool.dir.path().join("periodic-catchup.log");
    let child_holder = std::cell::RefCell::new(None);
    let triggered = maybe_trigger_with_spawner(&pool.store(), Some(&pool.database_path), now, &|db| {
        assert_eq!(db, Some(pool.database_path.as_path()));
        let mut cmd = std::process::Command::new(std::env::var_os("CUBE_TEST_BIN").expect("CUBE_TEST_BIN"));
        cmd.arg("periodic-catchup")
            .arg("--database")
            .arg(&pool.database_path)
            .env("CUBE_CONFIG_DIR", pool.dir.path())
            .env("CUBE_DATA_DIR", pool.dir.path())
            .env("CUBE_POOL_CATCHUP_STAGGER_MS", "0")
            .env("JJ_CONFIG", &pool.runner.config)
            .env("PATH", &child_path);
        *child_holder.borrow_mut() = Some(crate::app::periodic_cleanup::spawn_command(&mut cmd, &log)?);
        Ok(())
    })
    .expect("trigger");
    assert!(triggered, "urgent candidate must trigger periodic-catchup");

    let mut child = child_holder.into_inner().expect("spawned child");
    let wait_started = Instant::now();
    loop {
        if pool
            .store()
            .get_workspace_cleanup_status("mono", "mono-agent-001")
            .unwrap()
            == Some(CleanupStatus::Catchup)
        {
            break;
        }
        if wait_started.elapsed() > Duration::from_secs(5) {
            let _ = child.kill();
            let _ = child.wait();
            panic!("catch-up child never reserved the workspace");
        }
        if child.try_wait().unwrap().is_some() {
            panic!("catch-up child exited before reserving the workspace");
        }
        std::thread::sleep(Duration::from_millis(20));
    }

    let nice = process_niceness(child.id());
    assert!(
        nice.is_some_and(|n| n >= 10),
        "detached periodic-catchup must lower niceness, got {nice:?}"
    );

    let ws2 = pool.add_pool_workspace("mono-agent-002");
    {
        let store = pool.store();
        store
            .set_workspace_last_activity("mono", "mono-agent-002", now)
            .unwrap();
    }
    let lease_runner = lease_runner_for(&ws2, "head002");
    let lease_started = Instant::now();
    let leased = run_with_dependencies(
        Cli::parse_from(["cube", "workspace", "lease", "mono", "--task", "lease during catch-up"]),
        Some(&pool.database_path),
        &lease_runner,
    )
    .expect("lease must complete while catch-up holds the other workspace");
    lease_runner.assert_exhausted();
    assert!(
        lease_started.elapsed() < Duration::from_secs(3),
        "lease was delayed by catch-up: {:?}",
        lease_started.elapsed()
    );
    assert_eq!(leased.payload["workspace"]["workspace_id"], "mono-agent-002");
    assert!(
        child.try_wait().unwrap().is_none(),
        "catch-up child must still be running while the lease returns"
    );

    let _ = child.kill();
    let _ = child.wait();
    assert!(ws1.exists());
}

/// Kernel niceness of `pid`. The remote test sandbox has no `ps`, so Linux
/// reads `/proc/<pid>/stat` field 19 and other Unix uses `getpriority`.
fn process_niceness(pid: u32) -> Option<i32> {
    #[cfg(target_os = "linux")]
    {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let (_, tail) = stat.rsplit_once(')')?;
        let fields: Vec<&str> = tail.split_whitespace().collect();
        fields.get(16)?.parse().ok()
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        unsafe extern "C" {
            fn getpriority(which: std::ffi::c_int, who: std::ffi::c_uint) -> std::ffi::c_int;
            #[cfg(target_os = "macos")]
            fn __error() -> *mut std::ffi::c_int;
            #[cfg(not(target_os = "macos"))]
            fn __errno_location() -> *mut std::ffi::c_int;
        }
        const PRIO_PROCESS: std::ffi::c_int = 0;
        unsafe {
            #[cfg(target_os = "macos")]
            let errno = __error();
            #[cfg(not(target_os = "macos"))]
            let errno = __errno_location();
            *errno = 0;
            let nice = getpriority(PRIO_PROCESS, pid);
            if nice == -1 && *errno != 0 {
                return None;
            }
            Some(nice)
        }
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        None
    }
}

#[test]
fn runtime_off_switches_disable_catchup_and_urgent_markers_via_config_and_env() {
    let _env = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    SPAWN_REQUESTS.with(|r| r.borrow_mut().clear());

    let (tempdir, database_path) = with_database_path();
    let config_dir = tempdir.path().join("cfg");
    std::fs::create_dir_all(&config_dir).unwrap();
    let workspace_root = tempdir.path().join("workspaces");
    let ws1 = workspace_root.join("mono-agent-001");
    let ws2 = workspace_root.join("mono-agent-002");
    std::fs::create_dir_all(ws1.join(".jj")).unwrap();
    std::fs::create_dir_all(ws2.join(".jj")).unwrap();
    seed_mono_repo(&workspace_root, &database_path);
    let now = current_epoch_s().unwrap();
    {
        let mut store = Store::open_at(&database_path).unwrap();
        store
            .sync_workspaces(
                "mono",
                &[
                    WorkspaceCandidate {
                        workspace_id: "mono-agent-001".into(),
                        workspace_path: ws1.clone(),
                    },
                    WorkspaceCandidate {
                        workspace_id: "mono-agent-002".into(),
                        workspace_path: ws2.clone(),
                    },
                ],
            )
            .unwrap();
        store
            .set_workspace_last_activity("mono", "mono-agent-001", now - 10_000)
            .unwrap();
        store
            .set_workspace_last_activity("mono", "mono-agent-002", now)
            .unwrap();
        store.set_pool_metadata_i(IDLE_CATCHUP_LAST_AT_KEY, 0).unwrap();
    }

    struct EnvGuard;
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            // SAFETY: serialized under ENV_MUTEX.
            unsafe {
                std::env::remove_var("CUBE_CONFIG_DIR");
                std::env::remove_var("CUBE_POOL_CATCHUP_IDLE_WORKSPACES");
                std::env::remove_var("CUBE_POOL_PROBE_TIMEOUT_BACKOFF");
            }
        }
    }
    let _guard = EnvGuard;

    // 1. Config-file off switch: `[pool] catchup-idle-workspaces = false`.
    std::fs::write(
        config_dir.join("cube.toml"),
        "[pool]\ncatchup-idle-workspaces = false\n",
    )
    .unwrap();
    // SAFETY: serialized under ENV_MUTEX.
    unsafe { std::env::set_var("CUBE_CONFIG_DIR", &config_dir) };
    assert!(!config::load_config().unwrap().pool.catchup_idle_workspaces());

    let store = Store::open_at(&database_path).unwrap();
    let abandoned_at = now - 1_801;
    assert!(
        store
            .begin_catchup_reservation("mono", "mono-agent-001", abandoned_at, 0)
            .unwrap()
    );
    assert!(
        store
            .begin_catchup_reservation("mono", "mono-agent-002", abandoned_at, 0)
            .unwrap()
    );
    let lock_path = crate::app::util::repo_lock_path("mono", Some(&database_path))
        .unwrap()
        .with_extension("mono-agent-002.catchup.lock");
    let live_worker = crate::lock::RepoLock::acquire(&lock_path).unwrap();
    assert!(
        !maybe_trigger(&store, Some(&database_path), now).unwrap(),
        "config off switch must suppress periodic-catchup trigger"
    );
    assert_eq!(
        store.get_workspace_cleanup_status("mono", "mono-agent-001").unwrap(),
        None
    );
    assert_eq!(
        store.get_workspace_cleanup_status("mono", "mono-agent-002").unwrap(),
        Some(CleanupStatus::Catchup)
    );
    assert!(
        store
            .begin_catchup_reservation("mono", "mono-agent-001", now, 0)
            .unwrap()
    );
    let report = run_pass(
        &FakeRunner::failing_every_command(),
        &no_processes(),
        &store,
        Some(&database_path),
        &CatchupOptions::builder().build(),
    )
    .unwrap();
    assert!(report.disabled);
    assert_eq!(report.caught_up, 0);
    assert_eq!(
        store.get_workspace_cleanup_status("mono", "mono-agent-001").unwrap(),
        Some(CleanupStatus::Catchup),
        "fresh reservations survive"
    );
    assert_eq!(
        store.get_workspace_cleanup_status("mono", "mono-agent-002").unwrap(),
        Some(CleanupStatus::Catchup),
        "live workers retain old reservations"
    );
    drop(live_worker);
    run_pass(
        &FakeRunner::failing_every_command(),
        &no_processes(),
        &store,
        Some(&database_path),
        &CatchupOptions::builder().build(),
    )
    .unwrap();
    assert_eq!(
        store.get_workspace_cleanup_status("mono", "mono-agent-002").unwrap(),
        None,
        "disabled pass releases an abandoned reservation"
    );
    store.finish_catchup_reservation("mono", "mono-agent-001", now).unwrap();

    // With `catchup-idle-workspaces = false`, a timed-out lease probe must NOT
    // record an urgent marker; the existing lease backoff remains enabled.
    let slow_runner = lease_runner_for(&ws2, "head002").preceded_by(vec![
        ExpectedCommand::ok(ws1.clone(), "jj", &["status", "--no-pager"], jj_status_clean())
            .taking(Duration::from_secs(30)),
    ]);
    run_with_dependencies(
        Cli::parse_from([
            "cube",
            "workspace",
            "lease",
            "mono",
            "--task",
            "off switch lease",
            "--prefer",
            "mono-agent-001",
        ]),
        Some(&database_path),
        &slow_runner,
    )
    .unwrap();
    slow_runner.assert_exhausted();
    assert!(
        store
            .get_workspace_probe_timeout("mono", "mono-agent-001")
            .unwrap()
            .is_none(),
        "urgent marker must not be recorded when catch-up is switched off"
    );
    assert!(SPAWN_REQUESTS.with(|r| r.borrow().is_empty()));

    // 2. Environment-variable override (`CUBE_POOL_CATCHUP_IDLE_WORKSPACES=0`)
    // wins even when `cube.toml` enables catch-up.
    std::fs::write(config_dir.join("cube.toml"), "[pool]\ncatchup-idle-workspaces = true\n").unwrap();
    // SAFETY: serialized under ENV_MUTEX.
    unsafe { std::env::set_var("CUBE_POOL_CATCHUP_IDLE_WORKSPACES", "0") };
    assert!(!config::load_config().unwrap().pool.catchup_idle_workspaces());
    assert!(!maybe_trigger(&store, Some(&database_path), now).unwrap());

    // 3. `CUBE_POOL_CATCHUP_IDLE_WORKSPACES=1` with
    // `CUBE_POOL_PROBE_TIMEOUT_BACKOFF=0` keeps routine catch-up enabled while
    // disabling urgent markers.
    // SAFETY: serialized under ENV_MUTEX.
    unsafe {
        std::env::set_var("CUBE_POOL_CATCHUP_IDLE_WORKSPACES", "1");
        std::env::set_var("CUBE_POOL_PROBE_TIMEOUT_BACKOFF", "0");
    }
    let loaded = config::load_config().unwrap();
    assert!(loaded.pool.catchup_idle_workspaces());
    assert!(!loaded.pool.probe_timeout_backoff());
    assert!(
        maybe_trigger(&store, Some(&database_path), now).unwrap(),
        "routine catch-up remains active when only urgent signalling is switched off"
    );
}

#[test]
fn catchup_pass_yields_cleanly_when_store_gc_holds_exclusive_jj_gate() {
    let _env = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let (tempdir, database_path) = with_database_path();
    let workspace_root = tempdir.path().join("workspaces");
    let ws1 = workspace_root.join("mono-agent-001");
    std::fs::create_dir_all(ws1.join(".jj")).unwrap();
    seed_mono_repo(&workspace_root, &database_path);
    let now = current_epoch_s().unwrap();
    let mut store = Store::open_at(&database_path).unwrap();
    store
        .sync_workspaces(
            "mono",
            &[WorkspaceCandidate {
                workspace_id: "mono-agent-001".into(),
                workspace_path: ws1,
            }],
        )
        .unwrap();
    store
        .set_workspace_last_activity("mono", "mono-agent-001", now - 7_200)
        .unwrap();

    let gate_path = crate::command_runner::JjGate::path(tempdir.path());
    let _exclusive =
        crate::command_runner::JjGate::exclusive(&gate_path, Duration::ZERO).expect("acquire exclusive gate");

    let report = run_pass(
        &FakeRunner::failing_every_command(),
        &no_processes(),
        &store,
        Some(&database_path),
        &CatchupOptions::builder()
            .min_idle_secs(0)
            .stagger(Duration::ZERO)
            .build(),
    )
    .expect("pass should yield cleanly under exclusive JjGate");

    assert_eq!(report.caught_up, 0);
    assert_eq!(report.failed, 0);
    assert_eq!(report.skipped, 1);
    assert_eq!(
        store.get_workspace_cleanup_status("mono", "mono-agent-001").unwrap(),
        None
    );
}

#[test]
fn expired_catchup_reservation_is_recovered_and_repo_cleanup_running_is_never_taken() {
    let _env = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let (tempdir, database_path) = with_database_path();
    let workspace_root = tempdir.path().join("workspaces");
    let ws1 = workspace_root.join("mono-agent-001");
    let ws2 = workspace_root.join("mono-agent-002");
    for ws in [&ws1, &ws2] {
        std::fs::create_dir_all(ws.join(".jj")).unwrap();
    }
    seed_mono_repo(&workspace_root, &database_path);
    let now = current_epoch_s().unwrap();
    let mut store = Store::open_at(&database_path).unwrap();
    store
        .sync_workspaces(
            "mono",
            &[
                WorkspaceCandidate {
                    workspace_id: "mono-agent-001".into(),
                    workspace_path: ws1.clone(),
                },
                WorkspaceCandidate {
                    workspace_id: "mono-agent-002".into(),
                    workspace_path: ws2.clone(),
                },
            ],
        )
        .unwrap();
    store
        .set_workspace_last_activity("mono", "mono-agent-001", now - 7_200)
        .unwrap();
    store
        .set_workspace_last_activity("mono", "mono-agent-002", now - 7_200)
        .unwrap();

    assert!(
        store
            .begin_catchup_reservation("mono", "mono-agent-001", 100, 0)
            .unwrap()
    );
    assert!(store.begin_workspace_cleanup("mono", "mono-agent-002", 100, 0).unwrap());

    let runner = FakeRunner::new(vec![ExpectedCommand::ok(
        ws1.clone(),
        "jj",
        &["status", "--no-pager"],
        jj_status_clean(),
    )]);
    let report = run_pass(
        &runner,
        &no_processes(),
        &store,
        Some(&database_path),
        &CatchupOptions::builder()
            .min_idle_secs(1_800)
            .stagger(Duration::ZERO)
            .build(),
    )
    .expect("pass");
    runner.assert_exhausted();
    assert_eq!(report.caught_up, 1);
    assert_eq!(
        store.get_workspace_cleanup_status("mono", "mono-agent-001").unwrap(),
        None,
        "stale catch-up reservation must be taken over and released"
    );
    assert_eq!(
        store.get_workspace_cleanup_status("mono", "mono-agent-002").unwrap(),
        Some(CleanupStatus::Running),
        "repo-cleanup running mark must never be taken over"
    );
}

#[test]
fn failed_catchup_is_not_retried_until_backoff_elapses_while_other_candidates_progress() {
    let _env = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let (tempdir, database_path) = with_database_path();
    let workspace_root = tempdir.path().join("workspaces");
    let ws1 = workspace_root.join("mono-agent-001");
    let ws2 = workspace_root.join("mono-agent-002");
    for ws in [&ws1, &ws2] {
        std::fs::create_dir_all(ws.join(".jj")).unwrap();
    }
    seed_mono_repo(&workspace_root, &database_path);
    let now = current_epoch_s().unwrap();
    let mut store = Store::open_at(&database_path).unwrap();
    store
        .sync_workspaces(
            "mono",
            &[
                WorkspaceCandidate {
                    workspace_id: "mono-agent-001".into(),
                    workspace_path: ws1.clone(),
                },
                WorkspaceCandidate {
                    workspace_id: "mono-agent-002".into(),
                    workspace_path: ws2.clone(),
                },
            ],
        )
        .unwrap();
    store
        .set_workspace_last_activity("mono", "mono-agent-001", now - 7_200)
        .unwrap();
    store
        .set_workspace_last_activity("mono", "mono-agent-002", now - 7_200)
        .unwrap();
    record_timeout(&store, "mono-agent-001", now - 5);

    let first = FakeRunner::new(vec![
        ExpectedCommand::failing(ws1.clone(), "jj", &["status", "--no-pager"], "catch-up boom"),
        ExpectedCommand::ok(ws2.clone(), "jj", &["status", "--no-pager"], jj_status_clean()),
    ]);
    let report = run_pass(
        &first,
        &no_processes(),
        &store,
        Some(&database_path),
        &CatchupOptions::builder()
            .min_idle_secs(1_800)
            .stagger(Duration::ZERO)
            .build(),
    )
    .expect("first pass");
    first.assert_exhausted();
    assert_eq!(report.failed, 1);
    assert_eq!(report.caught_up, 1);
    let retry = store
        .get_workspace_catchup_retry("mono", "mono-agent-001")
        .unwrap()
        .expect("fail backoff");
    assert_eq!(retry.fail_count, 1);
    assert!(retry.retry_after_epoch_s > now);

    let second = FakeRunner::failing_every_command();
    let report = run_pass(
        &second,
        &no_processes(),
        &store,
        Some(&database_path),
        &CatchupOptions::builder()
            .min_idle_secs(1_800)
            .stagger(Duration::ZERO)
            .build(),
    )
    .expect("second pass");
    assert_eq!(report.failed, 0, "failed workspace must not be retried immediately");
    assert_eq!(report.caught_up, 0);
    assert!(
        store.latest_urgent_catchup_timeout_epoch_s(now, 0).unwrap().is_none(),
        "urgent trigger must stay quiet while the failed workspace is in backoff"
    );
}

#[test]
fn lease_prefer_probes_a_backed_off_workspace() {
    let _env = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let (tempdir, database_path) = with_database_path();
    let workspace_root = tempdir.path().join("workspaces");
    let ws1 = workspace_root.join("mono-agent-001");
    let ws2 = workspace_root.join("mono-agent-002");
    for ws in [&ws1, &ws2] {
        std::fs::create_dir_all(ws.join(".jj")).unwrap();
    }
    seed_mono_repo(&workspace_root, &database_path);
    {
        let mut store = Store::open_at(&database_path).unwrap();
        store
            .sync_workspaces(
                "mono",
                &[
                    WorkspaceCandidate {
                        workspace_id: "mono-agent-001".into(),
                        workspace_path: ws1.clone(),
                    },
                    WorkspaceCandidate {
                        workspace_id: "mono-agent-002".into(),
                        workspace_path: ws2.clone(),
                    },
                ],
            )
            .unwrap();
        record_timeout(&store, "mono-agent-001", current_epoch_s().unwrap());
    }

    let runner = lease_runner_for(&ws1, "head001");
    let leased = run_with_dependencies(
        Cli::parse_from([
            "cube",
            "workspace",
            "lease",
            "mono",
            "--task",
            "prefer backed off",
            "--prefer",
            "mono-agent-001",
        ]),
        Some(&database_path),
        &runner,
    )
    .expect("prefer lease");
    runner.assert_exhausted();
    assert_eq!(leased.payload["workspace"]["workspace_id"], "mono-agent-001");
    assert_eq!(leased.payload["health_scan"]["probe_backoff_skips"], 0);
    let store = Store::open_at(&database_path).unwrap();
    assert!(
        store
            .get_workspace_probe_timeout("mono", "mono-agent-001")
            .unwrap()
            .is_none(),
        "successful prefer probe must clear backoff"
    );
}

#[test]
fn clipped_scan_probe_timeout_does_not_record_backoff() {
    let _env = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let (tempdir, database_path) = with_database_path();
    let workspace_root = tempdir.path().join("workspaces");
    let ws1 = workspace_root.join("mono-agent-001");
    let ws2 = workspace_root.join("mono-agent-002");
    let ws3 = workspace_root.join("mono-agent-003");
    for ws in [&ws1, &ws2, &ws3] {
        std::fs::create_dir_all(ws.join(".jj")).unwrap();
    }
    seed_mono_repo(&workspace_root, &database_path);
    {
        let mut store = Store::open_at(&database_path).unwrap();
        store
            .sync_workspaces(
                "mono",
                &[
                    WorkspaceCandidate {
                        workspace_id: "mono-agent-001".into(),
                        workspace_path: ws1.clone(),
                    },
                    WorkspaceCandidate {
                        workspace_id: "mono-agent-002".into(),
                        workspace_path: ws2.clone(),
                    },
                    WorkspaceCandidate {
                        workspace_id: "mono-agent-003".into(),
                        workspace_path: ws3.clone(),
                    },
                ],
            )
            .unwrap();
    }

    let runner = FakeRunner::new(vec![
        ExpectedCommand::ok(ws1.clone(), "jj", &["status", "--no-pager"], jj_status_dirty())
            .taking(Duration::from_millis(2_200)),
        ExpectedCommand::ok(ws2.clone(), "jj", &["status", "--no-pager"], jj_status_clean())
            .taking(Duration::from_secs(30)),
    ])
    .failing_unexpected();
    let _ = run_with_dependencies(
        Cli::parse_from(["cube", "workspace", "lease", "mono", "--task", "clipped probe"]),
        Some(&database_path),
        &runner,
    );
    let store = Store::open_at(&database_path).unwrap();
    assert!(
        store
            .get_workspace_probe_timeout("mono", "mono-agent-002")
            .unwrap()
            .is_none(),
        "a probe clipped by the scan deadline must not record backoff"
    );
}

#[test]
fn full_budget_stale_recovery_deadline_records_probe_backoff() {
    let _env = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let (tempdir, database_path) = with_database_path();
    let workspace_root = tempdir.path().join("workspaces");
    let ws1 = workspace_root.join("mono-agent-001");
    let ws2 = workspace_root.join("mono-agent-002");
    for ws in [&ws1, &ws2] {
        std::fs::create_dir_all(ws.join(".jj")).unwrap();
    }
    seed_mono_repo(&workspace_root, &database_path);
    {
        let mut store = Store::open_at(&database_path).unwrap();
        store
            .sync_workspaces(
                "mono",
                &[
                    WorkspaceCandidate {
                        workspace_id: "mono-agent-001".into(),
                        workspace_path: ws1.clone(),
                    },
                    WorkspaceCandidate {
                        workspace_id: "mono-agent-002".into(),
                        workspace_path: ws2.clone(),
                    },
                ],
            )
            .unwrap();
    }

    // `jj status` must finish with enough of the 3s probe budget left to
    // spawn `update-stale` (`MIN_SUBPROCESS_BUDGET` is 1s). A 2.2s status
    // leaves 0.8s, so recovery never starts and the scan walks on to ws2.
    // `update-stale` then outlives the remaining full-budget timeout so
    // FakeRunner reports `CommandTimedOut` — the only error that records
    // probe-timeout backoff (a scan/probe `DeadlineExceeded` does not).
    let runner = lease_runner_for(&ws2, "head002").preceded_by(vec![
        ExpectedCommand::op_diverged(ws1.clone(), "jj", &["status", "--no-pager"]),
        ExpectedCommand::ok(ws1.clone(), "jj", &["workspace", "update-stale"], "").taking(Duration::from_secs(10)),
    ]);
    let leased = run_with_dependencies(
        Cli::parse_from([
            "cube",
            "workspace",
            "lease",
            "mono",
            "--task",
            "stale deadline",
            "--prefer",
            "mono-agent-001",
        ]),
        Some(&database_path),
        &runner,
    )
    .expect("lease");
    runner.assert_exhausted();
    assert_eq!(leased.payload["workspace"]["workspace_id"], "mono-agent-002");
    let store = Store::open_at(&database_path).unwrap();
    assert!(
        store
            .get_workspace_probe_timeout("mono", "mono-agent-001")
            .unwrap()
            .is_some(),
        "CommandTimedOut after a full-budget stale recovery must record backoff"
    );
}
