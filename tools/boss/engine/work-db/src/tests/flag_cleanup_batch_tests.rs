use super::*;
use crate::test_support::*;

fn product(db: &WorkDb) -> Product {
    db.create_product(
        CreateProductInput::builder()
            .name("Boss")
            .repo_remote_url("https://github.com/example/boss")
            .build(),
    )
    .unwrap()
}

fn chore(product_id: &str, name: &str) -> CreateChoreInput {
    CreateChoreInput::builder()
        .product_id(product_id.to_owned())
        .name(name.to_owned())
        .description("cleanup")
        .autostart(true)
        .build()
}

fn names(flags: &[&str]) -> Vec<String> {
    flags.iter().map(|flag| (*flag).to_owned()).collect()
}

#[test]
fn batch_deduplicates_sorts_and_skips_single_flag_cleanups() {
    let db = open_with_cached_schema(temp_db_path("flag-batch")).unwrap();
    let product = product(&db);

    let first = db
        .flag_cleanup_tasks_batch(
            &product.id,
            &names(&["zeta", "alpha", "alpha"]),
            Some(chore(&product.id, "batch")),
        )
        .unwrap();
    assert!(first.created);
    let first_task = first.task.unwrap();
    assert_eq!(first.flags, names(&["alpha", "zeta"]));
    assert_eq!(
        first_task.created_via,
        format!("{}alpha,zeta", boss_protocol::CREATED_VIA_FLAG_CLEANUP_PREFIX)
    );

    // Same set, different order and duplicates: the same chore.
    let again = db
        .flag_cleanup_tasks_batch(
            &product.id,
            &names(&["alpha", "zeta", "alpha"]),
            Some(chore(&product.id, "batch again")),
        )
        .unwrap();
    assert!(!again.created);
    assert_eq!(again.task.unwrap().id, first_task.id);

    // A single-flag UI cleanup claims its flag; the batch takes only the
    // remaining name and records that in created_via. Close the first
    // automatic batch first so the active-auto cap does not hide the skip.
    db.update_work_item(&first_task.id, WorkItemPatch::builder().status("done").build())
        .unwrap();
    let manual = db
        .flag_cleanup_task(&product.id, "alpha", Some(chore(&product.id, "manual")))
        .unwrap()
        .unwrap();
    let with_manual = db
        .flag_cleanup_tasks_batch(
            &product.id,
            &names(&["alpha", "beta"]),
            Some(chore(&product.id, "batch with manual")),
        )
        .unwrap();
    assert!(with_manual.created);
    assert_eq!(with_manual.flags, names(&["beta"]));
    assert_eq!(
        with_manual.task.unwrap().created_via,
        format!("{}beta", boss_protocol::CREATED_VIA_FLAG_CLEANUP_PREFIX)
    );
    assert_ne!(manual.id, first_task.id);
}

#[test]
fn at_most_one_automatic_batch_is_active() {
    let db = open_with_cached_schema(temp_db_path("flag-batch-cap")).unwrap();
    let product = product(&db);

    let first = db
        .flag_cleanup_tasks_batch(&product.id, &names(&["alpha"]), Some(chore(&product.id, "one")))
        .unwrap();
    assert!(first.created);
    let first = first.task.unwrap();

    let blocked = db
        .flag_cleanup_tasks_batch(&product.id, &names(&["beta"]), Some(chore(&product.id, "two")))
        .unwrap();
    assert!(!blocked.created);
    assert!(blocked.task.is_none());
    assert_eq!(blocked.flags, names(&["beta"]));

    db.update_work_item(&first.id, WorkItemPatch::builder().status("done").build())
        .unwrap();
    let after = db
        .flag_cleanup_tasks_batch(&product.id, &names(&["beta"]), Some(chore(&product.id, "three")))
        .unwrap();
    assert!(after.created);
}

#[test]
fn decision_chore_is_filed_once_per_switch_off_period() {
    let db = open_with_cached_schema(temp_db_path("flag-decision")).unwrap();
    let product = product(&db);

    let first = db
        .flag_decision_task(
            &product.id,
            "local_switch",
            1_800_000_000,
            Some(chore(&product.id, "decide")),
        )
        .unwrap();
    assert!(first.created);
    let first = first.task.unwrap();
    assert!(
        first
            .created_via
            .starts_with("feature-flag-decision:local_switch:1800000000")
    );

    // Same off period, even after the chore closes: no second chore.
    db.update_work_item(&first.id, WorkItemPatch::builder().status("done").build())
        .unwrap();
    let again = db
        .flag_decision_task(
            &product.id,
            "local_switch",
            1_800_000_000,
            Some(chore(&product.id, "decide")),
        )
        .unwrap();
    assert!(!again.created);
    assert_eq!(again.task.unwrap().id, first.id);

    // A later switch-off has a new timestamp and files a new chore.
    let later = db
        .flag_decision_task(
            &product.id,
            "local_switch",
            1_800_100_000,
            Some(chore(&product.id, "decide later")),
        )
        .unwrap();
    assert!(later.created);
    assert_ne!(later.task.unwrap().id, first.id);
}

#[test]
fn teardown_lookup_and_cleanup_task_listing_find_the_marker() {
    let db = open_with_cached_schema(temp_db_path("flag-teardown")).unwrap();
    let product = product(&db);
    let teardown = db
        .create_chore_with_creation_provenance(
            CreateChoreInput::builder()
                .product_id(product.id.clone())
                .name("Final teardown [teardown-after-legacy-drain]")
                .build(),
            boss_protocol::LAST_STATUS_ACTOR_ENGINE,
            None,
            None,
            boss_protocol::CreationTrigger::FlagCleanup {
                flag: "teardown".to_owned(),
            },
        )
        .unwrap();
    assert_eq!(
        db.flag_cleanup_teardown_task(&product.id).unwrap().unwrap().id,
        teardown.id
    );
    assert!(db.flag_cleanup_tasks(&product.id).unwrap().is_empty());
}
