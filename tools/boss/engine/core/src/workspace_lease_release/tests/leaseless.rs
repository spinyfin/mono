//! Runs that end without a workspace lease still have their detached
//! processes stopped, and say so when they cannot be.

use super::*;
use crate::config::ReaperMode;
use crate::orphan_reaper::{OrphanReaperPolicy, with_scoped_policy};
use boss_engine_storage_values::attention_kinds::RUN_PROCESSES_SURVIVED_ATTENTION_KIND;
use std::time::Duration;

fn leaseless_terminal_execution(db: &WorkDb, name: &str) -> WorkExecution {
    let product = create_test_product(db);
    let chore = create_test_chore(db, product.id.clone(), name);
    let execution = create_ready_chore_execution(db, chore.id);
    db.mark_execution_orphaned(&execution.id, "worker pane gone").unwrap();
    let execution = db.get_execution(&execution.id).unwrap();
    assert!(execution.cube_lease_id.is_none());
    assert!(execution.status.is_terminal());
    execution
}

#[tokio::test]
async fn default_log_only_mode_logs_leaseless_escaped_jobs_without_signalling_them() {
    let logs = crate::test_support::log_capture::install();
    let (_dir, db) = open_db();
    let execution = leaseless_terminal_execution(&db, "leaseless-log-only");
    let elsewhere = tempfile::TempDir::new().unwrap();
    let nohup = spawn_escaped(Escape::Nohup, elsewhere.path(), Some(&execution.id));

    reap_leaseless_run_processes(&db, &execution).await;

    assert!(nohup.is_alive(), "log-only default must not signal escaped jobs");
    let text = String::from_utf8_lossy(&logs.lock()).into_owned();
    assert!(
        text.contains("would_kill") && text.contains(&execution.id) && text.contains(&nohup.pid().to_string()),
        "expected structured would_kill log entry for pid {}, got:\n{text}",
        nohup.pid()
    );
    assert!(
        db.list_attention_items(&execution.id).unwrap().is_empty(),
        "log-only mode must not file a survivor attention item"
    );
}

#[tokio::test]
async fn enforce_mode_stops_escaped_jobs_of_a_finished_run_without_a_lease() {
    let (_dir, db) = open_db();
    let execution = leaseless_terminal_execution(&db, "leaseless");
    let elsewhere = tempfile::TempDir::new().unwrap();
    let nohup = spawn_escaped(Escape::Nohup, elsewhere.path(), Some(&execution.id));
    let setsid = spawn_escaped(Escape::Setsid, elsewhere.path(), Some(&execution.id));
    let other_run = spawn_escaped(Escape::Nohup, elsewhere.path(), Some("exec_another_run"));

    with_scoped_policy(
        OrphanReaperPolicy::fixed(ReaperMode::Enforce, ReaperMode::LogOnly),
        reap_leaseless_run_processes(&db, &execution),
    )
    .await;

    assert!(nohup.exited_within(Duration::from_secs(5)), "nohup job survived");
    assert!(setsid.exited_within(Duration::from_secs(5)), "new-session job survived");
    assert!(other_run.is_alive(), "another run's job must not be signalled");
    assert!(
        db.list_attention_items(&execution.id).unwrap().is_empty(),
        "a clean reap files nothing"
    );
}

#[tokio::test]
async fn a_non_terminal_run_is_never_reaped_even_in_enforce_mode() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "non-terminal-leaseless");
    let execution = create_ready_chore_execution(&db, chore.id);
    let elsewhere = tempfile::TempDir::new().unwrap();
    let job = spawn_escaped(Escape::Nohup, elsewhere.path(), Some(&execution.id));

    with_scoped_policy(
        OrphanReaperPolicy::fixed(ReaperMode::Enforce, ReaperMode::LogOnly),
        reap_leaseless_run_processes(&db, &execution),
    )
    .await;

    assert!(
        job.is_alive(),
        "a run whose DB row is non-terminal (e.g. re-adopted) must never be signalled"
    );
}

#[tokio::test]
async fn a_run_that_still_holds_a_lease_is_left_to_the_release_gate() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "leased");
    let execution = create_ready_chore_execution(&db, chore.id);
    let (execution, _run) = db
        .start_execution_run(&execution.id, "worker", "mono", "lease-held", "ws-held", "/tmp/ws-held")
        .unwrap();
    let elsewhere = tempfile::TempDir::new().unwrap();
    let job = spawn_escaped(Escape::Nohup, elsewhere.path(), Some(&execution.id));

    with_scoped_policy(
        OrphanReaperPolicy::fixed(ReaperMode::Enforce, ReaperMode::LogOnly),
        reap_leaseless_run_processes(&db, &execution),
    )
    .await;

    assert!(job.is_alive(), "the lease release gate owns this run's cleanup");
}

#[test]
fn survivors_are_reported_once_by_pid() {
    let (_dir, db) = open_db();
    let execution = leaseless_terminal_execution(&db, "survivors");

    report_leaseless_cleanup(&db, &execution, Ok(()));
    assert!(db.list_attention_items(&execution.id).unwrap().is_empty());

    for _ in 0..2 {
        report_leaseless_cleanup(
            &db,
            &execution,
            Err(anyhow::anyhow!("worker processes survived cleanup: [4242, 4243]")),
        );
    }
    let items = db.list_attention_items(&execution.id).unwrap();
    assert_eq!(items.len(), 1, "{items:?}");
    assert_eq!(items[0].kind, RUN_PROCESSES_SURVIVED_ATTENTION_KIND);
    assert!(
        items[0].body_markdown.contains("[4242, 4243]"),
        "{}",
        items[0].body_markdown
    );
}
