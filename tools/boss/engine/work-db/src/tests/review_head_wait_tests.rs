//! Captions for a Review-lane card name the current PR head's outstanding
//! blockers from engine state: CI, a live AI review, and a focus hold.

use super::*;
use boss_engine_storage_values::dispatch_wait::*;
use boss_protocol::{DispatchFocus, DispatchFocusTargetKind};

fn db() -> WorkDb {
    WorkDb::open(temp_db_path("review-head-wait")).unwrap()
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
    db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(work_item_id)
            .kind(ExecutionKind::PrReview)
            .status(status)
            .build(),
    )
    .unwrap()
}

fn insert_clean_verdict(db: &WorkDb, item_id: &str, execution_id: &str) {
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO pr_review_batches(id,cycle_root_id,base_sha,classification_json,created_at,phase,pr_number,pr_url,status,target_sha,updated_at)
             VALUES (?1,?2,'base','{}','1','pre_merge',7,'https://github.com/test/repo/pull/7','completed','head','1')",
            params![format!("batch-{item_id}"), item_id],
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO pr_review_verdicts(id,execution_id,work_item_id,head_sha,findings_count,revision_warranted,gate_outcome,created_at,batch_id)
             VALUES (?1,?2,?3,'head',0,0,'completed_clean','1',?4)",
            params![
                format!("verdict-{item_id}"),
                execution_id,
                item_id,
                format!("batch-{item_id}")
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
    insert_clean_verdict(&db, &item.id, &finished_review.id);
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
    insert_clean_verdict(&db, &item.id, &finished_review.id);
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
    insert_clean_verdict(&db, &item.id, &finished_review.id);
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
}
