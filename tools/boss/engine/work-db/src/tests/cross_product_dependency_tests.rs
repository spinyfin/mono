//! `blocks` edges whose two ends belong to different products.

use super::*;

/// Two products with one autostart chore each: the dependent in the first, the
/// prerequisite in the second.
fn two_products(db: &WorkDb) -> (Task, Task) {
    let home = create_test_product_named(db, "Harbor");
    let other = create_test_product_named(db, "Lighthouse");
    (
        create_test_chore(db, home.id, "dependent"),
        create_test_chore(db, other.id, "prerequisite"),
    )
}

fn blocks(db: &WorkDb, dependent: &Task, prerequisite: &Task) -> Result<WorkItemDependency> {
    db.add_dependency(AddDependencyInput {
        dependent: dependent.id.clone(),
        prerequisite: prerequisite.id.clone(),
        relation: None,
    })
}

fn chore(db: &WorkDb, id: &str) -> Task {
    let WorkItem::Chore(task) = db.get_work_item(id).unwrap() else {
        panic!("{id} is not a chore")
    };
    task
}

#[test]
fn a_prerequisite_in_another_product_holds_the_dependent_until_it_is_done() {
    let db = WorkDb::open(temp_db_path("cross-product-hold")).unwrap();
    let (dependent, prerequisite) = two_products(&db);
    blocks(&db, &dependent, &prerequisite).unwrap();

    // Held: blocked on the board, and the dispatch gate refuses to start it.
    assert_eq!(chore(&db, &dependent.id).status, TaskStatus::Blocked);
    db.reconcile_product_executions(&dependent.product_id).unwrap();
    let executions = db.list_executions(Some(&dependent.id)).unwrap();
    assert!(
        executions
            .iter()
            .all(|execution| execution.status != ExecutionStatus::Ready),
        "{executions:?}"
    );
    let refusal = db
        .request_execution(RequestExecutionInput::builder().work_item_id(&dependent.id).build())
        .unwrap_err()
        .to_string();
    assert!(refusal.contains("gated by"), "{refusal}");

    // The card names the peer, which its own board does not hold.
    let tree = db.get_work_tree(&dependent.product_id).unwrap();
    let card = tree.chores.iter().find(|task| task.id == dependent.id).unwrap();
    assert_eq!(
        card.blocked_status_summary.as_ref().map(|s| s.summary.clone()),
        Some(format!(
            "Blocked by lighthouse/T{} prerequisite",
            prerequisite.short_id.unwrap()
        ))
    );

    // Released by the other product's status change alone.
    db.update_work_item(
        &prerequisite.id,
        WorkItemPatch {
            status: Some("done".to_owned()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    assert_eq!(chore(&db, &dependent.id).status, TaskStatus::Todo);
    let executions = db.list_executions(Some(&dependent.id)).unwrap();
    assert!(
        executions
            .iter()
            .any(|execution| execution.status == ExecutionStatus::Ready),
        "{executions:?}"
    );
}

#[test]
fn a_cycle_that_spans_two_products_is_refused() {
    let db = WorkDb::open(temp_db_path("cross-product-cycle")).unwrap();
    let (dependent, prerequisite) = two_products(&db);
    let middle = create_test_chore(&db, dependent.product_id.clone(), "middle");
    blocks(&db, &dependent, &prerequisite).unwrap();
    blocks(&db, &prerequisite, &middle).unwrap();

    let err = blocks(&db, &middle, &dependent).unwrap_err();
    assert!(
        err.downcast_ref::<boss_protocol::DependencyCycleError>().is_some(),
        "{err:#}"
    );
}

#[test]
fn the_flag_gates_new_cross_product_edges_only() {
    let db = WorkDb::open(temp_db_path("cross-product-flag")).unwrap();
    let (dependent, prerequisite) = two_products(&db);

    db.set_cross_product_dependencies_enabled(false).unwrap();
    let refusal = blocks(&db, &dependent, &prerequisite).unwrap_err().to_string();
    assert!(refusal.contains("within a single product"), "{refusal}");

    db.set_cross_product_dependencies_enabled(true).unwrap();
    blocks(&db, &dependent, &prerequisite).unwrap();

    // An edge made while the flag was on still holds once it is off.
    db.set_cross_product_dependencies_enabled(false).unwrap();
    assert_eq!(chore(&db, &dependent.id).status, TaskStatus::Blocked);
}
