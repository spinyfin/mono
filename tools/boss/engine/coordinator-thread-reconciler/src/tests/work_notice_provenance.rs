use super::*;

#[test]
fn automatic_revision_lifecycle_is_silent_even_on_replay() {
    for prefix in [
        CREATED_VIA_MERGE_CONFLICT_PREFIX,
        CREATED_VIA_CI_FIX_PREFIX,
        CREATED_VIA_PR_REVIEW_PREFIX,
    ] {
        for status in ["done", "archived"] {
            let (_dir, db, p) = fixture();
            // Legacy automatic rows can be standalone; provenance remains authoritative.
            let task = db
                .fixture_chore(
                    CreateChoreInput::builder()
                        .product_id(&p.id)
                        .name("Ordinary title")
                        .created_via(format!("{prefix}attempt"))
                        .autostart(false)
                        .build(),
                )
                .unwrap();
            let (turns, mut snapshot) = history(&db, "work", &p, "Start");
            rpc(&db, "work", &mut snapshot, &task, true, true);
            reconcile(&db, "work", &snapshot, &turns, 200).unwrap();
            db.update_work_item(&task.id, WorkItemPatch::builder().status(status).build())
                .unwrap();
            if status == "archived" {
                db.delete_work_item_as_actor(&task.id, "engine").unwrap();
            }
            for now in [300, 301] {
                reconcile_work(&db, std::slice::from_ref(&task.id), now).unwrap();
                assert!(
                    db.pending_coordinator_thread_notices().unwrap().is_empty(),
                    "{prefix} {status}"
                );
            }
        }
    }
}

#[test]
fn owner_archive_records_actor_reason_and_survives_restart_without_duplicates() {
    let (dir, db, p) = fixture();
    let task = chore(&db, &p, "merge-conflict: misleading title");
    let (turns, mut snapshot) = history(&db, "work", &p, "Start");
    rpc(&db, "work", &mut snapshot, &task, true, true);
    reconcile(&db, "work", &snapshot, &turns, 200).unwrap();
    db.update_work_item(
        &task.id,
        WorkItemPatch::builder()
            .status("archived")
            .archived_reason("The replacement already shipped")
            .build(),
    )
    .unwrap();
    reconcile_work(&db, std::slice::from_ref(&task.id), 300).unwrap();
    let pending = db.pending_coordinator_thread_notices().unwrap();
    assert_eq!(pending.len(), 1);
    assert!(
        pending[0]
            .text
            .contains("was archived by the owner: The replacement already shipped")
    );
    archive_pending(&db, &p, "archive-notice");
    drop(db);
    let reopened = WorkDb::open(dir.path().join("state.db")).unwrap();
    reconcile_work(&reopened, &[task.id], 400).unwrap();
    assert!(reopened.pending_coordinator_thread_notices().unwrap().is_empty());
}

#[test]
fn kill_switch_restores_automatic_notices() {
    let (_dir, db, p) = fixture();
    let task = db
        .fixture_chore(
            CreateChoreInput::builder()
                .product_id(&p.id)
                .name("Automatic repair")
                .created_via(format!("{CREATED_VIA_CI_FIX_PREFIX}attempt"))
                .autostart(false)
                .build(),
        )
        .unwrap();
    let (turns, mut snapshot) = history(&db, "work", &p, "Start");
    rpc(&db, "work", &mut snapshot, &task, true, true);
    reconcile(&db, "work", &snapshot, &turns, 200).unwrap();
    db.update_work_item(&task.id, WorkItemPatch::builder().status("done").build())
        .unwrap();
    reconcile_work_with_notice_policy(&db, &[task.id], 300, false).unwrap();
    assert_eq!(db.pending_coordinator_thread_notices().unwrap().len(), 1);
}

#[test]
fn revision_chain_reports_only_its_pr_owner() {
    for prefix in [
        CREATED_VIA_MERGE_CONFLICT_PREFIX,
        CREATED_VIA_CI_FIX_PREFIX,
        CREATED_VIA_PR_REVIEW_PREFIX,
    ] {
        let (_dir, db, p) = fixture();
        let owner = chore(&db, &p, "Ship feature");
        db.update_work_item(
            &owner.id,
            WorkItemPatch::builder()
                .pr_url("https://github.com/example/repository/pull/1")
                .build(),
        )
        .unwrap();
        let revision = db
            .fixture_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(&owner.id)
                    .description("Repair pull request")
                    .created_via(format!("{prefix}attempt"))
                    .build(),
                &boss_work_db::StaticPrStateChecker(boss_work_db::PrOpenState::Open),
            )
            .unwrap();
        let (turns, mut snapshot) = history(&db, "work", &p, "Start");
        rpc(&db, "work", &mut snapshot, &owner, true, true);
        reconcile(&db, "work", &snapshot, &turns, 200).unwrap();
        for status in ["done", "archived"] {
            db.update_work_item(&revision.id, WorkItemPatch::builder().status(status).build())
                .unwrap();
            reconcile_work(&db, std::slice::from_ref(&revision.id), 300).unwrap();
            assert!(db.pending_coordinator_thread_notices().unwrap().is_empty());
        }
        db.update_work_item(&owner.id, WorkItemPatch::builder().status("done").build())
            .unwrap();
        reconcile_work(&db, &[owner.id], 400).unwrap();
        assert_eq!(db.pending_coordinator_thread_notices().unwrap().len(), 1);
    }
}

#[test]
fn coordinator_archive_and_delete_identify_the_actor() {
    for deleted in [false, true] {
        let (_dir, db, p) = fixture();
        let task = chore(&db, &p, "Owner request");
        let (turns, mut snapshot) = history(&db, "work", &p, "Start");
        rpc(&db, "work", &mut snapshot, &task, true, true);
        reconcile(&db, "work", &snapshot, &turns, 200).unwrap();
        if deleted {
            db.delete_work_item_as_actor(&task.id, "boss").unwrap();
        } else {
            db.update_work_item_as_actor(
                &task.id,
                WorkItemPatch::builder()
                    .status("archived")
                    .archived_reason("The owner chose the replacement")
                    .build(),
                "boss",
            )
            .unwrap();
        }
        reconcile_work(&db, &[task.id], 300).unwrap();
        let pending = db.pending_coordinator_thread_notices().unwrap();
        assert_eq!(pending.len(), 1);
        if deleted {
            assert!(pending[0].text.contains("was deleted by the coordinator"));
        } else {
            assert!(
                pending[0]
                    .text
                    .contains("was archived by the coordinator: The owner chose the replacement")
            );
        }
    }
}
