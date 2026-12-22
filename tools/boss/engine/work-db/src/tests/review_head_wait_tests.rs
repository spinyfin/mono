//! Captions for a Review-lane card name the current PR head's outstanding
//! blockers from engine state: CI, a live AI review, and a focus hold.

use super::*;
use boss_engine_storage_values::dispatch_wait::*;
use boss_protocol::{DispatchFocus, DispatchFocusTargetKind};

fn db() -> WorkDb {
    crate::test_support::open_with_cached_schema(temp_db_path("review-head-wait")).unwrap()
}

fn in_review_item(db: &WorkDb, product_id: &str, name: &str) -> Task {
    let item = create_test_chore(db, product_id, name);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review',
                    pr_url = 'https://github.com/test/repo/pull/7',
                    pr_head_sha = 'head'
             WHERE id = ?1",
            [&item.id],
        )
        .unwrap();
    item
}

fn set_ci(db: &WorkDb, id: &str, state: &str, detail: Option<&str>) {
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET ci_required_state = ?2, ci_required_detail = ?3 WHERE id = ?1",
            params![id, state, detail],
        )
        .unwrap();
}

fn set_head(db: &WorkDb, id: &str, sha: &str) {
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_head_sha = ?2 WHERE id = ?1", params![id, sha])
        .unwrap();
}

/// A live pre-merge batch at `target_sha` with `execution` as a member — the
/// production writer shape the caption-path live-review query reads.
fn attach_live_batch(db: &WorkDb, item_id: &str, execution_id: &str, target_sha: &str, suffix: &str) {
    let batch_id = format!("batch-{item_id}-{suffix}");
    let member_id = format!("member-{execution_id}");
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO pr_review_batches(id,cycle_root_id,base_sha,classification_json,created_at,phase,pr_number,pr_url,status,target_sha,updated_at)
             VALUES (?1,?2,'base','{}','1','pre_merge',7,'https://github.com/test/repo/pull/7','collecting',?3,'1')",
            params![batch_id, item_id, target_sha],
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO pr_review_batch_members(id,batch_id,attempt,created_at,provider_effort,requested_driver,resolved_model,role,status,updated_at,execution_id)
             VALUES (?1,?2,1,'1','medium','claude','synthetic','supervisor','pending','1',?3)",
            params![member_id, batch_id, execution_id],
        )
        .unwrap();
}

fn in_review_revision(db: &WorkDb, product_id: &str, parent_id: &str, name: &str) -> Task {
    let item = create_test_chore(db, product_id, name);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET kind = 'revision', parent_task_id = ?2, status = 'in_review' WHERE id = ?1",
            params![&item.id, parent_id],
        )
        .unwrap();
    item
}

fn complete_implementation(db: &WorkDb, work_item_id: &str) {
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(work_item_id)
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Completed)
                .build(),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET finished_at = '1', pr_head_after = 'head' WHERE id = ?1",
            [&execution.id],
        )
        .unwrap();
}

fn pending_review(db: &WorkDb, work_item_id: &str, status: ExecutionStatus) -> WorkExecution {
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(work_item_id)
                .kind(ExecutionKind::PrReview)
                .status(status)
                .build(),
        )
        .unwrap();
    // Unbatched reviews apply to the current head only when they record it.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET pr_head_before = 'head' WHERE id = ?1",
            [&execution.id],
        )
        .unwrap();
    execution
}

fn insert_clean_verdict(db: &WorkDb, item_id: &str, execution_id: &str, sha: &str) {
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO pr_review_batches(id,cycle_root_id,base_sha,classification_json,created_at,phase,pr_number,pr_url,status,target_sha,updated_at)
             VALUES (?1,?2,'base','{}','1','pre_merge',7,'https://github.com/test/repo/pull/7','completed',?3,'1')",
            params![format!("batch-{item_id}"), item_id, sha],
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO pr_review_verdicts(id,execution_id,work_item_id,head_sha,findings_count,revision_warranted,gate_outcome,created_at,batch_id)
             VALUES (?1,?2,?3,?5,0,0,'completed_clean','1',?4)",
            params![
                format!("verdict-{item_id}"),
                execution_id,
                item_id,
                format!("batch-{item_id}"),
                sha,
            ],
        )
        .unwrap();
}

fn wait(db: &WorkDb, product_id: &str, work_item_id: &str) -> TaskRuntime {
    let runtime = db.get_task_runtime(work_item_id).unwrap();
    let tree = db.get_work_tree(product_id).unwrap();
    let on_board = tree
        .task_runtimes
        .iter()
        .find(|runtime| runtime.work_item_id == work_item_id)
        .unwrap_or_else(|| panic!("{work_item_id} is missing from the board"));
    assert_eq!(on_board.dispatch_wait_reason, runtime.dispatch_wait_reason);
    assert_eq!(on_board.dispatch_wait_label, runtime.dispatch_wait_label);
    runtime
}

fn focus_on_named_project(db: &WorkDb, product_id: &str, name: &str) -> String {
    let project = db
        .create_project(CreateProjectInput {
            product_id: product_id.to_owned(),
            name: name.to_owned(),
            description: None,
            goal: None,
            autostart: false,
            no_design_task: true,
            design_reasoning_effort_xhigh: false,
        })
        .unwrap();
    let mut focus = DispatchFocus::default();
    focus.insert(DispatchFocusTargetKind::Project, project.id.clone());
    db.save_dispatch_focus(&focus).unwrap();
    project.id
}

#[test]
fn focus_held_review_execution_names_the_focused_project() {
    let db = db();
    let product = create_test_product(&db);
    focus_on_named_project(&db, &product.id, "Other Project");
    let item = in_review_item(&db, &product.id, "waiting on a held review");
    complete_implementation(&db, &item.id);
    set_ci(&db, &item.id, "success", None);
    let review = pending_review(&db, &item.id, ExecutionStatus::Ready);
    db.set_dispatch_wait_reason(&review.id, DISPATCH_WAIT_REASON_FOCUS_MODE)
        .unwrap();

    let runtime = wait(&db, &product.id, &item.id);
    assert_eq!(
        runtime.dispatch_wait_reason.as_deref(),
        Some(DISPATCH_WAIT_REASON_FOCUS_MODE)
    );
    assert_eq!(
        runtime.dispatch_wait_label.as_deref(),
        Some("Waiting on focus — AI review held while focus is on Other Project")
    );
    let display = runtime
        .queued_display
        .as_ref()
        .map(|display| display.text.as_str())
        .expect("a ready review still has a queued display");
    assert!(
        display.starts_with("Waiting on focus — AI review held while focus is on Other Project"),
        "queued display {display:?}"
    );
}

#[test]
fn focus_held_review_with_ci_names_both_blockers() {
    let db = db();
    let product = create_test_product(&db);
    focus_on_named_project(&db, &product.id, "Other Project");
    let item = in_review_item(&db, &product.id, "ci and held review");
    complete_implementation(&db, &item.id);
    set_ci(
        &db,
        &item.id,
        "in_progress",
        Some(r#"[{"name":"bazel-build-test","conclusion":null}]"#),
    );
    let review = pending_review(&db, &item.id, ExecutionStatus::Ready);
    db.set_dispatch_wait_reason(&review.id, DISPATCH_WAIT_REASON_FOCUS_MODE)
        .unwrap();

    let runtime = wait(&db, &product.id, &item.id);
    assert_eq!(
        runtime.dispatch_wait_reason.as_deref(),
        Some(DISPATCH_WAIT_REASON_FOCUS_MODE)
    );
    assert_eq!(
        runtime.dispatch_wait_label.as_deref(),
        Some("Waiting on CI (bazel-build-test) — AI review held while focus is on Other Project")
    );
}

#[test]
fn other_holds_on_a_review_keep_their_phrase() {
    let db = db();
    let product = create_test_product(&db);
    let item = in_review_item(&db, &product.id, "pool held review");
    complete_implementation(&db, &item.id);
    let review = pending_review(&db, &item.id, ExecutionStatus::Ready);
    db.set_dispatch_wait_reason(&review.id, DISPATCH_WAIT_REASON_POOL_EXHAUSTED)
        .unwrap();

    let runtime = wait(&db, &product.id, &item.id);
    assert_eq!(
        runtime.dispatch_wait_reason.as_deref(),
        Some(DISPATCH_WAIT_REASON_POOL_EXHAUSTED)
    );
    assert_eq!(
        runtime.dispatch_wait_label.as_deref(),
        Some(dispatch_wait_phrase(DISPATCH_WAIT_REASON_POOL_EXHAUSTED).as_str())
    );
}

#[test]
fn clean_current_head_with_running_ci_does_not_say_review_complete() {
    let db = db();
    let product = create_test_product(&db);
    let item = in_review_item(&db, &product.id, "clean but ci running");
    complete_implementation(&db, &item.id);
    let finished_review = pending_review(&db, &item.id, ExecutionStatus::Completed);
    insert_clean_verdict(&db, &item.id, &finished_review.id, "head");
    set_ci(&db, &item.id, "in_progress", Some(r#"[{"name":"bazel-build-test"}]"#));

    let runtime = wait(&db, &product.id, &item.id);
    assert_eq!(
        runtime.dispatch_wait_reason.as_deref(),
        Some(DISPATCH_WAIT_REASON_REVIEW_COMPLETE)
    );
    assert_eq!(
        runtime.dispatch_wait_label.as_deref(),
        Some("Waiting on CI (bazel-build-test)")
    );
}

#[test]
fn running_review_and_ci_name_both_blockers() {
    let db = db();
    let product = create_test_product(&db);
    let item = in_review_item(&db, &product.id, "running review and ci");
    complete_implementation(&db, &item.id);
    pending_review(&db, &item.id, ExecutionStatus::Running);
    set_ci(&db, &item.id, "in_progress", None);

    let runtime = wait(&db, &product.id, &item.id);
    assert_eq!(
        runtime.dispatch_wait_reason.as_deref(),
        Some(DISPATCH_WAIT_REASON_REVIEW_BATCH)
    );
    assert_eq!(
        runtime.dispatch_wait_label.as_deref(),
        Some("Waiting on CI and an AI review of the latest push")
    );
}

#[test]
fn running_review_without_ci_keeps_the_batch_phrase() {
    let db = db();
    let product = create_test_product(&db);
    let item = in_review_item(&db, &product.id, "running review only");
    complete_implementation(&db, &item.id);
    pending_review(&db, &item.id, ExecutionStatus::Running);
    set_ci(&db, &item.id, "success", None);

    let runtime = wait(&db, &product.id, &item.id);
    assert_eq!(
        runtime.dispatch_wait_reason.as_deref(),
        Some(DISPATCH_WAIT_REASON_REVIEW_BATCH)
    );
    assert_eq!(
        runtime.dispatch_wait_label.as_deref(),
        Some(dispatch_wait_phrase(DISPATCH_WAIT_REASON_REVIEW_BATCH).as_str())
    );
}

#[test]
fn clean_head_with_green_ci_still_says_review_complete() {
    let db = db();
    let product = create_test_product(&db);
    let item = in_review_item(&db, &product.id, "clean and green");
    complete_implementation(&db, &item.id);
    let finished_review = pending_review(&db, &item.id, ExecutionStatus::Completed);
    insert_clean_verdict(&db, &item.id, &finished_review.id, "head");
    set_ci(&db, &item.id, "success", None);

    let runtime = wait(&db, &product.id, &item.id);
    assert_eq!(
        runtime.dispatch_wait_reason.as_deref(),
        Some(DISPATCH_WAIT_REASON_REVIEW_COMPLETE)
    );
    assert_eq!(
        runtime.dispatch_wait_label.as_deref(),
        Some(dispatch_wait_phrase(DISPATCH_WAIT_REASON_REVIEW_COMPLETE).as_str())
    );
}

#[test]
fn new_head_ready_review_wins_over_stale_clean_verdict() {
    let db = db();
    let product = create_test_product(&db);
    focus_on_named_project(&db, &product.id, "Other Project");
    let item = in_review_item(&db, &product.id, "new head after a clean verdict");
    complete_implementation(&db, &item.id);
    set_ci(&db, &item.id, "success", None);
    let finished_review = pending_review(&db, &item.id, ExecutionStatus::Completed);
    insert_clean_verdict(&db, &item.id, &finished_review.id, "head");
    set_head(&db, &item.id, "new-head");
    let review = pending_review(&db, &item.id, ExecutionStatus::Ready);
    attach_live_batch(&db, &item.id, &review.id, "new-head", "new");
    db.set_dispatch_wait_reason(&review.id, DISPATCH_WAIT_REASON_FOCUS_MODE)
        .unwrap();

    let runtime = wait(&db, &product.id, &item.id);
    assert_eq!(
        runtime.dispatch_wait_reason.as_deref(),
        Some(DISPATCH_WAIT_REASON_FOCUS_MODE)
    );
    assert_eq!(
        runtime.dispatch_wait_label.as_deref(),
        Some("Waiting on focus — AI review held while focus is on Other Project")
    );
}

#[test]
fn old_head_focus_held_review_does_not_caption_the_new_head() {
    let db = db();
    let product = create_test_product(&db);
    focus_on_named_project(&db, &product.id, "Other Project");
    let item = in_review_item(&db, &product.id, "old head still held");
    complete_implementation(&db, &item.id);
    set_ci(&db, &item.id, "success", None);
    let stale = pending_review(&db, &item.id, ExecutionStatus::Ready);
    attach_live_batch(&db, &item.id, &stale.id, "head", "old");
    db.set_dispatch_wait_reason(&stale.id, DISPATCH_WAIT_REASON_FOCUS_MODE)
        .unwrap();
    set_head(&db, &item.id, "new-head");
    let current = pending_review(&db, &item.id, ExecutionStatus::Running);
    attach_live_batch(&db, &item.id, &current.id, "new-head", "new");

    let runtime = wait(&db, &product.id, &item.id);
    assert_eq!(
        runtime.dispatch_wait_reason.as_deref(),
        Some(DISPATCH_WAIT_REASON_REVIEW_BATCH)
    );
    assert_eq!(
        runtime.dispatch_wait_label.as_deref(),
        Some(dispatch_wait_phrase(DISPATCH_WAIT_REASON_REVIEW_BATCH).as_str())
    );
}

#[test]
fn old_head_running_review_does_not_hide_new_head_clean_verdict() {
    let db = db();
    let product = create_test_product(&db);
    let item = in_review_item(&db, &product.id, "old head still running");
    complete_implementation(&db, &item.id);
    set_ci(&db, &item.id, "success", None);
    let stale = pending_review(&db, &item.id, ExecutionStatus::Running);
    attach_live_batch(&db, &item.id, &stale.id, "head", "old");
    set_head(&db, &item.id, "new-head");
    let finished = pending_review(&db, &item.id, ExecutionStatus::Completed);
    insert_clean_verdict(&db, &item.id, &finished.id, "new-head");

    let runtime = wait(&db, &product.id, &item.id);
    assert_eq!(
        runtime.dispatch_wait_reason.as_deref(),
        Some(DISPATCH_WAIT_REASON_REVIEW_COMPLETE)
    );
    assert_eq!(
        runtime.dispatch_wait_label.as_deref(),
        Some(dispatch_wait_phrase(DISPATCH_WAIT_REASON_REVIEW_COMPLETE).as_str())
    );
}

#[test]
fn running_non_review_on_in_review_is_not_a_review_wait() {
    let db = db();
    let product = create_test_product(&db);
    let item = in_review_item(&db, &product.id, "ci fix while in review");
    complete_implementation(&db, &item.id);
    set_ci(&db, &item.id, "success", None);
    db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(&item.id)
            .kind(ExecutionKind::CiRemediation)
            .status(ExecutionStatus::Running)
            .build(),
    )
    .unwrap();

    let runtime = wait(&db, &product.id, &item.id);
    assert_eq!(runtime.execution_status, Some(ExecutionStatus::Running));
    assert_eq!(runtime.dispatch_wait_reason, None);
}

#[test]
fn failing_ci_is_not_captioned_as_waiting_on_ci() {
    let db = db();
    let product = create_test_product(&db);
    let item = in_review_item(&db, &product.id, "clean but ci failed");
    complete_implementation(&db, &item.id);
    let finished_review = pending_review(&db, &item.id, ExecutionStatus::Completed);
    insert_clean_verdict(&db, &item.id, &finished_review.id, "head");
    set_ci(
        &db,
        &item.id,
        "fail",
        Some(r#"[{"name":"bazel-build-test","conclusion":"FAILURE"}]"#),
    );

    let runtime = wait(&db, &product.id, &item.id);
    assert_eq!(
        runtime.dispatch_wait_reason.as_deref(),
        Some(DISPATCH_WAIT_REASON_REVIEW_COMPLETE)
    );
    assert_eq!(
        runtime.dispatch_wait_label.as_deref(),
        Some(dispatch_wait_phrase(DISPATCH_WAIT_REASON_REVIEW_COMPLETE).as_str())
    );
}

#[test]
fn unpolled_ci_does_not_block_review_complete() {
    let db = db();
    let product = create_test_product(&db);
    let item = in_review_item(&db, &product.id, "clean never polled");
    complete_implementation(&db, &item.id);
    let finished_review = pending_review(&db, &item.id, ExecutionStatus::Completed);
    insert_clean_verdict(&db, &item.id, &finished_review.id, "head");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET ci_required_state = NULL, ci_required_detail = NULL WHERE id = ?1",
            [&item.id],
        )
        .unwrap();

    let runtime = wait(&db, &product.id, &item.id);
    assert_eq!(
        runtime.dispatch_wait_reason.as_deref(),
        Some(DISPATCH_WAIT_REASON_REVIEW_COMPLETE)
    );
    assert_eq!(
        runtime.dispatch_wait_label.as_deref(),
        Some(dispatch_wait_phrase(DISPATCH_WAIT_REASON_REVIEW_COMPLETE).as_str())
    );
}

#[test]
fn unknown_ci_does_not_block_review_complete() {
    let db = db();
    let product = create_test_product(&db);
    let item = in_review_item(&db, &product.id, "clean unknown ci");
    complete_implementation(&db, &item.id);
    let finished_review = pending_review(&db, &item.id, ExecutionStatus::Completed);
    insert_clean_verdict(&db, &item.id, &finished_review.id, "head");
    set_ci(&db, &item.id, "unknown", None);

    let runtime = wait(&db, &product.id, &item.id);
    assert_eq!(
        runtime.dispatch_wait_reason.as_deref(),
        Some(DISPATCH_WAIT_REASON_REVIEW_COMPLETE)
    );
    assert_eq!(
        runtime.dispatch_wait_label.as_deref(),
        Some(dispatch_wait_phrase(DISPATCH_WAIT_REASON_REVIEW_COMPLETE).as_str())
    );
}

#[test]
fn pending_ci_is_waiting_on_ci() {
    let db = db();
    let product = create_test_product(&db);
    let item = in_review_item(&db, &product.id, "clean pending ci");
    complete_implementation(&db, &item.id);
    let finished_review = pending_review(&db, &item.id, ExecutionStatus::Completed);
    insert_clean_verdict(&db, &item.id, &finished_review.id, "head");
    set_ci(&db, &item.id, "pending", Some(r#"[{"name":"bazel-build-test"}]"#));

    let runtime = wait(&db, &product.id, &item.id);
    assert_eq!(
        runtime.dispatch_wait_reason.as_deref(),
        Some(DISPATCH_WAIT_REASON_REVIEW_COMPLETE)
    );
    assert_eq!(
        runtime.dispatch_wait_label.as_deref(),
        Some("Waiting on CI (bazel-build-test)")
    );
}

#[test]
fn cleared_focus_keeps_the_recorded_focus_phrase() {
    let db = db();
    let product = create_test_product(&db);
    focus_on_named_project(&db, &product.id, "Other Project");
    let item = in_review_item(&db, &product.id, "focus cleared before rewrite");
    complete_implementation(&db, &item.id);
    set_ci(&db, &item.id, "success", None);
    let review = pending_review(&db, &item.id, ExecutionStatus::Ready);
    db.set_dispatch_wait_reason(&review.id, DISPATCH_WAIT_REASON_FOCUS_MODE)
        .unwrap();
    db.save_dispatch_focus(&DispatchFocus::default()).unwrap();

    let runtime = wait(&db, &product.id, &item.id);
    assert_eq!(
        runtime.dispatch_wait_reason.as_deref(),
        Some(DISPATCH_WAIT_REASON_FOCUS_MODE)
    );
    assert_eq!(
        runtime.dispatch_wait_label.as_deref(),
        Some(dispatch_wait_phrase(DISPATCH_WAIT_REASON_FOCUS_MODE).as_str())
    );
    assert!(
        !runtime
            .dispatch_wait_label
            .as_deref()
            .unwrap_or("")
            .contains("another project"),
        "inactive focus must not invent a project name"
    );
}

#[test]
fn review_on_a_revision_reads_ci_from_the_owner() {
    let db = db();
    let product = create_test_product(&db);
    let owner = in_review_item(&db, &product.id, "owner with running ci");
    complete_implementation(&db, &owner.id);
    set_ci(&db, &owner.id, "in_progress", Some(r#"[{"name":"bazel-build-test"}]"#));
    let revision = in_review_revision(&db, &product.id, &owner.id, "revision of owner");
    set_ci(&db, &revision.id, "success", None);
    pending_review(&db, &revision.id, ExecutionStatus::Running);

    let runtime = wait(&db, &product.id, &revision.id);
    assert_eq!(
        runtime.dispatch_wait_reason.as_deref(),
        Some(DISPATCH_WAIT_REASON_REVIEW_BATCH)
    );
    assert_eq!(
        runtime.dispatch_wait_label.as_deref(),
        Some("Waiting on CI (bazel-build-test) and an AI review of the latest push")
    );
}

#[test]
fn ready_review_on_a_revision_reads_owner_ci_while_focus_held() {
    let db = db();
    let product = create_test_product(&db);
    focus_on_named_project(&db, &product.id, "Other Project");
    let owner = in_review_item(&db, &product.id, "owner with pending ci");
    complete_implementation(&db, &owner.id);
    set_ci(&db, &owner.id, "in_progress", Some(r#"[{"name":"bazel-build-test"}]"#));
    let revision = in_review_revision(&db, &product.id, &owner.id, "held revision review");
    set_ci(&db, &revision.id, "success", None);
    let review = pending_review(&db, &revision.id, ExecutionStatus::Ready);
    db.set_dispatch_wait_reason(&review.id, DISPATCH_WAIT_REASON_FOCUS_MODE)
        .unwrap();

    let runtime = wait(&db, &product.id, &revision.id);
    assert_eq!(
        runtime.dispatch_wait_reason.as_deref(),
        Some(DISPATCH_WAIT_REASON_FOCUS_MODE)
    );
    let expected = review_head_wait_label(
        Some(&["bazel-build-test".to_owned()]),
        ReviewHeadReview::FocusHeld {
            names: vec!["Other Project".to_owned()],
        },
    );
    assert_eq!(runtime.dispatch_wait_label.as_deref(), Some(expected.as_str()));
    let display = runtime
        .queued_display
        .as_ref()
        .map(|display| display.text.as_str())
        .expect("a ready review still has a queued display");
    assert!(
        display == expected || display.starts_with(&expected),
        "queued display {display:?} should carry {expected}"
    );
}

#[test]
fn held_active_revision_names_the_focus_held_review_on_its_owner() {
    let db = db();
    let product = create_test_product(&db);
    focus_on_named_project(&db, &product.id, "Other Project");
    let owner = in_review_item(&db, &product.id, "owner with a held review");
    complete_implementation(&db, &owner.id);
    set_ci(&db, &owner.id, "success", None);
    let revision = in_review_revision(&db, &product.id, &owner.id, "revision held active");
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'active' WHERE id = ?1", [&revision.id])
        .unwrap();
    db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(&revision.id)
            .kind(ExecutionKind::RevisionImplementation)
            .status(ExecutionStatus::Completed)
            .build(),
    )
    .unwrap();
    let review = pending_review(&db, &owner.id, ExecutionStatus::Ready);
    db.set_dispatch_wait_reason(&review.id, DISPATCH_WAIT_REASON_FOCUS_MODE)
        .unwrap();

    let runtime = wait(&db, &product.id, &revision.id);
    assert_eq!(
        runtime.dispatch_wait_reason.as_deref(),
        Some(DISPATCH_WAIT_REASON_FOCUS_MODE)
    );
    assert_eq!(
        runtime.dispatch_wait_label.as_deref(),
        Some("Waiting on focus — AI review held while focus is on Other Project")
    );
}

#[test]
fn focus_held_post_merge_review_keeps_the_focus_mode_reason() {
    let db = db();
    let product = create_test_product(&db);
    focus_on_named_project(&db, &product.id, "Other Project");
    let item = in_review_item(&db, &product.id, "merged item with a post-merge review");
    complete_implementation(&db, &item.id);
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&item.id])
        .unwrap();
    let review = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&item.id)
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    db.set_dispatch_wait_reason(&review.id, DISPATCH_WAIT_REASON_FOCUS_MODE)
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO pr_review_batches(id,cycle_root_id,base_sha,classification_json,created_at,phase,pr_number,pr_url,status,target_sha,updated_at)
             VALUES ('post-batch',?1,'base','{}','1','post_merge',7,'https://github.com/test/repo/pull/7','collecting','merged','1')",
            [&item.id],
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO pr_review_batch_members(id,batch_id,attempt,created_at,provider_effort,requested_driver,resolved_model,role,status,updated_at,execution_id)
             VALUES ('post-member','post-batch',1,'1','medium','claude','synthetic','supervisor','pending','1',?1)",
            [&review.id],
        )
        .unwrap();

    let runtime = db.get_task_runtime(&item.id).unwrap();
    assert_eq!(
        runtime.dispatch_wait_reason.as_deref(),
        Some(DISPATCH_WAIT_REASON_FOCUS_MODE)
    );
    assert!(
        db.list_unexplained_dispatch_waits()
            .unwrap()
            .iter()
            .all(|wait| wait.work_item_id != item.id),
        "a focus-held post-merge review is explained"
    );
}

/// Read `work_item_id`'s runtime through a retained board cache and assert it
/// equals the uncached projection. Returns `(reason, label, epoch)`, where
/// `epoch` is the item's `board_runtime_epoch`, so a test can prove the input
/// it changed is one the epoch does not version.
fn cached_wait(
    db: &WorkDb,
    cache: &crate::board_caches::BoardCaches,
    product_id: &str,
    work_item_id: &str,
) -> (Option<String>, Option<String>, i64) {
    use boss_metrics::population_timing::PopulationTrace;
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let mut trace = PopulationTrace::new(product_id.to_owned(), "req", Some(1), std::time::Instant::now());
    let cached = db.get_work_tree_cached_at(product_id, &mut trace, cache, now).unwrap();
    let plain = db.get_work_tree_at(product_id, now).unwrap();
    let pick = |tree: &WorkTree| {
        let runtime = tree
            .task_runtimes
            .iter()
            .find(|runtime| runtime.work_item_id == work_item_id)
            .expect("runtime on the board");
        (
            runtime.dispatch_wait_reason.clone(),
            runtime.dispatch_wait_label.clone(),
            runtime.queued_display.as_ref().map(|display| display.text.clone()),
        )
    };
    let (reason, label, display) = pick(&cached);
    assert_eq!(
        (reason.clone(), label.clone(), display),
        pick(&plain),
        "cached caption diverged from the uncached projection"
    );
    let epoch = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT COALESCE((SELECT epoch FROM board_runtime_epoch WHERE work_item_id = ?1), 0)",
            [work_item_id],
            |row| row.get(0),
        )
        .unwrap();
    (reason, label, epoch)
}

#[test]
fn earlier_head_focus_held_caption_follows_a_verdict_through_the_board_cache() {
    let db = db();
    let cache = crate::board_caches::BoardCaches::default();
    let product = create_test_product(&db);
    focus_on_named_project(&db, &product.id, "Other Project");
    let item = in_review_item(&db, &product.id, "held review on an earlier head");
    complete_implementation(&db, &item.id);
    set_ci(&db, &item.id, "success", None);
    // The finished review comes first so the held ready review stays the
    // item's latest execution and the cached queued wait names it.
    let finished = pending_review(&db, &item.id, ExecutionStatus::Completed);
    let review = pending_review(&db, &item.id, ExecutionStatus::Ready);
    attach_live_batch(&db, &item.id, &review.id, "head", "old");
    db.set_dispatch_wait_reason(&review.id, DISPATCH_WAIT_REASON_FOCUS_MODE)
        .unwrap();
    set_head(&db, &item.id, "new-head");

    let (_, before, _) = cached_wait(&db, &cache, &product.id, &item.id);
    // Warm the cache, then add only a verdict at the new head.
    cached_wait(&db, &cache, &product.id, &item.id);
    let (_, _, epoch_settled) = cached_wait(&db, &cache, &product.id, &item.id);
    insert_clean_verdict(&db, &item.id, &finished.id, "new-head");
    let (reason, after, epoch_after) = cached_wait(&db, &cache, &product.id, &item.id);

    assert_eq!(epoch_settled, epoch_after, "the verdict write must not move the epoch");
    assert_ne!(before, after, "the caption must follow the verdict");
    assert_eq!(reason.as_deref(), Some(DISPATCH_WAIT_REASON_REVIEW_COMPLETE));
    assert_eq!(
        after.as_deref(),
        Some(dispatch_wait_phrase(DISPATCH_WAIT_REASON_REVIEW_COMPLETE).as_str())
    );
}

#[test]
fn focus_change_caption_follows_the_focus_through_the_board_cache() {
    let db = db();
    let cache = crate::board_caches::BoardCaches::default();
    let product = create_test_product(&db);
    focus_on_named_project(&db, &product.id, "Other Project");
    let item = in_review_item(&db, &product.id, "held review whose focus changes");
    complete_implementation(&db, &item.id);
    set_ci(&db, &item.id, "success", None);
    let review = pending_review(&db, &item.id, ExecutionStatus::Ready);
    db.set_dispatch_wait_reason(&review.id, DISPATCH_WAIT_REASON_FOCUS_MODE)
        .unwrap();
    let focused = db.load_dispatch_focus().unwrap();

    // Clear focus first so the recorded hold is what the cache would retain.
    db.save_dispatch_focus(&DispatchFocus::default()).unwrap();
    let (reason, cleared, epoch_cleared) = cached_wait(&db, &cache, &product.id, &item.id);
    cached_wait(&db, &cache, &product.id, &item.id);
    assert_eq!(reason.as_deref(), Some(DISPATCH_WAIT_REASON_FOCUS_MODE));
    assert_eq!(
        cleared.as_deref(),
        Some(dispatch_wait_phrase(DISPATCH_WAIT_REASON_FOCUS_MODE).as_str())
    );

    db.save_dispatch_focus(&focused).unwrap();
    let (reason, held, epoch_held) = cached_wait(&db, &cache, &product.id, &item.id);

    assert_eq!(epoch_cleared, epoch_held, "a focus change must not move the epoch");
    assert_eq!(reason.as_deref(), Some(DISPATCH_WAIT_REASON_FOCUS_MODE));
    assert_eq!(
        held.as_deref(),
        Some("Waiting on focus — AI review held while focus is on Other Project")
    );
}

fn poll_ci(db: &WorkDb, id: &str, state: &str, detail: Option<&str>) -> bool {
    db.update_task_pr_poll_state(
        id,
        crate::PrPollStateInput {
            ci_required_state: state,
            review_required_state: "approved",
            ci_required_detail: detail,
            pr_head_sha: Some("head"),
            ..Default::default()
        },
    )
    .unwrap()
    .changed
}

fn stored_ci_detail(db: &WorkDb, id: &str) -> Option<String> {
    db.connect()
        .unwrap()
        .query_row("SELECT ci_required_detail FROM tasks WHERE id = ?1", [id], |row| {
            row.get(0)
        })
        .unwrap()
}

fn set_pr_head_before(db: &WorkDb, execution_id: &str, sha: Option<&str>) {
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET pr_head_before = ?2 WHERE id = ?1",
            params![execution_id, sha],
        )
        .unwrap();
}

fn assert_caption(runtime: &TaskRuntime, code: &str, label: &str) {
    assert_eq!(runtime.dispatch_wait_reason.as_deref(), Some(code), "{label}");
    assert_eq!(runtime.dispatch_wait_label.as_deref(), Some(label));
    if let Some(display) = &runtime.queued_display {
        assert!(
            display.text == label
                || display.text.starts_with(label)
                || display.text.starts_with(&format!("Queued — {label}")),
            "queued display {:?} should carry {label}",
            display.text
        );
    }
}

#[test]
fn in_progress_poll_updates_stored_names_and_review_caption() {
    let db = db();
    let product = create_test_product(&db);
    let item = in_review_item(&db, &product.id, "poll writes outstanding names");
    complete_implementation(&db, &item.id);
    let finished = pending_review(&db, &item.id, ExecutionStatus::Completed);
    insert_clean_verdict(&db, &item.id, &finished.id, "head");

    let both = r#"[{"name":"bazel-build-test"},{"name":"checks"}]"#;
    let one = r#"[{"name":"bazel-build-test"}]"#;
    let fail = r#"[{"name":"bazel-build-test","conclusion":"FAILURE"}]"#;

    assert!(poll_ci(&db, &item.id, "in_progress", None));
    assert_eq!(stored_ci_detail(&db, &item.id), None);
    assert_caption(
        &wait(&db, &product.id, &item.id),
        DISPATCH_WAIT_REASON_REVIEW_COMPLETE,
        "Waiting on CI",
    );

    assert!(
        poll_ci(&db, &item.id, "in_progress", Some(both)),
        "NULL → named outstanding checks must write"
    );
    assert_eq!(stored_ci_detail(&db, &item.id).as_deref(), Some(both));
    assert_caption(
        &wait(&db, &product.id, &item.id),
        DISPATCH_WAIT_REASON_REVIEW_COMPLETE,
        "Waiting on CI (bazel-build-test, checks)",
    );

    assert!(
        poll_ci(&db, &item.id, "in_progress", Some(one)),
        "a shrinking outstanding-check set must write"
    );
    assert_eq!(stored_ci_detail(&db, &item.id).as_deref(), Some(one));
    assert_caption(
        &wait(&db, &product.id, &item.id),
        DISPATCH_WAIT_REASON_REVIEW_COMPLETE,
        "Waiting on CI (bazel-build-test)",
    );

    assert!(poll_ci(&db, &item.id, "fail", Some(fail)));
    assert_eq!(
        stored_ci_detail(&db, &item.id).as_deref(),
        Some(fail),
        "failing-only consumers still see conclusion-bearing detail"
    );
    assert_caption(
        &wait(&db, &product.id, &item.id),
        DISPATCH_WAIT_REASON_REVIEW_COMPLETE,
        dispatch_wait_phrase(DISPATCH_WAIT_REASON_REVIEW_COMPLETE).as_str(),
    );
}

#[test]
fn null_head_legacy_focus_held_does_not_outrank_current_head_review() {
    let db = db();
    let product = create_test_product(&db);
    focus_on_named_project(&db, &product.id, "Other Project");
    let item = in_review_item(&db, &product.id, "null-head legacy beside current");
    complete_implementation(&db, &item.id);
    set_ci(&db, &item.id, "success", None);
    let stale = pending_review(&db, &item.id, ExecutionStatus::Ready);
    db.set_dispatch_wait_reason(&stale.id, DISPATCH_WAIT_REASON_FOCUS_MODE)
        .unwrap();
    set_pr_head_before(&db, &stale.id, None);
    let current = pending_review(&db, &item.id, ExecutionStatus::Running);
    attach_live_batch(&db, &item.id, &current.id, "head", "current");

    let runtime = wait(&db, &product.id, &item.id);
    assert_eq!(runtime.execution_status, Some(ExecutionStatus::Running));
    assert_caption(
        &runtime,
        DISPATCH_WAIT_REASON_REVIEW_BATCH,
        dispatch_wait_phrase(DISPATCH_WAIT_REASON_REVIEW_BATCH).as_str(),
    );
}

#[test]
fn old_head_ready_owner_review_uses_revision_current_head_caption() {
    let db = db();
    let product = create_test_product(&db);
    focus_on_named_project(&db, &product.id, "Other Project");
    let owner = in_review_item(&db, &product.id, "owner old-head ready");
    complete_implementation(&db, &owner.id);
    set_ci(&db, &owner.id, "success", None);
    let stale = pending_review(&db, &owner.id, ExecutionStatus::Ready);
    db.set_dispatch_wait_reason(&stale.id, DISPATCH_WAIT_REASON_FOCUS_MODE)
        .unwrap();
    set_pr_head_before(&db, &stale.id, Some("old-head"));
    let revision = in_review_revision(&db, &product.id, &owner.id, "current-head review");
    let current = pending_review(&db, &revision.id, ExecutionStatus::Running);
    attach_live_batch(&db, &owner.id, &current.id, "head", "current");

    let runtime = wait(&db, &product.id, &owner.id);
    assert_eq!(runtime.execution_status, Some(ExecutionStatus::Ready));
    assert_caption(
        &runtime,
        DISPATCH_WAIT_REASON_REVIEW_BATCH,
        dispatch_wait_phrase(DISPATCH_WAIT_REASON_REVIEW_BATCH).as_str(),
    );
}

#[test]
fn running_ci_remediation_is_not_a_review_wait_under_newer_cancelled_review() {
    let db = db();
    let product = create_test_product(&db);
    let item = in_review_item(&db, &product.id, "ci fix under cancelled review");
    complete_implementation(&db, &item.id);
    set_ci(&db, &item.id, "success", None);
    let live = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&item.id)
                .kind(ExecutionKind::CiRemediation)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(&item.id)
            .kind(ExecutionKind::PrReview)
            .status(ExecutionStatus::Cancelled)
            .build(),
    )
    .unwrap();

    let runtime = wait(&db, &product.id, &item.id);
    assert_eq!(runtime.execution_id.as_deref(), Some(live.id.as_str()));
    assert_eq!(runtime.execution_status, Some(ExecutionStatus::Running));
    assert_eq!(runtime.dispatch_wait_reason, None);
}

#[test]
fn running_review_keeps_review_caption_under_newer_progression() {
    let db = db();
    let product = create_test_product(&db);
    let item = in_review_item(&db, &product.id, "review under progression");
    complete_implementation(&db, &item.id);
    set_ci(&db, &item.id, "success", None);
    let review = pending_review(&db, &item.id, ExecutionStatus::Running);
    db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(&item.id)
            .kind(ExecutionKind::Progression)
            .status(ExecutionStatus::Running)
            .build(),
    )
    .unwrap();

    let runtime = wait(&db, &product.id, &item.id);
    assert_eq!(runtime.execution_id.as_deref(), Some(review.id.as_str()));
    assert_eq!(runtime.execution_status, Some(ExecutionStatus::Running));
    assert_caption(
        &runtime,
        DISPATCH_WAIT_REASON_REVIEW_BATCH,
        dispatch_wait_phrase(DISPATCH_WAIT_REASON_REVIEW_BATCH).as_str(),
    );
}
