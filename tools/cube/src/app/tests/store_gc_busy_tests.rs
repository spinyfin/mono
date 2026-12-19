//! What a pass does when it cannot have the store: a process table that does
//! not answer, a gate another repo's pass is holding, hourly retry through the
//! pool trigger, and staggering detached children across repos.
use std::time::Duration;

use super::store_gc_tests::{
    fresh_index_command, make_pool_gc_due, op_log, op_log_command, pr_ref_commands, ps_command, seed_store_files,
    source_of,
};
use super::support::{
    ExpectedCommand, FakeRunner, audit_events, jj_workspace_list_command, lease_runner_for, no_processes,
    seed_mono_repo, with_database_path,
};
use clap::Parser;

use crate::app::dispatch::run_with_dependencies;
use crate::app::errors::CubeError;
use crate::app::store_gc::{
    CONCURRENT_RETRY_SECS, Collection, DEFAULT_KEEP, START_DELAY_ENV, START_DELAY_MAX_SECS, StoreGcOutcome,
    gc_repo_store, start_delay, store_gc_attention, store_gc_due, wait_for_jj_quiescence,
};
use crate::app::store_gc_quiet::{PerStoreQuietInTest, STAGGER_SECS, StoreGcInTest};
use crate::cli::Cli;
use crate::store::Store;

/// The host-wide probe, killed at its bound without answering.
fn ps_timing_out(source: &std::path::Path) -> ExpectedCommand {
    let mut ps = ps_command(source, "");
    ps.result = Err(CubeError::CommandTimedOut {
        program: ps.program.clone(),
        args: ps.args.clone(),
        timeout_secs: 1,
    });
    ps
}

#[test]
fn a_process_table_that_does_not_answer_in_time_counts_as_busy_and_is_asked_again() {
    let dir = tempfile::tempdir().unwrap();
    // No answer, then an answer with no jj in it: quiet.
    let runner = FakeRunner::new(vec![ps_timing_out(dir.path()), ps_command(dir.path(), "/bin/sh\n")]);
    let quiet = wait_for_jj_quiescence(&runner, dir.path(), Duration::from_secs(5), Duration::from_millis(10));
    runner.assert_exhausted();
    assert!(quiet.unwrap());

    // No answer for as long as the wait lasts: busy, and still not an error.
    let runner = FakeRunner::new(vec![ps_timing_out(dir.path()), ps_timing_out(dir.path())]);
    let quiet = wait_for_jj_quiescence(
        &runner,
        dir.path(),
        Duration::from_millis(100),
        Duration::from_millis(60),
    );
    runner.assert_exhausted();
    assert!(!quiet.unwrap());

    // Anything else the probe fails with is still a failure.
    let runner = FakeRunner::failing_every_command();
    wait_for_jj_quiescence(&runner, dir.path(), Duration::from_secs(5), Duration::from_millis(10))
        .expect_err("a probe that cannot run is not a busy host");
}

#[test]
fn a_pass_whose_process_probe_times_out_skips_the_store_instead_of_failing() {
    let (tempdir, database_path) = with_database_path();
    seed_mono_repo(&tempdir.path().join("workspaces"), &database_path);
    let source = seed_store_files(&source_of(&database_path));
    let record = Store::open_at(&database_path)
        .unwrap()
        .get_repo("mono")
        .unwrap()
        .unwrap();
    let now = crate::app::util::current_epoch_s().unwrap();
    // No abandon and no collection is scripted: either would fail the runner.
    let mut expected = vec![
        op_log_command(&source, &op_log(now)),
        fresh_index_command(&source),
        ps_timing_out(&source),
    ];
    expected.extend(pr_ref_commands(&source, "", ""));
    let runner = FakeRunner::new(expected);
    let report = gc_repo_store(
        &runner,
        Some(&database_path),
        &record,
        DEFAULT_KEEP,
        Duration::from_millis(200),
        false,
        None,
    )
    .expect("a probe that times out is a busy host, not a failed pass");
    runner.assert_exhausted();
    assert_eq!(report.collection, Collection::Skipped);
    assert_eq!(report.abandoned_through, None);
    assert!(
        audit_events(&tempdir)
            .iter()
            .any(|row| row["event"] == "repo.store_gc" && row["collection"] == "skipped"),
        "{:?}",
        audit_events(&tempdir)
    );
}

#[test]
fn a_gate_held_past_the_wait_is_recorded_as_busy_and_retried_within_the_hour() {
    let (tempdir, database_path) = with_database_path();
    seed_mono_repo(&tempdir.path().join("workspaces"), &database_path);
    let source = seed_store_files(&source_of(&database_path));
    // The first jj command of the pass gives up at the gate.
    let mut op_log = op_log_command(&source, "");
    op_log.result = Err(CubeError::MaintenanceBusy);
    let runner = FakeRunner::new(vec![op_log]);
    let _per_store = PerStoreQuietInTest::set(true);
    let error = run_with_dependencies(
        Cli::parse_from(["cube", "repo", "gc", "mono"]),
        Some(&database_path),
        &runner,
    )
    .expect_err("the command still reports that it could not run");
    runner.assert_exhausted();
    // The caller is told to come back, as for any command that met the gate.
    assert!(matches!(error, CubeError::MaintenanceBusy), "{error}");

    let store = Store::open_at(&database_path).unwrap();
    let attention = store_gc_attention(&store, &["mono".to_owned()]);
    assert_eq!(attention[0].last_outcome, StoreGcOutcome::Skipped, "busy, not failed");
    let now = crate::app::util::current_epoch_s().unwrap();
    assert!(!store_gc_due(&store, "mono", now), "not at once");
    assert!(
        store_gc_due(&store, "mono", now + CONCURRENT_RETRY_SECS),
        "but long before the next daily pass"
    );
    assert!(
        audit_events(&tempdir)
            .iter()
            .any(|row| row["event"] == "repo.store_gc" && row["outcome"] == "busy"),
        "{:?}",
        audit_events(&tempdir)
    );

    // Advance the persisted timestamps by an hour, including a recent pool
    // completion. There are no workspace rows or unrelated backlog. Exercise
    // the real lease dispatch, rather than just the store's due predicate.
    let key = crate::app::store_gc::store_gc_last_at_key("mono");
    let stamp = store.get_pool_metadata_i(&key).unwrap().unwrap();
    store
        .set_pool_metadata_i(&key, stamp - CONCURRENT_RETRY_SECS - 1)
        .unwrap();
    store
        .set_pool_metadata_i(crate::app::gc::POOL_GC_LAST_AT_KEY, now - CONCURRENT_RETRY_SECS)
        .unwrap();
    let workspace_root = tempdir.path().join("workspaces");
    let workspace = workspace_root.join("mono-agent-001");
    std::fs::create_dir_all(workspace.join(".jj")).unwrap();
    let lease_runner =
        lease_runner_for(&workspace, "abc1234").preceded_by(vec![jj_workspace_list_command(&workspace_root)]);
    let leased = run_with_dependencies(
        Cli::parse_from(["cube", "workspace", "lease", "mono", "--task", "retry"]),
        Some(&database_path),
        &lease_runner,
    )
    .expect("the lease triggers hourly upkeep despite the recent pool completion");
    lease_runner.assert_exhausted();
    assert_eq!(leased.payload["workspace"]["workspace_id"], "mono-agent-001");
    assert_eq!(
        lease_runner
            .detached_spawns()
            .iter()
            .map(|spawn| spawn.args.clone())
            .collect::<Vec<_>>(),
        [vec!["repo", "gc", "mono"]]
    );

    let again = FakeRunner::failing_every_command();
    crate::app::gc::maybe_trigger_pool_gc_with_spawner(
        &again,
        &no_processes(),
        &mut Store::open_at(&database_path).unwrap(),
        Some(&database_path),
        now,
        &|_| Ok(()),
    )
    .unwrap();
    assert!(
        again.detached_spawns().is_empty(),
        "the spawn stamp still deduplicates upkeep"
    );
}

#[test]
fn a_start_delay_is_read_from_the_child_environment_and_capped() {
    assert_eq!(start_delay(None), Duration::ZERO);
    assert_eq!(start_delay(Some("30")), Duration::from_secs(30));
    assert_eq!(start_delay(Some(" 30\n")), Duration::from_secs(30));
    assert_eq!(start_delay(Some("soon")), Duration::ZERO);
    assert_eq!(start_delay(Some("-5")), Duration::ZERO);
    let far_too_long = (START_DELAY_MAX_SECS * 10).to_string();
    assert_eq!(
        start_delay(Some(&far_too_long)),
        Duration::from_secs(START_DELAY_MAX_SECS)
    );
}

#[test]
fn upkeep_children_started_by_one_pool_pass_start_one_after_another() {
    let (tempdir, database_path) = with_database_path();
    let workspace_root = tempdir.path().join("workspaces");
    seed_mono_repo(&workspace_root, &database_path);
    let mut store = Store::open_at(&database_path).unwrap();
    let mut second = store.get_repo("mono").unwrap().unwrap();
    second.repo = "second".to_owned();
    second.workspace_prefix = "second-agent-".to_owned();
    second.source = Some(tempdir.path().join("source/second"));
    std::fs::create_dir_all(second.source.as_ref().unwrap().join(".jj")).unwrap();
    store.upsert_repo(&second).unwrap();
    make_pool_gc_due(&database_path);

    let runner = FakeRunner::failing_every_command();
    crate::app::gc::maybe_trigger_pool_gc_with_spawner(
        &runner,
        &no_processes(),
        &mut store,
        Some(&database_path),
        crate::app::util::current_epoch_s().unwrap(),
        &|_| Ok(()),
    )
    .unwrap();
    let spawns = runner.detached_spawns();
    assert_eq!(
        spawns.iter().map(|spawn| spawn.args[2].as_str()).collect::<Vec<_>>(),
        ["mono", "second"],
        "one child per due repo"
    );
    let delays: Vec<_> = spawns
        .iter()
        .map(|spawn| {
            spawn
                .env
                .iter()
                .find(|(name, _)| name == START_DELAY_ENV)
                .map(|(_, secs)| secs.clone())
        })
        .collect();
    assert_eq!(delays, [None, Some(STAGGER_SECS.to_string())]);
}

#[test]
fn turning_store_gc_off_skips_detached_upkeep_and_the_hourly_trigger() {
    let (tempdir, database_path) = with_database_path();
    seed_mono_repo(&tempdir.path().join("workspaces"), &database_path);
    let now = crate::app::util::current_epoch_s().unwrap();
    let mut store = Store::open_at(&database_path).unwrap();
    store
        .set_pool_metadata_i(
            &crate::app::store_gc::store_gc_last_at_key("mono"),
            now - crate::app::store_gc::STORE_GC_INTERVAL_SECS - 1,
        )
        .unwrap();
    store
        .set_pool_metadata_i(crate::app::gc::POOL_GC_LAST_AT_KEY, now - CONCURRENT_RETRY_SECS)
        .unwrap();
    store
        .set_pool_metadata_i(crate::app::gc::POOL_GC_STARTED_AT_KEY, 0)
        .unwrap();

    let _off = StoreGcInTest::set(false);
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
        "automatic upkeep is off: {:?}",
        runner.detached_spawns()
    );
    assert_eq!(
        store.get_pool_metadata_i(crate::app::gc::POOL_GC_LAST_AT_KEY).unwrap(),
        Some(now - CONCURRENT_RETRY_SECS),
        "a due store must not re-run the full pool pass when upkeep is off"
    );
    assert_eq!(
        store
            .get_pool_metadata_i(crate::app::gc::POOL_GC_STARTED_AT_KEY)
            .unwrap(),
        Some(0)
    );

    make_pool_gc_due(&database_path);
    let daily = FakeRunner::failing_every_command();
    crate::app::gc::maybe_trigger_pool_gc_with_spawner(
        &daily,
        &no_processes(),
        &mut Store::open_at(&database_path).unwrap(),
        Some(&database_path),
        now,
        &|_| Ok(()),
    )
    .unwrap();
    assert!(
        daily.detached_spawns().is_empty(),
        "the daily pass still runs, but it starts no store-upkeep children: {:?}",
        daily.detached_spawns()
    );
}

#[test]
fn a_busy_pass_does_not_schedule_an_hourly_retry_when_store_gc_is_off() {
    let (tempdir, database_path) = with_database_path();
    seed_mono_repo(&tempdir.path().join("workspaces"), &database_path);
    let source = seed_store_files(&source_of(&database_path));
    let mut op_log = op_log_command(&source, "");
    op_log.result = Err(CubeError::MaintenanceBusy);
    let runner = FakeRunner::new(vec![op_log]);
    let _per_store = PerStoreQuietInTest::set(true);
    let _off = StoreGcInTest::set(false);
    run_with_dependencies(
        Cli::parse_from(["cube", "repo", "gc", "mono"]),
        Some(&database_path),
        &runner,
    )
    .expect_err("the command still reports that it could not run");
    runner.assert_exhausted();

    let store = Store::open_at(&database_path).unwrap();
    let now = crate::app::util::current_epoch_s().unwrap();
    assert!(
        !store_gc_due(&store, "mono", now + CONCURRENT_RETRY_SECS),
        "hourly retry is part of automatic upkeep"
    );
    assert!(
        store_gc_due(&store, "mono", now + crate::app::store_gc::STORE_GC_INTERVAL_SECS),
        "the daily stamp still advances"
    );
}

#[test]
fn failing_to_locate_cube_stamps_upkeep_so_the_next_lease_does_not_re_run_pool_gc() {
    let (tempdir, database_path) = with_database_path();
    seed_mono_repo(&tempdir.path().join("workspaces"), &database_path);
    let now = crate::app::util::current_epoch_s().unwrap();
    let mut store = Store::open_at(&database_path).unwrap();
    store
        .set_pool_metadata_i(
            &crate::app::store_gc::store_gc_last_at_key("mono"),
            now - crate::app::store_gc::STORE_GC_INTERVAL_SECS - 1,
        )
        .unwrap();
    store
        .set_pool_metadata_i(crate::app::gc::POOL_GC_LAST_AT_KEY, now - CONCURRENT_RETRY_SECS)
        .unwrap();
    store
        .set_pool_metadata_i(crate::app::gc::POOL_GC_STARTED_AT_KEY, 0)
        .unwrap();

    let first = FakeRunner::failing_every_command().without_cube_executable();
    crate::app::gc::maybe_trigger_pool_gc_with_spawner(
        &first,
        &no_processes(),
        &mut store,
        Some(&database_path),
        now,
        &|_| Ok(()),
    )
    .unwrap();
    assert!(
        first.detached_spawns().is_empty(),
        "nothing to start without a cube binary: {:?}",
        first.detached_spawns()
    );
    assert!(
        !store_gc_due(&store, "mono", now),
        "the stamp advances even when the child cannot start"
    );
    assert_eq!(
        store
            .get_pool_metadata_i(crate::app::gc::POOL_GC_STARTED_AT_KEY)
            .unwrap(),
        Some(now)
    );

    let later = now + 10;
    let second = FakeRunner::failing_every_command().without_cube_executable();
    crate::app::gc::maybe_trigger_pool_gc_with_spawner(
        &second,
        &no_processes(),
        &mut Store::open_at(&database_path).unwrap(),
        Some(&database_path),
        later,
        &|_| Ok(()),
    )
    .unwrap();
    assert!(
        second.detached_spawns().is_empty(),
        "a stamped miss must not keep re-running the full pass: {:?}",
        second.detached_spawns()
    );
    assert_eq!(
        Store::open_at(&database_path)
            .unwrap()
            .get_pool_metadata_i(crate::app::gc::POOL_GC_STARTED_AT_KEY)
            .unwrap(),
        Some(now),
        "the first pass ran once; the next lease kept that stamp"
    );
}
