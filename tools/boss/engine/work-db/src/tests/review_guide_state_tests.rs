//! `attach_review_guide_state` / `WorkDb::root_task_id_for_review_guide_series`
//! — the projection and lookup the completion finalizer and every
//! board/task read path depend on to surface `Task.review_guide_lifecycle`
//! / `review_guide_readable_version_id` / `review_guide_stale_source`. The
//! feature ships inert behind those two fields, so a regression here (a
//! renamed column, a changed join key) would make the whole affordance
//! silently absent with every other test green.

use super::*;
use crate::test_support::{review_guide_source_packet, seed_review_guide_series, seed_review_guide_series_for_pr};

#[test]
fn unknown_files_keep_every_root_kind_eligible() {
    let (_dir, db) = open_db();
    let ts = "2026-05-14T00:00:00Z";
    let mut tasks = vec![
        make_bare_task(
            "task_design",
            "design",
            None,
            Some("https://github.com/acme/widget/pull/1"),
            ts,
        ),
        make_bare_task(
            "task_investigation",
            "investigation",
            None,
            Some("https://github.com/acme/widget/pull/2"),
            ts,
        ),
        make_bare_task(
            "task_impl",
            "task",
            None,
            Some("https://github.com/acme/widget/pull/3"),
            ts,
        ),
        make_bare_task(
            "task_revision",
            "revision",
            Some("task_impl"),
            Some("https://github.com/acme/widget/pull/3"),
            ts,
        ),
    ];
    let mut chores = vec![make_bare_task(
        "chore_impl",
        "chore",
        None,
        Some("https://github.com/acme/widget/pull/4"),
        ts,
    )];

    {
        let conn = db.connect().unwrap();
        attach_review_guide_state(&conn, &mut tasks, &mut chores).unwrap();
    }

    let eligibility = |id: &str| {
        tasks
            .iter()
            .chain(chores.iter())
            .find(|task| task.id == id)
            .unwrap()
            .review_guide_eligible
    };
    // Task kind alone cannot establish that a PR changes only documentation.
    assert_eq!(eligibility("task_design"), Some(true));
    assert_eq!(eligibility("task_investigation"), Some(true));
    // Implementation work is eligible even when it has a PR.
    assert_eq!(eligibility("task_impl"), Some(true));
    assert_eq!(eligibility("chore_impl"), Some(true));
    // Revision cards are not series roots; the root card owns the action.
    assert_eq!(eligibility("task_revision"), Some(false));

    let skip_reason = |id: &str| {
        tasks
            .iter()
            .chain(chores.iter())
            .find(|task| task.id == id)
            .unwrap()
            .review_guide_skip_reason
            .as_deref()
    };
    assert_eq!(skip_reason("task_design"), None);
    assert_eq!(skip_reason("task_investigation"), None);
    assert_eq!(skip_reason("task_impl"), None);
    assert_eq!(skip_reason("chore_impl"), None);
    assert_eq!(
        skip_reason("task_revision"),
        None,
        "a revision folds under its root and is not skipped on its own"
    );
}

#[test]
fn doc_only_skip_reason_requires_bound_pr_and_clears_when_a_readable_guide_exists() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let root = create_active_chore(&db, &product_id, "design with manual guide");
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET kind = 'design' WHERE id = ?1", [&root])
        .unwrap();

    // Without a bound PR, no skip reason is shown.
    let WorkItem::Task(without_pr) = db.get_work_item(&root).unwrap() else {
        panic!("design row must be a Task");
    };
    assert_eq!(without_pr.review_guide_eligible, Some(true));
    assert_eq!(without_pr.review_guide_skip_reason, None);

    // Once a PR is bound and no guide exists, the deliberate skip reason is attached.
    let pr_url = "https://github.com/acme/widget/pull/77";
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = ?2, status = 'in_review' WHERE id = ?1",
            params![root, pr_url],
        )
        .unwrap();
    let mut packet = review_guide_source_packet("base", "head");
    packet.canonical_pr_url = pr_url.to_owned();
    packet.files = vec![
        boss_pr_review_sources::SourceFile::builder()
            .path("docs/design.md")
            .change_kind(boss_pr_review_sources::ChangeKind::Modified)
            .additions(1)
            .deletions(0)
            .build(),
    ];
    let PrSourceCapturePersistOutcome::Stored(capture) = db
        .persist_pr_review_guide_source_capture(&root, 1, PrSourceCaptureTrigger::Creation, &packet)
        .unwrap()
    else {
        panic!("capture expected")
    };
    let WorkItem::Task(with_pr) = db.get_work_item(&root).unwrap() else {
        panic!("design row must be a Task");
    };
    assert_eq!(
        with_pr.review_guide_skip_reason.as_deref(),
        Some("No guide: doc-only PR")
    );

    // If a historical or manually generated guide version exists for that PR,
    // the card offers the readable guide rather than saying there is none.
    let (series_id, comparison_id) = (capture.series_id, capture.comparison_id);
    let attempt = db
        .create_pr_review_guide_attempt(&series_id, &comparison_id, "review-guide-v1")
        .unwrap();
    db.publish_pr_review_guide_version(&attempt.id, "# Manual guide", "# Manual guide")
        .unwrap();
    let WorkItem::Task(with_guide) = db.get_work_item(&root).unwrap() else {
        panic!("design row must be a Task");
    };
    assert!(with_guide.review_guide_readable_version_id.is_some());
    assert_eq!(with_guide.review_guide_skip_reason, None);
}

#[test]
fn single_item_reads_project_review_guide_eligibility() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let project = db
        .create_project(CreateProjectInput {
            product_id: product_id.clone(),
            name: "Design-owned project".to_owned(),
            description: None,
            goal: None,
            autostart: true,
            no_design_task: false,
            design_reasoning_effort_xhigh: false,
        })
        .unwrap();
    let design = db
        .list_tasks(&product_id, Some(&project.id), None, false)
        .unwrap()
        .into_iter()
        .find(|task| task.kind == TaskKind::Design)
        .expect("project should auto-create a design task");
    let WorkItem::Task(design) = db.get_work_item(&design.id).unwrap() else {
        panic!("design task must be a task work item")
    };
    assert_eq!(design.review_guide_eligible, Some(true));
    assert_eq!(
        design.review_guide_skip_reason, None,
        "no file evidence means no doc-only label"
    );

    let chore = create_active_chore(&db, &product_id, "implementation work");
    let WorkItem::Chore(chore) = db.get_work_item(&chore).unwrap() else {
        panic!("chore must be a chore work item")
    };
    assert_eq!(chore.review_guide_eligible, Some(true));
}

#[test]
fn root_task_id_for_review_guide_series_resolves_the_seeded_root() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let root = create_active_chore(&db, &product_id, "review guide state test");
    let (series_id, _comparison_id) = seed_review_guide_series(&db, &root);

    assert_eq!(db.root_task_id_for_review_guide_series(&series_id).unwrap(), Some(root));
}

#[test]
fn root_task_id_for_review_guide_series_is_none_for_an_unknown_series() {
    let (_dir, db) = open_db();
    assert_eq!(db.root_task_id_for_review_guide_series("prgs_missing").unwrap(), None);
}

/// After a version publishes, `attach_review_guide_state` must set
/// `lifecycle == "ready"` plus the readable version id on the PR-bearing
/// root task, while leaving a non-PR task and a revision row untouched
/// (`None`) — a series is always keyed by the chain-root task id, and the
/// affordance is deliberately absent from every other row shape.
#[test]
fn attach_review_guide_state_sets_ready_lifecycle_on_the_root_only() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let root = create_active_chore(&db, &product_id, "review guide state test");
    let (series_id, comparison_id) = seed_review_guide_series(&db, &root);

    let attempt = db
        .create_pr_review_guide_attempt(&series_id, &comparison_id, "review-guide-v1")
        .unwrap();
    assert_eq!(attempt.status, "queued");
    let published = db
        .publish_pr_review_guide_version(&attempt.id, "# Guide\n\n## Problem\n", "raw")
        .unwrap();
    let PublishReviewGuideOutcome::Published(version) = published else {
        panic!("must publish")
    };

    let ts = "2026-05-14T00:00:00Z";
    let mut tasks = vec![
        make_bare_task(&root, "chore", None, Some("https://github.com/acme/widget/pull/9"), ts),
        make_bare_task("task_no_pr", "task", None, None, ts),
        // Carries a `pr_url` too, to prove the guard is the id mismatch (a
        // series is always keyed by the chain-root task id, never a
        // revision's own id) rather than merely the absence of a PR URL,
        // which `task_no_pr` above already covers.
        make_bare_task(
            "task_revision",
            "revision",
            Some(&root),
            Some("https://github.com/acme/widget/pull/9"),
            ts,
        ),
    ];
    let mut chores: Vec<Task> = vec![];

    {
        let conn = db.connect().unwrap();
        attach_review_guide_state(&conn, &mut tasks, &mut chores).unwrap();
    }

    let root_task = tasks.iter().find(|t| t.id == root).unwrap();
    assert_eq!(root_task.review_guide_lifecycle.as_deref(), Some("ready"));
    assert_eq!(
        root_task.review_guide_readable_version_id.as_deref(),
        Some(version.id.as_str())
    );
    assert_eq!(root_task.review_guide_stale_source, Some(false));
    assert_eq!(
        root_task.review_guide_selected_comparison_id.as_deref(),
        Some(comparison_id.as_str())
    );

    // A later capture with a different head SHA advances
    // `selected_comparison_id` while `readable_version_id` stays on the
    // published version — the true branch of `stale_source`.
    db.persist_pr_review_guide_source_capture(
        &root,
        2,
        PrSourceCaptureTrigger::Poller,
        &review_guide_source_packet("base2", "head2"),
    )
    .unwrap();
    {
        let conn = db.connect().unwrap();
        attach_review_guide_state(&conn, &mut tasks, &mut chores).unwrap();
    }
    let root_task = tasks.iter().find(|t| t.id == root).unwrap();
    assert_eq!(root_task.review_guide_stale_source, Some(true));
    assert_eq!(
        root_task.review_guide_readable_version_id.as_deref(),
        Some(version.id.as_str()),
        "a later capture must not clear the already-published readable version"
    );
    assert_ne!(
        root_task.review_guide_selected_comparison_id.as_deref(),
        Some(comparison_id.as_str())
    );

    let non_pr_task = tasks.iter().find(|t| t.id == "task_no_pr").unwrap();
    assert_eq!(
        non_pr_task.review_guide_lifecycle, None,
        "a non-PR row must never carry series state"
    );

    let revision_task = tasks.iter().find(|t| t.id == "task_revision").unwrap();
    assert_eq!(
        revision_task.review_guide_lifecycle, None,
        "a revision row's own id is never a series key"
    );
}

fn publish_ready_guide(db: &WorkDb, series_id: &str, comparison_id: &str, markdown: &str) -> String {
    let attempt = db
        .create_pr_review_guide_attempt(series_id, comparison_id, "review-guide-v1")
        .unwrap();
    let published = db
        .publish_pr_review_guide_version(&attempt.id, markdown, "raw")
        .unwrap();
    let PublishReviewGuideOutcome::Published(version) = published else {
        panic!("must publish")
    };
    version.id
}

/// Replacing the card's PR attaches a new series and preserves the previous
/// one. The card projection must follow the task's current `pr_url`, not
/// whichever series was touched last.
#[test]
fn attach_review_guide_state_follows_current_pr_not_retired_sibling() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let root = create_active_chore(&db, &product_id, "replaced PR");
    let retired_pr = "https://github.com/acme/widget/pull/9";
    let current_pr = "https://github.com/acme/widget/pull/10";

    let (retired_series, retired_comparison) = seed_review_guide_series_for_pr(&db, &root, retired_pr, "base", "head");
    let retired_version = publish_ready_guide(&db, &retired_series, &retired_comparison, "# Retired\n");

    let (current_series, current_comparison) =
        seed_review_guide_series_for_pr(&db, &root, current_pr, "base-b", "head-b");
    let current_version = publish_ready_guide(&db, &current_series, &current_comparison, "# Current\n");

    // A later capture on the retired PR bumps `updated_at` (and
    // `latest_observation_sequence`) after the current series exists —
    // the exact window a last-touched-wins lookup would mis-bind.
    let mut late_packet = review_guide_source_packet("base-late", "head-late");
    late_packet.canonical_pr_url = retired_pr.to_owned();
    db.persist_pr_review_guide_source_capture(&root, 2, PrSourceCaptureTrigger::Poller, &late_packet)
        .unwrap();

    let ts = "2026-05-14T00:00:00Z";
    let mut tasks = vec![make_bare_task(&root, "chore", None, Some(current_pr), ts)];
    let mut chores: Vec<Task> = vec![];
    {
        let conn = db.connect().unwrap();
        attach_review_guide_state(&conn, &mut tasks, &mut chores).unwrap();
    }
    let root_task = &tasks[0];
    assert_eq!(root_task.review_guide_lifecycle.as_deref(), Some("ready"));
    assert_eq!(
        root_task.review_guide_readable_version_id.as_deref(),
        Some(current_version.as_str()),
        "projection must follow the current PR, not the retired series even after a late updated_at bump"
    );
    assert_ne!(
        root_task.review_guide_readable_version_id.as_deref(),
        Some(retired_version.as_str())
    );
    assert_eq!(
        root_task.review_guide_selected_comparison_id.as_deref(),
        Some(current_comparison.as_str())
    );
    assert_eq!(root_task.review_guide_stale_source, Some(false));
}

/// Until the replacement PR has a series of its own, the card must not
/// fall back to the retired PR's guide.
#[test]
fn attach_review_guide_state_is_none_until_current_pr_has_a_series() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let root = create_active_chore(&db, &product_id, "replaced PR no capture yet");
    let current_pr = "https://github.com/acme/widget/pull/10";

    let (retired_series, retired_comparison) = seed_review_guide_series(&db, &root);
    let _retired_version = publish_ready_guide(&db, &retired_series, &retired_comparison, "# Retired\n");

    let ts = "2026-05-14T00:00:00Z";
    let mut tasks = vec![make_bare_task(&root, "chore", None, Some(current_pr), ts)];
    let mut chores: Vec<Task> = vec![];
    {
        let conn = db.connect().unwrap();
        attach_review_guide_state(&conn, &mut tasks, &mut chores).unwrap();
    }
    let root_task = &tasks[0];
    assert_eq!(
        root_task.review_guide_lifecycle, None,
        "a replacement PR with no series must not inherit the retired PR's guide"
    );
    assert_eq!(root_task.review_guide_readable_version_id, None);
    assert_eq!(root_task.review_guide_selected_comparison_id, None);
    assert_eq!(root_task.review_guide_stale_source, None);
}

/// A failed attempt's stored error must appear on the card projection and
/// the series summary so `boss task show --json` / the app retry state can
/// render the engine's reason instead of a generic "failed".
#[test]
fn attach_review_guide_state_projects_failed_attempt_error() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let root = create_active_chore(&db, &product_id, "review guide failure reason");
    let (series_id, comparison_id) = seed_review_guide_series(&db, &root);
    let attempt = db
        .create_pr_review_guide_attempt(&series_id, &comparison_id, "review-guide-v1")
        .unwrap();
    db.fail_pr_review_guide_attempt(&attempt.id, "Codex hook-trust gate refused the session")
        .unwrap();

    let ts = "2026-05-14T00:00:00Z";
    let mut tasks = vec![make_bare_task(
        &root,
        "chore",
        None,
        Some("https://github.com/acme/widget/pull/9"),
        ts,
    )];
    let mut chores: Vec<Task> = vec![];
    {
        let conn = db.connect().unwrap();
        attach_review_guide_state(&conn, &mut tasks, &mut chores).unwrap();
    }
    let root_task = &tasks[0];
    assert_eq!(root_task.review_guide_lifecycle.as_deref(), Some("failed"));
    assert_eq!(
        root_task.review_guide_error.as_deref(),
        Some("Codex hook-trust gate refused the session"),
    );

    let summary = db.get_pr_review_guide_summary_for_root(&root).unwrap().unwrap();
    assert_eq!(summary.lifecycle, "failed");
    assert_eq!(
        summary.error.as_deref(),
        Some("Codex hook-trust gate refused the session"),
    );
    let wire = crate::to_wire_review_guide_summary(summary);
    assert_eq!(wire.error.as_deref(), Some("Codex hook-trust gate refused the session"),);
}

/// A later cancelled attempt must replace an older failed attempt's reason
/// on both the card projection and the series summary. Cancellation also
/// flips `guide_lifecycle` to `failed`.
#[test]
fn attach_review_guide_state_projects_latest_cancelled_attempt_error() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let root = create_active_chore(&db, &product_id, "review guide cancelled reason");
    let (series_id, comparison_id) = seed_review_guide_series(&db, &root);
    let first = db
        .create_pr_review_guide_attempt(&series_id, &comparison_id, "review-guide-v1")
        .unwrap();
    db.fail_pr_review_guide_attempt(&first.id, "attempt A failed").unwrap();
    let second = db
        .create_pr_review_guide_attempt(&series_id, &comparison_id, "review-guide-v1")
        .unwrap();
    db.cancel_pr_review_guide_attempt(&second.id, "attempt B cancelled")
        .unwrap();

    let ts = "2026-05-14T00:00:00Z";
    let mut tasks = vec![make_bare_task(
        &root,
        "chore",
        None,
        Some("https://github.com/acme/widget/pull/9"),
        ts,
    )];
    let mut chores: Vec<Task> = vec![];
    {
        let conn = db.connect().unwrap();
        attach_review_guide_state(&conn, &mut tasks, &mut chores).unwrap();
    }
    let root_task = &tasks[0];
    assert_eq!(root_task.review_guide_lifecycle.as_deref(), Some("failed"));
    assert_eq!(root_task.review_guide_error.as_deref(), Some("attempt B cancelled"),);

    let summary = db.get_pr_review_guide_summary_for_root(&root).unwrap().unwrap();
    assert_eq!(summary.lifecycle, "failed");
    assert_eq!(summary.error.as_deref(), Some("attempt B cancelled"));
}

/// The board-sized lookup must be answered from the series root index and
/// never read `tasks`, so its cost follows the board and not the product's
/// task history.
#[test]
fn review_guide_card_states_plan_never_touches_tasks() {
    let (_dir, db) = open_db();
    let conn = db.connect().unwrap();
    let plan: String = conn
        .prepare(&format!("EXPLAIN QUERY PLAN {}", review_guide_card_states_sql()))
        .unwrap()
        .query_map(["[\"root\"]"], |row| row.get::<_, String>(3))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
        .join("\n");
    assert!(!plan.contains("tasks"), "{plan}");
    assert!(plan.contains("pr_review_guide_source_series_observation_idx"), "{plan}");
}
