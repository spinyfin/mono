use super::*;
use std::sync::mpsc;
use std::time::Duration;

#[test]
fn committed_write_before_publication_cannot_join_the_old_tree() {
    let dir = tempfile::tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("tree.db")).unwrap();
    let product = db
        .create_product(boss_protocol::CreateProductInput::builder().name("Before").build())
        .unwrap();
    let loads = WorkTreeLoads::default();
    let revision = AtomicU64::new(0);
    let (started, running) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let gate = StdMutex::new(gate);
    let (joining, registered) = mpsc::channel();
    std::thread::scope(|scope| {
        let first = scope.spawn(|| {
            loads
                .flights
                .run(
                    BoardViewKey::new(&product.id, None),
                    || loads.freshness(&db, &revision),
                    || {
                        let tree = db.reader().unwrap().get_work_tree(&product.id).unwrap();
                        started.send(()).unwrap();
                        gate.lock().unwrap().recv_timeout(Duration::from_secs(10)).unwrap();
                        Ok((0, tree))
                    },
                )
                .unwrap()
        });
        running.recv_timeout(Duration::from_secs(10)).unwrap();
        // An independent writer proves the fence does not rely on a callback
        // on the engine's own connection, or on publishing an invalidation.
        let writer = rusqlite::Connection::open(db.path()).unwrap();
        writer
            .execute("UPDATE products SET name = 'After' WHERE id = ?1", [&product.id])
            .unwrap();
        let second = scope.spawn(|| {
            loads
                .flights
                .run(
                    BoardViewKey::new(&product.id, None),
                    || {
                        let stamp = loads.freshness(&db, &revision);
                        joining.send(()).unwrap();
                        stamp
                    },
                    || Ok((0, db.reader().unwrap().get_work_tree(&product.id).unwrap())),
                )
                .unwrap()
        });
        registered.recv_timeout(Duration::from_secs(10)).unwrap();
        release.send(()).unwrap();
        let first = first.join().unwrap();
        let second = second.join().unwrap();
        assert_eq!(first.value.as_ref().unwrap().1.product.name, "Before");
        assert_eq!(second.value.as_ref().unwrap().1.product.name, "After");
        assert!(second.sequence > first.sequence);
        assert_eq!(revision.load(Ordering::SeqCst), 0);
    });
}

#[test]
fn invalidation_without_a_database_write_changes_the_fence() {
    let dir = tempfile::tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("tree.db")).unwrap();
    let loads = WorkTreeLoads::default();
    let revision = AtomicU64::new(0);
    let before = loads.freshness(&db, &revision).unwrap();
    revision.fetch_add(1, Ordering::SeqCst);
    let after = loads.freshness(&db, &revision).unwrap();
    assert_ne!(before, after);
    assert_eq!(before.1, after.1);
}

#[test]
fn freshness_probe_and_tree_read_do_not_wait_for_an_uncommitted_writer() {
    let dir = tempfile::tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("tree.db")).unwrap();
    let product = db
        .create_product(boss_protocol::CreateProductInput::builder().name("Committed").build())
        .unwrap();
    let writer = rusqlite::Connection::open(db.path()).unwrap();
    writer
        .execute_batch("BEGIN IMMEDIATE; UPDATE products SET name = 'Uncommitted'")
        .unwrap();
    let loaded = WorkTreeLoads::default()
        .load(
            &db,
            &AtomicU64::new(0),
            &boss_metrics::Registry::new(),
            &product.id,
            None,
            &mut boss_metrics::population_timing::PopulationTrace::disabled(),
        )
        .unwrap();
    assert_eq!(loaded.value.as_ref().unwrap().1.product.name, "Committed");
    writer.execute_batch("ROLLBACK").unwrap();
}

#[test]
fn projection_retention_evicts_the_least_recently_read_product() {
    let loads = WorkTreeLoads::default();
    let k = |name: &str| BoardViewKey::new(name, None);
    let hot = loads.projection(&k("hot"));
    let cold = loads.projection(&k("cold"));
    loads.projection(&k("third"));
    loads.projection(&k("fourth"));
    assert!(Arc::ptr_eq(&hot, &loads.projection(&k("hot"))));
    loads.projection(&k("fifth"));
    assert!(Arc::ptr_eq(&hot, &loads.projection(&k("hot"))));
    assert!(!Arc::ptr_eq(&cold, &loads.projection(&k("cold"))));
}

#[test]
fn done_section_selection_and_boundaries_separate_projection_cache_slots() {
    let loads = WorkTreeLoads::default();
    let day1 = boss_protocol::DoneSectionSelection::for_local_day(1_775_611_800, 0, 1, ["today".into()]);
    let day1_more =
        boss_protocol::DoneSectionSelection::for_local_day(1_775_611_800, 0, 1, ["today".into(), "yesterday".into()]);
    let day2 = boss_protocol::DoneSectionSelection::for_local_day(1_775_611_800 + 86_400, 0, 1, ["today".into()]);

    let full = loads.projection(&BoardViewKey::new("p1", None));
    let sel_day1 = loads.projection(&BoardViewKey::new("p1", Some(day1.clone())));
    assert!(!Arc::ptr_eq(&full, &sel_day1));

    // Same canonical selection reuses the same slot even if unknown bucket ids were included.
    let mut with_stale = day1.clone();
    with_stale.expanded_buckets.insert("weekday-99".into());
    assert!(Arc::ptr_eq(
        &sel_day1,
        &loads.projection(&BoardViewKey::new("p1", Some(with_stale)))
    ));

    let sel_day1_more = loads.projection(&BoardViewKey::new("p1", Some(day1_more)));
    let sel_day2 = loads.projection(&BoardViewKey::new("p1", Some(day2)));
    assert!(!Arc::ptr_eq(&sel_day1, &sel_day1_more));
    assert!(!Arc::ptr_eq(&sel_day1, &sel_day2));
}

#[test]
fn repeated_toggles_and_rollover_do_not_evict_other_products() {
    let loads = WorkTreeLoads::default();
    let base_day = 1_775_611_800i64;
    let p2_slot = loads.projection(&BoardViewKey::new("p2", None));
    let p3_slot = loads.projection(&BoardViewKey::new("p3", None));
    let p4_slot = loads.projection(&BoardViewKey::new("p4", None));

    // Repeatedly toggle expanded buckets and roll over days on p1.
    let first_p1 = loads.projection(&BoardViewKey::new(
        "p1",
        Some(boss_protocol::DoneSectionSelection::for_local_day(
            base_day,
            0,
            1,
            ["today".into()],
        )),
    ));
    for day in 1..=5 {
        let sel = boss_protocol::DoneSectionSelection::for_local_day(
            base_day + day * 86_400,
            0,
            1,
            ["today".into(), "earlier".into()],
        );
        loads.projection(&BoardViewKey::new("p1", Some(sel)));
    }

    // p1's oldest view was evicted within p1's own per-product cap.
    let reloaded_first_p1 = loads.projection(&BoardViewKey::new(
        "p1",
        Some(boss_protocol::DoneSectionSelection::for_local_day(
            base_day,
            0,
            1,
            ["today".into()],
        )),
    ));
    assert!(!Arc::ptr_eq(&first_p1, &reloaded_first_p1));

    // Other products' warm projections remain completely intact.
    assert!(Arc::ptr_eq(&p2_slot, &loads.projection(&BoardViewKey::new("p2", None))));
    assert!(Arc::ptr_eq(&p3_slot, &loads.projection(&BoardViewKey::new("p3", None))));
    assert!(Arc::ptr_eq(&p4_slot, &loads.projection(&BoardViewKey::new("p4", None))));
}

/// A reconnect burst re-requests the board once per connection. Unchanged
/// state must not turn each request into a cold rebuild: only the first load
/// may build the projection from a snapshot, however many clients ask.
#[test]
fn a_burst_of_loads_on_unchanged_state_builds_the_board_once() {
    const BURST: usize = 16;
    let dir = tempfile::tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("burst.db")).unwrap();
    let product = db
        .create_product(boss_protocol::CreateProductInput::builder().name("Burst").build())
        .unwrap();
    let loads = WorkTreeLoads::default();
    let revision = AtomicU64::new(0);
    let metrics = boss_metrics::Registry::new();
    std::thread::scope(|scope| {
        for _ in 0..BURST {
            scope.spawn(|| {
                let loaded = loads
                    .load(
                        &db,
                        &revision,
                        &metrics,
                        &product.id,
                        None,
                        &mut boss_metrics::population_timing::PopulationTrace::disabled(),
                    )
                    .unwrap();
                assert_eq!(loaded.value.as_ref().unwrap().1.product.name, "Burst");
            });
        }
    });
    let all_snapshots: u64 = metrics
        .counter_snapshots()
        .iter()
        .filter(|c| c.name.starts_with("board.projection.snapshot."))
        .map(|c| c.value)
        .sum();
    assert_eq!(
        all_snapshots, 1,
        "exactly one load builds the projection from a snapshot"
    );
}
