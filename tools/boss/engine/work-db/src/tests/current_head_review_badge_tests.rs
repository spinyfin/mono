use super::*;

fn observe(db: &WorkDb, root: &str, sha: Option<&str>, ci: &str, mergeable: &str) {
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_head_sha = ?2, ci_required_state = ?3, pr_mergeable_state = ?4 WHERE id = ?1",
            rusqlite::params![root, sha, ci, mergeable],
        )
        .unwrap();
}

fn verdict(db: &WorkDb, owner: &str, sha: &str, outcome: &'static str) -> String {
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(owner)
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
        [&execution.id],
    )
    .unwrap();
    WorkDb::insert_review_verdict_in_tx(
        &conn,
        &execution.id,
        owner,
        &crate::ReviewVerdictInput {
            head_sha: Some(sha.to_owned()),
            findings_count: if outcome == "completed_clean" { 0 } else { 2 },
            revision_warranted: outcome == "completed_with_findings",
            gate_outcome: outcome,
        },
    )
    .unwrap();
    execution.id
}

fn card(db: &WorkDb, product: &str, root: &str) -> Task {
    db.get_work_tree(product)
        .unwrap()
        .chores
        .into_iter()
        .find(|t| t.id == root)
        .unwrap()
}

#[test]
fn current_head_review_badge_never_projects_a_self_referencing_findings_revision() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("current-head-review-self-link")).unwrap();
    let product = make_revision_product(&db, "current-head-self-link");
    let root = make_in_review_chore(&db, &product, "https://github.com/spinyfin/mono/pull/8006");
    let revision = insert_revision_row(&db, &product, &root);
    let sibling = insert_revision_row(&db, &product, &root);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review' WHERE id IN (?1, ?2)",
            rusqlite::params![revision, sibling],
        )
        .unwrap();
    for (owner, head) in [(&root, "root-head"), (&revision, "revision-head")] {
        observe(&db, &root, Some(head), "success", "mergeable");
        let findings = verdict(&db, owner, head, "completed_with_findings");
        db.set_review_verdict_revision_task_id(&findings, &revision).unwrap();
        let tree = db.get_work_tree(&product).unwrap();
        for id in [&root, &revision, &sibling] {
            let task = tree
                .tasks
                .iter()
                .chain(tree.chores.iter())
                .find(|task| &task.id == id)
                .unwrap();
            assert_eq!(task.ai_review_state.as_deref(), Some("reviewed_with_findings"));
            assert_eq!(
                task.ai_review_findings_revision_id.as_deref(),
                if id == &revision { None } else { Some(revision.as_str()) }
            );
            let badge = task.ai_review_badge.as_ref().unwrap();
            let tooltip = badge.tooltip_after_review.as_deref().unwrap_or(&badge.tooltip);
            assert!(tooltip.contains(if id == &revision {
                "No separate findings revision is available"
            } else {
                "Click to read the findings"
            }));
        }
    }
}

#[test]
fn current_head_review_badge_findings_revision_clean_then_new_unreviewed_head() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("current-head-review-transition")).unwrap();
    let product = make_revision_product(&db, "current-head-transition");
    let root = make_in_review_chore(&db, &product, "https://github.com/spinyfin/mono/pull/8002");
    let revision = insert_revision_row(&db, &product, &root);
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [&revision])
        .unwrap();
    observe(&db, &root, Some("old"), "success", "mergeable");
    // Legacy verdict on a revision must not outrank the cycle root's later
    // clean batch verdict for the new head.
    let findings = verdict(&db, &revision, "old", "completed_with_findings");
    db.set_review_verdict_revision_task_id(&findings, &revision).unwrap();
    let old = card(&db, &product, &root);
    assert_eq!(old.ai_review_state.as_deref(), Some("reviewed_with_findings"));
    let badge = old.ai_review_badge.as_ref().unwrap();
    assert_eq!(badge.label, "AI review: 2 findings");
    assert!(badge.last_review.as_ref().unwrap().reviewed_sha.starts_with("old"));
    assert!(
        badge
            .tooltip_after_review
            .as_deref()
            .unwrap()
            .contains("Findings revision:")
    );

    assert_eq!(old.ai_review_findings_revision_id.as_deref(), Some(revision.as_str()));

    observe(&db, &root, Some("fixed"), "success", "mergeable");
    for (status, expected) in [("active", "not_reviewed"), ("in_review", "review_not_required")] {
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = ?2 WHERE id = ?1",
                rusqlite::params![root, status],
            )
            .unwrap();
        assert_eq!(card(&db, &product, &root).ai_review_state.as_deref(), Some(expected));
    }
    verdict(&db, &root, "fixed", "completed_clean");
    let clean = card(&db, &product, &root);
    assert_eq!(clean.ai_review_state.as_deref(), Some("reviewed_all_clear"));
    assert!(clean.ai_review_findings_revision_id.is_none());
    assert_eq!(clean.ai_review_badge.as_ref().unwrap().label, "AI review: clean");
    let last_review = clean.ai_review_badge.as_ref().unwrap().last_review.as_ref().unwrap();
    assert!(last_review.reviewed_sha.starts_with("fixed"));

    // Returning to Doing preserves the current head's review evidence,
    // but must not imply readiness while implementation is in progress.
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'active' WHERE id = ?1", [&root])
        .unwrap();
    assert_eq!(
        card(&db, &product, &root).ai_review_state.as_deref(),
        Some("reviewed_clean_pending")
    );
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [&root])
        .unwrap();

    // A late result for the superseded SHA must not displace this review.
    verdict(&db, &root, "old", "completed_with_findings");
    assert_eq!(
        card(&db, &product, &root).ai_review_state.as_deref(),
        Some("reviewed_all_clear")
    );
    let badge = card(&db, &product, &root).ai_review_badge.unwrap();
    assert!(badge.last_review.as_ref().unwrap().reviewed_sha.starts_with("fixed"));
    observe(&db, &root, Some("next"), "success", "mergeable");
    let badge = card(&db, &product, &root).ai_review_badge.unwrap();
    assert!(
        badge
            .tooltip_after_review
            .as_deref()
            .unwrap()
            .contains("Current head next differs from the reviewed commit")
    );

    assert_eq!(
        card(&db, &product, &root).ai_review_state.as_deref(),
        Some("review_not_required")
    );
    verdict(&db, &root, "next", "completed_with_findings");
    assert_eq!(
        card(&db, &product, &root).ai_review_state.as_deref(),
        Some("reviewed_with_findings")
    );
    observe(&db, &root, None, "success", "mergeable");
    assert_eq!(
        card(&db, &product, &root).ai_review_state.as_deref(),
        Some("not_reviewed")
    );
}

#[test]
fn current_head_review_badge_clean_does_not_imply_ready_with_ci_conflicts_or_pending_revisions() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("current-head-review-readiness")).unwrap();
    let product = make_revision_product(&db, "current-head-readiness");
    let root = make_in_review_chore(&db, &product, "https://github.com/spinyfin/mono/pull/8003");
    verdict(&db, &root, "clean", "completed_clean");
    for (ci, mergeable) in [
        ("fail", "mergeable"),
        ("in_progress", "mergeable"),
        ("success", "conflicting"),
        ("success", "unknown"),
    ] {
        observe(&db, &root, Some("clean"), ci, mergeable);
        assert_eq!(
            card(&db, &product, &root).ai_review_state.as_deref(),
            Some("reviewed_clean_pending")
        );
    }
    observe(&db, &root, Some("clean"), "success", "mergeable");
    let revision = insert_revision_row(&db, &product, &root);
    for status in ["todo", "active", "blocked"] {
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = ?2 WHERE id = ?1",
                rusqlite::params![revision, status],
            )
            .unwrap();
        assert_eq!(
            card(&db, &product, &root).ai_review_state.as_deref(),
            Some("reviewed_clean_pending")
        );
    }
    // in_review means the revision has already delivered. Its presence alone
    // cannot negate the clean verdict for exactly the head now on the PR.
    for status in ["in_review", "done"] {
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = ?2 WHERE id = ?1",
                rusqlite::params![revision, status],
            )
            .unwrap();
        assert_eq!(
            card(&db, &product, &root).ai_review_state.as_deref(),
            Some("reviewed_all_clear")
        );
    }
}

fn poll(db: &WorkDb, root: &str, sha: &str, ci: &str) {
    db.update_task_pr_poll_state(
        root,
        PrPollStateInput {
            ci_required_state: ci,
            review_required_state: "approved",
            pr_mergeable_state: "mergeable",
            pr_head_sha: Some(sha),
            ..Default::default()
        },
    )
    .unwrap();
}

#[test]
fn current_head_review_badge_ci_success_for_old_head_is_not_all_clear() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("current-head-review-ci-head")).unwrap();
    let product = make_revision_product(&db, "current-head-ci-head");
    let root = make_in_review_chore(&db, &product, "https://github.com/spinyfin/mono/pull/8004");
    poll(&db, &root, "a", "success");
    // A partial `boss pr status --refresh` observation moves the head only.
    db.set_pr_status_observation(&root, "mergeable", Some("CLEAN"), Some("b"), "2026-01-01T00:00:00Z")
        .unwrap();
    verdict(&db, &root, "b", "completed_clean");
    assert_eq!(
        card(&db, &product, &root).ai_review_state.as_deref(),
        Some("reviewed_clean_pending")
    );
    poll(&db, &root, "b", "success");
    assert_eq!(
        card(&db, &product, &root).ai_review_state.as_deref(),
        Some("reviewed_all_clear")
    );
}

#[test]
fn current_head_review_badge_done_card_without_matching_verdict_shows_no_badge() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("current-head-review-done")).unwrap();
    let product = make_revision_product(&db, "current-head-done");
    let root = make_in_review_chore(&db, &product, "https://github.com/spinyfin/mono/pull/8005");
    observe(&db, &root, None, "success", "mergeable");
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&root])
        .unwrap();
    assert_eq!(card(&db, &product, &root).ai_review_state, None);
}

/// Record the revision's single execution as completed. `head_after` is what
/// the engine stores as `pr_head_after`: `None` when the worker made no commit.
fn complete_revision_execution(db: &WorkDb, revision: &str, head_after: Option<&str>) {
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(revision)
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed', finished_at = '2026-01-01T00:00:00Z',
                    pr_head_after = ?2 WHERE id = ?1",
            rusqlite::params![execution.id, head_after],
        )
        .unwrap();
}

fn set_status(db: &WorkDb, id: &str, status: &str) {
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = ?2 WHERE id = ?1",
            rusqlite::params![id, status],
        )
        .unwrap();
}

fn findings_with_revision(db: &WorkDb, product: &str, root: &str, sha: &str) -> String {
    let revision = insert_revision_row(db, product, root);
    let findings = verdict(db, root, sha, "completed_with_findings");
    db.set_review_verdict_revision_task_id(&findings, &revision).unwrap();
    revision
}

#[test]
fn current_head_review_badge_findings_revision_delivered_without_head_change_is_not_orange() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("current-head-review-no-commit-fix")).unwrap();
    let product = make_revision_product(&db, "current-head-no-commit-fix");
    let root = make_in_review_chore(&db, &product, "https://github.com/spinyfin/mono/pull/8006");
    observe(&db, &root, Some("h1"), "success", "mergeable");
    let revision = findings_with_revision(&db, &product, &root, "h1");

    // Revision still running: findings remain unresolved.
    set_status(&db, &revision, "active");
    let running = card(&db, &product, &root);
    assert_eq!(running.ai_review_state.as_deref(), Some("reviewed_with_findings"));
    assert_eq!(
        running.ai_review_findings_revision_id.as_deref(),
        Some(revision.as_str())
    );

    // Delivered, but no execution has completed yet: no evidence of resolution.
    set_status(&db, &revision, "in_review");
    assert_eq!(
        card(&db, &product, &root).ai_review_state.as_deref(),
        Some("reviewed_with_findings")
    );

    // Delivered with no commit (PR body edit / justified no-change).
    complete_revision_execution(&db, &revision, None);
    assert_eq!(
        db.get_task_runtime(&root).unwrap().dispatch_wait_reason.as_deref(),
        Some(boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_AWAITING_MERGE)
    );
    assert!(
        !db.list_unexplained_dispatch_waits()
            .unwrap()
            .iter()
            .any(|wait| wait.work_item_id == root)
    );
    // Revision rows inherit the PR rather than carrying their own URL.
    assert!(
        query_task(&db.connect().unwrap(), &revision)
            .unwrap()
            .unwrap()
            .pr_url
            .is_none()
    );
    assert_eq!(
        db.get_task_runtime(&revision).unwrap().dispatch_wait_reason.as_deref(),
        Some(boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_AWAITING_MERGE)
    );
    let delivered = card(&db, &product, &root);
    assert_eq!(delivered.ai_review_state.as_deref(), Some("review_not_required"));
    assert!(delivered.ai_review_findings_revision_id.is_none());
    let badge = delivered.ai_review_badge.unwrap();
    assert_eq!(badge.label, "Findings addressed");
    assert_eq!(badge.system_image, "checkmark.circle");
    assert!(badge.last_review.as_ref().unwrap().reviewed_sha.starts_with("h1"));
    assert!(badge.tooltip.contains(
        "The findings revision delivered without a new commit. No subsequent AI review is recorded or scheduled."
    ));
    assert!(
        badge
            .tooltip_after_review
            .as_deref()
            .unwrap()
            .contains("Findings addressed; the fix has not been AI-reviewed.")
    );
    assert!(badge.tooltip_after_review.as_deref().unwrap().contains("(Review)"));
    let tree = db.get_work_tree(&product).unwrap();
    let revision_card = tree.tasks.iter().find(|row| row.id == revision).unwrap();
    let revision_badge = revision_card.ai_review_badge.as_ref().unwrap();
    assert_eq!(revision_badge.label, badge.label);
    assert_eq!(revision_badge.system_image, badge.system_image);
    assert!(
        revision_badge
            .tooltip_after_review
            .as_deref()
            .unwrap()
            .contains("This revision addresses the findings")
    );
    assert!(
        !revision_badge
            .tooltip_after_review
            .as_deref()
            .unwrap()
            .contains("Findings revision:")
    );
    assert!(revision_card.ai_review_findings_revision_id.is_none());

    // A newer verdict for the same head wins over the resolution.
    verdict(&db, &root, "h1", "completed_with_findings");
    assert_eq!(
        card(&db, &product, &root).ai_review_state.as_deref(),
        Some("reviewed_with_findings")
    );
    verdict(&db, &root, "h1", "completed_clean");
    assert_eq!(
        card(&db, &product, &root).ai_review_state.as_deref(),
        Some("reviewed_all_clear")
    );
}

#[test]
fn current_head_review_badge_findings_revision_with_new_commit_keeps_head_rules() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("current-head-review-commit-fix")).unwrap();
    let product = make_revision_product(&db, "current-head-commit-fix");
    let root = make_in_review_chore(&db, &product, "https://github.com/spinyfin/mono/pull/8007");
    observe(&db, &root, Some("h1"), "success", "mergeable");
    let revision = findings_with_revision(&db, &product, &root, "h1");
    set_status(&db, &revision, "in_review");
    // The revision pushed a new head the poller has not observed yet.
    complete_revision_execution(&db, &revision, Some("h2"));
    assert_eq!(
        card(&db, &product, &root).ai_review_state.as_deref(),
        Some("reviewed_with_findings")
    );

    // Once the new head is observed with a review due, it is not yet reviewed.
    db.create_attention_item(CreateAttentionItemInput {
        work_item_id: Some(root.clone()),
        kind: "pr_review_admission_deferred".to_owned(),
        title: "Review deferred".to_owned(),
        body_markdown: "Waiting for review pool slot.".to_owned(),
        execution_id: None,
        status: None,
        resolved_at: None,
    })
    .unwrap();
    observe(&db, &root, Some("h2"), "success", "mergeable");
    let badge = card(&db, &product, &root).ai_review_badge.unwrap();
    assert_eq!(badge.label, "Not reviewed: latest commit");
    assert!(
        badge
            .tooltip_after_review
            .as_deref()
            .unwrap()
            .contains("Current head h2 differs")
    );
    assert!(
        badge
            .tooltip_after_review
            .as_deref()
            .unwrap()
            .contains("Findings addressed; the fix has not been AI-reviewed")
    );

    assert_eq!(
        card(&db, &product, &root).ai_review_state.as_deref(),
        Some("not_reviewed")
    );
    verdict(&db, &root, "h2", "completed_clean");
    assert_eq!(
        card(&db, &product, &root).ai_review_state.as_deref(),
        Some("reviewed_all_clear")
    );
}

#[test]
fn review_badge_follows_resolved_review_state_outside_the_review_lane() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("review-badge-lanes")).unwrap();
    let product = make_revision_product(&db, "review-badge-lanes");
    let root = make_in_review_chore(&db, &product, "https://github.com/spinyfin/mono/pull/8010");
    let revision = insert_revision_row(&db, &product, &root);
    observe(&db, &root, Some("head"), "success", "mergeable");
    verdict(&db, &root, "head", "completed_clean");
    for id in [&root, &revision] {
        for status in ["todo", "active", "blocked", "in_review", "done"] {
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE tasks SET status = ?2 WHERE id = ?1",
                    rusqlite::params![id, status],
                )
                .unwrap();
            let conn = db.connect().unwrap();
            let mut row = query_task(&conn, id).unwrap().unwrap();
            attach_ai_review_state(&conn, std::slice::from_mut(&mut row), &mut []).unwrap();
            let expects_badge = matches!(status, "active" | "in_review" | "done");
            assert_eq!(row.ai_review_badge.is_some(), expects_badge, "{id}: {status}");
        }
    }
}

#[test]
fn active_revision_inherits_current_head_findings_count() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("active-revision-findings-count")).unwrap();
    let product = make_revision_product(&db, "active-revision-findings-count");
    let root = make_in_review_chore(&db, &product, "https://github.com/spinyfin/mono/pull/8012");
    let revision = insert_revision_row(&db, &product, &root);
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'active' WHERE id = ?1", [&revision])
        .unwrap();
    observe(&db, &root, Some("head"), "success", "mergeable");
    verdict(&db, &root, "head", "completed_with_findings");
    let tree = db.get_work_tree(&product).unwrap();
    let revision_card = tree
        .tasks
        .iter()
        .find(|task| task.id == revision)
        .expect("active revision is on the board");
    assert_eq!(revision_card.status, TaskStatus::Active);
    assert_eq!(revision_card.ai_review_state.as_deref(), Some("reviewed_with_findings"));
    let badge = revision_card
        .ai_review_badge
        .as_ref()
        .expect("findings popover on an active revision needs a badge");
    assert_eq!(badge.finding_count, Some(2));
}

#[test]
fn review_badge_does_not_attribute_a_headless_verdict_to_a_legacy_reviewed_sha() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("review-badge-headless-verdict")).unwrap();
    let product = make_revision_product(&db, "review-badge-headless-verdict");
    let root = make_in_review_chore(&db, &product, "https://github.com/spinyfin/mono/pull/8011");
    db.create_attention_item(CreateAttentionItemInput {
        work_item_id: Some(root.clone()),
        kind: "pr_review_admission_deferred".to_owned(),
        title: "Review deferred".to_owned(),
        body_markdown: "Waiting for review pool slot.".to_owned(),
        execution_id: None,
        status: None,
        resolved_at: None,
    })
    .unwrap();
    observe(&db, &root, Some("current-head"), "success", "mergeable");
    let execution = verdict(&db, &root, "unknown", "completed_clean");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET last_reviewed_sha = ?2 WHERE id = ?1",
            rusqlite::params![root, "legacy-head"],
        )
        .unwrap();
    for sha in [None, Some("")] {
        db.connect()
            .unwrap()
            .execute(
                "UPDATE pr_review_verdicts SET head_sha = ?2 WHERE execution_id = ?1",
                rusqlite::params![execution, sha],
            )
            .unwrap();
        let badge = card(&db, &product, &root).ai_review_badge.unwrap();
        assert_eq!(badge.label, "Not reviewed: latest commit");
        let last_review = badge.last_review.as_ref().unwrap();
        assert!(last_review.reviewed_sha.starts_with("legacy-"));
        assert_eq!(last_review.finding_count, None);
    }
}

#[test]
fn single_item_primary_review_badge_matches_the_board_projection() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("single-item-primary-review-badge")).unwrap();
    let product = make_revision_product(&db, "single-item-badge");
    let root = make_in_review_chore(&db, &product, "https://github.com/spinyfin/mono/pull/8007");
    observe(&db, &root, Some("reviewed-head"), "success", "mergeable");
    verdict(&db, &root, "reviewed-head", "completed_clean");
    let board = card(&db, &product, &root);
    let (WorkItem::Task(single) | WorkItem::Chore(single)) = db.get_work_item(&root).unwrap() else {
        panic!("expected primary task");
    };
    assert!(board.ai_review_badge.is_some());
    assert_eq!(single.ai_review_badge, board.ai_review_badge);
}

fn skip_execution(db: &WorkDb, owner: &str) -> String {
    db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(owner)
            .kind(ExecutionKind::RevisionImplementation)
            .status(ExecutionStatus::Ready)
            .build(),
    )
    .unwrap()
    .id
}

/// A findings revision that delivered without moving the head leaves the
/// findings verdict as the newest informative row; the skip the completion
/// gate records for that unchanged head must still end the wait, while the
/// findings history stays readable.
#[test]
fn current_head_review_badge_findings_revision_delivered_unmoved_with_skip_is_not_required() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("current-head-review-unmoved-skip")).unwrap();
    let product = make_revision_product(&db, "current-head-unmoved-skip");
    let root = make_in_review_chore(&db, &product, "https://github.com/spinyfin/mono/pull/8007");
    observe(&db, &root, Some("h1"), "success", "mergeable");
    let revision = findings_with_revision(&db, &product, &root, "h1");
    set_status(&db, &revision, "in_review");
    complete_revision_execution(&db, &revision, None);
    assert_eq!(
        card(&db, &product, &root).ai_review_state.as_deref(),
        Some("review_not_required"),
        "without a skip verdict or any scheduled review, the unmoved head does not wait"
    );

    let queued_review = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&root)
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    assert_eq!(
        card(&db, &product, &root).ai_review_state.as_deref(),
        Some("review_queued"),
        "with a queued review, the unmoved head waits"
    );
    // Removing the queued review (not leaving a recoverable dead review row)
    // leaves nothing due, so the skip verdict resolves to review_not_required.
    db.connect()
        .unwrap()
        .execute("DELETE FROM work_executions WHERE id = ?1", [&queued_review.id])
        .unwrap();

    let execution = skip_execution(&db, &revision);
    db.record_settled_review_skip(&execution, &root, Some("h1"), "skipped_noop", None, None)
        .unwrap();
    for tree in [
        db.get_work_tree(&product).unwrap(),
        db.get_work_tree_cached(
            &product,
            &mut boss_metrics::population_timing::PopulationTrace::new(
                product.clone(),
                "skip",
                None,
                std::time::Instant::now(),
            ),
            &crate::board_caches::BoardCaches::default(),
        )
        .unwrap(),
    ] {
        let card = tree.chores.into_iter().find(|t| t.id == root).unwrap();
        assert_eq!(card.ai_review_state.as_deref(), Some("review_not_required"));
        // The findings evidence stays on the badge and the baseline is unmoved.
        assert!(
            card.ai_review_badge
                .unwrap()
                .last_review
                .unwrap()
                .reviewed_sha
                .starts_with("h1")
        );
    }
}

/// A skip verdict at a head is bookkeeping, not a review result: it must not
/// displace the informative verdict as the root's latest, or the duplicate
/// admission guard would let a second review of the same SHA through.
#[test]
fn skip_verdict_does_not_defeat_the_already_reviewed_at_head_guard() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("skip-verdict-already-reviewed")).unwrap();
    let product = make_revision_product(&db, "skip-verdict-already-reviewed");
    let root = make_in_review_chore(&db, &product, "https://github.com/spinyfin/mono/pull/8008");
    observe(&db, &root, Some("h1"), "success", "mergeable");
    verdict(&db, &root, "h1", "completed_clean");
    let reviewed = |db: &WorkDb| WorkDb::already_reviewed_at_head_in_tx(&db.connect().unwrap(), &root, "h1").unwrap();
    assert!(reviewed(&db));

    let execution = skip_execution(&db, &root);
    db.record_settled_review_skip(&execution, &root, Some("h1"), "skipped_noop", None, None)
        .unwrap();
    assert!(reviewed(&db));
    assert_eq!(
        db.latest_review_verdict(&root).unwrap().unwrap().gate_outcome,
        "completed_clean"
    );
}

/// Closed work shows no badge unless a verdict matches its last observed
/// head: a merged card whose head has no verdict gains neither
/// "not reviewed" nor "review not required".
#[test]
fn merged_card_without_a_verdict_for_its_head_shows_no_review_state() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("done-card-no-verdict")).unwrap();
    let product = make_revision_product(&db, "done-card-no-verdict");
    let root = make_in_review_chore(&db, &product, "https://github.com/spinyfin/mono/pull/8009");
    observe(&db, &root, Some("h1"), "success", "mergeable");
    verdict(&db, &root, "h0", "completed_clean");
    set_status(&db, &root, "done");
    let done = card(&db, &product, &root);
    assert_eq!(done.ai_review_state, None);
    assert!(done.ai_review_badge.is_none());
}

/// The board's "a review is coming" answer for a dead reviewer is built from
/// the same predicates the recovery sweep uses: whenever the sweep would
/// re-fire the review the card waits, and once a batch owns recovery (even a
/// failed newest one) both stand down.
#[test]
fn dead_review_recovery_eligibility_matches_the_recovery_sweep() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("dead-review-equivalence")).unwrap();
    let product = make_revision_product(&db, "dead-review-equivalence");
    let root = make_in_review_chore(&db, &product, "https://github.com/spinyfin/mono/pull/8010");
    observe(&db, &root, Some("h1"), "success", "mergeable");
    let dead = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&root)
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE work_executions SET status = 'failed' WHERE id = ?1", [&dead.id])
        .unwrap();
    let sweep_would_refire = |db: &WorkDb| {
        db.list_dead_pr_review_candidates()
            .unwrap()
            .iter()
            .any(|candidate| candidate.work_item_id == root)
            && !db.pre_merge_batch_owns_review_recovery(&root).unwrap()
    };

    assert!(sweep_would_refire(&db));
    assert_eq!(
        card(&db, &product, &root).ai_review_state.as_deref(),
        Some("not_reviewed")
    );

    // A failed newest batch retains ownership: neither re-fires.
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO pr_review_batches(id, cycle_root_id, base_sha, classification_json, created_at, phase, pr_number, pr_url, status, target_sha, updated_at, generation, explicit)
             VALUES ('eq-batch', ?1, 'b', '{}', '1', 'pre_merge', 8010, 'https://github.com/spinyfin/mono/pull/8010', 'failed', 'other', '1', 9, 0)",
            [&root],
        )
        .unwrap();
    assert!(!sweep_would_refire(&db));
    assert_eq!(
        card(&db, &product, &root).ai_review_state.as_deref(),
        Some("review_not_required")
    );
}

/// Legacy revision-owned dead reviews carry their own `pr_url` and execution
/// on the revision child while batch ownership still resolves to the cycle
/// root. The board projection and recovery sweep must agree on them too.
#[test]
fn dead_review_recovery_eligibility_matches_the_recovery_sweep_for_legacy_revision_owned_attempt() {
    let db =
        crate::test_support::open_with_cached_schema(temp_db_path("dead-review-legacy-revision-equivalence")).unwrap();
    let product = make_revision_product(&db, "dead-review-legacy-revision-equivalence");
    let root = make_in_review_chore(&db, &product, "https://github.com/spinyfin/mono/pull/8011");
    observe(&db, &root, Some("h1"), "success", "mergeable");

    let revision = insert_revision_row(&db, &product, &root);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/spinyfin/mono/pull/8011' WHERE id = ?1",
            [&revision],
        )
        .unwrap();

    let dead = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&revision)
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE work_executions SET status = 'failed' WHERE id = ?1", [&dead.id])
        .unwrap();

    let sweep_would_refire = |db: &WorkDb| {
        db.list_dead_pr_review_candidates()
            .unwrap()
            .iter()
            .any(|candidate| candidate.work_item_id == revision)
            && !db.pre_merge_batch_owns_review_recovery(&root).unwrap()
    };

    assert!(sweep_would_refire(&db));
    assert_eq!(
        card(&db, &product, &root).ai_review_state.as_deref(),
        Some("not_reviewed")
    );

    // A failed newest batch on the cycle root takes ownership: neither re-fires.
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO pr_review_batches(id, cycle_root_id, base_sha, classification_json, created_at, phase, pr_number, pr_url, status, target_sha, updated_at, generation, explicit)
             VALUES ('eq-rev-batch', ?1, 'b', '{}', '1', 'pre_merge', 8011, 'https://github.com/spinyfin/mono/pull/8011', 'failed', 'other', '1', 9, 0)",
            [&root],
        )
        .unwrap();
    assert!(!sweep_would_refire(&db));
    assert_eq!(
        card(&db, &product, &root).ai_review_state.as_deref(),
        Some("review_not_required")
    );

    // Removing the batch restores recovery; parking the revision child stops it.
    db.connect()
        .unwrap()
        .execute("DELETE FROM pr_review_batches WHERE id = 'eq-rev-batch'", [])
        .unwrap();
    assert!(sweep_would_refire(&db));
    assert_eq!(
        card(&db, &product, &root).ai_review_state.as_deref(),
        Some("not_reviewed")
    );

    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET parked_at = '2026-01-01T00:00:00Z' WHERE id = ?1",
            [&revision],
        )
        .unwrap();
    assert!(!sweep_would_refire(&db));
    assert_eq!(
        card(&db, &product, &root).ai_review_state.as_deref(),
        Some("review_not_required")
    );
}
