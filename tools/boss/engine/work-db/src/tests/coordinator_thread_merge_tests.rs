use super::coordinator_threads_tests::{history, link, project, task, thread};
use super::*;
use boss_protocol::{
    CoordinatorThreadCreationTrigger as Trigger, CoordinatorThreadLinkKind as LinkKind,
    CoordinatorThreadStatus as Status, TaskStatus,
};

fn status_of(db: &WorkDb, id: &str, status: TaskStatus) {
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status=?2,autostart=0 WHERE id=?1",
            params![id, status.as_str()],
        )
        .unwrap();
}

#[test]
fn merging_keeps_messages_links_notices_and_unread_state() {
    let (_dir, db) = crate::test_support::open_db();
    let product = create_test_product(&db);
    let filed = task(&db, &product.id, None);
    status_of(&db, &filed.id, TaskStatus::Todo);
    let (kept, moved) = (history(&db, "one"), history(&db, "two"));
    let mut conversation = thread("conversation", &product.id);
    conversation.last_seen_at = Some(150);
    db.save_coordinator_thread(&conversation).unwrap();
    let mut agent = thread("agent", &product.id);
    agent.creation_trigger = Trigger::Subagent;
    agent.title = "Measure".into();
    agent.created_at = 50;
    agent.status = Status::Reported;
    agent.reported_at = Some(200);
    agent.last_seen_at = Some(120);
    agent.links = vec![
        link(LinkKind::Subagent, "gen:child"),
        link(LinkKind::WorkItem, &filed.id),
    ];
    db.save_coordinator_thread(&agent).unwrap();
    db.tag_coordinator_thread_item("conversation", &kept[0], "utility_followup", 100)
        .unwrap();
    db.tag_coordinator_thread_item("agent", &moved[0], "engine_subagent", 100)
        .unwrap();
    db.tag_coordinator_thread_item("agent", &kept[0], "engine_subagent", 100)
        .unwrap();
    let both = ["conversation".to_owned(), "agent".to_owned()];
    db.queue_coordinator_thread_notice("work:x", "terminal", "Finished.", None, &both, 210)
        .unwrap();

    let merge = db
        .merge_coordinator_threads("conversation", "agent", 300)
        .unwrap()
        .unwrap();
    assert_eq!(merge.retired_id, "agent");
    let merged = merge.thread;
    assert_eq!(merged.id, "conversation");
    assert_eq!(merged.title, "Cache rollout");
    assert_eq!(merged.created_at, 50);
    assert_eq!(merged.links.len(), 2);
    assert_eq!(merged.pending_notice_text.as_deref(), Some("Finished."));
    // The agent's result had not been read, so the combined thread is unread.
    assert_eq!(merged.status, Status::Reported);
    assert_eq!((merged.reported_at, merged.last_seen_at), (Some(200), Some(120)));

    let notified: String = db
        .connect()
        .unwrap()
        .query_row("SELECT thread_ids FROM coordinator_thread_notices", [], |r| r.get(0))
        .unwrap();
    assert_eq!(notified, r#"["conversation"]"#);
    for item in [&kept[0], &moved[0]] {
        let tags = db
            .coordinator_chat_item_thread_tags(std::slice::from_ref(item))
            .unwrap();
        assert_eq!(tags[0].thread_ids, ["conversation"]);
    }
}

#[test]
fn a_retired_id_keeps_resolving_to_its_survivor() {
    let (_dir, db) = crate::test_support::open_db();
    let product = create_test_product(&db);
    let items = history(&db, "one");
    for id in ["a", "b", "c"] {
        db.save_coordinator_thread(&thread(id, &product.id)).unwrap();
    }
    db.merge_coordinator_threads("b", "a", 200).unwrap().unwrap();
    db.merge_coordinator_threads("c", "b", 210).unwrap().unwrap();
    assert_eq!(db.get_coordinator_thread("a").unwrap().unwrap().id, "c");
    db.tag_coordinator_thread_item("a", &items[0], "active_filter", 220)
        .unwrap();
    let page = db
        .fetch_coordinator_thread_history_page(None, None, Some("b"), 10)
        .unwrap();
    assert_eq!(page.items.len(), 1);
    // Replaying the retired thread's own creation lands on the survivor.
    let turn: String = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT turn_uid FROM coordinator_history_items WHERE item_uid=?1",
            [&items[0]],
            |r| r.get(0),
        )
        .unwrap();
    let replayed = db
        .reconcile_coordinator_thread(
            &thread("a", &product.id),
            std::slice::from_ref(&turn),
            "engine_turn",
            false,
        )
        .unwrap();
    assert_eq!(replayed.id, "c");
    // The CLI verbs take a retired id too.
    assert_eq!(db.resolve_coordinator_thread("a").unwrap().id, "c");
    assert_eq!(db.count_coordinator_thread_items("a").unwrap(), 2);
    assert_eq!(db.rename_coordinator_thread("a", "Renamed", None, 230).unwrap().id, "c");
    let manual = link(LinkKind::Subagent, "gen:manual");
    assert_eq!(
        db.tag_coordinator_thread_cli(None, "a", Some(&manual), None, "cli_manual", 240)
            .unwrap()
            .0
            .id,
        "c"
    );
    assert!(
        db.untag_coordinator_thread_cli("b", Some(&manual), None, 250)
            .unwrap()
            .0
            .links
            .is_empty()
    );
    assert_eq!(
        db.untag_coordinator_thread_cli("a", None, Some(&turn), 255).unwrap().1,
        2
    );
    let (tagged, added, _) = db
        .tag_coordinator_thread_cli(None, "a", None, Some(&turn), "cli_manual", 260)
        .unwrap();
    assert_eq!((tagged.id.as_str(), added), ("c", 2));
    let (untagged, removed, _) = db.untag_coordinator_thread_cli("b", None, Some(&turn), 270).unwrap();
    assert_eq!((untagged.id.as_str(), removed), ("c", 2));
    assert_eq!(
        db.list_coordinator_threads(Some(&product.id), false, None, 10)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn merging_keeps_a_status_set_by_hand() {
    let (_dir, db) = crate::test_support::open_db();
    let product = create_test_product(&db);
    for id in ["keep", "gone", "later"] {
        db.save_coordinator_thread(&thread(id, &product.id)).unwrap();
    }
    db.rename_coordinator_thread("gone", "Cache rollout", Some("Waiting on vendor"), 150)
        .unwrap();

    let merged = db.merge_coordinator_threads("keep", "gone", 200).unwrap().unwrap();
    assert_eq!(merged.thread.status_line, "Waiting on vendor");
    assert_eq!(
        db.refresh_coordinator_thread_status_line("keep", 210).unwrap(),
        "Waiting on vendor"
    );

    // The survivor's own status wins over the absorbed one.
    db.rename_coordinator_thread("later", "Cache rollout", Some("Paused"), 220)
        .unwrap();
    let merged = db.merge_coordinator_threads("keep", "later", 230).unwrap().unwrap();
    assert_eq!(merged.thread.status_line, "Waiting on vendor");
}

#[test]
fn unlinking_after_a_merge_still_removes_a_derived_project_link() {
    let (_dir, db) = crate::test_support::open_db();
    let product = create_test_product(&db);
    let parent = project(&db, &product.id);
    let filed = task(&db, &product.id, Some(&parent.id));
    db.save_coordinator_thread(&thread("keep", &product.id)).unwrap();
    let mut gone = thread("gone", &product.id);
    let work_item = link(LinkKind::WorkItem, &filed.id);
    gone.links = vec![work_item.clone()];
    db.save_coordinator_thread(&gone).unwrap();

    let merged = db.merge_coordinator_threads("keep", "gone", 200).unwrap().unwrap();
    assert_eq!(merged.thread.links.len(), 2);
    let (untagged, ..) = db
        .untag_coordinator_thread_cli("keep", Some(&work_item), None, 210)
        .unwrap();
    assert!(untagged.links.is_empty(), "{:?}", untagged.links);
}

#[test]
fn closed_foreign_and_hand_made_threads_are_not_absorbed() {
    let (_dir, db) = crate::test_support::open_db();
    let product = create_test_product(&db);
    let other = db
        .create_product(
            CreateProductInput::builder()
                .name("Other")
                .repo_remote_url("https://github.com/example/other")
                .build(),
        )
        .unwrap();
    db.save_coordinator_thread(&thread("keep", &product.id)).unwrap();
    db.save_coordinator_thread(&thread("closed", &product.id)).unwrap();
    db.set_coordinator_thread_closed("closed", true, 150).unwrap();
    db.save_coordinator_thread(&thread("foreign", &other.id)).unwrap();
    let mut manual = thread("manual", &product.id);
    manual.creation_trigger = Trigger::Manual;
    db.save_coordinator_thread(&manual).unwrap();
    for id in ["closed", "foreign", "manual", "keep", "missing"] {
        assert!(db.merge_coordinator_threads("keep", id, 200).unwrap().is_none(), "{id}");
    }
    assert!(db.merge_coordinator_threads("manual", "keep", 200).unwrap().is_some());
}

#[test]
fn status_counts_every_item_and_a_running_one_is_never_hidden() {
    let (_dir, db) = crate::test_support::open_db();
    let product = create_test_product(&db);
    let queued = create_test_chore(&db, &product.id, "Fix the dashboard");
    let running = create_test_chore(&db, &product.id, "Fix the rollout");
    status_of(&db, &queued.id, TaskStatus::Todo);
    status_of(&db, &running.id, TaskStatus::Todo);
    let mut both = thread("both", &product.id);
    both.links = vec![
        link(LinkKind::WorkItem, &queued.id),
        link(LinkKind::WorkItem, &running.id),
    ];
    db.save_coordinator_thread(&both).unwrap();
    assert_eq!(
        db.refresh_coordinator_thread_status_line("both", 200).unwrap(),
        "2 queued"
    );

    // An item that was only filed does not hold back a finished agent's report.
    let reported = db
        .refresh_coordinator_thread_activity("both", Some("Result reported in chat"), true, 210)
        .unwrap();
    assert_eq!(reported.status, Status::Reported);

    status_of(&db, &running.id, TaskStatus::Active);
    assert_eq!(
        db.refresh_coordinator_thread_status_line("both", 220).unwrap(),
        "1 running · 1 queued"
    );
    assert_eq!(
        db.get_coordinator_thread("both").unwrap().unwrap().status,
        Status::Active
    );
}

#[test]
fn merging_keeps_the_survivors_name_unless_the_retired_one_is_manual() {
    for (keep_source, retired_source, expected_title, expected_source) in [
        ("work_item", "utility_refined", "Work item", "work_item"),
        ("work_item", "manual", "Owner name", "manual"),
        ("seed", "work_item", "Owner name", "work_item"),
        ("seed", "utility_refined", "Owner name", "utility_refined"),
        ("seed", "manual", "Owner name", "manual"),
        ("seed", "seed", "Work item", "seed"),
    ] {
        let (_dir, db) = crate::test_support::open_db();
        let product = create_test_product(&db);
        let mut keep = thread("keep", &product.id);
        keep.title = "Work item".into();
        keep.title_source = keep_source.into();
        db.save_coordinator_thread(&keep).unwrap();
        let mut gone = thread("gone", &product.id);
        gone.title = "Owner name".into();
        gone.title_source = retired_source.into();
        db.save_coordinator_thread(&gone).unwrap();

        let merged = db.merge_coordinator_threads("keep", "gone", 200).unwrap().unwrap();
        assert_eq!(merged.thread.title, expected_title, "{keep_source} + {retired_source}");
        assert_eq!(
            merged.thread.title_source, expected_source,
            "{keep_source} + {retired_source}"
        );
    }
}
