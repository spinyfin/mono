use crate::*;

fn fixture() -> (tempfile::TempDir, WorkDb, String) {
    let (dir, db) = crate::test_support::open_db();
    let product = crate::test_support::create_test_product(&db);
    let chore = crate::test_support::create_test_chore_manual(&db, product.id, "idle fallback");
    let execution = crate::test_support::request_manual_execution(&db, &chore.id);
    db.start_execution_run(&execution.id, "worker", "repo", "lease", "workspace", "/tmp/workspace")
        .unwrap();
    (dir, db, execution.id)
}

fn declare(db: &WorkDb, run: &str, at: i64, duration: u64) -> String {
    db.record_declared_wait(
        DeclareDurableWaitInput::builder()
            .execution_id(run)
            .reason("CI")
            .declared_at_epoch(at)
            .expires_at_epoch(at + duration as i64)
            .granted_secs(duration)
            .build(),
    )
    .unwrap()
    .wait_id
}

#[test]
fn deadline_renewal_and_terminal_status_guard_writes_atomically() {
    let (_dir, db, run) = fixture();
    let old = declare(&db, &run, 1000, 60);
    assert!(!db.queue_wait_resume(&old, "probe", 1059).unwrap());
    assert!(db.queue_wait_resume(&old, "probe", 1060).unwrap());
    let new = declare(&db, &run, 1060, 180);
    assert!(
        !db.record_wait_resume_delivery(&old, "probe", "writing", 1060, "write")
            .unwrap()
    );
    assert!(!db.queue_wait_resume(&old, "stale", 2000).unwrap());
    assert_eq!(db.latest_declared_wait(&run).unwrap().unwrap().id, new);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
            params![run],
        )
        .unwrap();
    assert!(!db.queue_wait_resume(&new, "late", 2000).unwrap());
}

#[test]
fn uncertain_writes_and_observed_resumption_survive_reopening() {
    let (_dir, db, run) = fixture();
    let wait = declare(&db, &run, 1000, 60);
    assert!(db.queue_wait_resume(&wait, "probe", 1060).unwrap());
    assert!(
        db.record_wait_resume_delivery(&wait, "probe", "writing", 1060, "starting transport")
            .unwrap()
    );
    let path = db.path().to_path_buf();
    drop(db);
    let db = crate::test_support::open_with_cached_schema(path).unwrap();
    assert!(!db.queue_wait_resume(&wait, "duplicate", 1100).unwrap());
    assert_eq!(db.wait_resume_record(&wait).unwrap().unwrap().state, "writing");
    assert!(db.record_expired_wait_resumed(&run, 1101).unwrap());
    assert!(!db.record_expired_wait_resumed(&run, 1102).unwrap());
    assert!(
        !db.record_wait_resume_delivery(&wait, "probe", "written", 1103, "late transport reply")
            .unwrap()
    );
    assert_eq!(db.wait_resume_record(&wait).unwrap().unwrap().state, "resumed");
}

#[test]
fn a_preexpiry_status_turn_does_not_consume_the_fallback() {
    let (_dir, db, run) = fixture();
    let wait = declare(&db, &run, 1000, 180);
    assert!(!db.record_expired_wait_resumed(&run, 1179).unwrap());
    assert!(db.wait_resume_record(&wait).unwrap().is_none());
    assert!(db.record_expired_wait_resumed(&run, 1180).unwrap());
    assert!(!db.queue_wait_resume(&wait, "unneeded", 1180).unwrap());
}

#[test]
fn migration_upgrades_existing_waits_without_inventing_delivery_evidence() {
    let (_dir, db, run) = fixture();
    let wait = declare(&db, &run, 1000, 60);
    db.connect()
        .unwrap()
        .execute_batch(
            "DROP TABLE execution_wait_resumes;
         DELETE FROM schema_migrations WHERE id = '20261218_0700_execution_wait_resume';",
        )
        .unwrap();
    let path = db.path().to_path_buf();
    drop(db);
    let upgraded = crate::test_support::open_with_cached_schema(path).unwrap();
    assert!(upgraded.wait_resume_record(&wait).unwrap().is_none());
    assert_eq!(upgraded.latest_declared_wait(&run).unwrap().unwrap().expires_at, 1060);
    assert!(upgraded.queue_wait_resume(&wait, "recovered", 1060).unwrap());
    let evidence = upgraded.wait_resume_record(&wait).unwrap();
    super::execution_wait_resume::migrate(&upgraded.connect().unwrap()).unwrap();
    assert_eq!(upgraded.wait_resume_record(&wait).unwrap(), evidence);
}
