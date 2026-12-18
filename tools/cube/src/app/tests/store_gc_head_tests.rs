//! Phase-accurate head and ancestry-walk failures in the audited GC pass.
use super::store_gc_tests::{
    gc_index_command, mono_record, op_log, op_log_command, pr_ref_commands, ps_command, run_host_quiet_gc,
    seed_store_files, source_of,
};
use super::support::{ExpectedCommand, FakeRunner, audit_events, seed_mono_repo, with_database_path};
use crate::app::dispatch::run_with_dependencies;
use crate::app::errors::CubeError;
use crate::app::store_gc::Collection;
use crate::cli::Cli;
use crate::command_runner::JjGate;
use clap::Parser;
use std::path::{Path, PathBuf};
use std::time::Duration;

fn marker_path(database: &Path) -> PathBuf {
    JjGate::quarantine_path(&JjGate::path(database.parent().unwrap()))
}

fn write_marker(database: &Path, owner: &Path) {
    std::fs::create_dir_all(marker_path(database).parent().unwrap()).unwrap();
    std::fs::write(marker_path(database), owner.display().to_string()).unwrap();
}

fn operation_command(source: &std::path::Path, head: &str, output: &str) -> ExpectedCommand {
    ExpectedCommand::ok(
        source.to_path_buf(),
        "jj",
        &[
            "--ignore-working-copy",
            "--at-operation",
            head,
            "debug",
            "operation",
            "--display",
            "operation",
            head,
        ],
        output,
    )
}

fn parent_of(parent: &str) -> String {
    format!("Operation {{ parents: [OperationId(\"{parent}\")], metadata: {{}} }}")
}

#[test]
fn the_ancestry_walk_reports_budget_exhaustion_differently_from_reaching_the_root() {
    use crate::app::store_gc_integrity::{MAX_ANCESTRY_OPERATIONS, require_safe_progress};

    let source = std::path::Path::new("/stores/mono");
    let id = |n: usize| format!("{n:0128x}");
    let ancestor = "f".repeat(128);

    // A long linear chain that never contains the ancestor, like a head built
    // on mono's pre-abandon history, runs out of budget.
    let chain: Vec<_> = (0..MAX_ANCESTRY_OPERATIONS)
        .map(|n| operation_command(source, &id(n), &parent_of(&id(n + 1))))
        .collect();
    let fake = FakeRunner::new(chain);
    let error = require_safe_progress(&fake, source, &ancestor, &id(0)).unwrap_err();
    // Exactly the budgeted number of lookups ran, then the walk stopped.
    fake.assert_exhausted();
    let text = error.to_string();
    assert!(text.contains("unsafe operation heads"), "{text}");
    assert!(
        text.contains(&format!("exceeded {MAX_ANCESTRY_OPERATIONS} operations / 60 seconds")),
        "{text}"
    );
    assert!(!text.contains("no readable parents"), "{text}");

    // A short chain that ends at the root operation says so instead.
    let fake = FakeRunner::new(vec![
        operation_command(source, &id(0), &parent_of(&id(1))),
        operation_command(source, &id(1), "Operation { parents: [], metadata: {} }"),
    ]);
    let text = require_safe_progress(&fake, source, &ancestor, &id(0))
        .unwrap_err()
        .to_string();
    fake.assert_exhausted();
    assert!(text.contains("no readable parents"), "{text}");
    assert!(!text.contains("exceeded"), "{text}");
}

/// Run the repo's gc pass through the CLI so the persisted outcome is the
/// one `cube workspace list` would show.
fn gc_with_concurrent_head(abandonable: bool) -> (tempfile::TempDir, std::path::PathBuf, Result<(), CubeError>) {
    let (tempdir, database) = with_database_path();
    seed_mono_repo(&tempdir.path().join("workspaces"), &database);
    let source = seed_store_files(&source_of(&database));
    std::fs::write(source.join(".jj/repo/op_heads/heads/raced"), b"").unwrap();
    let verify = |head: &str| gc_index_command(&source, &["--at-operation", head, "debug", "reindex"]);
    let now = crate::app::util::current_epoch_s().unwrap();
    let mut expected = if abandonable {
        // An abandonable log: the pass waits for a quiet host, takes the
        // exclusive gate and must re-read the heads before rewriting.
        vec![
            op_log_command(&source, &op_log(now)),
            verify("head"),
            verify("raced"),
            ps_command(&source, ""),
            ps_command(&source, ""),
        ]
    } else {
        // Nothing is old enough to abandon, so the pass reaches the
        // collection rebuild with both heads still there.
        vec![
            op_log_command(&source, &format!("{} {now}\n", "a".repeat(64))),
            verify("head"),
            verify("raced"),
        ]
    };
    expected.extend(pr_ref_commands(&source, "", ""));
    let fake = FakeRunner::new(expected);
    let result = run_host_quiet_gc(Cli::parse_from(["cube", "repo", "gc", "mono"]), Some(&database), &fake).map(|_| ());
    fake.assert_exhausted();
    (tempdir, database, result)
}

fn assert_retryable_skip(tempdir: &tempfile::TempDir, database: &std::path::Path) {
    let rows = audit_events(tempdir);
    let row = rows.iter().find(|row| row["event"] == "repo.store_gc").unwrap();
    assert_eq!(row["collection"], "concurrent", "{row}");
    assert!(!rows.iter().any(|row| row["outcome"] == "failed"));
    assert!(!row.to_string().contains("Repair"), "{row}");
    // The persisted outcome is a skip, and it counts toward the attention the
    // listing raises: a store that is busy every time must not go unreported.
    let store = crate::store::Store::open_at(database).unwrap();
    assert_eq!(
        store
            .get_pool_metadata_i(&crate::app::store_gc::store_gc_outcome_key("mono"))
            .unwrap(),
        Some(3)
    );
    assert_eq!(
        store
            .get_pool_metadata_i(&crate::app::store_gc::store_gc_failures_key("mono"))
            .unwrap()
            .unwrap_or(0),
        1
    );
    // No quarantine marker was left behind.
    let gate = crate::command_runner::JjGate::path(database.parent().unwrap());
    assert!(!crate::command_runner::JjGate::quarantine_path(&gate).exists());
}

#[test]
fn two_heads_before_any_rewrite_are_a_retryable_skip_not_a_failure() {
    let (tempdir, database, result) = gc_with_concurrent_head(false);
    result.expect("a concurrent head is a skip, not an error");
    assert_retryable_skip(&tempdir, &database);
}

#[test]
fn a_preexisting_second_head_stops_an_abandonable_pass_before_op_abandon() {
    // The FakeRunner has no `op abandon` expectation, so running one fails
    // the test; the pass must also not blame a race or ask for a repair.
    let (tempdir, database, result) = gc_with_concurrent_head(true);
    result.expect("a pre-existing second head is a skip, not an error");
    assert_retryable_skip(&tempdir, &database);
}

/// A pass whose collection is followed by a second head published by a
/// concurrent worker. `descends` is whether that head builds on the head the
/// collection ran against.
fn collect_then_publish_a_head(descends: bool) -> (tempfile::TempDir, Result<Collection, CubeError>) {
    let (tempdir, database) = with_database_path();
    seed_mono_repo(&tempdir.path().join("workspaces"), &database);
    let source = seed_store_files(&source_of(&database));
    std::fs::remove_dir(source.join(".git")).unwrap();
    let heads = source.join(".jj/repo/op_heads/heads");
    let original = "b".repeat(128);
    let raced = "c".repeat(128);
    std::fs::rename(heads.join("head"), heads.join(&original)).unwrap();
    let verify = |head: &str| gc_index_command(&source, &["--at-operation", head, "debug", "reindex"]);
    let now = crate::app::util::current_epoch_s().unwrap();
    let parent_output = if descends {
        parent_of(&original)
    } else {
        "Operation { parents: [], metadata: {} }".to_owned()
    };
    let mut expected = vec![
        op_log_command(&source, &format!("{original} {now}\n")),
        verify(&original),
        verify(&original),
        ps_command(&source, ""),
        gc_index_command(&source, &["util", "gc", "--expire", "now"]).creating_dir(heads.join(&raced)),
        verify(&original),
        operation_command(&source, &raced, &parent_output),
    ];
    if descends {
        expected.push(verify(&raced));
    }
    let fake = FakeRunner::new(expected);
    let result = crate::app::store_gc::gc_repo_store(
        &fake,
        Some(&database),
        &mono_record(&database),
        crate::app::store_gc::DEFAULT_KEEP,
        std::time::Duration::from_millis(200),
        false,
        None,
    )
    .map(|report| report.collection);
    fake.assert_exhausted();
    (tempdir, result)
}

#[test]
fn a_benign_head_published_after_the_collection_is_verified_not_refused() {
    let (tempdir, result) = collect_then_publish_a_head(true);
    assert_eq!(result.unwrap(), Collection::Immediate);
    assert!(
        !audit_events(&tempdir)
            .iter()
            .any(|row| row["event"] == "repo.store_gc" && row["outcome"] == "failed")
    );
}

#[test]
fn an_unsafe_head_published_after_the_collection_says_collection_completed() {
    let (tempdir, result) = collect_then_publish_a_head(false);
    let text = result.unwrap_err().to_string();
    assert!(text.contains("collection completed"), "{text}");
    assert!(text.contains("fresh-index verification was not performed"), "{text}");
    assert!(!text.contains("nothing was collected"), "{text}");
    let row = audit_events(&tempdir)
        .into_iter()
        .find(|row| row["event"] == "repo.store_gc" && row["outcome"] == "failed")
        .unwrap();
    let audited = row["error"].as_str().unwrap();
    assert!(audited.contains("collection completed"), "{audited}");
    assert!(!audited.contains("nothing was collected"), "{audited}");
}

#[test]
fn an_abandon_raced_by_a_second_head_still_asks_for_repair() {
    // The after-abandon failure keeps its repair advice: abandoned ancestry
    // may be merged by the next jj command.
    let (tempdir, database) = with_database_path();
    seed_mono_repo(&tempdir.path().join("workspaces"), &database);
    let source = seed_store_files(&source_of(&database));
    let heads = source.join(".jj/repo/op_heads/heads");
    let now = crate::app::util::current_epoch_s().unwrap();
    let fake = FakeRunner::new(vec![
        op_log_command(&source, &op_log(now)),
        gc_index_command(&source, &["--at-operation", "head", "debug", "reindex"]),
        ps_command(&source, ""),
        ps_command(&source, ""),
        super::store_gc_tests::abandon_command(&source).creating_dir(heads.join("interrupted")),
    ]);
    let error = run_host_quiet_gc(Cli::parse_from(["cube", "repo", "gc", "mono"]), Some(&database), &fake)
        .expect_err("raced abandon");
    fake.assert_exhausted();
    let text = error.to_string();
    assert!(text.contains("2 operation heads after the abandon"), "{text}");
    assert!(text.contains("Repair the operation heads"), "{text}");
}

#[test]
fn the_oldest_client_declaration_is_stored_per_repo() {
    let (tempdir, database) = with_database_path();
    seed_mono_repo(&tempdir.path().join("workspaces"), &database);
    let source = seed_store_files(&source_of(&database));
    let version = |text: &str| ExpectedCommand::ok(source.clone(), "jj", &["--version"], text);
    let run_gc =
        |fake: &FakeRunner| run_host_quiet_gc(Cli::parse_from(["cube", "repo", "gc", "mono"]), Some(&database), fake);

    // Without a declaration a newer jj is refused, and the message says where to declare.
    let fake = FakeRunner::new(vec![version("jj 0.34.0\n")]);
    let error = run_gc(&fake).expect_err("undeclared newer collector");
    fake.assert_exhausted();
    assert!(
        error.to_string().contains("cube repo declare-oldest-jj mono"),
        "{error}"
    );

    // A malformed declaration is rejected and changes nothing.
    let fake = FakeRunner::default();
    for version in ["0.47", "1.0"] {
        let error = run_with_dependencies(
            Cli::parse_from(["cube", "repo", "declare-oldest-jj", "mono", version]),
            Some(&database),
            &fake,
        )
        .unwrap_err();
        assert!(error.to_string().contains("not supported yet"), "{error}");
        let probe = FakeRunner::new(vec![ExpectedCommand::ok(
            source.clone(),
            "jj",
            &["--version"],
            &format!("jj {version}.0"),
        )]);
        let error = crate::app::store_gc_integrity::collector_version(&probe, &source, "mono", (9, 0)).unwrap_err();
        assert!(error.to_string().contains("not supported yet"), "{error}");
        assert!(!error.to_string().contains("declare-oldest-jj"), "{error}");
        probe.assert_exhausted();
    }
    for bad in [
        "0",
        "0.34.1",
        "latest",
        "0.34-rc1",
        "0.1000",
        "0.-1",
        "99999999999999999999.0",
        "0.34+x",
    ] {
        run_with_dependencies(
            Cli::parse_from(["cube", "repo", "declare-oldest-jj", "mono", bad]),
            Some(&database),
            &fake,
        )
        .expect_err("malformed version");
    }

    // The explicit, audited, per-repo declaration is what lets a newer jj collect.
    run_with_dependencies(
        Cli::parse_from(["cube", "repo", "declare-oldest-jj", "mono", "0.34"]),
        Some(&database),
        &fake,
    )
    .unwrap();
    assert!(
        audit_events(&tempdir)
            .iter()
            .any(|row| row["event"] == "repo.oldest_jj_declared" && row["oldest_jj"] == "0.34")
    );
    let mut op_log = op_log_command(&source, "");
    op_log.result = Err(CubeError::InvalidArgument("op log unreadable".into()));
    let fake = FakeRunner::new(vec![version("jj 0.34.0\n"), op_log]);
    run_gc(&fake).expect_err("op log failure");
    fake.assert_exhausted();
    assert!(
        audit_events(&tempdir)
            .iter()
            .any(|row| row["outcome"] == "failed" && row["collector_jj_version"] == "jj 0.34.0")
    );
}

#[test]
fn every_collector_newer_than_the_oldest_client_stages_its_rewrite() {
    use crate::app::store_gc_integrity::uses_staged_rewrite;
    // Small 0.26 stores keep the in-place path; large stores must not exclude
    // leases for the rewrite. Newer jj also needs the working-copy refresh.
    assert!(!uses_staged_rewrite((0, 26), 9_999));
    assert!(uses_staged_rewrite((0, 26), 10_000));
    for minor in [27, 32, 36, 40, 45, 46] {
        assert!(uses_staged_rewrite((0, minor), 0), "0.{minor}");
    }
}

#[test]
fn a_refresh_is_refused_while_a_second_head_exists() {
    let dir = tempfile::tempdir().unwrap();
    let heads = dir.path().join(".jj/repo/op_heads/heads");
    std::fs::create_dir_all(&heads).unwrap();
    std::fs::write(heads.join("rewritten"), b"").unwrap();
    std::fs::write(heads.join("sibling"), b"").unwrap();
    // No jj command is expected: update-stale would merge the heads.
    let runner = FakeRunner::new(vec![]);
    let error =
        crate::app::store_gc::recover_refresh(&runner, dir.path(), "original", "rewritten", Duration::from_secs(1))
            .unwrap_err();
    assert!(error.to_string().contains("2 operation heads"), "{error}");
    runner.assert_exhausted();
}

#[test]
fn a_pending_refresh_is_redone_and_verified_before_readers_are_admitted() {
    let (tempdir, database) = with_database_path();
    seed_mono_repo(&tempdir.path().join("workspaces"), &database);
    let source = seed_store_files(&source_of(&database));
    write_marker(&database, &source);
    let refresh = marker_path(&database).with_extension("refresh");
    // The seeded store's one head is the published rewrite.
    std::fs::write(&refresh, "original\nhead").unwrap();
    let update_stale = || ExpectedCommand::ok(source.clone(), "jj", &["workspace", "update-stale"], "");
    let mut failing = update_stale();
    failing.result = Err(CubeError::InvalidArgument("working copy refresh failed".into()));

    let fake = FakeRunner::new(vec![ps_command(&source, ""), failing]);
    let error = JjGate::shared_for_database_with_runner(Some(&database), &fake)
        .err()
        .expect("recovery fails closed");
    assert!(matches!(error, CubeError::MaintenanceQuarantined(_)), "{error}");
    fake.assert_exhausted();
    assert!(marker_path(&database).exists() && refresh.exists());

    let fake = FakeRunner::new(vec![ps_command(&source, ""), update_stale()]);
    JjGate::shared_for_database_with_runner(Some(&database), &fake).unwrap();
    fake.assert_exhausted();
    assert!(!marker_path(&database).exists() && !refresh.exists());
}

#[test]
fn a_refresh_record_for_a_rewrite_that_never_became_the_head_is_dropped() {
    let (tempdir, database) = with_database_path();
    seed_mono_repo(&tempdir.path().join("workspaces"), &database);
    let source = seed_store_files(&source_of(&database));
    write_marker(&database, &source);
    let refresh = marker_path(&database).with_extension("refresh");
    // The seeded store's one head is the original: publication never happened.
    std::fs::write(&refresh, "head\nnever-published").unwrap();
    // No jj command is expected: there is nothing to refresh.
    let fake = FakeRunner::new(vec![ps_command(&source, "")]);
    JjGate::shared_for_database_with_runner(Some(&database), &fake).unwrap();
    fake.assert_exhausted();
    assert!(!marker_path(&database).exists() && !refresh.exists());
}
