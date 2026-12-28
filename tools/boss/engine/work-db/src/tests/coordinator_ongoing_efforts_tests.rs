use super::coordinator_threads_tests::{link, project as make_project, thread as request_thread};
use super::*;

mod regressions;
use boss_protocol::{
    CoordinatorChatItem, CoordinatorChatItemKind, CoordinatorChatMessageItem, CoordinatorChatMessageRole,
    CoordinatorThreadCreationTrigger as Trigger, CoordinatorThreadLinkKind as LinkKind,
};

const BASE: i64 = 1_800_000_000_000;
const MINUTE: i64 = 60_000;

fn thread(id: &str, product: &str) -> boss_protocol::CoordinatorThreadSummary {
    let mut thread = request_thread(id, product);
    thread.creation_trigger = Trigger::OngoingEffort;
    thread
}

fn persist_turn(db: &WorkDb, session: &str, seq: i64, product: &str, started_at: i64, owner: &str, refs: &[String]) {
    let turn_uid = format!("{session}:turn:{seq}");
    let message = |role, text: &str, suffix: &str, item_seq: i64| {
        let item = CoordinatorChatItem {
            id: format!("{turn_uid}:{suffix}"),
            seq: item_seq as u64,
            updated_seq: item_seq as u64,
            ts_ms: started_at as u64 + item_seq as u64,
            kind: CoordinatorChatItemKind::Message(CoordinatorChatMessageItem::builder().role(role).text(text).build()),
        };
        CoordinatorHistoryItemInput::builder()
            .item_uid(format!("{turn_uid}:{suffix}"))
            .item_id(item.id.clone())
            .item_seq(item_seq)
            .created_at_ms(started_at + item_seq)
            .item_kind("message")
            .item_json(serde_json::to_string(&item).unwrap())
            .searchable_text(text)
            .build()
    };
    let items = vec![
        message(CoordinatorChatMessageRole::Operator, owner, "owner", 1),
        message(CoordinatorChatMessageRole::Coordinator, "Working on it.", "reply", 2),
    ];
    db.persist_coordinator_history_session(
        &CoordinatorHistorySessionInput::builder()
            .session_id(session)
            .source_key(session)
            .source_kind("chat_generation")
            .generation_id(session)
            .driver("claude")
            .started_at_ms(BASE)
            .build(),
        &[CoordinatorHistoryTurnInput::builder()
            .turn_uid(&turn_uid)
            .turn_seq(seq)
            .primary_product_id(product)
            .product_ids(vec![product.to_owned()])
            .product_source("selected_product")
            .referenced_entities(refs.to_vec())
            .owner_excerpt(owner)
            .reply_excerpt("Working on it.")
            .started_at_ms(started_at)
            .ended_at_ms(started_at + 1_000)
            .items(items)
            .build()],
    )
    .unwrap();
}

fn tag_sources(db: &WorkDb, thread_id: &str) -> Vec<String> {
    let mut sources: Vec<String> = db
        .connect()
        .unwrap()
        .prepare("SELECT DISTINCT tag_source FROM coordinator_thread_items WHERE thread_id=?1")
        .unwrap()
        .query_map([thread_id], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    sources.sort();
    sources
}

#[test]
fn deterministic_promotion_requires_span_or_sessions_and_backfills_history() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let project = make_project(&db, &product.id);
    let refs = vec![format!("project:{}", project.id)];
    persist_turn(&db, "s1", 1, &product.id, BASE, "Start the cache rollout", &refs);
    persist_turn(
        &db,
        "s1",
        2,
        &product.id,
        BASE + 10 * MINUTE,
        "More cache rollout",
        &refs,
    );
    persist_turn(
        &db,
        "s1",
        3,
        &product.id,
        BASE + 20 * MINUTE,
        "Keep going on cache",
        &refs,
    );
    assert!(
        db.promote_ongoing_effort_threads(BASE + 21 * MINUTE)
            .unwrap()
            .is_empty()
    );

    persist_turn(
        &db,
        "s1",
        4,
        &product.id,
        BASE + 31 * MINUTE,
        "Finish the cache plan",
        &refs,
    );
    let promoted = db.promote_ongoing_effort_threads(BASE + 32 * MINUTE).unwrap();
    assert_eq!(promoted.len(), 1);
    let promotion = &promoted[0];
    assert_eq!(
        promotion.thread.primary_project_id.as_deref(),
        Some(project.id.as_str())
    );
    assert_eq!(promotion.thread.creation_trigger, Trigger::OngoingEffort);
    assert_eq!(promotion.turn_uids.len(), 4);
    assert_eq!(tag_sources(&db, &promotion.thread.id), ["engine_backfill"]);
    for seq in 1..=4 {
        let turn = format!("s1:turn:{seq}");
        assert!(promotion.turn_uids.contains(&turn), "{turn}");
    }
}

#[test]
fn cross_session_promotion_and_multi_project_roundup_exclusion() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let project = make_project(&db, &product.id);
    let refs = vec![format!("project:{}", project.id)];
    for (seq, session) in [(1, "a"), (2, "b"), (3, "c")] {
        persist_turn(
            &db,
            session,
            seq,
            &product.id,
            BASE + seq * MINUTE,
            "Coordinate cache",
            &refs,
        );
    }
    let promoted = db.promote_ongoing_effort_threads(BASE + 10 * MINUTE).unwrap();
    assert_eq!(promoted.len(), 1, "two sessions satisfy the threshold");

    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let a = make_project(&db, &product.id);
    let b = make_project(&db, &product.id);
    let c = make_project(&db, &product.id);
    let roundup = vec![
        format!("project:{}", a.id),
        format!("project:{}", b.id),
        format!("project:{}", c.id),
    ];
    for seq in 1..=3 {
        persist_turn(
            &db,
            "roundup",
            seq,
            &product.id,
            BASE + seq * 10 * MINUTE,
            "Status across the board",
            &roundup,
        );
    }
    assert!(
        db.promote_ongoing_effort_threads(BASE + 40 * MINUTE)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_roundup_with_one_clearly_focused_project_still_promotes_that_project() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let alpha = db
        .create_project(
            CreateProjectInput::builder()
                .product_id(&product.id)
                .name("Alpha")
                .autostart(false)
                .build(),
        )
        .unwrap();
    let beta = db
        .create_project(
            CreateProjectInput::builder()
                .product_id(&product.id)
                .name("Beta")
                .autostart(false)
                .build(),
        )
        .unwrap();
    let gamma = db
        .create_project(
            CreateProjectInput::builder()
                .product_id(&product.id)
                .name("Gamma")
                .autostart(false)
                .build(),
        )
        .unwrap();
    let refs = vec![
        format!("project:{}", alpha.id),
        format!("project:{}", beta.id),
        format!("project:{}", gamma.id),
    ];
    for (seq, session) in [(1, "a"), (2, "b"), (3, "c")] {
        persist_turn(
            &db,
            session,
            seq,
            &product.id,
            BASE + seq * MINUTE,
            "Deep dive on Alpha only",
            &refs,
        );
    }
    let promoted = db.promote_ongoing_effort_threads(BASE + 10 * MINUTE).unwrap();
    assert_eq!(promoted.len(), 1);
    assert_eq!(
        promoted[0].thread.primary_project_id.as_deref(),
        Some(alpha.id.as_str())
    );
}

#[test]
fn promotion_upgrades_open_project_thread_and_backfills_lineage_references() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let project = make_project(&db, &product.id);
    db.set_project_design_doc(boss_protocol::SetProjectDesignDocInput {
        project_id: project.id.clone(),
        design_doc_path: Some("tools/boss/docs/designs/cache.md".into()),
        unset: false,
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
            "UPDATE tasks SET pr_url='https://github.com/example/repo/pull/42' WHERE id=?1",
            [&child.id],
        )
        .unwrap();
    let mut existing = thread("thr_work_project", &product.id);
    existing.creation_trigger = Trigger::WorkItem;
    existing.primary_project_id = Some(project.id.clone());
    existing.links = vec![link(LinkKind::Project, &project.id)];
    db.save_coordinator_thread(&existing).unwrap();

    let lineage = [
        format!("task:{}", child.id),
        "pr:42".into(),
        "doc:tools/boss/docs/designs/cache.md".into(),
    ];
    for ((seq, session), reference) in [(1, "a"), (2, "b"), (3, "c")].into_iter().zip(lineage) {
        persist_turn(
            &db,
            session,
            seq,
            &product.id,
            BASE + seq * MINUTE,
            "Cache work",
            &[reference],
        );
    }
    let promoted = db.promote_ongoing_effort_threads(BASE + 10 * MINUTE).unwrap();
    assert_eq!(promoted.len(), 1);
    assert_eq!(promoted[0].thread.id, "thr_work_project");
    assert_eq!(promoted[0].thread.creation_trigger, Trigger::OngoingEffort);
    assert_eq!(promoted[0].turn_uids.len(), 3);
}

#[test]
fn backfill_finds_legacy_turns_by_design_doc_and_project_slug_fts() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let project = make_project(&db, &product.id);
    db.set_project_design_doc(boss_protocol::SetProjectDesignDocInput {
        project_id: project.id.clone(),
        design_doc_path: Some("tools/boss/docs/designs/cache.md".into()),
        ..Default::default()
    })
    .unwrap();
    let mut effort = thread("thr_effort", &product.id);
    effort.primary_project_id = Some(project.id.clone());
    let saved = db.save_coordinator_thread(&effort).unwrap();
    persist_turn(
        &db,
        "legacy",
        1,
        &product.id,
        BASE,
        "The old transcript mentions tools/boss/docs/designs/cache.md",
        &[],
    );
    persist_turn(
        &db,
        "legacy",
        2,
        &product.id,
        BASE + MINUTE,
        "Another old cache discussion",
        &[],
    );
    let turns = db
        .backfill_coordinator_thread_effort(&saved.id, &[], BASE + 2 * MINUTE)
        .unwrap();
    assert_eq!(turns, vec!["legacy:turn:1".to_owned()]);
}

#[test]
fn ongoing_threads_keep_mn_links_and_adopt_their_canonical_project() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let project = make_project(&db, &product.id);
    let mut semantic = thread("thr_semantic", &product.id);
    semantic.primary_project_id = None;
    semantic.links = vec![];
    db.save_coordinator_thread(&semantic).unwrap();
    let mut existing = thread("thr_work_project", &product.id);
    existing.creation_trigger = Trigger::WorkItem;
    existing.primary_project_id = Some(project.id.clone());
    existing.links = vec![link(LinkKind::Project, &project.id)];
    db.save_coordinator_thread(&existing).unwrap();

    let (survivor, retired, moved) = db
        .adopt_ongoing_effort_project("thr_semantic", &project.id, BASE)
        .unwrap();
    assert!(moved.is_empty());
    assert_eq!(survivor.id, "thr_work_project");
    assert_eq!(retired.as_deref(), Some("thr_semantic"));
    assert_eq!(survivor.creation_trigger, Trigger::OngoingEffort);
    assert_eq!(survivor.primary_project_id.as_deref(), Some(project.id.as_str()));
    assert!(
        survivor
            .links
            .iter()
            .any(|l| { l.target_kind == LinkKind::Project && l.target_id == project.id })
    );
}

#[test]
fn project_status_line_aggregates_child_task_completion() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let project = make_project(&db, &product.id);
    complete_design_for_project(&db, &project.id);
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
    let mut effort = thread("thr_effort", &product.id);
    effort.primary_project_id = Some(project.id.clone());
    effort.links = vec![link(LinkKind::Project, &project.id)];
    let saved = db.save_coordinator_thread(&effort).unwrap();
    db.update_work_item(&project.id, WorkItemPatch::builder().status("active").build())
        .unwrap();
    db.update_work_item(&child.id, WorkItemPatch::builder().status("done").build())
        .unwrap();
    let line = db.refresh_coordinator_thread_status_line(&saved.id, BASE).unwrap();
    assert_eq!(line, "Active · 1/1 tasks done (0 running)");
}
