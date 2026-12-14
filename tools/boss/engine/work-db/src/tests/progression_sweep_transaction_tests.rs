//! The progression sweep's transaction scope: the candidates are read outside
//! the write transaction, and the write transaction re-checks each one so a
//! candidate that changes in between is not given a second writer.
use super::*;
use boss_protocol::{ExecutionKind, ExecutionStatus};
use std::cell::Cell;

const HOUR: i64 = 3600;

/// A chore stuck on a merge conflict for `hours` hours: a candidate.
fn stuck(db: &WorkDb, product: &str, name: &str, hours: i64) -> String {
    let id = create_test_chore_manual(db, product, name).id;
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE tasks SET status = 'blocked', blocked_reason = 'merge_conflict' WHERE id = ?1",
        [&id],
    )
    .unwrap();
    conn.execute(
        "UPDATE task_status_audit SET changed_at = CAST(changed_at AS INTEGER) - ?2 WHERE work_item_id = ?1",
        rusqlite::params![id, hours * HOUR],
    )
    .unwrap();
    id
}

fn progression_runs(db: &WorkDb, id: &str) -> Vec<WorkExecution> {
    db.list_executions(Some(id))
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == ExecutionKind::Progression)
        .collect()
}

/// A second connection to the same file, holding the writer lock until it is
/// dropped or committed.
fn hold_writer_lock(db: &WorkDb) -> crate::db_diagnostics::OwnedConnection {
    let holder = db.connect_new().unwrap();
    holder
        .execute_batch("BEGIN IMMEDIATE; INSERT INTO metadata(key, value) VALUES ('lock_probe', '1');")
        .unwrap();
    holder
}

/// While another connection holds the writer lock, the read half of a pass
/// completes: it reads the candidates without taking the lock. The previous
/// shape, one `IMMEDIATE` transaction around the whole pass, cannot even
/// begin until the lock is released.
#[test]
fn the_candidate_read_does_not_take_the_writer_lock() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db).id;
    let item = stuck(&db, &product, "Stuck on a conflict", 30);

    let holder = hold_writer_lock(&db);
    db.connect().unwrap().busy_timeout(std::time::Duration::ZERO).unwrap();

    let read = db.read_progression_pass(None).unwrap();
    assert_eq!(read.candidates, vec![item.clone()]);

    let blocked = db.mint_cleared_progression_executions_in_one_transaction(None);
    assert!(
        format!("{:#}", blocked.unwrap_err()).contains("locked"),
        "the single-transaction pass needs the writer lock before it reads"
    );

    holder.execute_batch("ROLLBACK").unwrap();
    let mint = db.mint_read_progression_pass(&read).unwrap();
    assert_eq!(mint.minted.len(), 1);
    assert_eq!(progression_runs(&db, &item).len(), 1);
}

/// Between the read and the write the writer lock is free, and the write half
/// takes it only to re-check and mint: another connection can commit while
/// the pass sits between its halves.
#[test]
fn the_writer_lock_is_free_between_the_read_and_the_write() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db).id;
    let item = stuck(&db, &product, "Stuck on a conflict", 30);
    let checked = Cell::new(false);
    let mint = db
        .mint_cleared_progression_executions_with(None, &|| {
            let other = db.connect_new().unwrap();
            other.busy_timeout(std::time::Duration::ZERO).unwrap();
            other
                .execute_batch("BEGIN IMMEDIATE; INSERT INTO metadata(key, value) VALUES ('between', '1'); COMMIT;")
                .expect("no writer lock is held between the halves");
            checked.set(true);
        })
        .unwrap();
    assert!(checked.get());
    assert_eq!(mint.minted.len(), 1);
    assert_eq!(progression_runs(&db, &item).len(), 1);
}

/// A candidate that picks up live work between the read and the write is
/// re-checked inside the write transaction and not minted a run.
#[test]
fn a_candidate_given_live_work_after_the_read_is_not_minted() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db).id;
    let picked_up = stuck(&db, &product, "Picked up meanwhile", 30);
    let untouched = stuck(&db, &product, "Still stuck", 20);

    let mint = db
        .mint_cleared_progression_executions_with(None, &|| {
            create_ready_chore_execution(&db, &picked_up);
        })
        .unwrap();

    let minted: Vec<_> = mint.minted.iter().map(|(c, _)| c.work_item_id.clone()).collect();
    assert_eq!(minted, vec![untouched.clone()]);
    assert!(progression_runs(&db, &picked_up).is_empty());
    assert_eq!(progression_runs(&db, &untouched).len(), 1);
}

/// Two passes that read the same candidates: the one that writes first mints
/// the run, and the other re-checks and finds the item is no longer a
/// candidate (its run is live work), so the item gets one run, not two.
#[test]
fn overlapping_passes_do_not_double_mint() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db).id;
    let item = stuck(&db, &product, "Stuck on a conflict", 30);
    let inner_minted = Cell::new(0);

    let outer = db
        .mint_cleared_progression_executions_with(None, &|| {
            let inner = db.mint_cleared_progression_executions(None).unwrap();
            inner_minted.set(inner.minted.len());
        })
        .unwrap();

    assert_eq!(inner_minted.get(), 1, "the pass that wrote first mints");
    assert!(
        outer.minted.is_empty(),
        "the overlapping pass must re-check: {:?}",
        outer.minted
    );
    let runs = progression_runs(&db, &item);
    assert_eq!(runs.len(), 1, "{runs:?}");
    assert_eq!(runs[0].status, ExecutionStatus::Ready);
}

/// A candidate held by the owner between the read and the write is not given
/// a run either: the re-check is the whole predicate, not only live work.
#[test]
fn a_candidate_held_by_the_owner_after_the_read_is_not_minted() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db).id;
    let item = stuck(&db, &product, "Deferred meanwhile", 30);

    let mint = db
        .mint_cleared_progression_executions_with(None, &|| {
            db.connect()
                .unwrap()
                .execute("UPDATE tasks SET deferred = 1 WHERE id = ?1", [&item])
                .unwrap();
        })
        .unwrap();

    assert!(mint.minted.is_empty(), "{:?}", mint.minted);
    assert!(progression_runs(&db, &item).is_empty());
}

/// When the read finds nothing to do, the write half takes no writer lock.
#[test]
fn a_pass_with_nothing_to_mint_takes_no_writer_lock_after_the_read() {
    let (_dir, db) = open_db();
    let read = db.read_progression_pass(None).unwrap();
    assert_eq!(read, crate::progression_candidates::ProgressionPassRead::default());
    let holder = hold_writer_lock(&db);
    db.connect().unwrap().busy_timeout(std::time::Duration::ZERO).unwrap();
    let mint = db.mint_read_progression_pass(&read).unwrap();
    assert!(mint.minted.is_empty() && mint.asked.is_empty());
    holder.execute_batch("ROLLBACK").unwrap();
}

/// The kill-switch path still mints exactly as before.
#[test]
fn the_single_transaction_pass_still_mints() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db).id;
    let item = stuck(&db, &product, "Stuck on a conflict", 30);
    let mint = db.mint_cleared_progression_executions_in_one_transaction(None).unwrap();
    assert_eq!(mint.minted.len(), 1);
    assert_eq!(progression_runs(&db, &item).len(), 1);
    let again = db.mint_cleared_progression_executions_in_one_transaction(None).unwrap();
    assert!(again.minted.is_empty());
}
