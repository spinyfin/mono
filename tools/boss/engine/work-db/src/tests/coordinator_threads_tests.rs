use super::*;
use boss_protocol::{
    CoordinatorThreadCreationTrigger as Trigger, CoordinatorThreadLink as Link, CoordinatorThreadLinkKind as LinkKind,
    CoordinatorThreadStatus as Status, CoordinatorThreadSummary as Thread,
};

pub(super) fn thread(id: &str, product: &str) -> Thread {
    Thread::builder()
        .id(id)
        .primary_product_id(product)
        .title("Cache rollout")
        .creation_trigger(Trigger::OngoingEffort)
        .created_at(100)
        .updated_at(100)
        .last_activity_at(100)
        .build()
}
pub(super) fn link(kind: LinkKind, id: &str) -> Link {
    Link {
        target_kind: kind,
        target_id: id.into(),
        product_id: None,
    }
}
pub(super) fn project(db: &WorkDb, product: &str) -> Project {
    db.create_project(
        CreateProjectInput::builder()
            .product_id(product)
            .name("Cache")
            .autostart(false)
            .build(),
    )
    .unwrap()
}
pub(super) fn task(db: &WorkDb, product: &str, project: Option<&str>) -> Task {
    match project {
        Some(project) => db
            .create_task(
                CreateTaskInput::builder()
                    .product_id(product)
                    .project_id(project)
                    .name(format!("Deploy cache for {project}"))
                    .autostart(false)
                    .build(),
            )
            .unwrap(),
        None => create_test_chore(db, product, "Deploy cache"),
    }
}
fn revision(db: &WorkDb, product: &str, parent: &str) -> Task {
    let revision = create_test_chore(db, product, format!("Improve {parent}"));
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET kind='revision',parent_task_id=?2 WHERE id=?1",
            params![revision.id, parent],
        )
        .unwrap();
    revision
}
pub(super) fn history(db: &WorkDb, session: &str) -> Vec<String> {
    history_of(db, session, 2)
}
fn history_of(db: &WorkDb, session: &str, count: usize) -> Vec<String> {
    use crate::{CoordinatorHistoryItemInput, CoordinatorHistorySessionInput, CoordinatorHistoryTurnInput};
    use boss_protocol::{
        CoordinatorChatItem, CoordinatorChatItemKind, CoordinatorChatMessageItem, CoordinatorChatMessageRole,
    };
    let ids: Vec<_> = (1..=count).map(|i| format!("{session}:item:{i}")).collect();
    let items = ids
        .iter()
        .enumerate()
        .map(|(i, id)| {
            let item = CoordinatorChatItem {
                id: format!("item:{i}"),
                seq: i as u64,
                updated_seq: i as u64,
                ts_ms: 100 + i as u64,
                kind: CoordinatorChatItemKind::Message(
                    CoordinatorChatMessageItem::builder()
                        .role(if i == 0 {
                            CoordinatorChatMessageRole::Operator
                        } else {
                            CoordinatorChatMessageRole::Coordinator
                        })
                        .text("cache rollout")
                        .build(),
                ),
            };
            CoordinatorHistoryItemInput::builder()
                .item_uid(id)
                .item_id(format!("item:{i}"))
                .item_seq(i as i64)
                .created_at_ms(100 + i as i64)
                .item_kind("message")
                .item_json(serde_json::to_string(&item).unwrap())
                .searchable_text("cache rollout")
                .build()
        })
        .collect();
    db.persist_coordinator_history_session(
        &CoordinatorHistorySessionInput::builder()
            .session_id(session)
            .source_key(session)
            .source_kind("chat_generation")
            .generation_id(session)
            .driver("claude")
            .started_at_ms(100)
            .build(),
        &[CoordinatorHistoryTurnInput::builder()
            .turn_uid(format!("{session}:turn"))
            .turn_seq(1)
            .product_source("unscoped")
            .started_at_ms(100)
            .ended_at_ms(101)
            .items(items)
            .build()],
    )
    .unwrap();
    ids
}

#[test]
fn coordinator_threads_normalize_nested_revisions_and_project_lineage_across_products() {
    let (_dir, db) = open_db();
    let a = create_test_product(&db);
    let b = create_test_product_named(&db, "Beta");
    let p = project(&db, &b.id);
    let root = task(&db, &b.id, Some(&p.id));
    let rev = revision(&db, &b.id, &root.id);
    let nested = revision(&db, &b.id, &rev.id);
    let mut t = thread("thr_a", &a.id);
    t.primary_project_id = Some(p.id.clone());
    t.links = vec![link(LinkKind::WorkItem, &nested.id), link(LinkKind::WorkItem, &root.id)];
    let saved = db.save_coordinator_thread(&t).unwrap();
    assert_eq!(
        saved
            .links
            .iter()
            .filter(|l| l.target_kind == LinkKind::WorkItem)
            .map(|l| &l.target_id)
            .collect::<Vec<_>>(),
        vec![&root.id]
    );
    assert!(
        saved
            .links
            .iter()
            .any(|l| l.target_kind == LinkKind::Project && l.target_id == p.id)
    );
    assert!(saved.product_ids.contains(&a.id) && saved.product_ids.contains(&b.id));
    for product in [&a.id, &b.id] {
        assert_eq!(
            db.list_coordinator_threads(Some(product), false, None, 10).unwrap(),
            vec![saved.clone()]
        );
    }
    let design = db
        .list_tasks(&b.id, Some(&p.id), None, false)
        .unwrap()
        .into_iter()
        .find(|t| t.kind == TaskKind::Design)
        .unwrap();
    for id in [&nested.id, &root.id, &design.id] {
        assert_eq!(
            db.coordinator_threads_for_link(&link(LinkKind::WorkItem, id)).unwrap(),
            vec![saved.clone()]
        );
    }
    assert_eq!(
        db.coordinator_threads_for_link(&link(LinkKind::Project, &p.id))
            .unwrap(),
        vec![saved]
    );
}

#[test]
fn coordinator_threads_crud_closed_search_and_canonical_project_uniqueness() {
    let (_dir, db) = open_db();
    let a = create_test_product(&db);
    let p = project(&db, &a.id);
    let mut t = thread("thr_a", &a.id);
    t.primary_project_id = Some(p.id.clone());
    let mut saved = db.save_coordinator_thread(&t).unwrap();
    let mut duplicate = t.clone();
    duplicate.id = "thr_duplicate".into();
    assert!(db.save_coordinator_thread(&duplicate).is_err());
    assert!(db.get_coordinator_thread(&duplicate.id).unwrap().is_none());
    duplicate.creation_trigger = Trigger::Manual;
    db.save_coordinator_thread(&duplicate).unwrap();
    saved.status = Status::Closed;
    saved.closed_at = Some(200);
    saved.close_reason = Some("manual".into());
    saved.last_activity_at = 200;
    saved.updated_at = 200;
    saved.title = "Cache 100%_ready".into();
    db.save_coordinator_thread(&saved).unwrap();
    let conn = db.connect().unwrap();
    let membership_times: (i64, i64) = conn
        .query_row(
            "SELECT p.added_at,l.created_at FROM coordinator_thread_products p
         JOIN coordinator_thread_links l ON l.thread_id=p.thread_id
         WHERE p.thread_id=?1 AND p.product_id=?2",
            params![saved.id, a.id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        membership_times,
        (100, 100),
        "renaming and closing preserve membership provenance"
    );
    drop(conn);
    assert_eq!(
        db.list_coordinator_threads(Some(&a.id), true, Some("100%_READY"), 10)
            .unwrap(),
        vec![saved.clone()]
    );
    assert!(
        db.list_coordinator_threads(Some(&a.id), true, Some("missing"), 10)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        db.list_coordinator_threads(Some(&a.id), false, None, 10).unwrap().len(),
        1
    );
    assert!(db.delete_coordinator_thread(&duplicate.id).unwrap());
    assert!(!db.delete_coordinator_thread(&duplicate.id).unwrap());
    saved.status = Status::Active;
    saved.closed_at = None;
    saved.close_reason = None;
    db.save_coordinator_thread(&saved).unwrap();
    assert_eq!(
        db.list_coordinator_threads(Some(&a.id), false, None, 10).unwrap(),
        vec![saved]
    );
}

#[test]
fn coordinator_threads_invalid_replacement_rolls_back_every_membership() {
    let (_dir, db) = open_db();
    let a = create_test_product(&db);
    let t = db.save_coordinator_thread(&thread("thr_a", &a.id)).unwrap();
    let mut invalid = t.clone();
    invalid.title = "Changed".into();
    invalid.product_ids.push("missing_product".into());
    assert!(db.save_coordinator_thread(&invalid).is_err());
    assert_eq!(db.get_coordinator_thread(&t.id).unwrap(), Some(t.clone()));
    invalid = t.clone();
    invalid.links.push(link(LinkKind::WorkItem, "missing_task"));
    assert!(db.save_coordinator_thread(&invalid).is_err());
    assert_eq!(db.get_coordinator_thread(&t.id).unwrap(), Some(t));
}

#[test]
fn coordinator_threads_tags_survive_raw_pruning_reopen_and_updates_across_sessions() {
    let (dir, db) = open_db();
    let a = create_test_product(&db);
    let first = history(&db, "old_generation");
    let second = history(&db, "new_generation");
    let all: Vec<_> = first.iter().chain(&second).cloned().collect();
    let mut t = db.save_coordinator_thread(&thread("thr_a", &a.id)).unwrap();
    db.save_coordinator_thread(&thread("thr_b", &a.id)).unwrap();
    assert_eq!(
        db.tag_coordinator_thread_turn(&t.id, "old_generation:turn", "engine_backfill", 200)
            .unwrap(),
        2
    );
    assert_eq!(
        db.tag_coordinator_thread_turn(&t.id, "old_generation:turn", "engine_backfill", 201)
            .unwrap(),
        0
    );
    db.tag_coordinator_thread_turn(&t.id, "new_generation:turn", "active_filter", 201)
        .unwrap();
    assert!(
        db.tag_coordinator_thread_item("thr_b", &first[0], "cli_manual", 202)
            .unwrap()
    );
    assert!(
        !db.tag_coordinator_thread_item("thr_b", &first[0], "cli_manual", 203)
            .unwrap()
    );
    assert!(
        db.tag_coordinator_thread_item(&t.id, "missing", "cli_manual", 203)
            .is_err()
    );
    assert!(
        db.tag_coordinator_thread_turn("missing", "old_generation:turn", "cli_manual", 203)
            .is_err()
    );
    t.status = Status::Closed;
    db.save_coordinator_thread(&t).unwrap();
    let raw = dir.path().join("coordinator-chat/old_generation");
    std::fs::create_dir_all(&raw).unwrap();
    std::fs::write(raw.join("wire.jsonl"), "raw journal").unwrap();
    std::fs::remove_dir_all(&raw).unwrap();
    let path = db.path().to_path_buf();
    drop(db);
    let db = crate::test_support::open_with_cached_schema(path).unwrap();
    let page = db.fetch_coordinator_history_page(None, None, 10).unwrap();
    assert_eq!(page.session_dividers.len(), 2);
    assert_eq!(
        page.items
            .iter()
            .map(|i| &i.item_uid)
            .collect::<std::collections::BTreeSet<_>>(),
        all.iter().collect()
    );
    let tags = db.coordinator_chat_item_thread_tags(&all).unwrap();
    assert_eq!(tags.len(), 4);
    assert_eq!(
        tags.iter().find(|t| t.item_uid == first[0]).unwrap().thread_ids,
        vec!["thr_a", "thr_b"]
    );
    assert!(db.untag_coordinator_thread_item("thr_b", &first[0]).unwrap());
    assert!(!db.untag_coordinator_thread_item("thr_b", &first[0]).unwrap());
    db.delete_coordinator_thread("thr_a").unwrap();
    assert!(db.coordinator_chat_item_thread_tags(&all).unwrap().is_empty());
    assert_eq!(db.search_coordinator_history_fts("cache", 10).unwrap().len(), 4);
}

#[test]
fn coordinator_threads_history_deletion_cascades_tags_without_deleting_thread() {
    let (_dir, db) = open_db();
    let a = create_test_product(&db);
    let ids = history(&db, "generation");
    db.save_coordinator_thread(&thread("thr_a", &a.id)).unwrap();
    db.tag_coordinator_thread_turn("thr_a", "generation:turn", "engine_backfill", 200)
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "DELETE FROM coordinator_history_turns WHERE turn_uid=?1",
            ["generation:turn"],
        )
        .unwrap();
    assert!(db.coordinator_chat_item_thread_tags(&ids).unwrap().is_empty());
    assert!(db.get_coordinator_thread("thr_a").unwrap().is_some());
}

#[test]
fn coordinator_threads_status_projects_work_items_and_human_questions() {
    let (_dir, db) = open_db();
    let a = create_test_product(&db);
    let root = task(&db, &a.id, None);
    let mut t = thread("thr_task", &a.id);
    t.links.push(link(LinkKind::WorkItem, &root.id));
    db.save_coordinator_thread(&t).unwrap();
    assert_eq!(db.refresh_coordinator_thread_status_line(&t.id, 200).unwrap(), "Queued");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status='active',driver='claude' WHERE id=?1",
            [&root.id],
        )
        .unwrap();
    assert_eq!(
        db.refresh_coordinator_thread_status_line(&t.id, 201).unwrap(),
        "Running · claude"
    );
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status='in_review',pr_url='https://github.com/spinyfin/mono/pull/42' WHERE id=?1",
            [&root.id],
        )
        .unwrap();
    assert_eq!(
        db.refresh_coordinator_thread_status_line(&t.id, 202).unwrap(),
        "In review · PR #42"
    );
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET merge_queue_state='queued' WHERE id=?1", [&root.id])
        .unwrap();
    assert_eq!(
        db.refresh_coordinator_thread_status_line(&t.id, 203).unwrap(),
        "Merging · PR #42"
    );
    let rev = revision(&db, &a.id, &root.id);
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO operator_questions (id,work_item_id,question_json,status,created_at)
        VALUES ('question',?1,'{}','open','2026-12-15')",
            [&rev.id],
        )
        .unwrap();
    assert!(
        db.refresh_coordinator_thread_status_line(&t.id, 204)
            .unwrap()
            .starts_with("Needs attention · ")
    );
    db.connect()
        .unwrap()
        .execute(
            "UPDATE operator_questions SET status='answered' WHERE id='question'",
            [],
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status='done' WHERE id=?1", [&root.id])
        .unwrap();
    assert_eq!(
        db.refresh_coordinator_thread_status_line(&t.id, 205).unwrap(),
        "Done · PR #42"
    );
    assert_eq!(
        db.get_coordinator_thread(&t.id).unwrap().unwrap().status,
        Status::Active
    );

    let p = project(&db, &a.id);
    let design = db
        .list_tasks(&a.id, Some(&p.id), None, false)
        .unwrap()
        .into_iter()
        .find(|t| t.kind == TaskKind::Design)
        .unwrap();
    let mut t = thread("thr_project", &a.id);
    t.primary_project_id = Some(p.id.clone());
    db.save_coordinator_thread(&t).unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status='active' WHERE id=?1", [&design.id])
        .unwrap();
    assert_eq!(
        db.refresh_coordinator_thread_status_line(&t.id, 206).unwrap(),
        "Design running"
    );
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status='in_review',pr_url='https://github.com/spinyfin/mono/pull/43' WHERE id=?1",
            [&design.id],
        )
        .unwrap();
    assert_eq!(
        db.refresh_coordinator_thread_status_line(&t.id, 207).unwrap(),
        "Design in review · PR #43"
    );
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status='done' WHERE id=?1", [&design.id])
        .unwrap();
    let child = task(&db, &a.id, Some(&p.id));
    db.connect()
        .unwrap()
        .execute("UPDATE projects SET status='active' WHERE id=?1", [&p.id])
        .unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status='active' WHERE id=?1", [&child.id])
        .unwrap();
    assert_eq!(
        db.refresh_coordinator_thread_status_line(&t.id, 208).unwrap(),
        "Active · 0/1 tasks done (1 running)"
    );
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status='done' WHERE id=?1", [&child.id])
        .unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE projects SET status='done' WHERE id=?1", [&p.id])
        .unwrap();
    assert_eq!(
        db.refresh_coordinator_thread_status_line(&t.id, 209).unwrap(),
        "Done · 1/1 tasks complete"
    );
}

#[test]
fn coordinator_threads_upgrade_preserves_history_and_reopens_idempotently() {
    let (_dir, db) = open_db();
    let a = create_test_product(&db);
    let ids = history(&db, "existing");
    let path = db.path().to_path_buf();
    let conn = db.connect().unwrap();
    conn.execute_batch(
        "DROP TABLE coordinator_thread_items; DROP TABLE coordinator_thread_links;
        DROP TABLE coordinator_thread_products; DROP TABLE coordinator_threads;
        DELETE FROM schema_migrations WHERE id IN
            ('20261215_0639_coordinator_threads', '20261223_1800_coordinator_thread_overrides');",
    )
    .unwrap();
    drop(conn);
    drop(db);
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let t = db.save_coordinator_thread(&thread("thr_upgrade", &a.id)).unwrap();
    db.tag_coordinator_thread_turn(&t.id, "existing:turn", "engine_backfill", 200)
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "DELETE FROM schema_migrations WHERE id=?1",
            [crate::schema_init::schema_coordinator_threads::MIGRATION_ID],
        )
        .unwrap();
    drop(db);
    let db = crate::test_support::open_with_cached_schema(path).unwrap();
    assert_eq!(db.get_coordinator_thread(&t.id).unwrap(), Some(t));
    assert_eq!(db.coordinator_chat_item_thread_tags(&ids).unwrap().len(), 2);
    let conn = db.connect().unwrap();
    assert!(!conn.prepare("PRAGMA foreign_key_check").unwrap().exists([]).unwrap());
    let mode: (String, Option<String>) = conn
        .query_row(
            "SELECT session_mode,fork_generation_id FROM coordinator_threads WHERE id='thr_upgrade'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(mode, ("tagged".into(), None));
}

#[test]
fn coordinator_thread_history_filters_before_pagination_and_keeps_all_badges() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    db.save_coordinator_thread(&thread("thr_a", &product.id)).unwrap();
    db.save_coordinator_thread(&thread("thr_b", &product.id)).unwrap();
    let first = history(&db, "gen:first");
    let second = history(&db, "gen:second");
    history(&db, "gen:unrelated");
    db.tag_coordinator_thread_item("thr_a", &first[0], "active_filter", 100)
        .unwrap();
    db.tag_coordinator_thread_item("thr_a", &second[1], "active_filter", 101)
        .unwrap();
    db.tag_coordinator_thread_item("thr_b", &second[1], "manual", 101)
        .unwrap();
    db.set_coordinator_thread_closed("thr_b", true, 102).unwrap();
    let newest = db
        .fetch_coordinator_thread_history_page(None, None, Some("thr_a"), 1)
        .unwrap();
    assert_eq!(newest.items[0].item_uid, second[1]);
    assert_eq!(newest.item_threads[0].thread_ids, vec!["thr_a", "thr_b"]);
    let cursor = crate::CoordinatorHistoryCursor::parse(newest.next_cursor.as_ref().unwrap()).unwrap();
    let older = db
        .fetch_coordinator_thread_history_page(Some(&cursor), None, Some("thr_a"), 1)
        .unwrap();
    assert_eq!(older.items[0].item_uid, first[0]);
    assert_eq!(older.session_dividers[0].session_id, "gen:first");
    assert!(older.next_cursor.is_none());
    let all = db.fetch_coordinator_history_page(None, None, 50).unwrap();
    assert_eq!(all.items.len(), 6);
    assert_eq!(all.item_threads.len(), 2);
    assert!(
        db.fetch_coordinator_thread_history_page(None, Some(&product.id), Some("thr_a"), 50)
            .unwrap()
            .items
            .is_empty(),
        "thread filter must intersect the product filter"
    );
    assert!(
        db.fetch_coordinator_thread_history_page(None, None, Some("missing"), 50)
            .unwrap()
            .items
            .is_empty()
    );
    assert_eq!(
        db.coordinator_turn_tag_threads_batch(&["gen:second:turn".to_owned()])
            .unwrap()
            .remove("gen:second:turn"),
        Some(vec!["thr_a".to_owned()])
    );
}

#[test]
fn coordinator_thread_mutations_preserve_links_and_monotonic_seen_time() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let other_product = create_test_product_named(&db, "Other");
    let mut initial = thread("thr_a", &product.id);
    initial.status = Status::Reported;
    initial.reported_at = Some(100);
    initial.unrelated_turns_since_report = 2;
    db.save_coordinator_thread(&initial).unwrap();
    db.save_coordinator_thread(&thread("thr_b", &other_product.id)).unwrap();
    let closed = db.set_coordinator_thread_closed("thr_a", true, 200).unwrap();
    assert_eq!(closed.status, Status::Closed);
    assert_eq!(closed.closed_at, Some(200));
    assert_eq!(closed.title, initial.title);
    let reopened = db.set_coordinator_thread_closed("thr_a", false, 300).unwrap();
    assert_eq!(reopened.status, Status::Active);
    assert!(reopened.closed_at.is_none() && reopened.reported_at.is_none());
    assert_eq!(reopened.unrelated_turns_since_report, 0);
    assert_eq!(reopened.last_activity_at, 300);
    db.mark_coordinator_threads_seen(Some("thr_a"), None, 350).unwrap();
    let seen = db.mark_coordinator_threads_seen(None, Some(&product.id), 320).unwrap();
    assert_eq!(seen[0].last_seen_at, Some(350));
    assert!(
        db.get_coordinator_thread("thr_b")
            .unwrap()
            .unwrap()
            .last_seen_at
            .is_none()
    );
    assert!(db.set_coordinator_thread_closed("unknown", false, 400).is_err());
    assert!(db.mark_coordinator_threads_seen(Some("unknown"), None, 400).is_err());
}

#[test]
fn coordinator_thread_cli_helpers_list_resolve_rename_link_and_untag() {
    let (_dir, db) = open_db();
    let product_a = create_test_product_named(&db, "Alpha");
    let product_b = create_test_product_named(&db, "Beta");
    let project = db
        .create_project(
            CreateProjectInput::builder()
                .product_id(&product_b.id)
                .name("Cache migration")
                .no_design_task(true)
                .build(),
        )
        .unwrap();
    let chore = create_test_chore_manual(&db, product_b.id.clone(), "Roll out shard");

    let mut t1 = thread("thr_alpha", &product_a.id);
    t1.title = "Cache rollout".into();
    t1.last_activity_at = 200;
    let mut t2 = thread("thr_beta", &product_b.id);
    t2.title = "Cache metrics".into();
    t2.last_activity_at = 300;
    db.save_coordinator_thread(&t1).unwrap();
    db.save_coordinator_thread(&t2).unwrap();

    // Listing without a product spans both products ordered newest first.
    let all = db.list_coordinator_threads(None, false, None, 50).unwrap();
    assert_eq!(
        all.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
        vec!["thr_beta", "thr_alpha"]
    );

    // resolve_coordinator_thread supports exact id, exact title (case-insensitive),
    // unique substring, and rejects ambiguous substrings.
    assert_eq!(db.resolve_coordinator_thread("thr_alpha").unwrap().id, "thr_alpha");
    assert_eq!(db.resolve_coordinator_thread("cache rollout").unwrap().id, "thr_alpha");
    assert_eq!(db.resolve_coordinator_thread("metrics").unwrap().id, "thr_beta");
    let ambiguous = db.resolve_coordinator_thread("cache").unwrap_err().to_string();
    assert!(ambiguous.contains("ambiguous"), "{ambiguous}");
    assert!(db.resolve_coordinator_thread("nonexistent").is_err());

    // rename sets title_source='manual' and optional status_line.
    let renamed = db
        .rename_coordinator_thread("thr_alpha", "CAS backend migration", Some("Investigating"), 400)
        .unwrap();
    assert_eq!(renamed.title, "CAS backend migration");
    assert_eq!(renamed.title_source, "manual");
    assert_eq!(renamed.status_line, "Investigating");

    // Linking attaches the target and its product; unlinking removes it.
    let work_item = link(LinkKind::WorkItem, &chore.id);
    let (linked, _, _) = db
        .tag_coordinator_thread_cli(None, "thr_alpha", Some(&work_item), None, "cli_manual", 450)
        .unwrap();
    assert!(linked.links.iter().any(|l| l.target_id == chore.id));
    assert!(linked.product_ids.contains(&product_b.id));
    let project_link = link(LinkKind::Project, &project.id);
    let (linked_proj, _, _) = db
        .tag_coordinator_thread_cli(None, "thr_alpha", Some(&project_link), None, "cli_manual", 460)
        .unwrap();
    assert!(linked_proj.links.iter().any(|l| l.target_id == project.id));

    let (unlinked, _, _) = db
        .untag_coordinator_thread_cli("thr_alpha", Some(&work_item), None, 470)
        .unwrap();
    assert!(!unlinked.links.iter().any(|l| l.target_id == chore.id));

    // Turn tagging, counting, and untagging.
    let items = history(&db, "gen:s1");
    assert!(db.coordinator_history_turn_exists("gen:s1:turn").unwrap());
    assert_eq!(db.coordinator_history_turn_item_uids("gen:s1:turn").unwrap(), items);
    assert_eq!(
        db.tag_coordinator_thread_turn("thr_alpha", "gen:s1:turn", "cli_manual", 500)
            .unwrap(),
        2
    );
    assert_eq!(db.count_coordinator_thread_items("thr_alpha").unwrap(), 2);
    let (_, untagged, _) = db
        .untag_coordinator_thread_cli("thr_alpha", None, Some("gen:s1:turn"), 510)
        .unwrap();
    assert_eq!(untagged, 2);
    assert_eq!(db.count_coordinator_thread_items("thr_alpha").unwrap(), 0);
}

#[test]
fn a_manual_turn_tag_extends_to_items_appended_to_the_turn() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    db.save_coordinator_thread(&thread("thr_a", &product.id)).unwrap();
    history_of(&db, "gen:s1", 1);
    db.tag_coordinator_thread_cli(None, "thr_a", None, Some("gen:s1:turn"), "cli_manual", 500)
        .unwrap();
    let items = history_of(&db, "gen:s1", 3);

    let recovered = db
        .coordinator_turn_tag_threads_batch(&["gen:s1:turn".to_owned()])
        .unwrap();
    assert_eq!(recovered.get("gen:s1:turn"), Some(&vec!["thr_a".to_owned()]));
    db.tag_coordinator_thread_turn("thr_a", "gen:s1:turn", "active_filter", 600)
        .unwrap();
    assert_eq!(db.count_coordinator_thread_items("thr_a").unwrap(), items.len());
}

#[test]
fn turning_per_request_off_lets_running_work_hold_a_tracked_thread() {
    let (_dir, db) = crate::test_support::open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, &product.id, "Deploy cache");
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status='active' WHERE id=?1", [&chore.id])
        .unwrap();
    let mut t = thread("thr_a", &product.id);
    t.links = vec![link(LinkKind::WorkItem, &chore.id)];
    db.save_coordinator_thread(&t).unwrap();
    db.track_coordinator_threads(&[t.id.clone()]).unwrap();

    let reported = db
        .refresh_coordinator_thread_activity("thr_a", Some("Result reported in chat"), true, 210)
        .unwrap();
    assert_eq!(reported.status, Status::Reported);

    db.refresh_coordinator_thread_status_line("thr_a", 220).unwrap();
    assert_eq!(
        db.get_coordinator_thread("thr_a").unwrap().unwrap().status,
        Status::Reported
    );

    db.set_metadata(boss_feature_flags::COORDINATOR_THREAD_PER_REQUEST_FLAG, "false")
        .unwrap();
    db.refresh_coordinator_thread_status_line("thr_a", 230).unwrap();
    assert_eq!(
        db.get_coordinator_thread("thr_a").unwrap().unwrap().status,
        Status::Active
    );
    let kept = db
        .refresh_coordinator_thread_activity("thr_a", Some("Result reported in chat"), true, 240)
        .unwrap();
    assert_eq!(kept.status, Status::Active);
}

fn record_exchange(db: &WorkDb, turn: &str, operator: bool, asks: bool) {
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO coordinator_turn_exchanges VALUES (?1,?2,?3)
             ON CONFLICT(turn_uid) DO UPDATE SET operator=excluded.operator,asks=excluded.asks",
            params![turn, operator, asks],
        )
        .unwrap();
}

fn move_turn_to(db: &WorkDb, turn: &str, started_at: i64) {
    db.connect()
        .unwrap()
        .execute(
            "UPDATE coordinator_history_turns SET started_at=?2 WHERE turn_uid=?1",
            params![turn, started_at],
        )
        .unwrap();
}

#[test]
fn listing_orders_waiting_running_unread_read_and_closed_threads() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let mut waiting = thread("waiting", &product.id);
    waiting.last_activity_at = 100;
    db.save_coordinator_thread(&waiting).unwrap();
    let mut running = thread("running", &product.id);
    running.last_activity_at = 400;
    db.save_coordinator_thread(&running).unwrap();
    let mut unread = thread("unread", &product.id);
    unread.status = Status::Reported;
    unread.last_activity_at = 300;
    unread.reported_at = Some(500);
    unread.last_seen_at = Some(100);
    db.save_coordinator_thread(&unread).unwrap();
    let mut read = thread("read", &product.id);
    read.status = Status::Reported;
    read.last_activity_at = 200;
    read.reported_at = Some(500);
    read.last_seen_at = Some(500);
    db.save_coordinator_thread(&read).unwrap();
    let mut resolved = thread("resolved", &product.id);
    resolved.status = Status::Resolved;
    resolved.last_activity_at = 600;
    db.save_coordinator_thread(&resolved).unwrap();
    let mut closed = thread("closed", &product.id);
    closed.status = Status::Closed;
    closed.last_activity_at = 50;
    db.save_coordinator_thread(&closed).unwrap();
    // An engine-notice-only turn must not make a thread wait for the owner.
    let mut notice = thread("notice", &product.id);
    notice.last_activity_at = 50;
    db.save_coordinator_thread(&notice).unwrap();

    history_of(&db, "question", 2);
    move_turn_to(&db, "question:turn", 150);
    record_exchange(&db, "question:turn", false, true);
    db.tag_coordinator_thread_turn("waiting", "question:turn", "engine_turn", 160)
        .unwrap();
    history_of(&db, "notice_only", 2);
    move_turn_to(&db, "notice_only:turn", 175);
    record_exchange(&db, "notice_only:turn", false, true);
    db.tag_coordinator_thread_turn("notice", "notice_only:turn", "engine_notice", 180)
        .unwrap();

    let ids = |db: &WorkDb| {
        db.list_coordinator_threads(Some(&product.id), false, None, 50)
            .unwrap()
            .into_iter()
            .map(|thread| thread.id)
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(&db), ["waiting", "running", "notice", "unread", "read"]);

    let all = db
        .list_coordinator_threads(Some(&product.id), true, None, 50)
        .unwrap()
        .into_iter()
        .map(|thread| thread.id)
        .collect::<Vec<_>>();
    assert_eq!(
        all,
        ["waiting", "running", "notice", "unread", "read", "resolved", "closed"]
    );
}

#[test]
fn listing_breaks_group_ties_by_activity_then_id_descending() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    for (id, activity) in [("a", 100), ("b", 100), ("c", 200)] {
        let mut thread = thread(id, &product.id);
        thread.last_activity_at = activity;
        db.save_coordinator_thread(&thread).unwrap();
    }
    let ids = db
        .list_coordinator_threads(Some(&product.id), false, None, 50)
        .unwrap()
        .into_iter()
        .map(|thread| thread.id)
        .collect::<Vec<_>>();
    assert_eq!(ids, ["c", "b", "a"]);
}

#[test]
fn an_incomplete_owner_turn_clears_waiting_without_resolving_the_thread() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    db.save_coordinator_thread(&thread("thr", &product.id)).unwrap();
    history_of(&db, "question", 2);
    move_turn_to(&db, "question:turn", 100);
    record_exchange(&db, "question:turn", false, true);
    db.tag_coordinator_thread_turn("thr", "question:turn", "engine_turn", 110)
        .unwrap();
    assert!(db.get_coordinator_thread("thr").unwrap().unwrap().awaiting_owner_reply);

    // The owner's reply is tagged, but its turn has not completed, so no
    // exchange row exists for it yet.
    history_of(&db, "reply", 2);
    move_turn_to(&db, "reply:turn", 200);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE coordinator_history_turns SET owner_excerpt='Yes, please do' WHERE turn_uid='reply:turn'",
            [],
        )
        .unwrap();
    db.tag_coordinator_thread_turn("thr", "reply:turn", "owner_reply", 210)
        .unwrap();

    let thread = db.get_coordinator_thread("thr").unwrap().unwrap();
    assert!(!thread.awaiting_owner_reply, "{thread:?}");
    assert_eq!(thread.status, Status::Active);
}
