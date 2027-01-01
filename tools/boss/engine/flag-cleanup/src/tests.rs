use super::*;
use std::sync::{
    Arc,
    atomic::{AtomicI64, Ordering},
};

fn fixture() -> (
    tempfile::TempDir,
    boss_work_db::WorkDb,
    FeatureFlagsStore,
    Arc<AtomicI64>,
    String,
) {
    let dir = tempfile::tempdir().unwrap();
    let db = boss_work_db::WorkDb::open(dir.path().join("work.db")).unwrap();
    let product = db
        .create_product(
            boss_protocol::CreateProductInput::builder()
                .name("Boss")
                .repo_remote_url("https://github.com/example/boss")
                .build(),
        )
        .unwrap();
    let clock = Arc::new(AtomicI64::new(1_700_000_000));
    let read = clock.clone();
    let flags = FeatureFlagsStore::with_registries(
        dir.path().join("flags.toml"),
        std::iter::once(boss_feature_flags::test_support::flag("auto_flag_cleanup", true))
            .chain(
                boss_feature_flags::CLASSIFIED_LEGACY_KILL_SWITCHES
                    .iter()
                    .take(12)
                    .map(|name| boss_feature_flags::test_support::flag(name, true)),
            )
            .collect(),
        vec![],
    )
    .with_clock(Arc::new(move || read.load(Ordering::SeqCst)));
    flags.load().unwrap();
    flags.snapshot_all(None);
    clock.store(1_700_000_000 + 8 * 86_400, Ordering::SeqCst);
    (dir, db, flags, clock, product.id)
}

fn manual(db: &boss_work_db::WorkDb, product: &str, name: &str) {
    db.flag_cleanup_task(
        product,
        name,
        Some(
            CreateChoreInput::builder()
                .product_id(product)
                .name(format!("Manual {name}"))
                .build(),
        ),
    )
    .unwrap();
}

#[test]
fn partial_manual_overlap_is_absent_from_recorded_names_title_count_and_brief() {
    let (_dir, db, flags, clock, product) = fixture();
    let expired = flags.expired_kill_switches(clock.load(Ordering::SeqCst));
    let claimed = &expired[0].name;
    manual(&db, &product, claimed);
    let (task, names) = file_expired_cleanup_batch(
        &Context {
            work_db: &db,
            feature_flags: &flags,
        },
        &product,
        clock.load(Ordering::SeqCst),
    )
    .unwrap()
    .unwrap();
    assert!(!names.contains(claimed));
    assert!(!task.description.contains(&format!("`{claimed}`")));
    assert!(task.name.contains(&format!("{} expired", names.len())));
    assert_eq!(
        task.created_via,
        format!("{}{}", boss_protocol::CREATED_VIA_FLAG_CLEANUP_PREFIX, names.join(","))
    );
}

#[test]
fn fully_claimed_first_batch_does_not_starve_later_flags_and_done_batch_stays_claimed() {
    let (_dir, db, flags, clock, product) = fixture();
    let now = clock.load(Ordering::SeqCst);
    let expired = flags.expired_kill_switches(now);
    let batches = cleanup_batches(&expired, flags.flag_specs());
    for entry in &batches[0] {
        manual(&db, &product, &entry.name);
    }
    let context = Context {
        work_db: &db,
        feature_flags: &flags,
    };
    let (task, names) = file_expired_cleanup_batch(&context, &product, now).unwrap().unwrap();
    assert!(names.iter().all(|name| batches[1].iter().any(|e| &e.name == name)));
    db.update_work_item_with_basis(
        &task.id,
        boss_protocol::WorkItemPatch::builder().status("done").build(),
        boss_protocol::LAST_STATUS_ACTOR_HUMAN,
        "test",
    )
    .unwrap();
    assert!(file_expired_cleanup_batch(&context, &product, now).unwrap().is_none());
}

#[test]
fn staged_teardown_seen_by_sweep_stays_held_on_release_and_human_start_wins() {
    let (_dir, db, flags, clock, product) = fixture();
    let task = db
        .create_chore_with_creation_provenance(
            CreateChoreInput::builder()
                .product_id(&product)
                .name("Delete legacy generated_flags mechanism and &str FlagQuery after sweep drain, and time builds")
                .autostart(false)
                .build(),
            boss_protocol::LAST_STATUS_ACTOR_ENGINE,
            None,
            None,
            boss_protocol::CreationTrigger::FlagCleanup {
                flag: "teardown".into(),
            },
        )
        .unwrap();
    let context = Context {
        work_db: &db,
        feature_flags: &flags,
    };
    run(&context, clock.load(Ordering::SeqCst), &[]).unwrap();
    db.release_project_task_with_cleanup_hold(&task.id, boss_protocol::LAST_STATUS_ACTOR_HUMAN, "rpc:release_project")
        .unwrap();
    assert!(!db.get_task_including_deleted(&task.id).unwrap().unwrap().autostart);
    db.update_work_item_with_basis(
        &task.id,
        boss_protocol::WorkItemPatch::builder().autostart(true).build(),
        boss_protocol::LAST_STATUS_ACTOR_HUMAN,
        "explicit start",
    )
    .unwrap();
    gate_legacy_teardown(&context, &product).unwrap();
    assert!(db.get_task_including_deleted(&task.id).unwrap().unwrap().autostart);
}

#[test]
fn typed_brief_points_to_owning_declaration_instead_of_a_nonexistent_legacy_file() {
    let dir = tempfile::tempdir().unwrap();
    let store = FeatureFlagsStore::with_registries(
        dir.path().join("flags.toml"),
        vec![boss_feature_flags::test_support::flag("typed_fixture", true)],
        vec![],
    );
    let brief = Target::resolve("typed_fixture", &store).unwrap().brief(true);
    assert!(brief.contains("declare_flags!"));
    assert!(!brief.contains("src/flags/typed_fixture.rs"));
}

#[test]
fn completed_batch_is_not_refiled_and_the_sweep_advances_with_flags_still_registered_on() {
    let (_dir, db, flags, clock, product) = fixture();
    let context = Context {
        work_db: &db,
        feature_flags: &flags,
    };
    let now = clock.load(Ordering::SeqCst);
    let (first, first_names) = file_expired_cleanup_batch(&context, &product, now).unwrap().unwrap();
    db.update_work_item_with_basis(
        &first.id,
        boss_protocol::WorkItemPatch::builder().status("done").build(),
        boss_protocol::LAST_STATUS_ACTOR_HUMAN,
        "test completion",
    )
    .unwrap();
    let (_, next_names) = file_expired_cleanup_batch(&context, &product, now).unwrap().unwrap();
    assert!(!next_names.is_empty());
    assert!(
        first_names
            .iter()
            .all(|name| flags.is_enabled(name) && !next_names.contains(name))
    );
}

#[test]
fn existing_blocked_teardown_is_held_instead_of_counted_as_human_started() {
    let (_dir, db, flags, clock, product) = fixture();
    let create = |name: &str| {
        db.create_chore_with_creation_provenance(
            CreateChoreInput::builder()
                .product_id(&product)
                .name(name)
                .autostart(true)
                .build(),
            boss_protocol::LAST_STATUS_ACTOR_ENGINE,
            None,
            None,
            boss_protocol::CreationTrigger::FlagCleanup { flag: "fixture".into() },
        )
        .unwrap()
    };
    let prerequisite = create("Move the remaining flags");
    // A task created before the creation-time hold existed has no markers.
    db.set_metadata("auto_flag_cleanup", "false").unwrap();
    let teardown =
        create("Delete legacy generated_flags mechanism and &str FlagQuery after sweep drain, and time builds");
    db.set_metadata("auto_flag_cleanup", "true").unwrap();
    db.add_dependency(boss_protocol::AddDependencyInput {
        dependent: teardown.id.clone(),
        prerequisite: prerequisite.id.clone(),
        relation: Some("blocks".to_owned()),
    })
    .unwrap();
    let current = || db.get_task_including_deleted(&teardown.id).unwrap().unwrap();
    assert!(current().autostart);
    assert_eq!(current().status, boss_protocol::TaskStatus::Blocked);

    let context = Context {
        work_db: &db,
        feature_flags: &flags,
    };
    let now = clock.load(Ordering::SeqCst);
    run(&context, now, &[]).unwrap();
    assert!(!current().autostart);

    db.update_work_item_with_basis(
        &prerequisite.id,
        boss_protocol::WorkItemPatch::builder().status("done").build(),
        boss_protocol::LAST_STATUS_ACTOR_HUMAN,
        "test completion",
    )
    .unwrap();
    run(&context, now, &[]).unwrap();
    assert!(!current().autostart, "a legacy switch is still on");
}
