//! Navigator board measurements on a private production-shaped database.
use super::*;
use boss_metrics::population_timing::PopulationTrace;
use std::time::Instant;

#[test]
fn navigator_history_scale_measurement() {
    let (_dir, db) = super::work_tree_scale_tests::open_seeded("navigator-history-scale");
    let product = "scale-product-0";
    {
        let mut connection = db.connect().unwrap();
        let tx = connection.transaction().unwrap();
        let description = "Synthetic completed work with a representative revision brief. ".repeat(50);
        for i in 0..4000 {
            tx.execute(
                "INSERT INTO tasks(id, product_id, kind, name, description, status,
                 parent_task_id, created_at, updated_at, completed_at)
                 VALUES (?1, ?2, ?3, ?1, ?4, 'done', ?5, '1', '1', '1')",
                params![
                    format!("history-{i:05}"),
                    product,
                    if i % 2 == 0 { "chore" } else { "revision" },
                    description,
                    (i % 2 == 1).then(|| format!("history-{:05}", i - 1)),
                ],
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }
    let selection = boss_protocol::DoneSectionSelection::for_local_day(1_797_480_000, 0, 1, []);
    // Both paths use an empty projection and fresh application caches on the
    // same database and test worker. Repeat in alternating order to expose
    // page-cache/order effects without changing Bazel's caches.
    for sample in 0..3 {
        let variants = if sample % 2 == 0 { [false, true] } else { [true, false] };
        for bounded in variants {
            let start = Instant::now();
            let (tree, _) = db
                .refresh_board_projection_for_selection(
                    product,
                    &mut None,
                    &mut PopulationTrace::disabled(),
                    &crate::board_caches::BoardCaches::default(),
                    1_797_480_000,
                    bounded.then_some(&selection),
                )
                .unwrap();
            let items = tree.tasks.len() + tree.chores.len();
            let bytes = serde_json::to_vec(&tree).unwrap().len();
            println!(
                "navigator_history sample={sample} bounded={bounded} items={items} bytes={bytes} total_ms={:.3}",
                start.elapsed().as_secs_f64() * 1000.0
            );
            if !bounded {
                assert_eq!(
                    tree.tasks
                        .iter()
                        .chain(&tree.chores)
                        .filter(|t| t.status == TaskStatus::Done)
                        .count(),
                    10640
                );
            }
        }
    }
}
