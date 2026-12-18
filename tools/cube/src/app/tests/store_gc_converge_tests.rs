//! A pass on a store that stays in use: the head moves while the rewrite is
//! prepared and again while it is caught up, other stores' jj runs beside it,
//! and a pass that fails part-way leaves files for the next one to clear.
//!
//! Every fixture is seeded with operation files nothing reaches, as a store
//! whose earlier passes failed holds them. That also puts the fixture past
//! the size at which the oldest shared client stages its rewrite, so these
//! tests take the staged path on every jj under test.
use super::*;
use crate::app::store_gc::{Converge, MAX_REPREPARES, StoreGcReport, measure_op_store};
use crate::app::store_gc_integrity::{OLDEST_SHARED_CLIENT_JJ, uses_staged_rewrite};
use crate::app::store_gc_quiet::{ESCALATE_BUSY_PASSES, lease_hold_path, wait_for_lease_hold};
use crate::app::tests::support::{EXCLUSIVE_GATE_WAIT, audit_events};
use workspace_procs_testing::{StaticProcessTable, fake_process};

/// Long enough for any single step of a pass on a fixture.
const QUIET_WAIT: Duration = Duration::from_secs(5);

/// Add operation files no head reaches until the store is one the oldest
/// shared client stages its rewrite for.
pub(super) fn seed_orphan_operations(f: &Fixture) -> Vec<PathBuf> {
    let operations = f.root.join(".jj/repo/op_store/operations");
    let mut count = measure_op_store(&f.root).operations;
    let mut orphans = Vec::new();
    while !uses_staged_rewrite(OLDEST_SHARED_CLIENT_JJ, count) {
        let orphan = operations.join(format!("{:0128x}", orphans.len() + 1));
        std::fs::write(&orphan, b"").unwrap();
        orphans.push(orphan);
        count += 1;
    }
    orphans
}

pub(super) fn converge_collect(
    f: &Fixture,
    database: &Path,
    runner: &dyn CommandRunner,
    quiescence: Duration,
    converge: Converge<'_>,
) -> Result<StoreGcReport> {
    gc_repo_store(
        runner,
        Some(database),
        &staged_record(f),
        Duration::ZERO,
        quiescence,
        false,
        Some(converge),
    )
}

/// Operation files that are neither in the store's log nor seeded orphans:
/// what a rewrite that was never published leaves behind.
fn stray_operation_files(f: &Fixture, orphans: &[PathBuf]) -> Vec<PathBuf> {
    let log = f.jj(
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
    let reachable: std::collections::HashSet<&str> = log.lines().map(str::trim).collect();
    std::fs::read_dir(f.root.join(".jj/repo/op_store/operations"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| !orphans.contains(path))
        .filter(|path| !reachable.contains(path.file_name().unwrap().to_str().unwrap()))
        .collect()
}

/// The directories rewrites are prepared in that are still in the store.
fn scratch_dirs(f: &Fixture) -> Vec<PathBuf> {
    std::fs::read_dir(f.root.join(".jj"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.file_name().unwrap().to_string_lossy().starts_with("cube-rewrite-"))
        .collect()
}

fn git(f: &Fixture, args: &[&str]) -> Result<String> {
    f.runner.run(&RealCommandRunner::invocation(&f.root, "git", args))
}

fn worker_log(f: &Fixture) -> String {
    f.jj(&f.ws, &["workspace", "update-stale"]);
    f.jj(&f.ws, &["log", "-r", "all()", "--no-graph", "-T", "description"])
}

#[test]
fn a_head_that_moves_during_preparation_and_every_catch_up_still_converges() {
    let (f, database) = staged_fixture();
    let orphans = seed_orphan_operations(&f);
    // More moves than a pass that prepares again each time would survive.
    let moves = MAX_REPREPARES + 2;
    let mut runner = Hooked::new(&f);
    // A worker describes its commit while the rewrite is prepared, and again
    // during each of the first catch-ups.
    runner.on_scratch_abandon = Box::new(move |f, n| {
        if n < moves {
            f.jj(&f.ws, &["describe", "-m", &format!("worker progress {n}")]);
        }
        None
    });
    let processes = no_processes();
    let report = converge_collect(&f, &database, &runner, QUIET_WAIT, Converge::new(&processes, false, 0)).unwrap();

    assert_eq!(report.collection, Collection::Immediate);
    assert_eq!(report.catch_ups as usize, moves);
    assert_eq!(
        runner.scratch_abandons.get(),
        moves + 1,
        "one preparation, then one catch-up per move"
    );
    assert!(report.abandoned_through.is_some());
    assert_eq!(report.lease_hold_ms, 0, "nothing was held to get there");
    assert_eq!(crate::app::store_gc::count_op_heads(&f.root).unwrap(), 1);
    assert_eq!(staged_markers(&database), (false, false));
    assert!(!staged_op_descriptions(&f).contains("reconcile"));
    // Nothing of the preparation is left, and the collection took the
    // unreachable operation files with it.
    assert_eq!(report.unpublished_removed, 0);
    assert_eq!(scratch_dirs(&f), Vec::<PathBuf>::new());
    assert_eq!(stray_operation_files(&f, &orphans), Vec::<PathBuf>::new());
    assert!(orphans.iter().all(|orphan| !orphan.exists()));
    assert!(report.index_refreshed);
    // The store still hands out workspaces, and the worker's last write is in
    // the published history.
    f.jj(
        &f.root,
        &["workspace", "add", f._dir.path().join("second").to_str().unwrap()],
    );
    assert!(worker_log(&f).contains(&format!("worker progress {}", moves - 1)));
}

#[test]
fn a_head_that_never_holds_still_costs_the_pass_and_leaves_nothing_behind() {
    let (f, database) = staged_fixture();
    let orphans = seed_orphan_operations(&f);
    let mut runner = Hooked::new(&f);
    runner.on_scratch_abandon = Box::new(|f, n| {
        f.jj(&f.ws, &["describe", "-m", &format!("progress {n}")]);
        None
    });
    let processes = no_processes();
    let report = converge_collect(
        &f,
        &database,
        &runner,
        QUIET_WAIT,
        Converge {
            budget: Duration::from_secs(2),
            ..Converge::new(&processes, false, 0)
        },
    )
    .unwrap();

    assert_eq!(report.collection, Collection::Concurrent);
    assert!(report.catch_ups >= 1, "{}", report.catch_ups);
    assert_eq!(report.abandoned_through, None);
    assert_eq!(staged_markers(&database), (false, false));
    assert_eq!(crate::app::store_gc::count_op_heads(&f.root).unwrap(), 1);
    // Every rewrite the pass wrote and did not publish is gone again: the
    // store holds what it held before, plus the operations the worker wrote.
    assert_eq!(
        report.unpublished_removed, 0,
        "unpublished output never entered the shared store"
    );
    assert_eq!(scratch_dirs(&f), Vec::<PathBuf>::new());
    assert_eq!(stray_operation_files(&f, &orphans), Vec::<PathBuf>::new());
    assert!(orphans.iter().all(|orphan| orphan.exists()), "nothing was collected");
    // The worker lost nothing: its last write is still its commit.
    let last_write = runner.scratch_abandons.get() - 1;
    assert!(worker_log(&f).contains(&format!("progress {last_write}")));
}

#[test]
fn a_store_busy_pass_after_pass_gets_its_window_by_holding_new_leases() {
    let (f, database) = staged_fixture();
    let orphans = seed_orphan_operations(&f);
    let hold_path = lease_hold_path("scratch", Some(&database)).unwrap();
    let writes = Cell::new(0usize);
    // Lease traffic: it writes an operation during every rewrite, and stops
    // only while new leases are held.
    let traffic = |f: &Fixture, _: usize| {
        let held = wait_for_lease_hold(&hold_path, Duration::from_millis(20)).unwrap() > Duration::ZERO;
        if !held {
            let n = writes.replace(writes.get() + 1);
            f.jj(&f.ws, &["describe", "-m", &format!("lease traffic {n}")]);
        }
        None::<CubeError>
    };
    let processes = no_processes();
    let hold_max = Duration::from_secs(30);
    let pass = |lease_hold: bool, consecutive_busy: i64| {
        let mut runner = Hooked::new(&f);
        runner.on_scratch_abandon = Box::new(&traffic);
        let report = converge_collect(
            &f,
            &database,
            &runner,
            QUIET_WAIT,
            Converge {
                // One look at the store, so the outcome does not depend on
                // how fast this machine is.
                budget: Duration::ZERO,
                hold_max,
                ..Converge::new(&processes, lease_hold, consecutive_busy)
            },
        )
        .unwrap();
        (report, runner.scratch_abandons.get())
    };

    // A first busy pass does not hold leases, and neither does a pass that
    // may not.
    for (lease_hold, consecutive_busy) in [(true, 0), (false, ESCALATE_BUSY_PASSES)] {
        let (report, abandons) = pass(lease_hold, consecutive_busy);
        assert_eq!(report.collection, Collection::Concurrent);
        assert_eq!(report.lease_hold_ms, 0);
        assert_eq!((report.catch_ups, abandons), (1, 2));
        assert_eq!(scratch_dirs(&f), Vec::<PathBuf>::new());
    }

    // After enough busy passes it does: the traffic stops, one more catch-up
    // reaches the head, and the rewrite is published.
    let (report, abandons) = pass(true, ESCALATE_BUSY_PASSES);
    assert_eq!(report.collection, Collection::Immediate);
    assert_eq!(
        (report.catch_ups, abandons),
        (2, 3),
        "one catch-up before the hold, one under it"
    );
    assert!(report.lease_hold_ms > 0);
    assert!(report.lease_hold_ms < hold_max.as_millis(), "{}", report.lease_hold_ms);
    assert_eq!(
        wait_for_lease_hold(&hold_path, QUIET_WAIT).unwrap(),
        Duration::ZERO,
        "the hold ends with the pass"
    );
    assert_eq!(crate::app::store_gc::count_op_heads(&f.root).unwrap(), 1);
    assert_eq!(staged_markers(&database), (false, false));
    assert!(orphans.iter().all(|orphan| !orphan.exists()));
    assert!(worker_log(&f).contains(&format!("lease traffic {}", writes.get() - 1)));
}

#[test]
fn the_next_pass_clears_what_a_failed_pass_left_in_the_store() {
    let (f, database) = staged_fixture();
    let orphans = seed_orphan_operations(&f);
    let mut failing = Hooked::new(&f);
    // The head moves during the preparation, and the catch-up that follows
    // dies: the pass ends with a finished rewrite it never published.
    failing.on_scratch_abandon = Box::new(|f, n| {
        if n == 0 {
            f.jj(&f.ws, &["describe", "-m", "worker progress"]);
            return None;
        }
        Some(CubeError::InvalidArgument("catch-up interrupted".into()))
    });
    let processes = no_processes();
    let converge = Converge::new(&processes, false, 0);
    let error = converge_collect(&f, &database, &failing, QUIET_WAIT, converge).unwrap_err();
    assert!(error.to_string().contains("catch-up interrupted"), "{error}");
    let left_behind = stray_operation_files(&f, &orphans);
    assert!(left_behind.is_empty(), "unpublished rewrites stay private");
    assert_eq!(
        scratch_dirs(&f).len(),
        1,
        "the completed private rewrite is recoverable"
    );
    assert_eq!(staged_markers(&database), (false, false));

    let report = converge_collect(&f, &database, &Hooked::new(&f), QUIET_WAIT, converge).unwrap();
    assert_eq!(report.unpublished_removed, left_behind.len());
    assert!(left_behind.iter().all(|file| !file.exists()));
    assert_eq!(scratch_dirs(&f), Vec::<PathBuf>::new());
    assert_eq!(stray_operation_files(&f, &orphans), Vec::<PathBuf>::new());
    assert_eq!(report.collection, Collection::Immediate);
    assert_eq!(crate::app::store_gc::count_op_heads(&f.root).unwrap(), 1);
    assert!(worker_log(&f).contains("worker progress"));
}

#[test]
fn failures_after_real_rewrite_writes_never_leak_output_to_the_shared_store() {
    for (fail_on, journal_failure) in [(0, false), (1, false), (0, true), (1, true)] {
        let (f, database) = staged_fixture();
        let orphans = seed_orphan_operations(&f);
        let wrote_output = Cell::new(false);
        let mut failing = Hooked::new(&f);
        failing.on_scratch_abandon = Box::new(|f, n| {
            f.jj(&f.ws, &["describe", "-m", &format!("worker progress {n}")]);
            None
        });
        failing.after_scratch_abandon = Box::new(|f, n| {
            if n != fail_on {
                return None;
            }
            let scratch = scratch_dirs(f).pop().unwrap();
            let operations = scratch.join(".jj/repo/op_store/operations");
            assert!(
                std::fs::read_dir(&operations).unwrap().any(|entry| {
                    !f.root
                        .join(".jj/repo/op_store/operations")
                        .join(entry.unwrap().file_name())
                        .exists()
                }),
                "the real child wrote private output before the fault"
            );
            wrote_output.set(true);
            if journal_failure {
                let record = scratch.join("cube-produced-heads");
                if record.is_file() {
                    std::fs::remove_file(&record).unwrap();
                }
                // Fail persistence after child success, before importing.
                std::fs::create_dir(&record).unwrap();
                None
            } else {
                // Model interruption after real writes but before reporting
                // success or recording the resulting head.
                Some(CubeError::InvalidArgument("interrupted after real writes".into()))
            }
        });
        let processes = no_processes();
        let error = converge_collect(&f, &database, &failing, QUIET_WAIT, Converge::new(&processes, false, 0))
            .expect_err("the injected post-write fault must fail preparation");
        assert!(wrote_output.get(), "{error}");
        assert!(stray_operation_files(&f, &orphans).is_empty());
        assert!(
            orphans.iter().all(|path| path.exists()),
            "no successful util gc cleaned up the fault"
        );
        assert!(worker_log(&f).contains(&format!("worker progress {fail_on}")));
    }
}

#[test]
fn collection_removes_the_keep_ref_and_object_of_a_commit_only_abandoned_operations_showed() {
    let (f, database) = staged_fixture();
    seed_orphan_operations(&f);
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
    std::fs::File::open(f.root.join(".git/objects").join(prefix).join(suffix))
        .unwrap()
        .set_modified(std::time::SystemTime::now() - Duration::from_secs(30 * 24 * 60 * 60))
        .unwrap();

    let processes = no_processes();
    let report = converge_collect(
        &f,
        &database,
        &Hooked::new(&f),
        QUIET_WAIT,
        Converge::new(&processes, false, 0),
    )
    .unwrap();
    assert_eq!(report.collection, Collection::Immediate);
    // The published head took over the old head's index, which still lists
    // the commit; the collection ran on one rebuilt for the rewritten log.
    assert!(report.index_refreshed);
    assert!(!keep_refs().lines().any(|name| name == keep_ref), "{}", keep_refs());
    git(&f, &["cat-file", "-e", doomed]).expect_err("the abandoned commit's object is pruned");
    // What the store still shows is all there.
    assert!(worker_log(&f).contains("three"));
    f.jj(&f.root, &["log", "-r", "all()", "--no-graph", "-T", "commit_id"]);
}

#[test]
fn only_jj_on_this_store_makes_a_pass_wait() {
    let (f, database) = staged_fixture();
    let orphans = seed_orphan_operations(&f);
    let elsewhere = f._dir.path().join("another-store");
    std::fs::create_dir_all(elsewhere.join(".jj/repo")).unwrap();
    let jj_in =
        |dir: &Path| StaticProcessTable::new(vec![fake_process(10, 1, "jj", Some(&dir.to_string_lossy()))], 900);
    let short = Duration::from_millis(300);

    // A worker's jj in one of this store's workspaces, for as long as the
    // pass looks: nothing is published.
    let here = jj_in(&f.ws);
    let report = converge_collect(
        &f,
        &database,
        &Hooked::new(&f),
        short,
        Converge {
            budget: short,
            ..Converge::new(&here, false, 0)
        },
    )
    .unwrap();
    assert_eq!(report.collection, Collection::Skipped);
    assert_eq!(report.abandoned_through, None);
    assert_eq!(
        report.unpublished_removed, 0,
        "unpublished output never entered the shared store"
    );
    assert_eq!(scratch_dirs(&f), Vec::<PathBuf>::new());
    assert_eq!(stray_operation_files(&f, &orphans), Vec::<PathBuf>::new());

    // A jj working on some other store is no reason to wait.
    let there = jj_in(&elsewhere);
    let report = converge_collect(
        &f,
        &database,
        &Hooked::new(&f),
        QUIET_WAIT,
        Converge::new(&there, false, 0),
    )
    .unwrap();
    assert_eq!(report.collection, Collection::Immediate);
    assert!(report.abandoned_through.is_some());
    assert!(orphans.iter().all(|orphan| !orphan.exists()));
}

#[test]
fn a_gate_another_pass_holds_for_longer_than_this_one_waits_is_reported_busy() {
    let (f, database) = staged_fixture();
    let other_pass = JjGate::exclusive(&JjGate::path(f._dir.path()), EXCLUSIVE_GATE_WAIT).unwrap();
    let processes = no_processes();
    let error = converge_collect(
        &f,
        &database,
        &Hooked::new(&f),
        Duration::from_millis(100),
        Converge::new(&processes, false, 0),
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
