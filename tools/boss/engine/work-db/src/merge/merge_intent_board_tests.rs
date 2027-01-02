use super::merge_conflict_merging::tests::*;
use super::merge_intent_board::REQUESTED;
use crate::WorkDbTestCreators;
use crate::{WorkDb, WorkItemPatch};
use boss_protocol::NavigatorSection::{Backlog, NeedsAttention, Working};
use boss_protocol::{CreateRevisionInput, TaskStatus, WorkItem};

const PR: &str = "https://github.com/example/repo/pull/42";

fn assert_folded(db: &WorkDb, product: &str, revision: &str, expected: bool) {
    let tree = db.get_work_tree(product).unwrap();
    let row = tree.tasks.iter().find(|task| task.id == revision).unwrap();
    assert_eq!(row.board_folded_revision, expected, "board");
    assert_eq!(single(db, revision).board_folded_revision, expected, "single item");
    let patch = db.get_work_runtime_patch(product, &[revision.to_owned()]).unwrap();
    let row = patch
        .items
        .iter()
        .find_map(|entry| match &entry.item {
            WorkItem::Task(task) | WorkItem::Chore(task) if task.id == revision => Some(task),
            _ => None,
        })
        .unwrap();
    assert_eq!(row.board_folded_revision, expected, "runtime patch");
    if expected {
        let selection = boss_protocol::DoneSectionSelection::for_local_day(1_800_000_000, 0, 1, []);
        let index =
            crate::done_sections::classify_board(&db.connect().unwrap(), product, &Default::default(), &selection)
                .unwrap();
        assert!(
            !index.visible_ids.contains(revision),
            "collapsed Merging must hide its folded revisions"
        );
    }
}

fn clean_review(db: &WorkDb, id: &str) {
    let execution = db
        .create_execution(
            boss_protocol::CreateExecutionInput::builder()
                .work_item_id(id)
                .kind(boss_protocol::ExecutionKind::PrReview)
                .status(crate::ExecutionStatus::Ready)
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
        id,
        &crate::ReviewVerdictInput {
            head_sha: Some("repaired-head".into()),
            findings_count: 0,
            revision_warranted: false,
            gate_outcome: crate::REVIEW_GATE_OUTCOME_COMPLETED_CLEAN,
        },
    )
    .unwrap();
    conn.execute(
        "UPDATE tasks SET last_reviewed_sha = 'repaired-head' WHERE id = ?1",
        [id],
    )
    .unwrap();
}

#[test]
fn pushed_conflict_fix_keeps_merging_with_current_checks_and_review_gate() {
    let (db, product, id, attempt) = fixture(true);
    let intent = record_earlier_intent(&db, &id);
    let revision = hand_off_to_revision(&db, &id, &attempt);
    set_revision_status(&db, &revision, "active");
    db.create_execution(
        boss_protocol::CreateExecutionInput::builder()
            .work_item_id(&revision)
            .kind(boss_protocol::ExecutionKind::RevisionImplementation)
            .status(crate::ExecutionStatus::Running)
            .build(),
    )
    .unwrap();
    assert_folded(&db, &product, &revision, false);
    db.clear_resolved_pr_signal(&id, PR, false).unwrap();
    db.connect()
        .unwrap()
        .execute(
            r#"UPDATE tasks SET pr_mergeable_state = 'mergeable', pr_head_sha = 'repaired-head',
         ci_observed_head_sha = 'repaired-head', ci_required_state = 'in_progress',
         ci_required_detail = '[{"name":"Buildkite","state":"pending","target_url":"https://buildkite.com/example/builds/42"}]'
         WHERE id = ?1"#,
            [&id],
        )
        .unwrap();
    clean_review(&db, &id);
    // Publication can precede the worker's final completion declaration.
    assert_merging(&db, &product, &id, true, "pushed, worker active");
    assert_folded(&db, &product, &revision, false);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed' WHERE work_item_id = ?1",
            [&revision],
        )
        .unwrap();
    set_revision_status(&db, &revision, "in_review");
    for task in [card(&db, &product, &id), single(&db, &id)] {
        assert_eq!(task.merge_queue_state.as_deref(), Some(REQUESTED));
        assert_eq!(task.review_section, None);
        let popover = task.merge_popover_status.unwrap();
        assert_eq!(popover.summary, "Merge: waiting for checks");
        assert!(!popover.request_merge);
    }
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET ci_required_state = 'fail', ci_required_detail = json_set(ci_required_detail, '$[0].state', 'failed') WHERE id = ?1", [&id])
        .unwrap();
    assert_merging(&db, &product, &id, true, "failed checks");
    assert_eq!(
        card(&db, &product, &id).merge_popover_status.unwrap().summary,
        "Merge: checks failed"
    );
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET ci_required_state = 'in_progress', ci_required_detail = json_set(ci_required_detail, '$[0].state', 'pending') WHERE id = ?1",
            [&id],
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_head_sha = 'new-head' WHERE id = ?1", [&id])
        .unwrap();
    assert_merging(&db, &product, &id, true, "review stale");
    assert_ne!(
        card(&db, &product, &id).merge_popover_status.unwrap().summary,
        "Merge: resolving conflicts"
    );
    let WorkItem::Chore(readiness) = db.get_work_item_for_merge_readiness(&id).unwrap() else {
        panic!("chore")
    };
    assert_eq!(readiness.merge_queue_state, None);
    end_intent(&db, &intent.id);
    assert_merging(&db, &product, &id, false, "withdrawn");
}

#[test]
fn running_repairs_fold_only_while_the_parent_intent_is_active() {
    for source in ["merge-conflict:repair", "ci-fix:repair", "pr_review:repair"] {
        let db = crate::test_support::open_with_cached_schema(std::path::PathBuf::from(":memory:")).unwrap();
        let product = crate::test_support::create_test_product_named(&db, "Merge intent");
        let task = crate::test_support::create_test_chore_manual(&db, product.id.clone(), "Merge repaired changes");
        db.update_work_item(
            &task.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some(PR.into()),
                ..Default::default()
            },
        )
        .unwrap();
        let revision = db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(&task.id)
                    .description("Repair the pull request")
                    .created_via(source)
                    .build(),
                &crate::FakePrStateChecker::always(crate::PrOpenState::Open),
            )
            .unwrap();
        let intent = db.record_merge_intent(&task.id, PR, Some("head")).unwrap();
        for state in ["todo", "active"] {
            set_revision_status(&db, &revision.id, state);
            assert_folded(&db, &product.id, &revision.id, true);
            let parent = card(&db, &product.id, &task.id);
            assert_eq!(
                parent.merge_popover_status.unwrap().running_revision_id.as_deref(),
                Some(revision.id.as_str())
            );
        }
        if source.starts_with("ci-fix:") {
            let second = db
                .create_revision(
                    CreateRevisionInput::builder()
                        .parent_task_id(&task.id)
                        .description("Resolve a second conflict")
                        .created_via("merge-conflict:second")
                        .build(),
                    &crate::FakePrStateChecker::always(crate::PrOpenState::Open),
                )
                .unwrap();
            set_revision_status(&db, &revision.id, "active");
            assert_folded(&db, &product.id, &revision.id, true);
            assert_folded(&db, &product.id, &second.id, true);
        }
        end_intent(&db, &intent.id);
        assert_folded(&db, &product.id, &revision.id, false);
        assert_merging(&db, &product.id, &task.id, false, "intent withdrawn");
    }
}

#[test]
fn terminal_items_never_inherit_merging_from_an_intent() {
    for status in [TaskStatus::Done, TaskStatus::Archived] {
        assert!(!super::merge_intent_board::holds_lane(&status, true));
    }
}

#[test]
fn merge_request_without_repairs_keeps_current_gate_and_queue_state() {
    let db = crate::test_support::open_with_cached_schema(std::path::PathBuf::from(":memory:")).unwrap();
    let product = crate::test_support::create_test_product_named(&db, "Merge request");
    let task = crate::test_support::create_test_chore_manual(&db, product.id.clone(), "Merge approved changes");
    db.update_work_item(
        &task.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(PR.into()),
            ..Default::default()
        },
    )
    .unwrap();
    db.record_merge_intent(&task.id, PR, Some("head")).unwrap();
    assert_merging(&db, &product.id, &task.id, true, "no repair required");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET merge_queue_state = 'queued', pr_mergeable_state = 'mergeable' WHERE id = ?1",
            [&task.id],
        )
        .unwrap();
    let queued = card(&db, &product.id, &task.id);
    assert_eq!(queued.merge_queue_state.as_deref(), Some("queued"));
    assert_merging(&db, &product.id, &task.id, true, "queued");
}

#[test]
fn warm_board_refreshes_keep_merge_intent_lane_and_folded_repairs() {
    let (db, product, id, attempt) = fixture(true);
    record_earlier_intent(&db, &id);
    let revision = hand_off_to_revision(&db, &id, &attempt);
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_mergeable_state = 'mergeable', merge_queue_state = NULL, merge_queue_detail = NULL WHERE id = ?1", [&id])
        .unwrap();
    let mut cached = None;
    let caches = crate::board_caches::BoardCaches::default();
    for _ in 0..2 {
        let (tree, _) = db
            .refresh_board_projection(
                &product,
                &mut cached,
                &mut boss_metrics::population_timing::PopulationTrace::disabled(),
                &caches,
                1_800_000_000,
            )
            .unwrap();
        let parent = tree.chores.iter().find(|task| task.id == id).unwrap();
        assert!(parent.merge_queue_state.is_some(), "warm lane");
        let repair = tree.tasks.iter().find(|task| task.id == revision).unwrap();
        assert!(repair.board_folded_revision, "warm revision");
    }
}

#[test]
fn collapsed_merging_counts_no_card_the_board_presents_as_in_review() {
    let (db, product, id, _attempt) = fixture(true);
    record_earlier_intent(&db, &id);
    assert_eq!(card(&db, &product, &id).status, TaskStatus::InReview);
    let selection = boss_protocol::DoneSectionSelection::for_local_day(1_800_000_000, 0, 1, []);
    let index = crate::done_sections::classify_board(&db.connect().unwrap(), &product, &Default::default(), &selection)
        .unwrap();
    let section = &index.done_sections[0];
    assert_eq!(section.total_count, 1, "card is in Merging");
    assert_eq!(section.blocked_counts, Default::default());
}

#[test]
fn halted_repairs_keep_their_own_card_under_an_active_intent() {
    let db = crate::test_support::open_with_cached_schema(std::path::PathBuf::from(":memory:")).unwrap();
    let product = crate::test_support::create_test_product_named(&db, "Halted repair");
    let task = crate::test_support::create_test_chore_manual(&db, product.id.clone(), "Merge repaired changes");
    db.update_work_item(
        &task.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(PR.into()),
            ..Default::default()
        },
    )
    .unwrap();
    let revision = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(&task.id)
                .description("Repair the pull request")
                .created_via("ci-fix:repair")
                .build(),
            &crate::FakePrStateChecker::always(crate::PrOpenState::Open),
        )
        .unwrap();
    db.record_merge_intent(&task.id, PR, Some("head")).unwrap();
    set_revision_status(&db, &revision.id, "todo");
    assert_folded(&db, &product.id, &revision.id, true);

    db.bounce_dispatch_failed_to_backlog(&revision.id, "cube_workspace_lease_failed", "lease refused")
        .unwrap();
    assert_halted_repair_is_visible(&db, &product.id, &task.id, &revision.id);
    assert_eq!(
        single(&db, &revision.id).dispatch_failed_reason.as_deref(),
        Some("cube_workspace_lease_failed")
    );

    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET dispatch_failed_reason = NULL, parked_at = '1' WHERE id = ?1",
            [&revision.id],
        )
        .unwrap();
    assert_halted_repair_is_visible(&db, &product.id, &task.id, &revision.id);
}

fn assert_halted_repair_is_visible(db: &WorkDb, product: &str, parent: &str, revision: &str) {
    assert_folded(db, product, revision, false);
    let selection = boss_protocol::DoneSectionSelection::for_local_day(1_800_000_000, 0, 1, []);
    let index =
        crate::done_sections::classify_board(&db.connect().unwrap(), product, &Default::default(), &selection).unwrap();
    assert!(index.visible_ids.contains(revision), "halted repair stays on the board");
    assert_merging(db, product, parent, true, "request still stands");
    let popover = card(db, product, parent).merge_popover_status.unwrap();
    assert_eq!(popover.running_revision_id, None);
}

#[test]
fn halted_conflict_repair_is_not_reported_as_running() {
    let (db, product, id, attempt) = fixture(true);
    record_earlier_intent(&db, &id);
    let revision = hand_off_to_revision(&db, &id, &attempt);
    for card in [card(&db, &product, &id), single(&db, &id)] {
        let popover = card.merge_popover_status.unwrap();
        assert_eq!(popover.running_revision_id.as_deref(), Some(revision.as_str()));
    }

    db.bounce_dispatch_failed_to_backlog(&revision, "cube_workspace_lease_failed", "lease refused")
        .unwrap();
    assert_halted_conflict_repair(&db, &product, &id, &revision);

    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET dispatch_failed_reason = NULL, parked_at = '1' WHERE id = ?1",
            [&revision],
        )
        .unwrap();
    assert_halted_conflict_repair(&db, &product, &id, &revision);
}

fn assert_halted_conflict_repair(db: &WorkDb, product: &str, parent: &str, revision: &str) {
    assert_folded(db, product, revision, false);
    assert_merging(db, product, parent, true, "request still stands");
    for card in [card(db, product, parent), single(db, parent)] {
        assert_eq!(card.merge_queue_state.as_deref(), Some(REQUESTED));
        assert_eq!(card.merge_revision_work, None);
        let blocking = card.merge_blocking_state.unwrap();
        assert_eq!(blocking.next_actor.as_deref(), Some("human"));
        assert_eq!(blocking.active_revision_id, None);
        let popover = card.merge_popover_status.unwrap();
        assert_eq!(popover.summary, "Merge: conflict fix stopped");
        assert_eq!(popover.running_revision_id, None);
    }
}

#[test]
fn withdrawing_a_request_records_the_caller_and_history_names_you() {
    let (db, _product, id, _attempt) = fixture(true);
    record_earlier_intent(&db, &id);
    let basis = "rpc:withdraw_merge_request peer=mac_app pid=20";
    assert!(
        db.withdraw_merge_request_as_actor(&id, boss_protocol::LAST_STATUS_ACTOR_HUMAN, Some(basis))
            .unwrap()
    );
    let snapshot = db.work_item_history_snapshot(&id).unwrap();
    let cleared = snapshot
        .audit_rows
        .iter()
        .find(|row| {
            row.property == "merge_intent"
                && row
                    .new_value
                    .as_deref()
                    .is_some_and(|value| value.contains("\"event\":\"cleared\""))
        })
        .expect("withdraw writes a cleared merge ledger row");
    assert_eq!(cleared.actor, boss_protocol::LAST_STATUS_ACTOR_HUMAN);
    assert_eq!(cleared.basis, basis);
    assert_eq!(cleared.reason_code.as_deref(), Some("withdrawn_by_user"));
    let history = boss_work_item_history::build_work_item_history(&snapshot, false, 1_800_000_000);
    let cancelled = history
        .events
        .iter()
        .find(|event| event.kind == boss_protocol::WorkItemHistoryEventKind::MergeCancelled)
        .expect("history folds the cleared row");
    assert_eq!(
        cancelled.title,
        "You cancelled merging PR #42 — you withdrew the request"
    );
}

#[test]
fn withdrawing_a_request_calls_off_its_github_submission() {
    let (db, _product, id, _attempt) = fixture(true);
    record_earlier_intent(&db, &id);
    assert!(db.withdraw_merge_request(&id).unwrap());
    let status: String = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT status FROM github_merge_intents WHERE work_item_id = ?1",
            [&id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(status, "disarm_pending");
}

#[test]
fn withdrawing_a_request_marks_its_trunk_intent_for_withdrawal() {
    let (db, _product, id, _attempt) = fixture(false);
    db.record_merge_intent(&id, PR, Some("head")).unwrap();
    db.insert_trunk_merge_intent(
        crate::TrunkMergeIntentInsertInput::builder()
            .work_item_id(&id)
            .pr_url(PR)
            .repo("example/repo")
            .pr_number(42)
            .target_branch("main")
            .build(),
    )
    .unwrap();
    assert!(db.withdraw_merge_request(&id).unwrap());
    let intent = db.get_active_trunk_merge_intent(&id).unwrap().unwrap();
    assert_eq!(intent.last_trunk_state.as_deref(), Some(crate::TRUNK_INTENT_WITHDRAW));
}

/// Start a worker on a repair through the dispatch path, which is what flips
/// the revision to `active`.
fn start_repair_worker(db: &WorkDb, revision: &str) -> (String, String) {
    let execution = crate::test_support::request_manual_execution(db, revision);
    let (execution, run) = db
        .start_execution_run(&execution.id, "worker", "repo", "lease", "workspace", "/tmp/fixture")
        .unwrap();
    (execution.id, run.id)
}

fn finish_repair_execution(db: &WorkDb, execution: &str, run: &str) {
    db.finish_execution_run(
        crate::FinishExecutionRunInput::builder()
            .execution_id(execution)
            .run_id(run)
            .execution_status(crate::ExecutionStatus::Completed)
            .run_status("completed")
            .build(),
    )
    .unwrap();
}

fn finish_repair_worker(db: &WorkDb, execution: &str, run: &str, revision: &str) {
    finish_repair_execution(db, execution, run);
    set_revision_status(db, revision, "in_review");
}

fn board_column(task: &boss_protocol::Task) -> boss_protocol::BoardColumn {
    boss_engine_board_gesture::BoardRow {
        status: task.status.clone(),
        autostart: task.autostart,
        deferred: task.deferred,
        blocked_reason: task.blocked_reason.clone(),
        merge_queue_state: task.merge_queue_state.clone(),
        has_open_question: task.operator_question.is_some(),
        is_actionable_human_task: false,
        merge_request_withdrawable: false,
    }
    .position()
    .column
}

/// The original stays in Merging on every read; the repair has a Doing card of
/// its own exactly while `running`, and is otherwise folded onto the original.
/// The navigator has one row per family, in `section`: it has no Merging lane,
/// so a request that only waits on checks or the queue sits in its Backlog.
fn assert_placement(
    db: &WorkDb,
    product: &str,
    parent: &str,
    revision: &str,
    running: bool,
    section: boss_protocol::NavigatorSection,
    step: &str,
) {
    assert_merging(db, product, parent, true, step);
    assert_folded(db, product, revision, !running);
    let original = card(db, product, parent);
    assert_eq!(
        original.navigator.clone().unwrap().root.unwrap().section,
        section,
        "{step}"
    );
    if !running {
        return;
    }
    let row = single(db, revision);
    assert_eq!(board_column(&row), boss_protocol::BoardColumn::Doing, "{step}");
    let selection = boss_protocol::DoneSectionSelection::for_local_day(1_800_000_000, 0, 1, []);
    let index =
        crate::done_sections::classify_board(&db.connect().unwrap(), product, &Default::default(), &selection).unwrap();
    assert!(index.visible_ids.contains(revision), "{step}: the Doing card is served");
    for read in [original.clone(), single(db, parent)] {
        let popover = read.merge_popover_status.unwrap();
        assert_eq!(popover.running_revision_id.as_deref(), Some(revision), "{step}");
    }
}

#[test]
fn a_running_conflict_fix_has_its_own_doing_card_from_start_to_merge() {
    let (db, product, id, attempt) = fixture(true);
    record_earlier_intent(&db, &id);
    // Requested, and the engine is resolving mechanically: no worker, no card.
    assert_merging(&db, &product, &id, true, "requested, mechanical resolution");
    assert!(db.get_work_tree(&product).unwrap().tasks.is_empty());

    let revision = hand_off_to_revision(&db, &id, &attempt);
    assert_placement(&db, &product, &id, &revision, false, Backlog, "queued");
    let (execution, run) = start_repair_worker(&db, &revision);
    assert_placement(&db, &product, &id, &revision, true, Working, "running");
    assert_eq!(
        card(&db, &product, &id).merge_popover_status.unwrap().summary,
        "Merge: resolving conflicts"
    );
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'waiting_human' WHERE id = ?1",
            [&execution],
        )
        .unwrap();
    assert_placement(
        &db,
        &product,
        &id,
        &revision,
        true,
        NeedsAttention,
        "worker waiting on a person",
    );

    db.clear_resolved_pr_signal(&id, PR, false).unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_mergeable_state = 'mergeable', pr_head_sha = 'repaired-head',
             ci_observed_head_sha = 'repaired-head', ci_required_state = 'in_progress' WHERE id = ?1",
            [&id],
        )
        .unwrap();
    assert_placement(
        &db,
        &product,
        &id,
        &revision,
        true,
        NeedsAttention,
        "pushed, still coding",
    );

    finish_repair_worker(&db, &execution, &run, &revision);
    assert_placement(
        &db,
        &product,
        &id,
        &revision,
        false,
        Backlog,
        "coding ended, CI running",
    );
    clean_review(&db, &id);
    assert_placement(&db, &product, &id, &revision, false, Backlog, "reviewed");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET ci_required_state = 'success', merge_queue_state = 'queued' WHERE id = ?1",
            [&id],
        )
        .unwrap();
    assert_placement(&db, &product, &id, &revision, false, Backlog, "merge queue");
    db.update_work_item(
        &id,
        WorkItemPatch {
            status: Some("done".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(card(&db, &product, &id).status, TaskStatus::Done);
    assert_folded(&db, &product, &revision, true);
}

/// A requested merge with one repair revision of the given source, not started.
fn requested_merge_with_repair(source: &str) -> (WorkDb, String, String, String, String) {
    let db = crate::test_support::open_with_cached_schema(std::path::PathBuf::from(":memory:")).unwrap();
    let product = crate::test_support::create_test_product_named(&db, "Running repair");
    let task = crate::test_support::create_test_chore_manual(&db, product.id.clone(), "Merge repaired changes");
    db.update_work_item(
        &task.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(PR.into()),
            ..Default::default()
        },
    )
    .unwrap();
    let revision = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(&task.id)
                .description("Repair the pull request")
                .created_via(source)
                .build(),
            &crate::FakePrStateChecker::always(crate::PrOpenState::Open),
        )
        .unwrap();
    let intent = db.record_merge_intent(&task.id, PR, Some("head")).unwrap();
    (db, product.id, task.id, revision.id, intent.id)
}

#[test]
fn running_ci_and_review_finding_repairs_have_their_own_doing_card() {
    for source in ["ci-fix:repair", "pr_review:repair"] {
        let (db, product, id, revision, _) = requested_merge_with_repair(source);
        assert_placement(&db, &product, &id, &revision, false, Backlog, source);
        let (execution, run) = start_repair_worker(&db, &revision);
        assert_placement(&db, &product, &id, &revision, true, Working, source);
        finish_repair_worker(&db, &execution, &run, &revision);
        assert_placement(&db, &product, &id, &revision, false, Backlog, source);
    }
}

#[test]
fn a_dead_repair_worker_leaves_no_doing_card() {
    let (db, product, id, attempt) = fixture(true);
    record_earlier_intent(&db, &id);
    let revision = hand_off_to_revision(&db, &id, &attempt);
    let (execution, _) = start_repair_worker(&db, &revision);

    // The run has exited but the execution is not yet reconciled.
    let set_run_status = |status: &str| {
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_runs SET status = ?2 WHERE execution_id = ?1",
                [execution.as_str(), status],
            )
            .unwrap();
    };
    set_run_status("failed");
    assert_placement(&db, &product, &id, &revision, false, Backlog, "run exited");
    set_run_status("active");

    db.mark_execution_orphaned(&execution, "worker pane died").unwrap();
    assert_placement(&db, &product, &id, &revision, false, Backlog, "orphaned");
    for read in [card(&db, &product, &id), single(&db, &id)] {
        let popover = read.merge_popover_status.unwrap();
        assert_eq!(popover.summary, "Merge: resolving conflicts");
        assert_eq!(
            popover.detail,
            "Boss is fixing the merge conflict (Resolve merge conflict is waiting for a worker)."
        );
    }
}

#[test]
fn a_finished_conflict_repair_in_review_hold_is_not_waiting_for_a_worker() {
    let (db, product, id, attempt) = fixture(true);
    record_earlier_intent(&db, &id);
    let revision = hand_off_to_revision(&db, &id, &attempt);
    let (execution, run) = start_repair_worker(&db, &revision);
    finish_repair_execution(&db, &execution, &run);

    // The execution completed, but the revision stays active until the
    // automatic review of its pushed head reaches a decision.
    assert_eq!(single(&db, &revision).status, TaskStatus::Active);
    for read in [card(&db, &product, &id), single(&db, &id)] {
        let popover = read.merge_popover_status.unwrap();
        assert_eq!(popover.summary, "Merge: resolving conflicts");
        assert_eq!(
            popover.detail,
            "Boss is fixing the merge conflict (Resolve merge conflict is running)."
        );
    }
}

#[test]
fn show_running_revision_prefers_a_running_repair_over_a_queued_conflict_fix() {
    let (db, product, id, attempt) = fixture(true);
    record_earlier_intent(&db, &id);
    let conflict_revision = hand_off_to_revision(&db, &id, &attempt);
    let running = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(&id)
                .description("Fix CI")
                .created_via("ci-fix:repair")
                .build(),
            &crate::FakePrStateChecker::always(crate::PrOpenState::Open),
        )
        .unwrap();
    // A repair is queued behind the conflict fix in revision order. This test
    // is about the card link, so let the CI repair run at the same time.
    db.connect()
        .unwrap()
        .execute(
            "DELETE FROM work_item_dependencies WHERE dependent_id = ?1 OR prerequisite_id = ?1",
            [&running.id],
        )
        .unwrap();
    set_revision_status(&db, &running.id, "todo");
    start_repair_worker(&db, &running.id);

    let blocking = card(&db, &product, &id).merge_blocking_state.unwrap();
    assert_eq!(
        blocking.active_revision_id.as_deref(),
        Some(conflict_revision.as_str()),
        "the queued conflict fix is what the blocking state names"
    );
    for read in [card(&db, &product, &id), single(&db, &id)] {
        let popover = read.merge_popover_status.unwrap();
        assert_eq!(popover.running_revision_id.as_deref(), Some(running.id.as_str()));
    }
}

#[test]
fn withdrawing_while_a_repair_runs_gives_both_cards_their_ordinary_placement() {
    let (db, product, id, revision, intent) = requested_merge_with_repair("ci-fix:repair");
    start_repair_worker(&db, &revision);
    end_intent(&db, &intent);
    assert_merging(&db, &product, &id, false, "withdrawn");
    assert_folded(&db, &product, &revision, false);
    assert_eq!(board_column(&single(&db, &revision)), boss_protocol::BoardColumn::Doing);
}

#[test]
fn warm_board_follows_a_repair_worker_and_the_kill_switch() {
    let (db, product, _id, revision, _) = requested_merge_with_repair("ci-fix:repair");
    let selection = boss_protocol::DoneSectionSelection::for_local_day(1_800_000_000, 0, 1, []);
    let mut cached = None;
    let caches = crate::board_caches::BoardCaches::default();
    let conn = db.connect().unwrap();
    let mut index = crate::done_sections::classify_board(&conn, &product, &Default::default(), &selection).unwrap();
    drop(conn);
    let affected = std::collections::BTreeSet::from([revision.clone()]);
    let mut assert_state = |folded: bool, step: &str, cold: bool| {
        let (tree, refresh) = db
            .refresh_board_projection_for_selection(
                &product,
                &mut cached,
                &mut boss_metrics::population_timing::PopulationTrace::disabled(),
                &caches,
                1_800_000_000,
                Some(&selection),
            )
            .unwrap();
        if cold {
            assert!(
                matches!(refresh, crate::board_projection::Refresh::Snapshot(_)),
                "{step}"
            );
        } else {
            assert!(
                matches!(refresh, crate::board_projection::Refresh::Incremental(_)),
                "{step}: the selective index applies the transition"
            );
        }
        let served = tree.tasks.iter().find(|task| task.id == revision);
        if folded {
            assert!(served.is_none(), "{step}: the folded revision is not served");
        } else {
            assert!(
                served.is_some_and(|task| !task.board_folded_revision),
                "{step}: the running repair is served as its own card"
            );
        }
        let conn = db.connect().unwrap();
        index
            .apply_affected(&conn, &product, &Default::default(), &selection, &affected)
            .unwrap();
        assert_eq!(index.visible_ids.contains(&revision), !folded, "{step}: visible_ids");
    };
    assert_state(true, "queued", true);
    let (execution, _) = start_repair_worker(&db, &revision);
    assert_state(false, "running", false);
    db.set_merge_running_repair_cards(false).unwrap();
    assert_state(true, "kill switch off", false);
    db.set_merge_running_repair_cards(true).unwrap();
    assert_state(false, "kill switch on", false);
    db.mark_execution_orphaned(&execution, "worker pane died").unwrap();
    assert_state(true, "dead worker", false);
}

fn mark_waiting_on_dependency(db: &WorkDb, prerequisite_id: &str, revision_id: &str) -> String {
    let execution = db
        .create_execution(
            boss_protocol::CreateExecutionInput::builder()
                .work_item_id(revision_id)
                .kind(boss_protocol::ExecutionKind::RevisionImplementation)
                .status(crate::ExecutionStatus::WaitingDependency)
                .build(),
        )
        .unwrap();
    let conn = db.connect().unwrap();
    conn.execute(
        "INSERT OR IGNORE INTO work_item_dependencies(dependent_id, prerequisite_id, relation, created_at)
         VALUES (?1, ?2, 'blocks', '1')",
        [revision_id, prerequisite_id],
    )
    .unwrap();
    conn.execute(
        "UPDATE tasks SET status = 'blocked', blocked_reason = 'dependency' WHERE id = ?1",
        [revision_id],
    )
    .unwrap();
    execution.id
}

#[test]
fn dependency_waiting_repairs_fold_under_active_parent_intent_across_reads() {
    for source in ["ci-fix:repair", "pr_review:repair"] {
        let (db, product, parent_id, revision_id, intent_id) = requested_merge_with_repair(source);
        let prerequisite = crate::test_support::create_test_chore_manual(&db, product.clone(), "Prerequisite task");
        let execution_id = mark_waiting_on_dependency(&db, &prerequisite.id, &revision_id);

        assert_folded(&db, &product, &revision_id, true);

        let rev_card = single(&db, &revision_id);
        assert_eq!(rev_card.status, TaskStatus::Blocked, "{source}: stays blocked");
        assert_eq!(
            rev_card.blocked_reason.as_deref(),
            Some("dependency"),
            "{source}: preserves dependency reason"
        );
        let exec_status: String = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT status FROM work_executions WHERE id = ?1",
                [&execution_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(exec_status, "waiting_dependency", "{source}: stays gated");

        for read in [card(&db, &product, &parent_id), single(&db, &parent_id)] {
            assert_eq!(
                read.merge_popover_status.unwrap().running_revision_id.as_deref(),
                Some(revision_id.as_str()),
                "{source}: parent keeps link to grouped dependency-waiting repair"
            );
        }

        // Warm selective board projection agrees with cold reads.
        let selection = boss_protocol::DoneSectionSelection::for_local_day(1_800_000_000, 0, 1, []);
        let mut cached = None;
        let caches = crate::board_caches::BoardCaches::default();
        let (tree, _) = db
            .refresh_board_projection_for_selection(
                &product,
                &mut cached,
                &mut boss_metrics::population_timing::PopulationTrace::disabled(),
                &caches,
                1_800_000_000,
                Some(&selection),
            )
            .unwrap();
        assert!(
            tree.tasks.iter().all(|task| task.id != revision_id),
            "{source}: collapsed board omits folded dependency-waiting repair"
        );

        // Withdrawing the parent intent ungroups the repair across all reads.
        end_intent(&db, &intent_id);
        assert_folded(&db, &product, &revision_id, false);
        assert_merging(&db, &product, &parent_id, false, "intent withdrawn");
    }
}

#[test]
fn parent_repair_link_prefers_runnable_todo_repair_over_dependency_waiting_repair() {
    let (db, product, parent_id, earlier_todo, _) = requested_merge_with_repair("ci-fix:first");
    let later_waiting = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(&parent_id)
                .description("Follow-up CI repair")
                .created_via("ci-fix:second")
                .build(),
            &crate::FakePrStateChecker::always(crate::PrOpenState::Open),
        )
        .unwrap();
    set_revision_status(&db, &earlier_todo, "todo");
    mark_waiting_on_dependency(&db, &earlier_todo, &later_waiting.id);

    assert_folded(&db, &product, &earlier_todo, true);
    assert_folded(&db, &product, &later_waiting.id, true);
    for read in [card(&db, &product, &parent_id), single(&db, &parent_id)] {
        assert_eq!(
            read.merge_popover_status.unwrap().running_revision_id.as_deref(),
            Some(earlier_todo.as_str()),
            "runnable queued repair stays preferred in FIFO order"
        );
    }
}

#[test]
fn genuine_halt_and_owner_question_repairs_keep_their_own_card() {
    // Dispatched-failed and parked dependency-waiting repairs keep their card.
    {
        let (db, product, parent_id, revision_id, _) = requested_merge_with_repair("ci-fix:repair");
        let prerequisite = crate::test_support::create_test_chore_manual(&db, product.clone(), "Prerequisite task");
        mark_waiting_on_dependency(&db, &prerequisite.id, &revision_id);
        assert_folded(&db, &product, &revision_id, true);

        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET dispatch_failed_reason = 'cube_workspace_lease_failed' WHERE id = ?1",
                [&revision_id],
            )
            .unwrap();
        assert_halted_repair_is_visible(&db, &product, &parent_id, &revision_id);

        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET dispatch_failed_reason = NULL, parked_at = '1' WHERE id = ?1",
                [&revision_id],
            )
            .unwrap();
        assert_halted_repair_is_visible(&db, &product, &parent_id, &revision_id);
    }

    // Non-dependency blocked reasons keep their card.
    for reason in ["worker_failed", "awaiting_operator_answer"] {
        let (db, product, parent_id, revision_id, _) = requested_merge_with_repair("pr_review:repair");
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = 'blocked', blocked_reason = ?2 WHERE id = ?1",
                [revision_id.as_str(), reason],
            )
            .unwrap();
        assert_halted_repair_is_visible(&db, &product, &parent_id, &revision_id);
    }

    // Open owner questions on either dependency-waiting or todo repairs keep their card.
    for wait_on_dep in [true, false] {
        let (db, product, parent_id, revision_id, _) = requested_merge_with_repair("ci-fix:repair");
        let execution_id = if wait_on_dep {
            let prerequisite = crate::test_support::create_test_chore_manual(&db, product.clone(), "Prerequisite task");
            mark_waiting_on_dependency(&db, &prerequisite.id, &revision_id)
        } else {
            set_revision_status(&db, &revision_id, "todo");
            db.create_execution(
                boss_protocol::CreateExecutionInput::builder()
                    .work_item_id(&revision_id)
                    .kind(boss_protocol::ExecutionKind::RevisionImplementation)
                    .status(crate::ExecutionStatus::Ready)
                    .build(),
            )
            .unwrap()
            .id
        };
        db.connect()
            .unwrap()
            .execute(
                "INSERT INTO operator_questions(id, work_item_id, execution_id, proposal_id, question_json, status, created_at)
                 VALUES (?1, ?2, ?3, 'prop', ?4, 'open', '50')",
                rusqlite::params![
                    format!("oq-repair-{wait_on_dep}"),
                    &revision_id,
                    &execution_id,
                    r#"{"text":"Proceed?","answer_type":{"kind":"yes_no"},"explanation":"needs owner input"}"#
                ],
            )
            .unwrap();
        assert_halted_repair_is_visible(&db, &product, &parent_id, &revision_id);
    }
}
