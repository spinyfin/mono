use super::*;
use boss_work_db::WorkDbTestCreators;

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
    reconcile_work_with_notice_policy(&db, &[task.id], 300, false, false).unwrap();
    assert_eq!(db.pending_coordinator_thread_notices().unwrap().len(), 1);

    let (_dir2, db2, p2) = fixture();
    let task2 = db2
        .fixture_chore(
            CreateChoreInput::builder()
                .product_id(&p2.id)
                .name("Automatic repair via import")
                .created_via(format!("{CREATED_VIA_CI_FIX_PREFIX}attempt"))
                .autostart(false)
                .build(),
        )
        .unwrap();
    let (turns2, mut snapshot2) = history(&db2, "work", &p2, "Start");
    rpc(&db2, "work", &mut snapshot2, &task2, true, true);
    db2.update_work_item(&task2.id, WorkItemPatch::builder().status("done").build())
        .unwrap();
    Reconciler::default()
        .reconcile(&db2, "work", &snapshot2, &turns2, 300, false)
        .unwrap();
    let notices = db2.pending_coordinator_thread_notices().unwrap();
    assert_eq!(notices.len(), 1);
    assert!(notices[0].text.contains("finished."));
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

#[test]
fn actor_labels_and_punctuation_are_consistent_for_tasks_and_projects() {
    let (_dir, db, p) = fixture();
    let task = chore(&db, &p, "Bg coordinator task");
    let (turns, mut snapshot) = history(&db, "work", &p, "Start");
    rpc(&db, "work", &mut snapshot, &task, true, true);
    reconcile(&db, "work", &snapshot, &turns, 200).unwrap();
    db.delete_work_item_as_actor(&task.id, "bg_coordinator").unwrap();
    reconcile_work(&db, &[task.id], 300).unwrap();
    let pending = db.pending_coordinator_thread_notices().unwrap();
    assert_eq!(pending.len(), 1);
    assert!(pending[0].text.contains("was deleted by the coordinator."));

    let (_dir2, db2, p2) = fixture();
    let task2 = chore(&db2, &p2, "Boothby task");
    let (turns2, mut snapshot2) = history(&db2, "work", &p2, "Start");
    rpc(&db2, "work", &mut snapshot2, &task2, true, true);
    reconcile(&db2, "work", &snapshot2, &turns2, 200).unwrap();
    db2.connect()
        .unwrap()
        .execute(
            "INSERT INTO boothby_passes (id, trigger, started_at) VALUES ('bp_1', 'schedule', '2026-12-23T00:00:00Z')",
            [],
        )
        .unwrap();
    let _boothby_guard = db2
        .arm_boothby_action(
            boss_work_db::BoothbyActionContext::builder()
                .verb("close_stale_task")
                .rationale("Already superseded.")
                .reversibility(boss_protocol::BOOTHBY_REVERSIBILITY_REVERSIBLE)
                .build(),
        )
        .unwrap();
    db2.update_work_item_as_actor(
        &task2.id,
        WorkItemPatch::builder()
            .status("archived")
            .archived_reason("Already superseded.")
            .build(),
        "boothby",
    )
    .unwrap();
    drop(_boothby_guard);
    reconcile_work(&db2, &[task2.id], 300).unwrap();
    let pending2 = db2.pending_coordinator_thread_notices().unwrap();
    assert_eq!(pending2.len(), 1);
    assert!(
        pending2[0]
            .text
            .contains("was archived by Boothby: Already superseded."),
        "got {:?}",
        pending2[0].text
    );
    assert!(!pending2[0].text.contains(".."), "got {:?}", pending2[0].text);

    let (_dir3, db3, p3) = fixture();
    let project = db3
        .create_project(CreateProjectInput {
            product_id: p3.id.clone(),
            name: "Coord project".to_owned(),
            description: None,
            goal: None,
            autostart: false,
            no_design_task: true,
            design_reasoning_effort_xhigh: false,
        })
        .unwrap();
    let (turns3, mut snapshot3) = history(&db3, "work", &p3, "Start");
    db3.record_coordinator_thread_rpcs(
        "work",
        &[CoordinatorThreadRpc {
            turn_id: "prompt-1".into(),
            target_id: project.id.clone(),
            operation: "project".into(),
            started: true,
        }],
    )
    .unwrap();
    snapshot3.root_executions.push(
        RootExecution::builder()
            .item_id(format!("tool-{}", project.id))
            .tool_call_id(format!("tool-{}", project.id))
            .turn_id("prompt-1")
            .input(r#"{"command":"boss project create"}"#)
            .output(&project.id)
            .build(),
    );
    reconcile(&db3, "work", &snapshot3, &turns3, 200).unwrap();
    db3.update_work_item_as_actor(
        &project.id,
        WorkItemPatch::builder().status("archived").build(),
        "bg_coordinator",
    )
    .unwrap();
    reconcile_work(&db3, &[project.id], 300).unwrap();
    let pending3 = db3.pending_coordinator_thread_notices().unwrap();
    assert_eq!(pending3.len(), 1);
    assert!(
        pending3[0].text.contains("was archived by the coordinator."),
        "got {:?}",
        pending3[0].text
    );
}
