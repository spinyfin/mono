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

fn candidates(flags: &[&str]) -> Vec<boss_feature_flags::ExpiredKillSwitch> {
    flags
        .iter()
        .map(|name| boss_feature_flags::ExpiredKillSwitch {
            name: (*name).to_owned(),
            state_since_epoch_s: 0,
            state_since_exact: true,
        })
        .collect()
}

#[test]
fn batch_deduplicates_sorts_and_skips_single_flag_cleanups() {
    let db = open_with_cached_schema(temp_db_path("flag-batch")).unwrap();
    let product = product(&db);

    let first = db
        .flag_cleanup_tasks_batch(&product.id, &candidates(&["zeta", "alpha", "alpha"]), |_| {
            Some(chore(&product.id, "batch"))
        })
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
        .flag_cleanup_tasks_batch(&product.id, &candidates(&["alpha", "zeta", "alpha"]), |_| {
            Some(chore(&product.id, "batch again"))
        })
        .unwrap();
    assert!(!again.created);
    assert!(again.task.is_none());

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
        .flag_cleanup_tasks_batch(&product.id, &candidates(&["alpha", "beta"]), |_| {
            Some(chore(&product.id, "batch with manual"))
        })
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
        .flag_cleanup_tasks_batch(&product.id, &candidates(&["alpha"]), |_| {
            Some(chore(&product.id, "one"))
        })
        .unwrap();
    assert!(first.created);
    let first = first.task.unwrap();

    let blocked = db
        .flag_cleanup_tasks_batch(&product.id, &candidates(&["beta"]), |_| Some(chore(&product.id, "two")))
        .unwrap();
    assert!(!blocked.created);
    assert!(blocked.task.is_none());
    assert_eq!(blocked.flags, names(&["beta"]));

    db.update_work_item(&first.id, WorkItemPatch::builder().status("done").build())
        .unwrap();
    let after = db
        .flag_cleanup_tasks_batch(&product.id, &candidates(&["beta"]), |_| {
            Some(chore(&product.id, "three"))
        })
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
fn teardown_lookup_finds_the_plan_title_and_cleanup_listing_skips_it() {
    let db = open_with_cached_schema(temp_db_path("flag-teardown")).unwrap();
    let product = product(&db);
    let teardown = db
        .create_chore_with_creation_provenance(
            CreateChoreInput::builder()
                .product_id(product.id.clone())
                .name("Delete legacy generated_flags mechanism and &str FlagQuery after sweep drain, and time builds")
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

#[test]
fn completed_and_archived_batches_claim_the_current_on_period_but_not_a_new_one() {
    for status in ["done", "archived"] {
        let db = open_with_cached_schema(temp_db_path("flag-period")).unwrap();
        let product = product(&db);
        let initial = db
            .flag_cleanup_tasks_batch(&product.id, &candidates(&["alpha", "beta"]), |_| {
                Some(chore(&product.id, "initial"))
            })
            .unwrap()
            .task
            .unwrap();
        db.update_work_item(&initial.id, WorkItemPatch::builder().status(status).build())
            .unwrap();
        let next = db
            .flag_cleanup_tasks_batch(&product.id, &candidates(&["alpha", "beta", "gamma"]), |batch| {
                assert_eq!(batch.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), vec!["gamma"]);
                Some(chore(&product.id, "next"))
            })
            .unwrap();
        assert_eq!(next.flags, names(&["gamma"]));
        db.update_work_item(&next.task.unwrap().id, WorkItemPatch::builder().status("done").build())
            .unwrap();
        let mut fresh = candidates(&["alpha"]);
        fresh[0].state_since_epoch_s = 4_000_000_000;
        assert!(
            db.flag_cleanup_tasks_batch(&product.id, &fresh, |_| Some(chore(&product.id, "new on period")))
                .unwrap()
                .created
        );
    }
}

#[test]
fn manual_cleanup_returns_the_open_batch_and_matches_whole_names() {
    let db = open_with_cached_schema(temp_db_path("flag-whole-name")).unwrap();
    let product = product(&db);
    let batch = db
        .flag_cleanup_tasks_batch(&product.id, &candidates(&["alpha_extended", "beta"]), |_| {
            Some(chore(&product.id, "batch"))
        })
        .unwrap()
        .task
        .unwrap();
    assert_eq!(
        db.flag_cleanup_task(&product.id, "alpha_extended", Some(chore(&product.id, "duplicate")))
            .unwrap()
            .unwrap()
            .id,
        batch.id
    );
    assert!(db.flag_cleanup_task(&product.id, "alpha", None).unwrap().is_none());
}

#[test]
fn staged_teardown_is_held_before_commit_and_bulk_release_preserves_hold() {
    let db = open_with_cached_schema(temp_db_path("staged-teardown")).unwrap();
    let product = product(&db);
    let teardown = db
        .create_chore_with_creation_provenance(
            chore(
                &product.id,
                "Delete legacy generated_flags mechanism and &str FlagQuery after sweep drain, and time builds",
            ),
            boss_protocol::LAST_STATUS_ACTOR_ENGINE,
            None,
            None,
            boss_protocol::CreationTrigger::FlagCleanup {
                flag: "teardown".into(),
            },
        )
        .unwrap();
    assert!(!teardown.autostart);
    db.release_project_task_with_cleanup_hold(
        &teardown.id,
        boss_protocol::LAST_STATUS_ACTOR_HUMAN,
        "rpc:release_project",
    )
    .unwrap();
    assert!(!db.get_task_including_deleted(&teardown.id).unwrap().unwrap().autostart);
    // The release path consults the hold, even before any sweep has run.
    db.update_work_item(&teardown.id, WorkItemPatch::builder().autostart(true).build())
        .unwrap();
    // An explicit individual human start is preserved by subsequent sweeps.
    assert!(db.get_task_including_deleted(&teardown.id).unwrap().unwrap().autostart);
}

#[test]
fn teardown_is_recognised_from_the_plan_entry_and_a_task_mentioning_the_marker_is_not() {
    let db = open_with_cached_schema(temp_db_path("flag-teardown-plan")).unwrap();
    let product = product(&db);
    let create = |name: &str, description: &str| {
        db.create_chore(
            CreateChoreInput::builder()
                .product_id(product.id.clone())
                .name(name)
                .description(description)
                .autostart(true)
                .build(),
        )
        .unwrap()
    };
    // Created first, so a loose match would also win the lookup.
    let sweep = create(
        "Add 7-day kill-switch cleanup sweep, lasting-option protection, and overdue integrity check",
        "Implement the 7-day-on `KillSwitch` expiry evaluator and drain the legacy switches in place before releasing `[teardown-after-legacy-drain]`.",
    );
    assert!(sweep.autostart);
    assert!(db.flag_cleanup_teardown_task(&product.id).unwrap().is_none());

    let description = "Final teardown (`[teardown-after-legacy-drain]`): held at `autostart = false` by Row 2's sweep (and linked to each auto-filed legacy cleanup task) until zero `on` switches from `CLASSIFIED_LEGACY_KILL_SWITCHES` remain in `REGISTRY` and all legacy cleanup tasks are `done`.";
    for name in [
        "Delete legacy generated_flags mechanism and &str FlagQuery after sweep drain, and time builds",
        "Retitled teardown",
    ] {
        let teardown = create(name, description);
        assert!(!teardown.autostart, "{name}");
        assert_eq!(
            db.flag_cleanup_teardown_task(&product.id).unwrap().unwrap().id,
            teardown.id
        );
        db.release_project_task_with_cleanup_hold(&teardown.id, boss_protocol::LAST_STATUS_ACTOR_HUMAN, "release")
            .unwrap();
        assert!(!db.get_task_including_deleted(&teardown.id).unwrap().unwrap().autostart);
        db.delete_work_item(&teardown.id).unwrap();
    }
}
