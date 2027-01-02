//! The Navigator projection through the real work tree: every step compares the
//! incrementally maintained tree with a complete assembly (`check`), so each
//! assertion below holds for both paths, and nothing is mocked beneath them.
use super::board_projection_tests::check;
use super::*;
use crate::board_projection::{CachedProjection, Refresh};
use boss_protocol::{
    CreateAttentionItemInput, NavigatorAction, NavigatorActivityKind, NavigatorCommandKind, NavigatorHumanAction,
    NavigatorProjection, NavigatorReason, NavigatorRoot, NavigatorSection, NavigatorWait, ReviewSection,
};

const PR: &str = "https://github.com/spinyfin/mono/pull/7";
const OTHER_PR: &str = "https://github.com/spinyfin/mono/pull/8";
const HEAD: &str = "head-1";
const NOW: i64 = 100;

type Model = Option<CachedProjection>;

#[path = "navigator_human_tasks.rs"]
mod human_tasks;
#[path = "navigator_owner_questions.rs"]
mod owner_questions;

fn projection(model: &Model, id: &str) -> NavigatorProjection {
    let tree = model.as_ref().expect("a retained projection").tree();
    tree.tasks
        .iter()
        .chain(&tree.chores)
        .find(|task| task.id == id)
        .unwrap_or_else(|| panic!("{id} is not on the board"))
        .navigator
        .as_deref()
        .cloned()
        .unwrap_or_else(|| panic!("{id} has no navigator projection"))
}

fn row(model: &Model, id: &str) -> NavigatorRoot {
    projection(model, id)
        .root
        .unwrap_or_else(|| panic!("{id} is folded into another row"))
}

fn card<'a>(model: &'a Model, id: &str) -> &'a boss_protocol::Task {
    let tree = model.as_ref().expect("a retained projection").tree();
    tree.tasks
        .iter()
        .chain(&tree.chores)
        .find(|task| task.id == id)
        .unwrap_or_else(|| panic!("{id} is not on the board"))
}

fn has_projection(model: &Model, id: &str) -> bool {
    let tree = model.as_ref().unwrap().tree();
    tree.tasks
        .iter()
        .chain(&tree.chores)
        .find(|task| task.id == id)
        .is_some_and(|task| task.navigator.is_some())
}

fn waiting(model: &Model, id: &str) -> NavigatorWait {
    match row(model, id).reason {
        NavigatorReason::Waiting { wait } => wait,
        other => panic!("{id} is not waiting: {other:?}"),
    }
}

fn actions(model: &Model, id: &str) -> Vec<(NavigatorHumanAction, String)> {
    row(model, id)
        .actions
        .into_iter()
        .filter_map(|action| match action {
            NavigatorAction::Attention { kind, task_id, .. } => Some((kind, task_id)),
            NavigatorAction::OpenInput { .. } | NavigatorAction::Unknown => None,
        })
        .collect()
}

fn step(db: &WorkDb, product: &str, model: &mut Model) -> Refresh {
    check(db, product, model, NOW)
}

fn exec(db: &WorkDb, id: &str, kind: ExecutionKind, status: &str, run: Option<&str>) -> String {
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(id)
                .kind(kind)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    if run.is_some() {
        db.start_execution_run(&execution.id, "synthetic", "repo", "lease", "ws", "/tmp/ws")
            .unwrap();
    }
    set_exec(db, &execution.id, status);
    if let Some(run) = run {
        set_run(db, &execution.id, run);
    }
    execution.id
}

fn set_exec(db: &WorkDb, id: &str, status: &str) {
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = ?2 WHERE id = ?1",
            params![id, status],
        )
        .unwrap();
}

fn set_run(db: &WorkDb, execution: &str, status: &str) {
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_runs SET status = ?2 WHERE execution_id = ?1",
            params![execution, status],
        )
        .unwrap();
}

fn update(db: &WorkDb, statement: &str, id: &str) {
    db.connect().unwrap().execute(statement, [id]).unwrap();
}

/// An open PR whose current head was observed green and reviewed clean.
fn reviewed_clean_pr(db: &WorkDb, root: &str) {
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_head_sha = ?2, ci_required_state = 'success', pr_mergeable_state = 'mergeable'
             WHERE id = ?1",
            params![root, HEAD],
        )
        .unwrap();
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(root)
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
        root,
        &crate::ReviewVerdictInput {
            head_sha: Some(HEAD.to_owned()),
            findings_count: 0,
            revision_warranted: false,
            gate_outcome: "completed_clean",
        },
    )
    .unwrap();
}

fn ask_with_id(db: &WorkDb, task: &str, execution: &str, id: &str) {
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO operator_questions(id, work_item_id, execution_id, proposal_id, question_json, status, created_at)
             VALUES (?1, ?2, ?3, 'prop', ?4, 'open', '50')",
            params![
                id,
                task,
                execution,
                r#"{"text":"Which channel?","answer_type":{"kind":"yes_no"},"explanation":"why"}"#
            ],
        )
        .unwrap();
}

fn ask(db: &WorkDb, task: &str, execution: &str) {
    ask_with_id(db, task, execution, "oq-navigator");
}

#[test]
fn finished_revision_question_places_family_in_needs_attention() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("navigator-revision-question")).unwrap();
    let product = make_revision_product(&db, "navigator-revision-question");
    let root = make_in_review_chore(&db, &product, PR);
    reviewed_clean_pr(&db, &root);
    let revision = insert_revision_row(&db, &product, &root);
    let repair = exec(
        &db,
        &revision,
        ExecutionKind::RevisionImplementation,
        "completed",
        Some("completed"),
    );
    update(
        &db,
        "UPDATE tasks SET status = 'blocked', blocked_reason = 'awaiting_operator_answer' WHERE id = ?1",
        &revision,
    );
    ask(&db, &revision, &repair);
    let mut model = None;
    step(&db, &product, &mut model);

    assert_eq!(
        card(&model, &revision).review_section,
        Some(ReviewSection::NeedsAttention)
    );
    assert_eq!(row(&model, &root).section, NavigatorSection::NeedsAttention);
    assert_eq!(
        actions(&model, &root),
        [(NavigatorHumanAction::Question, revision.clone())]
    );

    // Answering hands the family back to the root's own review placement.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE operator_questions SET status = 'answered' WHERE id = 'oq-navigator'",
            [],
        )
        .unwrap();
    update(
        &db,
        "UPDATE tasks SET status = 'in_review', blocked_reason = NULL WHERE id = ?1",
        &revision,
    );
    step(&db, &product, &mut model);
    assert_eq!(row(&model, &root).section, NavigatorSection::Ready);

    // The same rule reaches a descendant revision, not only a direct child.
    let nested = insert_revision_row(&db, &product, &revision);
    let nested_repair = exec(
        &db,
        &nested,
        ExecutionKind::RevisionImplementation,
        "completed",
        Some("completed"),
    );
    update(
        &db,
        "UPDATE tasks SET status = 'blocked', blocked_reason = 'awaiting_operator_answer' WHERE id = ?1",
        &nested,
    );
    ask_with_id(&db, &nested, &nested_repair, "oq-navigator-nested");
    step(&db, &product, &mut model);
    assert_eq!(row(&model, &root).section, NavigatorSection::NeedsAttention);
    assert_eq!(
        actions(&model, &root),
        [(NavigatorHumanAction::Question, nested.clone())]
    );

    db.connect()
        .unwrap()
        .execute(
            "UPDATE operator_questions SET status = 'answered' WHERE id = 'oq-navigator-nested'",
            [],
        )
        .unwrap();
    update(
        &db,
        "UPDATE tasks SET status = 'in_review', blocked_reason = NULL WHERE id = ?1",
        &nested,
    );
    step(&db, &product, &mut model);
    assert_eq!(row(&model, &root).section, NavigatorSection::Ready);

    // The rollback preserves writer-first placement until the writer finishes.
    db.set_owner_question_placement(false).unwrap();
    let queued = insert_revision_row(&db, &product, &root);
    let queued_writer = exec(&db, &queued, ExecutionKind::RevisionImplementation, "queued", None);
    ask_with_id(&db, &queued, &queued_writer, "oq-navigator-queued");
    step(&db, &product, &mut model);
    assert_eq!(card(&model, &root).review_section, Some(ReviewSection::InRevision));
    assert_eq!(card(&model, &queued).review_section, None);
    assert_ne!(row(&model, &root).section, NavigatorSection::NeedsAttention);
    assert!(actions(&model, &root).is_empty());

    set_exec(&db, &queued_writer, "completed");
    step(&db, &product, &mut model);
    assert_eq!(
        card(&model, &queued).review_section,
        Some(ReviewSection::NeedsAttention)
    );
    assert_eq!(row(&model, &root).section, NavigatorSection::NeedsAttention);
    assert_eq!(
        actions(&model, &root),
        [(NavigatorHumanAction::Question, queued.clone())]
    );
}

#[test]
fn rollback_keeps_root_question_behind_queued_revision_writer() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("navigator-root-question-writer")).unwrap();
    db.set_owner_question_placement(false).unwrap();
    let product = make_revision_product(&db, "navigator-root-question-writer");
    let root = make_in_review_chore(&db, &product, PR);
    reviewed_clean_pr(&db, &root);
    let root_exec = exec(&db, &root, ExecutionKind::ChoreImplementation, "completed", None);
    ask(&db, &root, &root_exec);
    let revision = insert_revision_row(&db, &product, &root);
    let writer = exec(&db, &revision, ExecutionKind::RevisionImplementation, "queued", None);
    let mut model = None;
    step(&db, &product, &mut model);
    assert_eq!(card(&model, &root).review_section, Some(ReviewSection::InRevision));
    assert_eq!(card(&model, &revision).review_section, None);
    assert_ne!(row(&model, &root).section, NavigatorSection::NeedsAttention);
    assert!(actions(&model, &root).is_empty());

    set_exec(&db, &writer, "completed");
    update(&db, "UPDATE tasks SET status = 'in_review' WHERE id = ?1", &revision);
    step(&db, &product, &mut model);
    assert_eq!(card(&model, &root).review_section, Some(ReviewSection::NeedsAttention));
    assert_eq!(row(&model, &root).section, NavigatorSection::NeedsAttention);
    assert_eq!(actions(&model, &root), [(NavigatorHumanAction::Question, root.clone())]);
}

#[test]
fn queued_revision_writer_suppresses_attention_group_question_until_finished() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("navigator-revision-group-question")).unwrap();
    let product = make_revision_product(&db, "navigator-revision-group-question");
    let root = make_in_review_chore(&db, &product, PR);
    reviewed_clean_pr(&db, &root);
    let revision = insert_revision_row(&db, &product, &root);
    let writer = exec(&db, &revision, ExecutionKind::RevisionImplementation, "queued", None);
    // The worker-question fallback and gatekeeper-preserved questions can
    // surface through an open attention group rather than the card's
    // `operator_question` projection. The writer rule must cover that surface
    // too, or a queued writer would still yield to Needs Attention.
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO attention_groups
             (id, product_id, kind, association_task_id, source_kind, source_task_id,
              grouping_key, generation, state, created_at)
             VALUES ('ag-revision-question', ?1, 'question', ?2, 'task_transcript', ?2,
                     'worker_question|test|ag-revision-question', 0, 'open', '50')",
            params![product, revision],
        )
        .unwrap();
    let mut model = None;
    step(&db, &product, &mut model);
    assert_ne!(row(&model, &root).section, NavigatorSection::NeedsAttention);
    assert!(actions(&model, &root).is_empty());

    set_exec(&db, &writer, "completed");
    step(&db, &product, &mut model);
    assert_eq!(row(&model, &root).section, NavigatorSection::NeedsAttention);
    assert_eq!(
        actions(&model, &root),
        [(NavigatorHumanAction::Question, revision.clone())]
    );
}

#[test]
fn waiting_human_revision_writer_keeps_owner_question_in_needs_attention() {
    // A blocked revision whose writer is waiting_human is already the owner's
    // turn. That status must not be treated as a pending writer that hides
    // the question from Navigator or Kanban.
    let db = crate::test_support::open_with_cached_schema(temp_db_path("navigator-waiting-human-question")).unwrap();
    let product = make_revision_product(&db, "navigator-waiting-human-question");
    let root = make_in_review_chore(&db, &product, PR);
    reviewed_clean_pr(&db, &root);
    let revision = insert_revision_row(&db, &product, &root);
    let writer = exec(
        &db,
        &revision,
        ExecutionKind::RevisionImplementation,
        "waiting_human",
        Some("active"),
    );
    update(
        &db,
        "UPDATE tasks SET status = 'blocked', blocked_reason = 'awaiting_operator_answer' WHERE id = ?1",
        &revision,
    );
    ask(&db, &revision, &writer);
    let mut model = None;
    step(&db, &product, &mut model);
    assert_eq!(
        card(&model, &revision).review_section,
        Some(ReviewSection::NeedsAttention)
    );
    assert_eq!(row(&model, &root).section, NavigatorSection::NeedsAttention);
    assert_eq!(
        actions(&model, &root),
        [(NavigatorHumanAction::Question, revision.clone())]
    );
}

#[test]
fn open_question_placement_tracks_answers_across_prior_lanes() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("question-placement")).unwrap();
    let product = make_revision_product(&db, "question-placement");
    let root = make_in_review_chore(&db, &product, PR);
    reviewed_clean_pr(&db, &root);
    let execution = exec(&db, &root, ExecutionKind::ChoreImplementation, "completed", None);
    let mut model = None;
    for status in ["todo", "active", "blocked", "in_review"] {
        db.connect()
            .unwrap()
            .execute("DELETE FROM operator_questions WHERE id = 'oq-navigator'", [])
            .unwrap();
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET status = ?1 WHERE id = ?2", params![status, root])
            .unwrap();
        // Ask after placing the item: a manual status edit withdraws an
        // existing question, which is a separate lifecycle from placement.
        ask(&db, &root, &execution);
        step(&db, &product, &mut model);
        assert_eq!(
            card(&model, &root).review_section,
            Some(boss_protocol::ReviewSection::NeedsAttention),
            "{status}"
        );
        assert_eq!(row(&model, &root).section, NavigatorSection::NeedsAttention, "{status}");
        assert_eq!(actions(&model, &root), [(NavigatorHumanAction::Question, root.clone())]);
    }
    db.connect()
        .unwrap()
        .execute(
            "UPDATE operator_questions SET status = 'answered' WHERE id = 'oq-navigator'",
            [],
        )
        .unwrap();
    step(&db, &product, &mut model);
    assert_eq!(
        card(&model, &root).review_section,
        Some(boss_protocol::ReviewSection::Ready)
    );
    assert_eq!(row(&model, &root).section, NavigatorSection::Ready);
}

#[test]
fn requested_changes_need_attention_even_with_green_ci_and_a_mergeable_pr() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("navigator-requested-changes")).unwrap();
    let product = make_revision_product(&db, "navigator-requested-changes");
    let root = make_in_review_chore(&db, &product, PR);
    reviewed_clean_pr(&db, &root);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET review_required_state = 'changes_requested' WHERE id = ?1",
            [&root],
        )
        .unwrap();
    let mut model = None;
    step(&db, &product, &mut model);
    assert_eq!(
        db.get_task_runtime(&root).unwrap().dispatch_wait_reason.as_deref(),
        Some("human_review")
    );
    assert_eq!(row(&model, &root).section, NavigatorSection::NeedsAttention);
    assert!(
        actions(&model, &root)
            .iter()
            .any(|(kind, _)| *kind == NavigatorHumanAction::Intervention)
    );
}

#[test]
fn a_family_moves_through_review_revision_question_and_merge_without_changing_rows() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("navigator-family")).unwrap();
    let product = make_revision_product(&db, "navigator-family");
    let root = make_in_review_chore(&db, &product, PR);
    let mut model = None;
    assert_eq!(step(&db, &product, &mut model), Refresh::Snapshot("cold"));

    // An open PR whose CI and review facts are unknown is nobody's turn.
    assert_eq!(row(&model, &root).section, NavigatorSection::Backlog);
    assert!(actions(&model, &root).is_empty());

    // Green, mergeable and clean on the current head: a person may review.
    reviewed_clean_pr(&db, &root);
    assert!(matches!(step(&db, &product, &mut model), Refresh::Incremental(_)));
    let ready = row(&model, &root);
    assert_eq!(ready.section, NavigatorSection::Ready);
    assert_eq!(
        ready.reason,
        NavigatorReason::Human {
            action: NavigatorHumanAction::Review
        }
    );
    assert_eq!(ready.reason_label, "Review");
    assert_eq!(ready.default_detail, boss_protocol::NavigatorDetail::Review);
    assert_eq!(actions(&model, &root), [(NavigatorHumanAction::Review, root.clone())]);
    assert!(ready.sort_key.starts_with("0|"), "{}", ready.sort_key);
    let review_sort_key = ready.sort_key.clone();
    assert!(
        ready
            .commands
            .iter()
            .any(|command| command.kind == NavigatorCommandKind::OpenPr)
    );

    // Approval turns the same decision into a merge; Ready sorts by root
    // creation time then id, so the sort key stays unchanged.
    update(
        &db,
        "UPDATE tasks SET review_required_state = 'approved' WHERE id = ?1",
        &root,
    );
    step(&db, &product, &mut model);
    assert_eq!(actions(&model, &root), [(NavigatorHumanAction::Merge, root.clone())]);
    assert_eq!(row(&model, &root).section, NavigatorSection::Ready);
    assert_eq!(row(&model, &root).sort_key, review_sort_key);

    // A queued revision withdraws the decision; the family keeps one row.
    let revision = insert_revision_row(&db, &product, &root);
    step(&db, &product, &mut model);
    assert_eq!(row(&model, &root).section, NavigatorSection::Backlog);
    assert!(actions(&model, &root).is_empty());
    let folded = projection(&model, &revision);
    assert_eq!(folded.root_task_id, root);
    assert!(folded.root.is_none());
    let summary = row(&model, &root).revisions;
    assert_eq!((summary.total, summary.open), (1, 1));
    assert_eq!(summary.current_task_id.as_deref(), Some(revision.as_str()));

    // A running CI-fix revision makes the original row Working. The runtime
    // change alone (no task status change after the first step) refreshes it.
    update(
        &db,
        "UPDATE tasks SET status = 'active', created_via = 'ci-fix:cir_1' WHERE id = ?1",
        &revision,
    );
    let repair = exec(
        &db,
        &revision,
        ExecutionKind::RevisionImplementation,
        "running",
        Some("active"),
    );
    step(&db, &product, &mut model);
    let working = row(&model, &root);
    assert_eq!(working.section, NavigatorSection::Working);
    assert_eq!(
        working.reason,
        NavigatorReason::Active {
            activity: NavigatorActivityKind::FixingCi
        }
    );
    assert_eq!(working.activities.len(), 1);
    assert_eq!(working.activities[0].execution_id, repair);
    assert_eq!(working.activities[0].task_id, revision);
    assert!(working.sort_key.starts_with("1|"));
    set_run(&db, &repair, "completed");
    step(&db, &product, &mut model);
    assert_eq!(
        row(&model, &root).section,
        NavigatorSection::Working,
        "a completed dispatch run under a live execution is still working"
    );

    // An open owner decision takes placement even while its execution is live.
    ask(&db, &revision, &repair);
    step(&db, &product, &mut model);
    assert_eq!(row(&model, &root).section, NavigatorSection::NeedsAttention);
    assert_eq!(row(&model, &root).activities, working.activities);
    assert_eq!(
        actions(&model, &root),
        [(NavigatorHumanAction::Question, revision.clone())]
    );

    // Once the agent itself waits on a person, nothing is progressing.
    set_exec(&db, &repair, "waiting_human");
    step(&db, &product, &mut model);
    let waiting_on_person = row(&model, &root);
    assert_eq!(waiting_on_person.section, NavigatorSection::NeedsAttention);
    assert_eq!(
        waiting_on_person.default_detail,
        boss_protocol::NavigatorDetail::Attention
    );
    assert_eq!(waiting_on_person.actions.len(), 2);
    assert!(matches!(
        waiting_on_person.actions[1],
        NavigatorAction::OpenInput { .. }
    ));

    // Answering clears the question; the terminal wait remains.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE operator_questions SET status = 'answered' WHERE id = 'oq-navigator'",
            [],
        )
        .unwrap();
    step(&db, &product, &mut model);
    let input_only = row(&model, &root);
    assert_eq!(input_only.section, NavigatorSection::NeedsAttention);
    assert_eq!(
        input_only.reason,
        NavigatorReason::Human {
            action: NavigatorHumanAction::Input
        }
    );
    assert_eq!(input_only.default_detail, boss_protocol::NavigatorDetail::Activity);

    // The revision completes: the original PR is ready to merge again.
    set_exec(&db, &repair, "completed");
    update(&db, "UPDATE tasks SET status = 'done' WHERE id = ?1", &revision);
    step(&db, &product, &mut model);
    assert_eq!(row(&model, &root).section, NavigatorSection::Ready);
    assert_eq!(row(&model, &root).revisions.open, 0);
    assert_eq!(row(&model, &root).revisions.total, 1);

    // The real merge-observation path lands the row, and a stale running child
    // cannot take it back.
    assert!(db.mark_chore_pr_merged(&root, PR).unwrap().is_some());
    step(&db, &product, &mut model);
    let stale = insert_revision_row(&db, &product, &root);
    update(&db, "UPDATE tasks SET status = 'active' WHERE id = ?1", &stale);
    exec(
        &db,
        &stale,
        ExecutionKind::RevisionImplementation,
        "running",
        Some("active"),
    );
    step(&db, &product, &mut model);
    let landed = row(&model, &root);
    assert_eq!(landed.section, NavigatorSection::Landed);
    assert_eq!(landed.reason_label, "Merged");
    assert_eq!(landed.merge_evidence.as_ref().unwrap().pr_url, PR);
    assert!(landed.sort_key.starts_with("4|"));

    // Rebinding to another PR cannot inherit the old merge.
    update(&db, "UPDATE tasks SET status = 'done' WHERE id = ?1", &stale);
    update(
        &db,
        &format!("UPDATE tasks SET pr_url = '{OTHER_PR}' WHERE id = ?1"),
        &root,
    );
    step(&db, &product, &mut model);
    assert_eq!(row(&model, &root).section, NavigatorSection::Backlog);
    assert_eq!(waiting(&model, &root), NavigatorWait::MergeUnverified);
    assert!(row(&model, &root).merge_evidence.is_none());
    update(&db, &format!("UPDATE tasks SET pr_url = '{PR}' WHERE id = ?1"), &root);
    step(&db, &product, &mut model);
    assert_eq!(row(&model, &root).section, NavigatorSection::Landed);
}

#[test]
fn relationship_changes_reproject_every_family_they_touch() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("navigator-relationships")).unwrap();
    let product = make_revision_product(&db, "navigator-relationships");
    let first = make_in_review_chore(&db, &product, PR);
    let second = create_test_chore_manual(&db, product.clone(), "second family").id;
    update(
        &db,
        &format!("UPDATE tasks SET status = 'in_review', pr_url = '{OTHER_PR}' WHERE id = ?1"),
        &second,
    );
    let revision = insert_revision_row(&db, &product, &first);
    let nested = insert_revision_row(&db, &product, &revision);
    let mut model = None;
    step(&db, &product, &mut model);
    // A nested revision belongs to the same row as the revision above it.
    assert_eq!(projection(&model, &nested).root_task_id, first);
    assert_eq!(row(&model, &first).revisions.total, 2);
    assert_eq!(row(&model, &second).revisions.total, 0);

    // Reparenting moves the revision, and the nested one with it.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET parent_task_id = ?2 WHERE id = ?1",
            params![revision, second],
        )
        .unwrap();
    assert!(matches!(step(&db, &product, &mut model), Refresh::Incremental(_)));
    assert_eq!(projection(&model, &nested).root_task_id, second);
    assert_eq!(row(&model, &first).revisions.total, 0);
    assert_eq!(row(&model, &second).revisions.total, 2);

    // Hard deletion removes it from the family it left.
    db.connect()
        .unwrap()
        .execute("DELETE FROM tasks WHERE id = ?1", [&nested])
        .unwrap();
    step(&db, &product, &mut model);
    assert_eq!(row(&model, &second).revisions.total, 1);

    // Archiving the root removes it from the Work population; its live
    // revisions do not become independent rows. Restoring it folds them again.
    update(&db, "UPDATE tasks SET status = 'archived' WHERE id = ?1", &second);
    step(&db, &product, &mut model);
    assert!(
        !model
            .as_ref()
            .unwrap()
            .tree()
            .chores
            .iter()
            .any(|task| task.id == second)
    );
    assert!(
        !has_projection(&model, &revision),
        "revisions of an archived root are not independent rows"
    );
    update(&db, "UPDATE tasks SET status = 'in_review' WHERE id = ?1", &second);
    step(&db, &product, &mut model);
    assert_eq!(projection(&model, &revision).root_task_id, second);
    assert!(projection(&model, &revision).root.is_none());
}

#[test]
fn holds_and_deferred_conflicts_are_backlog_waits_with_engine_labels() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("navigator-waits")).unwrap();
    let product = make_revision_product(&db, "navigator-waits");
    let held = create_test_chore_manual(&db, product.clone(), "held").id;
    let conflicted = make_in_review_chore(&db, &product, PR);
    update(
        &db,
        "UPDATE tasks SET review_required_state = 'approved', ci_required_state = 'success', pr_mergeable_state = 'conflicting' WHERE id = ?1",
        &conflicted,
    );
    let mut model = None;
    step(&db, &product, &mut model);

    // A ready execution the scheduler holds outside the dispatch focus set.
    let execution = exec(&db, &held, ExecutionKind::ChoreImplementation, "ready", None);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET dispatch_wait_reason = 'focus_mode' WHERE id = ?1",
            [&execution],
        )
        .unwrap();
    step(&db, &product, &mut model);
    assert_eq!(waiting(&model, &held), NavigatorWait::FocusHeld);

    // A conflict whose resolution is deferred, with a revision held by focus too.
    db.record_conflict_deferral(
        ConflictResolutionInsertInput::builder()
            .product_id(&product)
            .work_item_id(&conflicted)
            .pr_url(PR)
            .pr_number(7)
            .head_branch("feature")
            .base_branch("main")
            .base_sha_at_trigger("base-1")
            .head_sha_before("h1")
            .build(),
    )
    .unwrap();
    step(&db, &product, &mut model);
    assert_eq!(
        waiting(&model, &conflicted),
        NavigatorWait::DeferredConflict { blocker: None }
    );
    let sibling = insert_revision_row(&db, &product, &conflicted);
    let held_revision = exec(&db, &sibling, ExecutionKind::RevisionImplementation, "ready", None);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET dispatch_wait_reason = 'focus_mode' WHERE id = ?1",
            [&held_revision],
        )
        .unwrap();
    step(&db, &product, &mut model);
    assert_eq!(row(&model, &conflicted).section, NavigatorSection::Backlog);
    assert!(
        row(&model, &conflicted)
            .actions
            .iter()
            .all(|action| !matches!(action, NavigatorAction::Attention { .. })),
        "a conflict is not a request to a person"
    );
    db.end_conflict_deferral(&conflicted, ConflictDeferralEnd::ConflictCleared)
        .unwrap();
    step(&db, &product, &mut model);
}

#[test]
fn engine_order_is_priority_then_start_time_and_automation_work_is_excluded() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("navigator-order")).unwrap();
    let product = make_revision_product(&db, "navigator-order");
    let mut ids = Vec::new();
    for (name, priority, started) in [
        ("late", "medium", "30"),
        ("early", "medium", "10"),
        ("urgent", "high", "50"),
    ] {
        let id = create_test_chore(&db, product.clone(), name).id;
        update(
            &db,
            &format!("UPDATE tasks SET priority = '{priority}', status = 'active' WHERE id = ?1"),
            &id,
        );
        let execution = exec(&db, &id, ExecutionKind::ChoreImplementation, "running", Some("active"));
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET started_at = ?2, created_at = ?2 WHERE id = ?1",
                params![execution, started],
            )
            .unwrap();
        ids.push(id);
    }
    let owned = create_test_chore_manual(&db, product.clone(), "automation").id;
    // The automation row itself is irrelevant to the projection.
    db.connect()
        .unwrap()
        .execute_batch(&format!(
            "PRAGMA foreign_keys = OFF; UPDATE tasks SET source_automation_id = 'automation-1' WHERE id = '{owned}';"
        ))
        .unwrap();
    let owned_revision = insert_revision_row(&db, &product, &owned);
    let mut model = None;
    step(&db, &product, &mut model);
    let mut by_key: Vec<_> = ids.iter().map(|id| (row(&model, id).sort_key, id.clone())).collect();
    by_key.sort();
    assert_eq!(
        by_key.into_iter().map(|(_, id)| id).collect::<Vec<_>>(),
        [ids[2].clone(), ids[1].clone(), ids[0].clone()],
        "priority first, then the earlier start"
    );
    assert!(!has_projection(&model, &owned));
    assert!(!has_projection(&model, &owned_revision));
}

#[test]
fn typed_question_attentions_reach_the_owning_family_until_actioned_or_dismissed() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("navigator-attentions")).unwrap();
    let product = make_revision_product(&db, "navigator-attentions");
    let root = make_in_review_chore(&db, &product, PR);
    let revision = insert_revision_row(&db, &product, &root);
    let mut model = None;
    step(&db, &product, &mut model);
    assert!(actions(&model, &root).is_empty());

    let (attention, group) = db
        .create_attention(
            CreateAttentionInput::builder()
                .kind("question")
                .association_task_id(&revision)
                .group_key("navigator-question")
                .source_kind("design_doc")
                .source_doc_path("docs/question.md")
                .question_type("yes_no")
                .prompt_text("Ship it?")
                .build(),
        )
        .unwrap();
    // Attention groups are in the full-snapshot invalidation class.
    assert_eq!(step(&db, &product, &mut model), Refresh::Snapshot("broad_input"));
    let asked = row(&model, &root);
    assert_eq!(asked.section, NavigatorSection::NeedsAttention);
    assert_eq!(
        asked.reason,
        NavigatorReason::Human {
            action: NavigatorHumanAction::Question
        }
    );
    assert_eq!(asked.default_detail, boss_protocol::NavigatorDetail::Attention);
    assert_eq!(
        actions(&model, &root),
        [(NavigatorHumanAction::Question, revision.clone())]
    );

    // Saving an answer is not actioning the group: it stays the person's turn.
    db.answer_attention(&attention.id, Some("yes".to_owned()), false, false)
        .unwrap();
    assert_eq!(step(&db, &product, &mut model), Refresh::Snapshot("broad_input"));
    assert_eq!(
        actions(&model, &root),
        [(NavigatorHumanAction::Question, revision.clone())]
    );
    assert_eq!(row(&model, &root).section, NavigatorSection::NeedsAttention);

    db.dismiss_attention(&group.id, None).unwrap();
    assert_eq!(step(&db, &product, &mut model), Refresh::Snapshot("broad_input"));
    assert!(actions(&model, &root).is_empty(), "a dismissed group is history");
    assert_eq!(row(&model, &root).section, NavigatorSection::Backlog);
}

#[test]
fn typed_followup_attentions_reach_the_owning_family_until_actioned_or_dismissed() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("navigator-followups")).unwrap();
    let product = make_revision_product(&db, "navigator-followups");
    let root = make_in_review_chore(&db, &product, PR);
    let revision = insert_revision_row(&db, &product, &root);
    let mut model = None;
    step(&db, &product, &mut model);
    assert!(actions(&model, &root).is_empty());

    let (_attention, group) = db
        .create_attention(
            CreateAttentionInput::builder()
                .kind("followup")
                .association_task_id(&revision)
                .group_key("navigator-followup")
                .source_kind("task_transcript")
                .source_task_id(&revision)
                .proposed_name("Add retry")
                .proposed_description("Retry transient failures.")
                .build(),
        )
        .unwrap();
    assert_eq!(step(&db, &product, &mut model), Refresh::Snapshot("broad_input"));
    let asked = row(&model, &root);
    assert_eq!(asked.section, NavigatorSection::NeedsAttention);
    assert_eq!(
        asked.reason,
        NavigatorReason::Human {
            action: NavigatorHumanAction::Question
        }
    );
    assert_eq!(asked.default_detail, boss_protocol::NavigatorDetail::Attention);
    assert_eq!(
        actions(&model, &root),
        [(NavigatorHumanAction::Question, revision.clone())]
    );
    let attention_ids: Vec<_> = asked
        .actions
        .iter()
        .filter_map(|action| match action {
            NavigatorAction::Attention { attention_id, .. } => Some(attention_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(attention_ids, [group.id.as_str()]);

    db.dismiss_attention(&group.id, None).unwrap();
    assert_eq!(step(&db, &product, &mut model), Refresh::Snapshot("broad_input"));
    assert!(actions(&model, &root).is_empty(), "a dismissed follow-up is history");
    assert_eq!(row(&model, &root).section, NavigatorSection::Backlog);
}

fn in_review_named(db: &WorkDb, product_id: &str, name: &str, pr_url: &str) -> String {
    let id = create_test_chore_manual(db, product_id, name).id;
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review', pr_url = ?2 WHERE id = ?1",
            params![id, pr_url],
        )
        .unwrap();
    id
}

fn spawn_live(db: &WorkDb, work_item_id: &str, kind: ExecutionKind) -> String {
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(work_item_id)
                .kind(kind)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    let (execution, run) = db
        .start_execution_run(&execution.id, "synthetic", "repo-1", "lease-1", "ws-1", "/tmp/ws")
        .unwrap();
    db.finish_execution_run(
        FinishExecutionRunInput::builder()
            .execution_id(&execution.id)
            .run_id(&run.id)
            .execution_status(ExecutionStatus::Running)
            .run_status("completed")
            .build(),
    )
    .unwrap();
    execution.id
}

#[test]
fn a_completed_dispatch_run_under_a_live_execution_is_working_then_waiting_then_gone() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("navigator-live-run")).unwrap();
    let product = make_revision_product(&db, "navigator-live-run");
    let root = create_test_chore(&db, product.clone(), "live worker").id;
    let mut model = None;
    step(&db, &product, &mut model);

    let execution = spawn_live(&db, &root, ExecutionKind::ChoreImplementation);
    assert!(matches!(step(&db, &product, &mut model), Refresh::Incremental(_)));
    let working = row(&model, &root);
    assert_eq!(working.section, NavigatorSection::Working);
    assert_eq!(working.activities.len(), 1);
    assert_eq!(working.activities[0].execution_id, execution);

    set_exec(&db, &execution, "waiting_human");
    step(&db, &product, &mut model);
    let waiting_on_person = row(&model, &root);
    assert_eq!(waiting_on_person.section, NavigatorSection::NeedsAttention);
    assert!(
        waiting_on_person
            .actions
            .iter()
            .any(|action| matches!(action, NavigatorAction::OpenInput { .. })),
        "a waiting_human execution with a completed dispatch run is still an input wait"
    );

    set_exec(&db, &execution, "completed");
    step(&db, &product, &mut model);
    assert_eq!(row(&model, &root).section, NavigatorSection::Backlog);
    assert!(row(&model, &root).activities.is_empty());
}

#[test]
fn archived_family_members_stay_with_their_owner_and_unresolved_chains_fall_back() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("navigator-archive")).unwrap();
    let product = make_revision_product(&db, "navigator-archive");
    let root = make_in_review_chore(&db, &product, PR);
    let archived_child = insert_revision_row(&db, &product, &root);
    let live_child = insert_revision_row(&db, &product, &root);
    let intermediate = insert_revision_row(&db, &product, &root);
    let descendant = insert_revision_row(&db, &product, &intermediate);
    let mut model = None;
    step(&db, &product, &mut model);
    assert_eq!(row(&model, &root).revisions.total, 4);

    update(
        &db,
        "UPDATE tasks SET status = 'archived' WHERE id = ?1",
        &archived_child,
    );
    step(&db, &product, &mut model);
    assert_eq!(
        row(&model, &root).revisions.total,
        4,
        "an archived child stays in the family"
    );
    assert_eq!(projection(&model, &live_child).root_task_id, root);
    assert!(
        !model
            .as_ref()
            .unwrap()
            .tree()
            .tasks
            .iter()
            .any(|task| task.id == archived_child)
    );

    update(&db, "UPDATE tasks SET status = 'archived' WHERE id = ?1", &intermediate);
    update(&db, "UPDATE tasks SET status = 'active' WHERE id = ?1", &descendant);
    let nested_worker = spawn_live(&db, &descendant, ExecutionKind::RevisionImplementation);
    step(&db, &product, &mut model);
    let through_archive = row(&model, &root);
    assert_eq!(through_archive.revisions.total, 4);
    assert_eq!(projection(&model, &descendant).root_task_id, root);
    assert_eq!(through_archive.section, NavigatorSection::Working);
    assert_eq!(through_archive.activities[0].execution_id, nested_worker);
    assert!(
        model
            .as_ref()
            .unwrap()
            .tree()
            .tasks
            .iter()
            .all(|task| task.id != intermediate)
    );

    let other = in_review_named(&db, &product, "other root", OTHER_PR);
    let orphan = insert_revision_row(&db, &product, &other);
    step(&db, &product, &mut model);
    update(&db, "UPDATE tasks SET status = 'archived' WHERE id = ?1", &other);
    step(&db, &product, &mut model);
    assert!(
        !has_projection(&model, &orphan),
        "archiving a root does not mint Parent unavailable rows"
    );
    update(&db, "UPDATE tasks SET status = 'in_review' WHERE id = ?1", &other);
    step(&db, &product, &mut model);
    assert_eq!(projection(&model, &orphan).root_task_id, other);
    assert!(projection(&model, &orphan).root.is_none());

    let missing_parent = in_review_named(
        &db,
        &product,
        "missing parent",
        "https://github.com/spinyfin/mono/pull/9",
    );
    let missing_child = insert_revision_row(&db, &product, &missing_parent);
    step(&db, &product, &mut model);
    db.connect()
        .unwrap()
        .execute_batch(&format!(
            "PRAGMA foreign_keys = OFF; DELETE FROM tasks WHERE id = '{missing_parent}';"
        ))
        .unwrap();
    step(&db, &product, &mut model);
    assert_eq!(waiting(&model, &missing_child), NavigatorWait::UnavailableParent);

    let tombstoned_parent = in_review_named(
        &db,
        &product,
        "tombstoned parent",
        "https://github.com/spinyfin/mono/pull/10",
    );
    let tombstoned_child = insert_revision_row(&db, &product, &tombstoned_parent);
    step(&db, &product, &mut model);
    update(
        &db,
        "UPDATE tasks SET deleted_at = '1' WHERE id = ?1",
        &tombstoned_parent,
    );
    step(&db, &product, &mut model);
    assert_eq!(waiting(&model, &tombstoned_child), NavigatorWait::UnavailableParent);
}

#[test]
fn archived_broken_ancestor_keeps_visible_revision_fallback() {
    for deleted in [false, true] {
        let db = crate::test_support::open_with_cached_schema(temp_db_path("navigator-archived-broken")).unwrap();
        let product = make_revision_product(&db, "navigator-archived-broken");
        let owner = make_in_review_chore(&db, &product, PR);
        let ancestor = insert_revision_row(&db, &product, &owner);
        let child = insert_revision_row(&db, &product, &ancestor);
        let mut model = None;
        step(&db, &product, &mut model);
        update(&db, "UPDATE tasks SET status = 'archived' WHERE id = ?1", &ancestor);
        update(&db, "UPDATE tasks SET status = 'todo' WHERE id = ?1", &child);
        step(&db, &product, &mut model);
        assert_eq!(projection(&model, &child).root_task_id, owner);
        if deleted {
            update(&db, "UPDATE tasks SET deleted_at = '1' WHERE id = ?1", &owner);
        } else {
            db.connect()
                .unwrap()
                .execute_batch(&format!(
                    "PRAGMA foreign_keys = OFF; DELETE FROM tasks WHERE id = '{owner}';"
                ))
                .unwrap();
        }
        step(&db, &product, &mut model);
        assert_eq!(projection(&model, &child).root_task_id, child);
        assert_eq!(row(&model, &child).section, NavigatorSection::Backlog);
        assert_eq!(waiting(&model, &child), NavigatorWait::UnavailableParent);
    }
}

#[test]
fn active_spawn_and_readopted_runs_are_working() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("navigator-spawn-readopt")).unwrap();
    let product = make_revision_product(&db, "navigator-spawn-readopt");
    let task = create_test_chore(&db, &product, "live worker").id;
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&task)
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    let mut model = None;
    step(&db, &product, &mut model);
    db.start_execution_run(&execution.id, "worker", "repo", "lease", "ws", "/tmp/ws")
        .unwrap();
    step(&db, &product, &mut model);
    assert_eq!(row(&model, &task).section, NavigatorSection::Working);

    set_exec(&db, &execution.id, "waiting_human");
    step(&db, &product, &mut model);
    assert_eq!(row(&model, &task).section, NavigatorSection::NeedsAttention);
    db.mark_execution_orphaned(&execution.id, "lost worker").unwrap();
    step(&db, &product, &mut model);
    assert_eq!(row(&model, &task).section, NavigatorSection::Backlog);
    db.readopt_inferred_terminal_execution(&execution.id, "hook_after_terminal", None)
        .unwrap();
    step(&db, &product, &mut model);
    assert_eq!(row(&model, &task).section, NavigatorSection::Working);
    assert_eq!(row(&model, &task).activities[0].execution_id, execution.id);
}

#[test]
fn project_worker_question_reaches_task_but_design_question_does_not() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("navigator-project-question")).unwrap();
    let product = make_revision_product(&db, "navigator-project-question");
    let project = db
        .create_project(CreateProjectInput {
            product_id: product.clone(),
            name: "Project".into(),
            description: None,
            goal: None,
            autostart: true,
            no_design_task: true,
            design_reasoning_effort_xhigh: false,
        })
        .unwrap();
    let task = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(&product)
                .project_id(&project.id)
                .name("Task")
                .build(),
        )
        .unwrap();
    let execution = spawn_live(&db, &task.id, ExecutionKind::TaskImplementation);
    let mut model = None;
    step(&db, &product, &mut model);
    db.record_worker_awaiting_operator_answer(
        &execution,
        "decision needed",
        &boss_protocol::OperatorQuestion {
            text: "Use the proposed layout?".into(),
            answer_type: boss_protocol::OperatorAnswerType::YesNo,
            explanation: "The layout needs a decision.".into(),
        },
    )
    .unwrap()
    .expect("live worker failure");
    assert_eq!(step(&db, &product, &mut model), Refresh::Snapshot("broad_input"));
    assert_eq!(row(&model, &task.id).section, NavigatorSection::NeedsAttention);
    assert_eq!(
        actions(&model, &task.id),
        [(NavigatorHumanAction::Question, task.id.clone())]
    );
    let group: String = db.connect().unwrap().query_row(
        "SELECT id FROM attention_groups WHERE source_task_id = ?1 AND source_kind = 'task_transcript' AND association_task_id IS NULL",
        [&task.id], |row| row.get(0)).unwrap();
    db.dismiss_attention(&group, None).unwrap();
    db.create_attention(
        CreateAttentionInput::builder()
            .kind("question")
            .association_project_id(&project.id)
            .source_task_id(&task.id)
            .group_key("design-question")
            .source_kind("design_doc")
            .source_doc_path("docs/design.md")
            .question_type("yes_no")
            .prompt_text("Use this design?")
            .build(),
    )
    .unwrap();
    step(&db, &product, &mut model);
    assert_eq!(row(&model, &task.id).section, NavigatorSection::Backlog);
    assert!(actions(&model, &task.id).is_empty());
}

/// Navigator Ready is the Review column's Ready fact (`classify_review_section`),
/// except an open question keeps the row in Needs attention.
#[test]
fn navigator_ready_shares_the_kanban_ready_predicate() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("navigator-ready-kanban")).unwrap();
    let product = make_revision_product(&db, "navigator-ready-kanban");
    let ready = in_review_named(&db, &product, "ready", PR);
    let pending = in_review_named(&db, &product, "pending", OTHER_PR);
    let conflicted = in_review_named(&db, &product, "conflicted", "https://github.com/spinyfin/mono/pull/9");
    let revising = in_review_named(&db, &product, "revising", "https://github.com/spinyfin/mono/pull/10");
    let asked = in_review_named(&db, &product, "asked", "https://github.com/spinyfin/mono/pull/11");
    reviewed_clean_pr(&db, &ready);
    reviewed_clean_pr(&db, &pending);
    reviewed_clean_pr(&db, &conflicted);
    reviewed_clean_pr(&db, &revising);
    reviewed_clean_pr(&db, &asked);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET ci_required_state = 'in_progress' WHERE id = ?1",
            [&pending],
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_mergeable_state = 'conflicting' WHERE id = ?1",
            [&conflicted],
        )
        .unwrap();
    let revision = insert_revision_row(&db, &product, &revising);
    let question_exec = exec(&db, &asked, ExecutionKind::ChoreImplementation, "completed", None);
    ask(&db, &asked, &question_exec);

    let mut model = None;
    step(&db, &product, &mut model);

    assert_eq!(card(&model, &ready).review_section, Some(ReviewSection::Ready));
    assert_eq!(row(&model, &ready).section, NavigatorSection::Ready);
    assert_eq!(
        row(&model, &ready).reason,
        NavigatorReason::Human {
            action: NavigatorHumanAction::Review
        }
    );

    assert_eq!(card(&model, &pending).review_section, Some(ReviewSection::Pending));
    assert_eq!(row(&model, &pending).section, NavigatorSection::Backlog);
    assert_eq!(waiting(&model, &pending), NavigatorWait::WaitingChecks);

    assert_eq!(card(&model, &conflicted).review_section, Some(ReviewSection::Ready));
    assert_eq!(row(&model, &conflicted).section, NavigatorSection::Backlog);

    assert_eq!(card(&model, &revising).review_section, Some(ReviewSection::InRevision));
    assert_eq!(row(&model, &revising).section, NavigatorSection::Backlog);
    assert_eq!(projection(&model, &revision).root_task_id, revising);

    // Both projections put unanswered owner questions in Needs Attention.
    assert_eq!(card(&model, &asked).review_section, Some(ReviewSection::NeedsAttention));
    assert_eq!(row(&model, &asked).section, NavigatorSection::NeedsAttention);
    assert_eq!(
        actions(&model, &asked),
        [(NavigatorHumanAction::Question, asked.clone())]
    );

    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET ci_required_state = 'in_progress' WHERE id = ?1",
            [&ready],
        )
        .unwrap();
    step(&db, &product, &mut model);
    assert_eq!(card(&model, &ready).review_section, Some(ReviewSection::Pending));
    assert_eq!(row(&model, &ready).section, NavigatorSection::Backlog);

    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET ci_required_state = 'success' WHERE id = ?1", [&ready])
        .unwrap();
    step(&db, &product, &mut model);
    assert_eq!(card(&model, &ready).review_section, Some(ReviewSection::Ready));
    assert_eq!(row(&model, &ready).section, NavigatorSection::Ready);
}

#[test]
fn revision_writer_outranks_owner_review_until_it_finishes() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("revision-owner-review")).unwrap();
    let product = make_revision_product(&db, "revision-owner-review");
    let root = make_in_review_chore(&db, &product, PR);
    reviewed_clean_pr(&db, &root);
    let intent = db.record_merge_intent(&root, PR, Some(HEAD)).unwrap();
    db.end_merge_intent(
        &intent.id,
        &crate::MergeIntentEnd {
            status: boss_protocol::MERGE_INTENT_NEEDS_REVIEW,
            reason: boss_protocol::MERGE_INTENT_REASON_NO_DECISION,
            detail: Some("Review the conflict fix before merging".into()),
            decided_head_sha: Some(HEAD.into()),
        },
    )
    .unwrap();
    let revision = insert_revision_row(&db, &product, &root);
    update(&db, "UPDATE tasks SET status = 'in_review' WHERE id = ?1", &revision);
    let mut model = None;
    step(&db, &product, &mut model);
    assert_eq!(card(&model, &root).review_section, Some(ReviewSection::Ready));

    let execution = exec(&db, &revision, ExecutionKind::RevisionImplementation, "queued", None);
    for status in ["queued", "ready", "claimed", "running"] {
        set_exec(&db, &execution, status);
        step(&db, &product, &mut model);
        let parent = card(&model, &root);
        assert_eq!(parent.status, TaskStatus::InReview);
        assert_eq!(parent.review_section, Some(ReviewSection::InRevision), "{status}");
        assert_eq!(
            parent.review_blocked_reason.as_deref(),
            Some("Review the conflict fix before merging")
        );
        assert_eq!(projection(&model, &revision).root_task_id, root);
        assert!(
            !actions(&model, &root)
                .iter()
                .any(|(kind, _)| *kind == NavigatorHumanAction::Review)
        );
        let single = match db.get_work_item(&root).unwrap() {
            WorkItem::Chore(task) | WorkItem::Task(task) => task,
            other => panic!("unexpected item: {other:?}"),
        };
        assert_eq!(single.review_section, parent.review_section);
    }
    set_exec(&db, &execution, "ready");
    db.start_execution_run(&execution, "synthetic", "repo", "lease", "ws", "/tmp/ws")
        .unwrap();
    step(&db, &product, &mut model);
    assert_eq!(card(&model, &root).review_section, Some(ReviewSection::InRevision));
    assert_eq!(row(&model, &root).section, NavigatorSection::Working);
    set_exec(&db, &execution, "completed");
    set_run(&db, &execution, "exited");
    update(&db, "UPDATE tasks SET status = 'in_review' WHERE id = ?1", &revision);
    step(&db, &product, &mut model);
    assert_eq!(card(&model, &root).review_section, Some(ReviewSection::Ready));
    assert!(actions(&model, &root).contains(&(NavigatorHumanAction::Review, root.clone())));

    // Automated review is not a revision writer and must not steal the subgroup.
    exec(&db, &revision, ExecutionKind::PrReview, "running", Some("running"));
    update(&db, "UPDATE tasks SET status = 'in_review' WHERE id = ?1", &revision);
    step(&db, &product, &mut model);
    assert_eq!(card(&model, &root).review_section, Some(ReviewSection::Ready));
}

/// Kanban Ready includes a deferred-conflict PR that is otherwise reviewable
/// (merge-intent settle keeps the standing request). Navigator Ready does
/// not: GitHub still reports CONFLICTING, so the card stays Backlog with
/// `DeferredConflict` and no Review or Merge action.
#[test]
fn deferred_conflict_waits_in_backlog_until_a_human_decision_is_needed() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("navigator-deferred-conflict-ready")).unwrap();
    let product = make_revision_product(&db, "navigator-deferred-conflict-ready");
    let review = in_review_named(
        &db,
        &product,
        "deferred-review",
        "https://github.com/spinyfin/mono/pull/21",
    );
    let merge = in_review_named(
        &db,
        &product,
        "deferred-merge",
        "https://github.com/spinyfin/mono/pull/22",
    );
    reviewed_clean_pr(&db, &review);
    reviewed_clean_pr(&db, &merge);
    for id in [&review, &merge] {
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_mergeable_state = 'conflicting' WHERE id = ?1",
                [id],
            )
            .unwrap();
    }
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET review_required_state = 'approved' WHERE id = ?1",
            [&merge],
        )
        .unwrap();
    for (id, pr_url, number) in [
        (&review, "https://github.com/spinyfin/mono/pull/21", 21),
        (&merge, "https://github.com/spinyfin/mono/pull/22", 22),
    ] {
        db.record_conflict_deferral(
            ConflictResolutionInsertInput::builder()
                .product_id(&product)
                .work_item_id(id)
                .pr_url(pr_url)
                .pr_number(number)
                .head_branch("feature")
                .base_branch("main")
                .base_sha_at_trigger("base-1")
                .head_sha_before(HEAD)
                .build(),
        )
        .unwrap();
    }

    let mut model = None;
    for human_review in [false, true] {
        if human_review {
            for id in [&review, &merge] {
                db.create_attention_item(
                    CreateAttentionItemInput::builder()
                        .kind("pr_review_cycle_bound")
                        .title("cycle limit")
                        .body_markdown("capped")
                        .work_item_id(id)
                        .build(),
                )
                .unwrap();
            }
        }
        step(&db, &product, &mut model);

        for id in [&review, &merge] {
            assert_eq!(
                db.get_task_runtime(id).unwrap().dispatch_wait_reason.as_deref(),
                Some(if human_review {
                    "human_review"
                } else {
                    "conflict_deferred"
                }),
                "{id} exercises the expected scheduler wait"
            );
            assert_eq!(
                card(&model, id).review_section,
                Some(ReviewSection::Ready),
                "{id} stays kanban Ready so merge-intent settle can keep the request"
            );
            assert!(card(&model, id).conflict_resolution_deferred, "{id}");
            assert_eq!(
                card(&model, id).pr_mergeable_state.as_deref(),
                Some("conflicting"),
                "{id}"
            );
            if human_review {
                assert_eq!(row(&model, id).section, NavigatorSection::NeedsAttention, "{id}");
                assert!(
                    actions(&model, id)
                        .iter()
                        .any(|(kind, _)| *kind == NavigatorHumanAction::Intervention)
                );
            } else {
                assert_eq!(row(&model, id).section, NavigatorSection::Backlog, "{id}");
                assert_eq!(
                    waiting(&model, id),
                    NavigatorWait::DeferredConflict { blocker: None },
                    "{id}"
                );
                assert!(
                    actions(&model, id)
                        .iter()
                        .all(|(kind, _)| *kind != NavigatorHumanAction::Review)
                );
            }
            assert!(
                actions(&model, id)
                    .iter()
                    .all(|(kind, _)| !matches!(kind, NavigatorHumanAction::Review | NavigatorHumanAction::Merge)),
                "{id} cannot offer Merge while GitHub reports CONFLICTING"
            );
        }
    }
}

fn skip_head(db: &WorkDb, root: &str, sha: &str, outcome: &'static str) {
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(root)
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
            [&execution.id],
        )
        .unwrap();
    db.record_settled_review_skip(&execution.id, root, Some(sha), outcome, None, None)
        .unwrap();
}

/// A new head with a review due (admission deferred) and CI still green and
/// MERGEABLE unchanged is not Ready on either surface until a verdict matches
/// that head.
#[test]
fn a_new_unreviewed_head_drops_ready_on_both_surfaces() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("navigator-ready-new-head")).unwrap();
    let product = make_revision_product(&db, "navigator-ready-new-head");
    let root = in_review_named(&db, &product, "ready", PR);
    reviewed_clean_pr(&db, &root);
    let mut model = None;
    step(&db, &product, &mut model);
    assert_eq!(card(&model, &root).review_section, Some(ReviewSection::Ready));
    assert_eq!(row(&model, &root).section, NavigatorSection::Ready);
    assert_eq!(
        card(&model, &root).ai_review_state.as_deref(),
        Some("reviewed_all_clear")
    );

    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_head_sha = 'head-2' WHERE id = ?1", [&root])
        .unwrap();
    db.create_attention_item(
        CreateAttentionItemInput::builder()
            .kind("pr_review_admission_deferred")
            .title("review deferred")
            .body_markdown("waiting for slot")
            .work_item_id(&root)
            .build(),
    )
    .unwrap();
    step(&db, &product, &mut model);
    assert_eq!(card(&model, &root).ci_required_state.as_deref(), Some("success"));
    assert_eq!(card(&model, &root).pr_mergeable_state.as_deref(), Some("mergeable"));
    assert_eq!(card(&model, &root).ai_review_state.as_deref(), Some("not_reviewed"));
    assert_eq!(card(&model, &root).review_section, Some(ReviewSection::Pending));
    assert_eq!(row(&model, &root).section, NavigatorSection::Backlog);
}

/// A head moved without a Boss producer has no review due, so Ready still
/// admits it on both surfaces.
#[test]
fn a_head_moved_without_a_boss_producer_stays_ready_on_both_surfaces() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("navigator-ready-human-push")).unwrap();
    let product = make_revision_product(&db, "navigator-ready-human-push");
    let root = in_review_named(&db, &product, "ready", PR);
    reviewed_clean_pr(&db, &root);
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_head_sha = 'head-2' WHERE id = ?1", [&root])
        .unwrap();
    let mut model = None;
    step(&db, &product, &mut model);
    assert_eq!(
        card(&model, &root).ai_review_state.as_deref(),
        Some("review_not_required")
    );
    assert_eq!(card(&model, &root).review_section, Some(ReviewSection::Ready));
    assert_eq!(row(&model, &root).section, NavigatorSection::Ready);
}

/// A revision push when revision-triggered reviews are disabled schedules no
/// reviewer, so the new head stays Ready on both surfaces.
#[test]
fn a_revision_push_without_revision_triggered_reviews_stays_ready_on_both_surfaces() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("navigator-ready-revision-off")).unwrap();
    let product = make_revision_product(&db, "navigator-ready-revision-off");
    let root = in_review_named(&db, &product, "ready", PR);
    reviewed_clean_pr(&db, &root);
    let revision = insert_revision_row(&db, &product, &root);
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_head_sha = 'head-2' WHERE id = ?1", [&root])
        .unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [&revision])
        .unwrap();
    let execution = exec(&db, &revision, ExecutionKind::RevisionImplementation, "completed", None);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET pr_head_after = 'head-2' WHERE id = ?1",
            [&execution],
        )
        .unwrap();
    let mut model = None;
    step(&db, &product, &mut model);
    assert_eq!(
        card(&model, &root).ai_review_state.as_deref(),
        Some("review_not_required")
    );
    assert_eq!(card(&model, &root).review_section, Some(ReviewSection::Ready));
    assert_eq!(row(&model, &root).section, NavigatorSection::Ready);
}

/// A no-op / pure-rebase skip records a skip verdict on the new head. Ready
/// must still admit it on both surfaces.
#[test]
fn a_noop_skipped_head_after_a_clean_verdict_stays_ready_on_both_surfaces() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("navigator-ready-skipped-head")).unwrap();
    let product = make_revision_product(&db, "navigator-ready-skipped-head");
    let root = in_review_named(&db, &product, "ready", PR);
    reviewed_clean_pr(&db, &root);
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_head_sha = 'head-2' WHERE id = ?1", [&root])
        .unwrap();
    skip_head(&db, &root, "head-2", crate::REVIEW_GATE_OUTCOME_SKIPPED_NOOP);
    let mut model = None;
    step(&db, &product, &mut model);
    assert_eq!(
        card(&model, &root).ai_review_state.as_deref(),
        Some("review_not_required")
    );
    assert_eq!(card(&model, &root).review_section, Some(ReviewSection::Ready));
    assert_eq!(row(&model, &root).section, NavigatorSection::Ready);
}

/// Cycle-capped heads record a cycle-cap skip verdict on the chain root while
/// the attention item lives on the producing revision child. The family must
/// surface that human decision in Needs Attention.
#[test]
fn a_cycle_capped_head_needs_attention_for_its_human_decision() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("navigator-ready-cycle-cap")).unwrap();
    let product = make_revision_product(&db, "navigator-ready-cycle-cap");
    let root = in_review_named(&db, &product, "ready", PR);
    reviewed_clean_pr(&db, &root);
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_head_sha = 'head-2' WHERE id = ?1", [&root])
        .unwrap();
    let revision = insert_revision_row(&db, &product, &root);
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [&revision])
        .unwrap();
    db.create_attention_item(
        CreateAttentionItemInput::builder()
            .kind("pr_review_cycle_bound")
            .title("cycle limit")
            .body_markdown("capped")
            .work_item_id(&revision)
            .build(),
    )
    .unwrap();
    skip_head(&db, &root, "head-2", crate::REVIEW_GATE_OUTCOME_SKIPPED_CYCLE_CAP);
    let mut model = None;
    step(&db, &product, &mut model);
    assert_eq!(
        card(&model, &root).ai_review_state.as_deref(),
        Some("review_not_required")
    );
    assert_eq!(card(&model, &root).review_section, Some(ReviewSection::Ready));
    assert_eq!(row(&model, &root).section, NavigatorSection::NeedsAttention);
    assert!(
        actions(&model, &root)
            .iter()
            .any(|(kind, id)| *kind == NavigatorHumanAction::Intervention && id == &revision)
    );
}

/// A fresh `gave_up` head is still recoverable by `pr_review_recovery`, so it
/// stays out of Ready on both surfaces.
#[test]
fn a_fresh_gave_up_head_drops_ready_on_both_surfaces() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("navigator-ready-gave-up-fresh")).unwrap();
    let product = make_revision_product(&db, "navigator-ready-gave-up-fresh");
    let root = in_review_named(&db, &product, "ready", PR);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_head_sha = ?2, ci_required_state = 'success', pr_mergeable_state = 'mergeable'
             WHERE id = ?1",
            params![root, HEAD],
        )
        .unwrap();
    let execution = db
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
        .execute(
            "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
            [&execution.id],
        )
        .unwrap();
    WorkDb::insert_review_verdict_in_tx(
        &db.connect().unwrap(),
        &execution.id,
        &root,
        &crate::ReviewVerdictInput {
            head_sha: Some(HEAD.to_owned()),
            findings_count: 0,
            revision_warranted: false,
            gate_outcome: crate::REVIEW_GATE_OUTCOME_GAVE_UP,
        },
    )
    .unwrap();
    let mut model = None;
    step(&db, &product, &mut model);
    assert_eq!(card(&model, &root).ai_review_state.as_deref(), Some("not_reviewed"));
    assert_eq!(card(&model, &root).review_section, Some(ReviewSection::Pending));
    assert_eq!(row(&model, &root).section, NavigatorSection::Backlog);
}

/// An exhausted `gave_up` head will not be re-fired by recovery, so Ready
/// admits it on both surfaces.
#[test]
fn an_exhausted_gave_up_head_stays_ready_on_both_surfaces() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("navigator-ready-gave-up-exhausted")).unwrap();
    let product = make_revision_product(&db, "navigator-ready-gave-up-exhausted");
    let root = in_review_named(&db, &product, "ready", PR);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_head_sha = ?2, ci_required_state = 'success', pr_mergeable_state = 'mergeable'
             WHERE id = ?1",
            params![root, HEAD],
        )
        .unwrap();
    let now = boss_engine_utils::epoch_time::now_epoch_secs().to_string();
    for _ in 0..crate::ORPHAN_REDISPATCH_CHURN_GUARD_THRESHOLD {
        let execution = db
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
            .execute(
                "UPDATE work_executions SET status = 'completed', created_at = ?2 WHERE id = ?1",
                params![execution.id, now],
            )
            .unwrap();
        WorkDb::insert_review_verdict_in_tx(
            &db.connect().unwrap(),
            &execution.id,
            &root,
            &crate::ReviewVerdictInput {
                head_sha: Some(HEAD.to_owned()),
                findings_count: 0,
                revision_warranted: false,
                gate_outcome: crate::REVIEW_GATE_OUTCOME_GAVE_UP,
            },
        )
        .unwrap();
    }
    let mut model = None;
    step(&db, &product, &mut model);
    assert_eq!(
        card(&model, &root).ai_review_state.as_deref(),
        Some("review_not_required")
    );
    assert_eq!(card(&model, &root).review_section, Some(ReviewSection::Ready));
    assert_eq!(row(&model, &root).section, NavigatorSection::Ready);
}

/// A findings revision that delivered without moving the head is not due
/// another review, so Ready admits it on both surfaces.
#[test]
fn a_delivered_unmoved_findings_revision_reaches_ready_on_both_surfaces() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("navigator-ready-unmoved-findings")).unwrap();
    let product = make_revision_product(&db, "navigator-ready-unmoved-findings");
    let root = in_review_named(&db, &product, "ready", PR);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_head_sha = ?2, ci_required_state = 'success', pr_mergeable_state = 'mergeable'
             WHERE id = ?1",
            params![root, HEAD],
        )
        .unwrap();
    let revision = insert_revision_row(&db, &product, &root);
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&root)
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
            [&execution.id],
        )
        .unwrap();
        WorkDb::insert_review_verdict_in_tx(
            &conn,
            &execution.id,
            &root,
            &crate::ReviewVerdictInput {
                head_sha: Some(HEAD.to_owned()),
                findings_count: 2,
                revision_warranted: true,
                gate_outcome: "completed_with_findings",
            },
        )
        .unwrap();
    }
    db.set_review_verdict_revision_task_id(&execution.id, &revision)
        .unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [&revision])
        .unwrap();
    let fix = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&revision)
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed', finished_at = '100',
                    pr_head_after = NULL WHERE id = ?1",
            [&fix.id],
        )
        .unwrap();
    let mut model = None;
    step(&db, &product, &mut model);
    assert_eq!(
        card(&model, &root).ai_review_state.as_deref(),
        Some("review_not_required")
    );
    assert_eq!(card(&model, &root).review_section, Some(ReviewSection::Ready));
    assert_eq!(row(&model, &root).section, NavigatorSection::Ready);
}

#[test]
fn plain_required_review_and_cycle_cap_keep_the_ready_review_action() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("navigator-plain-review")).unwrap();
    let product = make_revision_product(&db, "navigator-plain-review");
    let root = make_in_review_chore(&db, &product, PR);
    reviewed_clean_pr(&db, &root);
    update(
        &db,
        "UPDATE tasks SET review_required_state = 'required' WHERE id = ?1",
        &root,
    );
    let mut model = None;
    for capped in [false, true] {
        if capped {
            db.create_attention_item(
                CreateAttentionItemInput::builder()
                    .kind("pr_review_cycle_bound")
                    .title("cycle limit")
                    .body_markdown("capped")
                    .work_item_id(&root)
                    .build(),
            )
            .unwrap();
        }
        step(&db, &product, &mut model);
        assert_eq!(row(&model, &root).section, NavigatorSection::Ready);
        assert!(
            actions(&model, &root)
                .iter()
                .any(|(kind, _)| *kind == NavigatorHumanAction::Review)
        );
        assert!(
            !actions(&model, &root)
                .iter()
                .any(|(kind, _)| *kind == NavigatorHumanAction::Intervention)
        );
    }
}

#[test]
fn ready_cards_sort_newest_created_first_then_by_id() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("navigator-ready-order")).unwrap();
    let product = make_revision_product(&db, "navigator-ready-order");
    let setup = |id_num: u32, created_at: &str, priority: &str, approved: bool| {
        let pr = format!("https://github.com/spinyfin/mono/pull/{id_num}");
        let root = make_in_review_chore(&db, &product, &pr);
        reviewed_clean_pr(&db, &root);
        let review_state = if approved { "approved" } else { "required" };
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET created_at = ?1, priority = ?2, review_required_state = ?3 WHERE id = ?4",
                rusqlite::params![created_at, priority, review_state, &root],
            )
            .unwrap();
        root
    };

    let oldest_high_review = setup(101, "2026-12-20T10:00:00Z", "high", false);
    let tied_a = setup(102, "2026-12-22T10:00:00Z", "low", true);
    let tied_b = setup(103, "2026-12-22T10:00:00Z", "high", false);
    let newest_low_merge = setup(104, "2026-12-25T10:00:00Z", "low", true);

    let mut model = None;
    step(&db, &product, &mut model);

    let mut expected_tied = [tied_a.clone(), tied_b.clone()];
    expected_tied.sort();

    let mut ready_rows: Vec<_> = [&oldest_high_review, &tied_a, &tied_b, &newest_low_merge]
        .into_iter()
        .map(|id| {
            let r = row(&model, id);
            assert_eq!(r.section, NavigatorSection::Ready, "{id}");
            (r.sort_key.clone(), id.clone())
        })
        .collect();
    ready_rows.sort_by(|a, b| a.0.cmp(&b.0));

    let ordered_ids: Vec<String> = ready_rows.into_iter().map(|(_, id)| id).collect();
    assert_eq!(
        ordered_ids,
        vec![
            newest_low_merge,
            expected_tied[0].clone(),
            expected_tied[1].clone(),
            oldest_high_review,
        ]
    );
}
