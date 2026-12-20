use super::*;

/// Compare against the single-item evaluator, not another call to the shared
/// board collector. Failure output deliberately omits card data and identifiers
/// so this also works with an authorized private snapshot.
pub(super) fn assert_scalar_runtimes(conn: &Connection, tree: &WorkTree, now: i64) {
    let cards: Vec<_> = tree.tasks.iter().chain(&tree.chores).collect();
    let mut scalar = Vec::new();
    for task in &cards {
        scalar.push(
            crate::dispatch_helpers::compute_task_runtime(
                conn,
                &task.id,
                &mut 0,
                now,
                crate::queued_wait::ReviewNaming::Deferred,
            )
            .unwrap()
            .runtime,
        );
    }
    crate::queued_wait::annotate_unscheduled_many(conn, cards.into_iter().zip(&mut scalar), None).unwrap();
    let expected: HashMap<_, _> = tree
        .task_runtimes
        .iter()
        .map(|runtime| (&runtime.work_item_id, runtime))
        .collect();
    for runtime in scalar {
        assert!(
            serde_json::to_value(&runtime).unwrap() == serde_json::to_value(expected[&runtime.work_item_id]).unwrap(),
            "batched and single-item runtime data differ"
        );
    }
}
