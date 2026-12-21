//! Post-merge follow-up whose findings target the origin PR's title or
//! description: verified origin-text completion without a new PR.

use super::*;
use crate::work::{PrSourceCapturePersistOutcome, PrSourceCaptureTrigger};
use boss_protocol::CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX;

const ORIGIN_PR_NUMBER: i64 = 5253;
const ORIGIN_PR: &str = "https://github.com/spinyfin/mono/pull/5253";
const REVIEWED_TITLE: &str = "Extract reporting RPC owners";
const REVIEWED_BODY: &str = "The owner decided this extraction adds no guard.\nKeep this.";
const EDITED_BODY: &str = "This extraction adds no compilation-budget or ownership-growth guard.\nKeep this.";

fn description_only_brief() -> String {
    format!(
        "**Provenance:** these findings were found in post-merge review of {ORIGIN_PR}.\n\
         \n\
         ### [low] PR body narrates owner decisions instead of describing the change\n\
         **File:** `PR description`  \n\
         **Category:** agent_isms\n\
         \n\
         Replace the paragraph with \"This extraction adds no compilation-budget or ownership-growth guard.\" or delete it.\n"
    )
}

fn mixed_brief() -> String {
    format!(
        "{}\n\
         ### [medium] Off-by-one in the bound\n\
         **File:** `src/lib.rs`  \n\
         **Category:** correctness\n\
         \n\
         Fix the exclusive bound.\n",
        description_only_brief()
    )
}

fn task_row(db: &WorkDb, id: &str) -> boss_protocol::Task {
    match db.get_work_item(id).unwrap() {
        WorkItem::Task(t) | WorkItem::Chore(t) => t,
        other => panic!("expected a task row, got {other:?}"),
    }
}

fn persist_reviewed_capture(db: &WorkDb, origin_id: &str) {
    let mut packet = source_capture_packet(ORIGIN_PR, "base", "head");
    packet.title = REVIEWED_TITLE.to_owned();
    packet.body = Some(REVIEWED_BODY.to_owned());
    match db
        .persist_pr_review_guide_source_capture(origin_id, 1, PrSourceCaptureTrigger::Creation, &packet)
        .unwrap()
    {
        PrSourceCapturePersistOutcome::Stored(_) => {}
        other => panic!("source capture must persist, got {other:?}"),
    }
}

async fn live_origin(title: &str, body: &str) -> Arc<StubBranchVerifier> {
    let verifier = StubBranchVerifier::ok("boss/test");
    verifier.set_title(Ok(title.to_owned())).await;
    verifier.set_body(Ok(body.to_owned())).await;
    verifier
}

/// Post-merge follow-up chore plus a started execution, with the origin
/// work item's source capture holding the reviewed title/body.
fn metadata_followup_fixture(workspace_path: &Path, description: String) -> (TempDir, Arc<WorkDb>, String, String) {
    let dir = tempdir().unwrap();
    let db = Arc::new(WorkDb::open(dir.path().join("boss.db")).unwrap());
    let product = create_test_product(&db);
    let origin = create_test_chore(&db, product.id.clone(), "Extract reporting RPC owners");
    persist_reviewed_capture(&db, &origin.id);
    let followup = db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(product.id.clone())
                .name("Address post-merge review findings")
                .maybe_description(Some(description))
                .maybe_kind_override(Some(TaskKind::Followup))
                .maybe_origin_pr_number(Some(ORIGIN_PR_NUMBER))
                .maybe_origin_task_short_id(origin.short_id)
                .created_via(format!("{CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX}prp_fixture"))
                .build(),
        )
        .unwrap();
    assert_eq!(followup.kind, TaskKind::Followup);
    assert!(
        followup.created_via.starts_with(CREATED_VIA_PR_REVIEW_PREFIX),
        "created_via={}",
        followup.created_via
    );
    let execution = create_ready_chore_execution(&db, followup.id.clone());
    let (execution, run) = db
        .start_execution_run(
            &execution.id,
            "worker-1",
            "mono",
            "lease-1",
            "mono-agent-001",
            workspace_path.to_str().unwrap(),
        )
        .unwrap();
    finish_run_worker_pane_alive(&db, &execution.id, &run.id, Some("spawned worker pane"));
    (dir, db, followup.id, execution.id)
}

fn harness_flags(path: &Path) -> Arc<crate::feature_flags::FeatureFlagsStore> {
    Arc::new(crate::feature_flags::FeatureFlagsStore::with_registries(
        path.join("feature-flags.toml"),
        crate::feature_flags::REGISTRY
            .iter()
            .cloned()
            .map(|mut spec| {
                if matches!(
                    spec.name,
                    "worker_terminal_protocol"
                        | "worker_proposals"
                        | "run_done_proposals_seam"
                        | "pr_created_proposals_seam"
                ) {
                    spec.default_enabled = false;
                }
                spec
            })
            .collect(),
        crate::feature_flags::EXPERIMENT_REGISTRY.clone(),
    ))
}

/// Description-only follow-up: after the engine verifies the origin PR
/// text changed, `no-changes-needed` closes the chore without a new PR.
#[tokio::test]
async fn description_only_followup_completes_after_verified_origin_edit() {
    let workspace = tempdir().unwrap();
    let (_dir, db, followup_id, execution_id) = metadata_followup_fixture(workspace.path(), description_only_brief());
    declare_no_changes_needed(&db, &execution_id);

    let TestHarness {
        handler, cube, pane, ..
    } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let handler = handler.with_branch_verifier(live_origin(REVIEWED_TITLE, EDITED_BODY).await);

    let outcome = handler.on_stop(&execution_id).await;
    assert!(
        matches!(&outcome, StopOutcome::NoChangesNeeded { work_item_id } if work_item_id == &followup_id),
        "verified origin-PR edit must close without a follow-up PR; got {outcome:?}"
    );

    let execution = db.get_execution(&execution_id).unwrap();
    assert_eq!(execution.status, ExecutionStatus::Completed);
    assert!(execution.finished_at.is_some());
    assert!(execution.cube_lease_id.is_none());
    assert_eq!(cube.release_calls.lock().await.as_slice(), ["lease-1"]);
    assert_eq!(pane.calls.lock().await.as_slice(), [execution_id.as_str()]);

    let followup = task_row(&db, &followup_id);
    assert_eq!(followup.status, TaskStatus::Done);
    assert!(followup.pr_url.is_none(), "must not bind the origin PR or invent one");
}

/// Same description-only follow-up: `delivered` without a new PR is
/// accepted once the origin text verifies.
#[tokio::test]
async fn description_only_followup_delivered_without_pr_completes_after_verified_edit() {
    let workspace = tempdir().unwrap();
    let (_dir, db, followup_id, execution_id) = metadata_followup_fixture(workspace.path(), description_only_brief());
    declare_delivered(&db, &execution_id);

    let TestHarness { handler, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let handler = handler.with_branch_verifier(live_origin(REVIEWED_TITLE, EDITED_BODY).await);

    let outcome = handler
        .finalize_declared_run_done(&execution_id, boss_protocol::RunDoneOutcome::Delivered)
        .await;
    assert!(
        matches!(&outcome, StopOutcome::NoChangesNeeded { work_item_id } if work_item_id == &followup_id),
        "verified delivered-without-PR must close; got {outcome:?}"
    );
    assert_eq!(
        db.get_execution(&execution_id).unwrap().status,
        ExecutionStatus::Completed
    );
    let followup = task_row(&db, &followup_id);
    assert_eq!(followup.status, TaskStatus::Done);
    assert!(followup.pr_url.is_none());
}

/// Unchanged origin title/body refuses the declaration; the worker stays
/// live and must declare again after editing.
#[tokio::test]
async fn description_only_followup_is_refused_when_origin_text_is_unchanged() {
    let workspace = tempdir().unwrap();
    let (_dir, db, followup_id, execution_id) = metadata_followup_fixture(workspace.path(), description_only_brief());
    declare_no_changes_needed(&db, &execution_id);

    let TestHarness { handler, probes, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let handler = handler.with_branch_verifier(live_origin(REVIEWED_TITLE, REVIEWED_BODY).await);

    let outcome = handler.on_stop(&execution_id).await;
    assert_eq!(outcome, StopOutcome::AwaitingInput, "{outcome:?}");

    let execution = db.get_execution(&execution_id).unwrap();
    assert_ne!(execution.status, ExecutionStatus::Completed);
    assert_ne!(execution.status, ExecutionStatus::Failed);
    assert_eq!(
        db.execution_run_done_outcome(&execution_id).unwrap(),
        None,
        "refused declaration must be consumed so the worker re-declares after editing"
    );

    let queued = probes.snapshot();
    assert_eq!(queued.len(), 1, "{queued:?}");
    assert!(
        queued[0].1.contains("propose done --outcome no-changes-needed"),
        "refusal probe must name the typed declaration:\n{}",
        queued[0].1
    );
    assert!(
        queued[0].1.contains("propose wait"),
        "refusal probe must name propose wait:\n{}",
        queued[0].1
    );
    assert!(
        queued[0].1.contains("gh pr edit"),
        "refusal probe must tell the worker to edit the merged PR:\n{}",
        queued[0].1
    );
    assert_eq!(task_row(&db, &followup_id).status, TaskStatus::Active);
}

/// Mixed follow-up: code findings still require a follow-up PR. A
/// `no-changes-needed` declaration is refused even when the origin
/// description was edited.
#[tokio::test]
async fn mixed_followup_no_changes_needed_is_refused() {
    let workspace = tempdir().unwrap();
    let (_dir, db, followup_id, execution_id) = metadata_followup_fixture(workspace.path(), mixed_brief());
    declare_no_changes_needed(&db, &execution_id);

    let TestHarness { handler, probes, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let handler = handler.with_branch_verifier(live_origin(REVIEWED_TITLE, EDITED_BODY).await);

    let outcome = handler.on_stop(&execution_id).await;
    assert_eq!(outcome, StopOutcome::AwaitingInput, "{outcome:?}");
    assert_ne!(
        db.get_execution(&execution_id).unwrap().status,
        ExecutionStatus::Completed
    );
    assert_ne!(db.get_execution(&execution_id).unwrap().status, ExecutionStatus::Failed);

    let queued = probes.snapshot();
    assert_eq!(queued.len(), 1, "{queued:?}");
    assert!(
        queued[0].1.contains("cube pr create"),
        "mixed refusal must tell the worker to open a follow-up PR:\n{}",
        queued[0].1
    );
    assert!(
        queued[0].1.contains("propose done --outcome no-changes-needed"),
        "mixed probe must still name the typed declaration:\n{}",
        queued[0].1
    );
    let followup = task_row(&db, &followup_id);
    assert_ne!(followup.status, TaskStatus::Done);
    assert!(followup.pr_url.is_none());
}

/// Mixed follow-up: `delivered` with no PR on this execution's branch is
/// refused. The run stays live so the worker can open the code-finding PR.
#[tokio::test]
async fn mixed_followup_delivered_without_pr_still_requires_a_pr() {
    let workspace = tempdir().unwrap();
    let (_dir, db, followup_id, execution_id) = metadata_followup_fixture(workspace.path(), mixed_brief());
    declare_delivered(&db, &execution_id);

    let TestHarness { handler, probes, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let handler = handler.with_branch_verifier(live_origin(REVIEWED_TITLE, EDITED_BODY).await);

    let outcome = handler
        .finalize_declared_run_done(&execution_id, boss_protocol::RunDoneOutcome::Delivered)
        .await;
    assert_eq!(outcome, StopOutcome::AwaitingInput, "{outcome:?}");
    let execution = db.get_execution(&execution_id).unwrap();
    assert_ne!(execution.status, ExecutionStatus::Completed);
    assert_ne!(execution.status, ExecutionStatus::Failed);
    assert_eq!(db.execution_run_done_outcome(&execution_id).unwrap(), None);

    let queued = probes.snapshot();
    assert_eq!(queued.len(), 1, "{queued:?}");
    assert!(
        queued[0].1.contains("cube pr create"),
        "mixed delivered-without-PR must require a follow-up PR:\n{}",
        queued[0].1
    );
    assert_eq!(task_row(&db, &followup_id).pr_url, None);
}

/// Flag off restores the previous delivered-without-PR failure for a
/// description-only follow-up.
#[tokio::test]
async fn flag_off_restores_delivered_without_pr_failure() {
    let workspace = tempdir().unwrap();
    let (_dir, db, followup_id, execution_id) = metadata_followup_fixture(workspace.path(), description_only_brief());
    declare_delivered(&db, &execution_id);

    let flags = harness_flags(workspace.path());
    flags
        .set(
            boss_feature_flags::POST_MERGE_PR_METADATA_FOLLOWUP_COMPLETION_FLAG,
            false,
        )
        .unwrap();

    let TestHarness { handler, cube, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let handler = handler
        .with_branch_verifier(live_origin(REVIEWED_TITLE, EDITED_BODY).await)
        .with_feature_flags(flags);

    let outcome = handler
        .finalize_declared_run_done(&execution_id, boss_protocol::RunDoneOutcome::Delivered)
        .await;
    assert!(
        matches!(outcome, StopOutcome::RunDoneDeclaredWithoutDelivery { .. }),
        "flag off must keep the old delivered-without-PR failure; got {outcome:?}"
    );
    assert_eq!(db.get_execution(&execution_id).unwrap().status, ExecutionStatus::Failed);
    assert_eq!(task_row(&db, &followup_id).status, TaskStatus::Blocked);
    assert_eq!(cube.release_calls.lock().await.as_slice(), ["lease-1"]);
}
