use super::*;
use boss_protocol::CoordinatorThreadStatus as Status;

fn sustained(db: &WorkDb, product: &str, project: &str) -> String {
    for (seq, session) in [(1, "a"), (2, "b"), (3, "c")] {
        persist_turn(
            db,
            session,
            seq,
            product,
            BASE + seq * MINUTE,
            "Coordinate cache rollout",
            &[format!("project:{project}")],
        );
    }
    db.promote_ongoing_effort_turns(&["c:turn:3".into()], BASE + 4 * MINUTE)
        .unwrap()
        .remove(0)
        .thread
        .id
}

#[test]
fn terminal_ongoing_threads_are_not_recreated_or_mutated_by_archiving() {
    for status in [Status::Closed, Status::Resolved, Status::Expired] {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let project = make_project(&db, &product.id);
        let id = sustained(&db, &product.id, &project.id);
        let mut closed = db.get_coordinator_thread(&id).unwrap().unwrap();
        closed.status = status;
        closed.closed_at = Some(BASE + 5 * MINUTE);
        closed.updated_at = BASE + 5 * MINUTE;
        let closed = db.save_coordinator_thread(&closed).unwrap();
        for at in [BASE + 6 * MINUTE, BASE + 7 * MINUTE] {
            assert!(
                db.promote_ongoing_effort_turns(&["c:turn:3".into()], at)
                    .unwrap()
                    .is_empty()
            );
            assert_eq!(db.get_coordinator_thread(&id).unwrap().unwrap(), closed);
            assert_eq!(
                db.list_coordinator_threads(Some(&product.id), true, None, 100)
                    .unwrap()
                    .len(),
                1
            );
        }
        // A manual close is still a decision even after fresh qualifying activity.
        persist_turn(
            &db,
            "d",
            4,
            &product.id,
            BASE + 8 * MINUTE,
            "More cache rollout",
            &[format!("project:{}", project.id)],
        );
        assert!(
            db.promote_ongoing_effort_turns(&["d:turn:4".into()], BASE + 9 * MINUTE)
                .unwrap()
                .is_empty()
        );
    }
}

#[test]
fn manual_untag_and_project_unlink_survive_later_archives_and_explicit_backfill() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let project = make_project(&db, &product.id);
    let id = sustained(&db, &product.id, &project.id);
    db.untag_coordinator_thread_cli(&id, None, Some("a:turn:1"), BASE + 5 * MINUTE)
        .unwrap();
    db.backfill_coordinator_thread_effort(&id, &[], BASE + 6 * MINUTE)
        .unwrap();
    assert!(db.coordinator_turn_threads("a:turn:1").unwrap().is_empty());
    persist_turn(
        &db,
        "d",
        4,
        &product.id,
        BASE + 8 * MINUTE,
        "More cache rollout",
        &[format!("project:{}", project.id)],
    );
    db.promote_ongoing_effort_turns(&["d:turn:4".into()], BASE + 9 * MINUTE)
        .unwrap();
    assert!(db.coordinator_turn_threads("a:turn:1").unwrap().is_empty());
    assert_eq!(db.coordinator_turn_threads("d:turn:4").unwrap()[0].id, id);
    db.untag_coordinator_thread_cli(
        &id,
        Some(&link(LinkKind::Project, &project.id)),
        None,
        BASE + 10 * MINUTE,
    )
    .unwrap();
    assert!(
        db.promote_ongoing_effort_turns(&["d:turn:4".into()], BASE + 11 * MINUTE)
            .unwrap()
            .is_empty()
    );
    assert!(
        db.get_coordinator_thread(&id)
            .unwrap()
            .unwrap()
            .primary_project_id
            .is_none()
    );
}

#[test]
fn reply_only_mentions_and_alias_substrings_do_not_promote() {
    for owner in ["How is the weather?", "Explain cached data"] {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let project = make_project(&db, &product.id);
        for (seq, session) in [(1, "a"), (2, "b"), (3, "c")] {
            persist_turn(
                &db,
                session,
                seq,
                &product.id,
                BASE + seq * MINUTE,
                owner,
                &[format!("project:{}", project.id)],
            );
        }
        assert!(
            db.promote_ongoing_effort_threads(BASE + 5 * MINUTE).unwrap().is_empty(),
            "{owner}"
        );
    }
}

#[test]
fn backfill_isolates_identical_pr_numbers_docs_and_slugs_by_product() {
    let (_dir, db) = open_db();
    let a = create_test_product_named(&db, "Product Alpha");
    let b = create_test_product_named(&db, "Product Beta");
    let project_a = make_project(&db, &a.id);
    let project_b = make_project(&db, &b.id);
    for (product, project, repo, session) in [(&a, &project_a, "alpha", "a"), (&b, &project_b, "beta", "b")] {
        db.set_project_design_doc(boss_protocol::SetProjectDesignDocInput {
            project_id: project.id.clone(),
            design_doc_path: Some("docs/cache.md".into()),
            ..Default::default()
        })
        .unwrap();
        let child = db
            .create_task(
                CreateTaskInput::builder()
                    .product_id(&product.id)
                    .project_id(&project.id)
                    .name("Ship cache")
                    .autostart(false)
                    .build(),
            )
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_url=?2 WHERE id=?1",
                params![child.id, format!("https://github.com/example/{repo}/pull/42")],
            )
            .unwrap();
        persist_turn(&db, session, 1, &product.id, BASE, "Discuss PR 42", &["pr:42".into()]);
        persist_turn(
            &db,
            session,
            2,
            &product.id,
            BASE + MINUTE,
            "Discuss docs/cache.md",
            &["doc:docs/cache.md".into()],
        );
        persist_turn(
            &db,
            session,
            3,
            &product.id,
            BASE + 2 * MINUTE,
            "docs/cache.md legacy transcript",
            &[],
        );
    }
    let mut effort = thread("effort_alpha", &a.id);
    effort.primary_project_id = Some(project_a.id.clone());
    db.save_coordinator_thread(&effort).unwrap();
    let turns = db
        .backfill_coordinator_thread_effort(&effort.id, &[], BASE + 3 * MINUTE)
        .unwrap();
    assert_eq!(turns, ["a:turn:1", "a:turn:2", "a:turn:3"]);
    for seq in 1..=3 {
        assert!(
            db.coordinator_turn_threads(&format!("b:turn:{seq}"))
                .unwrap()
                .is_empty()
        );
    }
    let polluted: bool = db.connect().unwrap().query_row(
        "SELECT EXISTS(SELECT 1 FROM coordinator_history_turn_products WHERE turn_uid LIKE 'b:%' AND product_id=?1)",
        [&a.id], |r| r.get(0)).unwrap();
    assert!(!polluted);
}

#[test]
fn child_request_with_only_a_derived_project_link_is_not_upgraded() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let project = make_project(&db, &product.id);
    let child = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(&product.id)
                .project_id(&project.id)
                .name("Narrow cache request")
                .autostart(false)
                .build(),
        )
        .unwrap();
    let mut request = thread("child_request", &product.id);
    request.creation_trigger = Trigger::WorkItem;
    request.links = vec![link(LinkKind::WorkItem, &child.id)];
    db.save_coordinator_thread(&request).unwrap();
    let id = sustained(&db, &product.id, &project.id);
    assert_ne!(id, request.id);
    assert_eq!(
        db.get_coordinator_thread(&request.id)
            .unwrap()
            .unwrap()
            .creation_trigger,
        Trigger::WorkItem
    );
}

#[test]
fn cli_project_link_adopts_and_backfills_with_message_updates() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let project = make_project(&db, &product.id);
    persist_turn(
        &db,
        "legacy",
        1,
        &product.id,
        BASE,
        "Cache rollout",
        &[format!("project:{}", project.id)],
    );
    persist_turn(&db, "topic", 2, &product.id, BASE + MINUTE, "Cache topic", &[]);
    let semantic = thread("semantic", &product.id);
    db.save_coordinator_thread(&semantic).unwrap();
    db.tag_coordinator_thread_turn(&semantic.id, "topic:turn:2", "utility_ongoing_effort", BASE)
        .unwrap();
    let mut canonical = thread("canonical", &product.id);
    canonical.creation_trigger = Trigger::WorkItem;
    canonical.primary_project_id = Some(project.id.clone());
    db.save_coordinator_thread(&canonical).unwrap();
    let (adopted, _, tags) = db
        .tag_coordinator_thread_cli(
            None,
            &semantic.id,
            Some(&link(LinkKind::Project, &project.id)),
            None,
            "cli_manual",
            BASE + 2 * MINUTE,
        )
        .unwrap();
    assert_eq!(adopted.id, canonical.id);
    assert_eq!(adopted.creation_trigger, Trigger::OngoingEffort);
    for uid in ["legacy:turn:1:owner", "topic:turn:2:owner"] {
        assert!(
            tags.iter()
                .any(|tag| tag.item_uid == uid && tag.thread_ids == [canonical.id.clone()]),
            "{uid}: {tags:?}"
        );
    }
}

#[test]
fn ongoing_switch_blocks_promotion_and_cli_adoption() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let project = make_project(&db, &product.id);
    db.set_metadata(boss_feature_flags::COORDINATOR_ONGOING_EFFORT_THREADS_FLAG, "false")
        .unwrap();
    for (seq, session) in [(1, "a"), (2, "b"), (3, "c")] {
        persist_turn(
            &db,
            session,
            seq,
            &product.id,
            BASE + seq * MINUTE,
            "Cache rollout",
            &[format!("project:{}", project.id)],
        );
    }
    assert!(db.promote_ongoing_effort_threads(BASE + 4 * MINUTE).unwrap().is_empty());
    let semantic = thread("semantic", &product.id);
    db.save_coordinator_thread(&semantic).unwrap();
    let (linked, _, tags) = db
        .tag_coordinator_thread_cli(
            None,
            &semantic.id,
            Some(&link(LinkKind::Project, &project.id)),
            None,
            "cli_manual",
            BASE + 5 * MINUTE,
        )
        .unwrap();
    assert!(linked.primary_project_id.is_none());
    assert!(tags.is_empty());
}

#[test]
fn tracked_effort_waits_for_child_work_before_reporting() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let project = make_project(&db, &product.id);
    let id = sustained(&db, &product.id, &project.id);
    db.track_coordinator_threads(std::slice::from_ref(&id)).unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE projects SET status='done' WHERE id=?1", [&project.id])
        .unwrap();
    let refreshed = db
        .refresh_coordinator_thread_activity(&id, Some("Agent done"), true, BASE + 5 * MINUTE)
        .unwrap();
    assert_eq!(refreshed.status, Status::Active);
}

#[test]
fn topic_anchors_search_earlier_perpetual_history() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let phrase = "Investigate recurring CAS corruption";
    persist_turn(&db, "old", 1, &product.id, BASE - 90 * 24 * 60 * MINUTE, phrase, &[]);
    persist_turn(&db, "anchor", 1, &product.id, BASE, phrase, &[]);
    let effort = thread("topic", &product.id);
    db.save_coordinator_thread(&effort).unwrap();
    let turns = db
        .backfill_coordinator_thread_effort(&effort.id, &["anchor:turn:1".into()], BASE + MINUTE)
        .unwrap();
    assert_eq!(turns, ["anchor:turn:1", "old:turn:1"]);
}

#[test]
fn adoption_rolls_back_the_merge_if_the_effort_upgrade_fails() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let project = make_project(&db, &product.id);
    let semantic = thread("semantic", &product.id);
    db.save_coordinator_thread(&semantic).unwrap();
    let mut canonical = thread("canonical", &product.id);
    canonical.creation_trigger = Trigger::WorkItem;
    canonical.primary_project_id = Some(project.id.clone());
    db.save_coordinator_thread(&canonical).unwrap();
    db.connect()
        .unwrap()
        .execute_batch(
            "CREATE TEMP TRIGGER fail_effort_upgrade
        BEFORE UPDATE OF creation_trigger ON coordinator_threads
        WHEN NEW.creation_trigger='ongoing_effort' AND NEW.id='canonical'
        BEGIN SELECT RAISE(ABORT,'injected effort upgrade failure'); END;",
        )
        .unwrap();
    assert!(
        db.adopt_ongoing_effort_project(&semantic.id, &project.id, BASE)
            .is_err()
    );
    assert!(db.get_coordinator_thread(&semantic.id).unwrap().is_some());
    assert_eq!(
        db.get_coordinator_thread(&canonical.id)
            .unwrap()
            .unwrap()
            .creation_trigger,
        Trigger::WorkItem
    );
    assert_eq!(db.resolve_coordinator_thread(&semantic.id).unwrap().id, semantic.id);
}

#[test]
fn a_closed_topic_with_a_project_link_is_also_a_promotion_decision() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let project = make_project(&db, &product.id);
    let mut topic = thread("closed_topic", &product.id);
    topic.links = vec![link(LinkKind::Project, &project.id)];
    topic.status = Status::Closed;
    db.save_coordinator_thread(&topic).unwrap();
    for (seq, session) in [(1, "a"), (2, "b"), (3, "c")] {
        persist_turn(
            &db,
            session,
            seq,
            &product.id,
            BASE + seq * MINUTE,
            "Coordinate cache rollout",
            &[format!("project:{}", project.id)],
        );
    }
    assert!(db.promote_ongoing_effort_threads(BASE + 4 * MINUTE).unwrap().is_empty());
    assert_eq!(
        db.get_coordinator_thread(&topic.id).unwrap().unwrap().status,
        Status::Closed
    );
}

#[test]
fn effort_migration_replay_preserves_manual_removals_and_link_backfill_state() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let project = make_project(&db, &product.id);
    let id = sustained(&db, &product.id, &project.id);
    db.untag_coordinator_thread_cli(&id, None, Some("a:turn:1"), BASE + 5 * MINUTE)
        .unwrap();
    {
        let conn = db.connect().unwrap();
        crate::coordinator::coordinator_threads::ongoing::migrate(&conn).unwrap();
    }
    db.backfill_coordinator_thread_effort(&id, &[], BASE + 6 * MINUTE)
        .unwrap();
    assert!(db.coordinator_turn_threads("a:turn:1").unwrap().is_empty());
    assert!(
        db.backfill_new_coordinator_effort_links(&id, BASE + 7 * MINUTE)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn an_explicit_relink_backfills_new_history_without_undoing_untags() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let project = make_project(&db, &product.id);
    let id = sustained(&db, &product.id, &project.id);
    let project_link = link(LinkKind::Project, &project.id);
    db.untag_coordinator_thread_cli(&id, Some(&project_link), Some("a:turn:1"), BASE + 5 * MINUTE)
        .unwrap();
    persist_turn(
        &db,
        "later",
        4,
        &product.id,
        BASE + 6 * MINUTE,
        "Cache rollout",
        &[format!("project:{}", project.id)],
    );
    let (linked, _, tags) = db
        .tag_coordinator_thread_cli(None, &id, Some(&project_link), None, "cli_manual", BASE + 7 * MINUTE)
        .unwrap();
    assert_eq!(linked.primary_project_id.as_deref(), Some(project.id.as_str()));
    assert!(
        tags.iter()
            .any(|tag| tag.item_uid == "later:turn:4:owner" && tag.thread_ids.contains(&id))
    );
    assert!(db.coordinator_turn_threads("a:turn:1").unwrap().is_empty());
}

#[test]
fn unlinking_an_ordinary_request_does_not_suppress_a_separate_effort() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let project = make_project(&db, &product.id);
    let mut request = request_thread("request", &product.id);
    request.links = vec![link(LinkKind::Project, &project.id)];
    db.save_coordinator_thread(&request).unwrap();
    db.untag_coordinator_thread_cli(&request.id, Some(&link(LinkKind::Project, &project.id)), None, BASE)
        .unwrap();
    let id = sustained(&db, &product.id, &project.id);
    assert_ne!(id, request.id);
    assert_eq!(
        db.get_coordinator_thread(&id)
            .unwrap()
            .unwrap()
            .primary_project_id
            .as_deref(),
        Some(project.id.as_str())
    );
}

#[test]
fn companion_project_removals_and_closes_do_not_suppress_its_own_effort() {
    for close in [false, true] {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let primary = make_project(&db, &product.id);
        let companion = make_project(&db, &product.id);
        let mut cross = thread("cross_effort", &product.id);
        cross.primary_project_id = Some(primary.id.clone());
        cross.links = vec![
            link(LinkKind::Project, &primary.id),
            link(LinkKind::Project, &companion.id),
        ];
        db.save_coordinator_thread(&cross).unwrap();
        if close {
            db.set_coordinator_thread_closed(&cross.id, true, BASE).unwrap();
        } else {
            db.untag_coordinator_thread_cli(&cross.id, Some(&link(LinkKind::Project, &companion.id)), None, BASE)
                .unwrap();
        }
        let id = sustained(&db, &product.id, &companion.id);
        assert_ne!(id, cross.id);
        assert_eq!(
            db.get_coordinator_thread(&id)
                .unwrap()
                .unwrap()
                .primary_project_id
                .as_deref(),
            Some(companion.id.as_str())
        );
    }
}

#[test]
fn one_new_project_turn_does_not_assign_a_primary_to_an_ambiguous_effort() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let a = make_project(&db, &product.id);
    let b = make_project(&db, &product.id);
    let mut topic = thread("cross_effort", &product.id);
    topic.links = vec![link(LinkKind::Project, &a.id), link(LinkKind::Project, &b.id)];
    db.save_coordinator_thread(&topic).unwrap();
    persist_turn(
        &db,
        "a",
        1,
        &product.id,
        BASE + MINUTE,
        "Coordinate cache",
        &[format!("project:{}", b.id)],
    );
    assert!(
        db.promote_ongoing_effort_turns(&["a:turn:1".into()], BASE + 2 * MINUTE)
            .unwrap()
            .is_empty()
    );
    assert!(
        db.get_coordinator_thread(&topic.id)
            .unwrap()
            .unwrap()
            .primary_project_id
            .is_none()
    );
}

#[test]
fn ongoing_promotion_counts_owner_short_ids_without_project_words() {
    for kind in ["task", "project", "qualified_task"] {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let project = make_project(&db, &product.id);
        let child = db
            .create_task(
                CreateTaskInput::builder()
                    .product_id(&product.id)
                    .project_id(&project.id)
                    .name("Repair")
                    .autostart(false)
                    .build(),
            )
            .unwrap();
        let (reference, owner) = if kind == "project" {
            (
                format!("project:{}", project.id),
                format!("P{} is failing again", project.short_id.unwrap()),
            )
        } else {
            let short = format!("T{}", child.short_id.unwrap());
            (
                format!("task:{}", child.id),
                format!(
                    "{} is failing again",
                    if kind == "qualified_task" {
                        format!("{}/{}", product.slug, short)
                    } else {
                        short
                    }
                ),
            )
        };
        for (seq, session) in [(1, "a"), (2, "b"), (3, "c")] {
            persist_turn(
                &db,
                session,
                seq,
                &product.id,
                BASE + seq * MINUTE,
                &owner,
                std::slice::from_ref(&reference),
            );
        }
        let promoted = db.promote_ongoing_effort_threads(BASE + 10 * MINUTE).unwrap();
        assert_eq!(promoted.len(), 1, "{kind}");
        assert_eq!(
            promoted[0].thread.primary_project_id.as_deref(),
            Some(project.id.as_str())
        );
        assert_eq!(promoted[0].turn_uids.len(), 3);
    }
}

#[test]
fn topic_anchors_exclude_generic_prompts_and_reply_only_matches() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    for (seq, phrase) in [(1, "yes, please go ahead"), (2, "what's the status?")] {
        persist_turn(&db, "unrelated", seq, &product.id, BASE, phrase, &[]);
        persist_turn(&db, "selected", seq, &product.id, BASE + MINUTE, phrase, &[]);
    }
    let phrase = "Investigate recurring CAS corruption";
    persist_turn(&db, "selected", 3, &product.id, BASE + MINUTE, phrase, &[]);
    persist_turn(&db, "reply_only", 1, &product.id, BASE, "Discuss release schedule", &[]);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE coordinator_history_fts SET searchable_text=?1 WHERE turn_uid='reply_only:turn:1'",
            [phrase],
        )
        .unwrap();
    let effort = thread("topic", &product.id);
    db.save_coordinator_thread(&effort).unwrap();
    let selected: Vec<String> = (1..=3).map(|seq| format!("selected:turn:{seq}")).collect();
    let turns = db
        .backfill_coordinator_thread_effort(&effort.id, &selected, BASE + 2 * MINUTE)
        .unwrap();
    assert_eq!(turns, selected);
}
