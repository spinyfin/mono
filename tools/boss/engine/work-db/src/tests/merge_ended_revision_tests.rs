use crate::WorkDbTestCreators;
use crate::merge_blocking::{ActiveRevisionSummary, MergeBlockingSignals, resolve};
use crate::test_support::{create_test_chore_manual, create_test_product_named};
use crate::{FakePrStateChecker, PrOpenState, WorkDb};
use boss_protocol::{
    CreateRevisionInput, MERGE_BLOCKING_KIND_MERGE_BLOCKED, MERGE_BLOCKING_KIND_MERGE_PAUSED,
    MERGE_BLOCKING_KIND_RESOLVING_CONFLICT, MERGE_INTENT_INVALIDATED, MERGE_INTENT_NEEDS_REVIEW,
    MERGE_INTENT_REASON_NON_REMEDIATION_REVISION, MergeIntent, NEXT_ACTOR_BOSS, NEXT_ACTOR_HUMAN, Task, TaskKind,
    TaskStatus, WorkItemPatch,
};
use std::path::PathBuf;

fn test_db() -> WorkDb {
    crate::test_support::open_with_cached_schema(PathBuf::from(":memory:")).unwrap()
}

fn card() -> Task {
    let mut t = Task::builder()
        .id("t1")
        .product_id("prod_1")
        .kind(TaskKind::Chore)
        .name("n")
        .description("")
        .status(TaskStatus::InReview)
        .created_at("")
        .updated_at("")
        .pr_url("https://github.com/example/repo/pull/4361")
        .build();
    t.pr_mergeable_state = Some("mergeable".to_owned());
    t
}

fn ended(status: &str, reason: Option<&str>, detail: Option<&str>) -> MergeIntent {
    MergeIntent::builder()
        .id("mi1")
        .work_item_id("t1")
        .pr_url("https://github.com/example/repo/pull/4361")
        .status(status)
        .maybe_reason(reason)
        .maybe_detail(detail)
        .requested_at("1")
        .build()
}

const REVIEW_ENDED: &str = "Merge request ended: the automatic review asked for changes after the merge was requested. Review the result, then merge again.";

#[test]
fn ended_merge_plus_running_review_revision_is_paused_not_red() {
    let mut t = card();
    t.merge_intent = Some(ended(
        MERGE_INTENT_INVALIDATED,
        Some(MERGE_INTENT_REASON_NON_REMEDIATION_REVISION),
        Some(REVIEW_ENDED),
    ));
    t.has_in_progress_revision = true;
    t.ai_review_state = Some("reviewed_with_findings".to_owned());
    let signals = MergeBlockingSignals {
        active_revisions: vec![ActiveRevisionSummary {
            id: "rev".into(),
            title: "PR #4361 review: 2 finding(s)".to_owned(),
            status: "running".to_owned(),
        }],
        ..Default::default()
    };
    let state = resolve(&t, Some(&signals)).expect("paused");
    assert_eq!(state.kind, MERGE_BLOCKING_KIND_MERGE_PAUSED);
    assert_eq!(state.next_actor.as_deref(), Some(NEXT_ACTOR_BOSS));
    assert!(
        state
            .next_step
            .as_deref()
            .unwrap()
            .contains("PR #4361 review: 2 finding(s)")
    );
    assert!(!state.blocks_review_progress());
}

#[test]
fn needs_review_plus_in_flight_revision_from_engine_signal_is_paused() {
    let mut t = card();
    t.merge_intent = Some(ended(
        MERGE_INTENT_NEEDS_REVIEW,
        Some(MERGE_INTENT_REASON_NON_REMEDIATION_REVISION),
        Some(REVIEW_ENDED),
    ));
    t.has_in_progress_revision = false;
    let signals = MergeBlockingSignals {
        active_revisions: vec![ActiveRevisionSummary {
            id: "rev".into(),
            title: "Rebase onto main".to_owned(),
            status: "running".to_owned(),
        }],
        ..Default::default()
    };
    let state = resolve(&t, Some(&signals)).expect("paused");
    assert_eq!(state.kind, MERGE_BLOCKING_KIND_MERGE_PAUSED);
    assert_eq!(state.next_actor.as_deref(), Some(NEXT_ACTOR_BOSS));
    assert!(state.next_step.as_deref().unwrap().contains("Rebase onto main"));
}

#[test]
fn ended_merge_without_running_revision_stays_actionable() {
    let mut t = card();
    t.merge_intent = Some(ended(
        MERGE_INTENT_INVALIDATED,
        Some(MERGE_INTENT_REASON_NON_REMEDIATION_REVISION),
        Some(REVIEW_ENDED),
    ));
    let state = resolve(&t, None).expect("blocked");
    assert_eq!(state.kind, MERGE_BLOCKING_KIND_MERGE_BLOCKED);
    assert_eq!(state.next_actor.as_deref(), Some(NEXT_ACTOR_HUMAN));
    assert!(state.next_step.as_deref().unwrap().starts_with("Your action:"));
}

#[test]
fn work_tree_names_running_review_revision_and_keeps_conflict_case() {
    exercise_ended_revision_card(false);
    exercise_ended_revision_card(true);
}

fn exercise_ended_revision_card(legacy_ending: bool) {
    let db = test_db();
    if legacy_ending {
        crate::merge_intent::migrate_rearm(&db.connect().unwrap()).unwrap();
    } else {
        // Upgrading a shipped trigger and replaying the new migration are safe.
        let conn = db.connect().unwrap();
        crate::merge_intent::migrate_rearm(&conn).unwrap();
        crate::merge_intent::migrate_revision_cause(&conn).unwrap();
        crate::merge_intent::migrate_revision_cause(&conn).unwrap();
    }
    let product = create_test_product_named(&db, "Ended-revision-card");
    let chore = create_test_chore_manual(&db, product.id.clone(), "Fix board");
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some("https://github.com/example/repo/pull/4361".into()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET ci_required_state = 'success', pr_mergeable_state = 'mergeable' WHERE id = ?1",
            [&chore.id],
        )
        .unwrap();
    db.record_merge_intent(&chore.id, "https://github.com/example/repo/pull/4361", Some("head"))
        .unwrap();
    let revision = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(&chore.id)
                .name("PR #4361 review: 2 finding(s)")
                .description("Address review findings")
                .created_via(format!("{}prp_1", boss_protocol::CREATED_VIA_PR_REVIEW_PREFIX))
                .build(),
            &FakePrStateChecker::always(PrOpenState::Open),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'active' WHERE id = ?1", [&revision.id])
        .unwrap();

    let rebase = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(&chore.id)
                .name("Rebase onto main")
                .description("Resolve the conflict")
                .created_via("merge-conflict:repair")
                .build(),
            &FakePrStateChecker::always(PrOpenState::Open),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'active' WHERE id IN (?1, ?2)",
            rusqlite::params![rebase.id, revision.id],
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET merge_queue_detail = ?2 WHERE id = ?1",
            rusqlite::params![
                chore.id,
                r#"{"source":"conflict_resolution","paused_label":"The merge request was withdrawn"}"#
            ],
        )
        .unwrap();

    let card = db
        .get_work_tree(&product.id)
        .unwrap()
        .chores
        .into_iter()
        .find(|c| c.id == chore.id)
        .unwrap();
    assert_eq!(
        card.merge_intent.as_ref().map(|i| i.status.as_str()),
        Some(MERGE_INTENT_INVALIDATED)
    );
    let blocking = card.merge_blocking_state.as_ref().unwrap();
    assert_eq!(blocking.kind, MERGE_BLOCKING_KIND_MERGE_PAUSED);
    assert!(
        blocking
            .next_step
            .as_deref()
            .unwrap()
            .contains("PR #4361 review: 2 finding(s)")
    );
    let popover = card.merge_popover_status.as_ref().unwrap();
    assert_eq!(popover.tone, "progress");
    assert!(popover.detail.contains("PR #4361 review: 2 finding(s)"));
    assert!(!popover.detail.contains("Your action"));
    assert!(popover.detail.contains("Rebase onto main"));
    assert!(popover.detail.contains("are running"));
    let work = card.merge_revision_work.as_deref().unwrap();
    assert_eq!(work.matches("PR #4361 review: 2 finding(s)").count(), 1);
    assert_eq!(work.matches("Rebase onto main").count(), 1);
    let mut root_only = vec![card.clone()];
    crate::merge_blocking::attach(&db.connect().unwrap(), &mut root_only, &mut [], "test");
    assert_eq!(root_only[0].merge_revision_work, card.merge_revision_work);
    assert!(
        popover
            .details
            .join("\n")
            .contains("The revision that ended this request was “PR #4361 review: 2 finding(s)”.")
    );
    assert!(!popover.detail.contains("withdrawn"));

    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&revision.id])
        .unwrap();
    let only_rebase = db
        .get_work_tree(&product.id)
        .unwrap()
        .chores
        .into_iter()
        .find(|c| c.id == chore.id)
        .unwrap();
    let work = only_rebase.merge_revision_work.as_deref().unwrap();
    assert_eq!(work, "Rebase onto main is running");
    let popover = only_rebase.merge_popover_status.as_ref().unwrap();
    assert!(!popover.detail.contains("The revision that ended this request"));
    let detail = popover.details.join("\n");
    assert!(detail.contains("The revision that ended this request was “PR #4361 review: 2 finding(s)”."));
    assert!(!detail.contains("(done)"));
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&rebase.id])
        .unwrap();
    let idle = db
        .get_work_tree(&product.id)
        .unwrap()
        .chores
        .into_iter()
        .find(|c| c.id == chore.id)
        .unwrap();
    assert_eq!(
        idle.merge_blocking_state.as_ref().unwrap().kind,
        MERGE_BLOCKING_KIND_MERGE_BLOCKED
    );
    let popover = idle.merge_popover_status.as_ref().unwrap();
    assert_eq!(popover.tone, "attention");
    assert!(popover.detail.contains("a revision ran after the merge was requested"));
    assert!(
        popover
            .details
            .join("\n")
            .contains("automatic review asked for changes")
    );
    assert!(!popover.detail.contains("The revision that ended this request"));
    assert!(
        popover
            .details
            .join("\n")
            .contains("The revision that ended this request was “PR #4361 review: 2 finding(s)”.")
    );
    assert!(!popover.detail.contains("withdrawn"));

    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_mergeable_state = 'conflicting', merge_queue_state = 'resolving_conflicts' WHERE id = ?1",
            [&chore.id],
        )
        .unwrap();
    let conflict = db
        .get_work_tree(&product.id)
        .unwrap()
        .chores
        .into_iter()
        .find(|c| c.id == chore.id)
        .unwrap();
    assert_eq!(
        conflict.merge_blocking_state.as_ref().unwrap().kind,
        MERGE_BLOCKING_KIND_RESOLVING_CONFLICT
    );
    assert_eq!(
        conflict.merge_popover_status.as_ref().unwrap().summary,
        "Merge: resolving conflicts"
    );
}

#[test]
fn current_work_lists_all_running_and_queued_revisions() {
    let mut t = card();
    t.merge_intent = Some(ended(
        MERGE_INTENT_INVALIDATED,
        Some(MERGE_INTENT_REASON_NON_REMEDIATION_REVISION),
        Some(REVIEW_ENDED),
    ));
    let signals = MergeBlockingSignals {
        active_revisions: vec![
            ActiveRevisionSummary {
                id: "one".into(),
                title: "Rebase onto main".into(),
                status: "running".into(),
            },
            ActiveRevisionSummary {
                id: "two".into(),
                title: "Rebase".into(),
                status: "running".into(),
            },
            ActiveRevisionSummary {
                id: "three".into(),
                title: "Fix review findings".into(),
                status: "queued".into(),
            },
        ],
        ..Default::default()
    };
    let state = resolve(&t, Some(&signals)).unwrap();
    let step = state.next_step.unwrap();
    assert!(step.contains("Rebase onto main and Rebase are running"));
    assert!(step.contains("Fix review findings is queued"));
}

#[test]
fn finished_findings_badge_does_not_replace_live_rebase() {
    let mut t = card();
    t.merge_intent = Some(ended(
        MERGE_INTENT_INVALIDATED,
        Some(MERGE_INTENT_REASON_NON_REMEDIATION_REVISION),
        Some(REVIEW_ENDED),
    ));
    t.ai_review_state = Some("reviewed_with_findings".into());
    t.ai_review_badge = Some(Box::new(
        boss_protocol::AiReviewBadge::builder()
            .label("AI review: 2 findings")
            .system_image("")
            .tooltip("")
            .finding_count(2)
            .findings_revision_title("Fix findings")
            .findings_revision_status("done")
            .build(),
    ));
    let signals = MergeBlockingSignals {
        active_revisions: vec![ActiveRevisionSummary {
            id: "rebase".into(),
            title: "Rebase onto main".into(),
            status: "running".into(),
        }],
        ..Default::default()
    };
    let state = resolve(&t, Some(&signals)).unwrap();
    let step = state.next_step.unwrap();
    assert!(step.contains("Rebase onto main is running"));
    assert!(!step.contains("Fix findings"));
    assert!(!step.contains("done"));
}

#[test]
fn cleared_blocker_ends_failure_presentation_but_keeps_request_again_action() {
    let mut task = card();
    task.merge_intent = Some(ended(
        MERGE_INTENT_INVALIDATED,
        Some(boss_protocol::MERGE_INTENT_REASON_BLOCKED),
        None,
    ));
    task.status = TaskStatus::Blocked;
    let blocked = resolve(&task, None).unwrap();
    assert_eq!(blocked.kind, MERGE_BLOCKING_KIND_MERGE_BLOCKED);
    assert!(blocked.next_step.unwrap().contains("unblock"));
    task.status = TaskStatus::InReview;
    let cleared = resolve(&task, None).unwrap();
    assert_eq!(cleared.kind, MERGE_BLOCKING_KIND_MERGE_PAUSED);
    assert_eq!(cleared.next_actor.as_deref(), Some(NEXT_ACTOR_HUMAN));
    assert!(cleared.tooltip.contains("blocker has since been resolved"));
    assert!(cleared.next_step.unwrap().contains("request the merge again"));
    assert!(!task.merge_intent.as_ref().unwrap().is_active());
}

#[test]
fn legacy_ending_attribution_survives_second_boundary_without_misattributing_neighbours() {
    let db = test_db();
    crate::merge_intent::migrate_rearm(&db.connect().unwrap()).unwrap();

    let product = create_test_product_named(&db, "Second-boundary-legacy-ending");
    let chore = create_test_chore_manual(&db, product.id.clone(), "Fix board");
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some("https://github.com/example/repo/pull/4361".into()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET ci_required_state = 'success', pr_mergeable_state = 'mergeable' WHERE id = ?1",
            [&chore.id],
        )
        .unwrap();

    let earlier = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(&chore.id)
                .name("Earlier revision")
                .description("Pre-request revision")
                .build(),
            &FakePrStateChecker::always(PrOpenState::Open),
        )
        .unwrap();

    db.record_merge_intent(&chore.id, "https://github.com/example/repo/pull/4361", Some("head"))
        .unwrap();

    let ending = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(&chore.id)
                .name("PR #4361 review: 2 finding(s)")
                .description("Address review findings")
                .created_via(format!("{}prp_1", boss_protocol::CREATED_VIA_PR_REVIEW_PREFIX))
                .build(),
            &FakePrStateChecker::always(PrOpenState::Open),
        )
        .unwrap();

    let later = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(&chore.id)
                .name("Later revision")
                .description("Post-end revision")
                .build(),
            &FakePrStateChecker::always(PrOpenState::Open),
        )
        .unwrap();

    // Deterministically place the ending revision's creation one second before
    // `merge_intents.ended_at` (as happens when `now_string()` and SQLite's
    // `strftime('%s', 'now')` straddle a second boundary), with neighbouring
    // revisions before `merge_intents.created_at` and after `ended_at`.
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE merge_intents SET created_at = '1700000100', ended_at = '1700000106' WHERE work_item_id = ?1",
            [&chore.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE tasks SET created_at = '1700000090', status = 'done' WHERE id = ?1",
            [&earlier.id],
        )
        .unwrap();
        conn.execute("UPDATE tasks SET created_at = '1700000105' WHERE id = ?1", [&ending.id])
            .unwrap();
        conn.execute(
            "UPDATE tasks SET created_at = '1700000106', status = 'done' WHERE id = ?1",
            [&later.id],
        )
        .unwrap();
    }

    let card = db
        .get_work_tree(&product.id)
        .unwrap()
        .chores
        .into_iter()
        .find(|c| c.id == chore.id)
        .unwrap();
    let popover = card.merge_popover_status.as_ref().unwrap();
    assert!(!popover.detail.contains("The revision that ended this request"));
    let detail = popover.details.join("\n");
    assert!(
        detail.contains("The revision that ended this request was “PR #4361 review: 2 finding(s)”."),
        "unexpected popover detail: {detail}"
    );
    assert!(!detail.contains("Earlier revision"));
    assert!(!detail.contains("Later revision"));
}

#[test]
fn descendants_query_uses_index_with_statistics_for_one_and_many_ids() {
    let db = test_db();
    let product = create_test_product_named(&db, "p");
    let target = create_test_chore_manual(&db, &product.id, "target");
    db.update_work_item(
        &target.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some("https://github.com/example/repo/pull/4361".into()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    let pr_checker = FakePrStateChecker::always(PrOpenState::Open);
    let parked_rev = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(&target.id)
                .name("parked-parent-rev")
                .description("desc")
                .autostart(false)
                .build(),
            &pr_checker,
        )
        .unwrap();
    let child_active_rev = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(&parked_rev.id)
                .name("child-active-rev")
                .description("desc")
                .autostart(false)
                .build(),
            &pr_checker,
        )
        .unwrap();

    let mut batch_ids = vec![target.id.clone()];
    {
        let mut conn = db.connect().unwrap();
        let tx = conn.transaction().unwrap();
        tx.execute(
            "UPDATE tasks SET status = 'active', parked_at = '2026-01-01T00:00:00Z' WHERE id = ?1",
            [&parked_rev.id],
        )
        .unwrap();
        tx.execute(
            "UPDATE tasks SET status = 'active' WHERE id = ?1",
            [&child_active_rev.id],
        )
        .unwrap();
        for idx in 0..2_000 {
            let id = format!("task_filler_{idx:04}");
            tx.execute(
                "INSERT INTO tasks (id, product_id, kind, name, description, status, ordinal, created_at, updated_at)
                 VALUES (?1, ?2, 'chore', 'filler', '', 'done', ?3, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                rusqlite::params![&id, &product.id, idx],
            )
            .unwrap();
            if batch_ids.len() < 50 {
                batch_ids.push(id);
            }
        }
        tx.execute("ANALYZE", []).unwrap();
        tx.commit().unwrap();
    }

    let conn = db.connect().unwrap();
    for (label, ids) in [
        ("one id", std::slice::from_ref(&target.id)),
        ("many ids", batch_ids.as_slice()),
    ] {
        let placeholders = std::iter::repeat_n("?", ids.len()).collect::<Vec<_>>().join(", ");
        let sql = crate::merge_blocking::descendants_rev_sql(&placeholders);

        let explain = format!("EXPLAIN QUERY PLAN {sql}");
        let mut eqp = conn.prepare(&explain).unwrap();
        let plan: Vec<String> = eqp
            .query_map(rusqlite::params_from_iter(ids.iter()), |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let joined_plan = plan.join("\n");
        assert!(
            joined_plan.contains("sqlite_autoindex_tasks_1") && joined_plan.contains("idx_tasks_parent_kind_id"),
            "{label}: expected index lookups on tasks, got:\n{joined_plan}"
        );
        assert!(
            !joined_plan.contains("SCAN t") && !joined_plan.contains("SCAN tasks"),
            "{label}: descendants query must not full-scan tasks, got:\n{joined_plan}"
        );

        let mut stmt = conn.prepare(&sql).unwrap();
        let rows: Vec<(String, String, String, String)> = stmt
            .query_map(rusqlite::params_from_iter(ids.iter()), |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            rows,
            vec![(
                target.id.clone(),
                "child-active-rev".to_owned(),
                "active".to_owned(),
                child_active_rev.id.clone(),
            )],
            "{label}: unexpected descendants rows"
        );
        let fullscan_steps = stmt.get_status(rusqlite::StatementStatus::FullscanStep);
        assert!(
            fullscan_steps < 100,
            "{label}: expected bounded full-scan steps, got {fullscan_steps}"
        );
    }
}
