//! Post-merge follow-up whose findings target the origin PR's title or
//! description: verified origin-text completion without a new PR.

use super::*;
use crate::work::{PrSourceCapturePersistOutcome, PrSourceCaptureTrigger};
use boss_protocol::CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX;
use boss_work_db_fixtures::WorkDbFixtures;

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
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    let product = create_test_product(&db);
    let origin = create_test_chore(&db, product.id.clone(), "Extract reporting RPC owners");
    persist_reviewed_capture(&db, &origin.id);
    let followup = db
        .fixture_chore(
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
    db.pin_pr_metadata_followup_baseline(&followup.id, REVIEWED_TITLE, REVIEWED_BODY)
        .unwrap();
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

const OFFENDING_BODY: &str = "The owner decided this extraction adds no guard.\nKeep this extra.";
const QUOTED_OFFENDING: &str = "The owner decided this extraction adds no guard.";
const FOLLOWUP_PR: &str = "https://github.com/spinyfin/mono/pull/9001";

fn quoted_span_brief() -> String {
    format!(
        "**Provenance:** these findings were found in post-merge review of {ORIGIN_PR}.\n\
         \n\
         ### [low] PR body narrates owner decisions instead of describing the change\n\
         **File:** `PR description`  \n\
         **Category:** agent_isms\n\
         \n\
         Remove the sentence \"{QUOTED_OFFENDING}\" from the merged PR body.\n"
    )
}

fn origin_id(db: &WorkDb, followup_id: &str) -> String {
    let task = task_row(db, followup_id);
    db.get_work_item_by_short_id(&task.product_id, task.origin_task_short_id.unwrap())
        .unwrap()
        .unwrap()
        .primary_id()
        .to_owned()
}

fn persist_capture(db: &WorkDb, origin_id: &str, title: &str, body: &str, base: &str, head: &str) {
    let mut packet = source_capture_packet(ORIGIN_PR, base, head);
    packet.title = title.to_owned();
    packet.body = Some(body.to_owned());
    match db
        .persist_pr_review_guide_source_capture(origin_id, 1, PrSourceCaptureTrigger::Creation, &packet)
        .unwrap()
    {
        PrSourceCapturePersistOutcome::Stored(_) => {}
        other => panic!("source capture must persist, got {other:?}"),
    }
}

fn assign_description_finding(db: &WorkDb, origin_id: &str, followup_id: &str) {
    let reviewer = create_ready_chore_execution(db, origin_id);
    let finding = serde_json::json!({
        "id": "C1", "severity": "high", "category": "agent_isms", "confidence": "high",
        "file": "PR description", "title": "PR body narrates owner decisions",
        "detail": "Rewrite the paragraph.", "sources": ["codex-1"]
    });
    let payload = serde_json::json!({"batch_id":"unused", "verdict":{
        "batch_id":"unused", "pr_url": ORIGIN_PR, "target_sha":"reviewed", "phase":"post_merge",
        "summary":"One issue", "revision_warranted":true, "findings":[finding], "contradictions":[]
    }});
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE tasks SET pr_url = ?2 WHERE id = ?1",
        rusqlite::params![origin_id, ORIGIN_PR],
    )
    .unwrap();
    conn.execute(
        "UPDATE work_executions SET pr_url = ?2 WHERE id = ?1",
        rusqlite::params![reviewer.id, ORIGIN_PR],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO worker_proposals (id, execution_id, work_item_id, kind, payload_json, idempotency_key, state, created_at)
         VALUES ('verdict-proposal', ?1, ?2, 'review_verdict', ?3, 'verdict', 'applied', ?4)",
        rusqlite::params![reviewer.id, origin_id, payload.to_string(), crate::work::now_string()],
    )
    .unwrap();
    crate::work::WorkDb::insert_review_verdict_in_tx(
        &conn,
        &reviewer.id,
        origin_id,
        &crate::work::ReviewVerdictInput {
            head_sha: Some("reviewed".into()),
            findings_count: 1,
            revision_warranted: true,
            gate_outcome: crate::work::REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS,
        },
    )
    .unwrap();
    conn.execute(
        "UPDATE pr_review_verdicts SET proposal_id = 'verdict-proposal', revision_task_id = ?1 WHERE execution_id = ?2",
        rusqlite::params![followup_id, reviewer.id],
    )
    .unwrap();
}

/// A real post-merge verdict assignment must not block `propose done` for a
/// description-only follow-up. The engine records not_applicable outcomes.
#[tokio::test]
async fn description_only_followup_with_verdict_assignment_completes_through_propose_done() {
    let workspace = tempdir().unwrap();
    let (_dir, db, followup_id, execution_id) = metadata_followup_fixture(workspace.path(), description_only_brief());
    let origin_id = origin_id(&db, &followup_id);
    assign_description_finding(&db, &origin_id, &followup_id);
    declare_no_changes_needed(&db, &execution_id);

    let TestHarness { handler, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let handler = handler.with_branch_verifier(live_origin(REVIEWED_TITLE, EDITED_BODY).await);
    let outcome = handler.on_stop(&execution_id).await;
    assert!(
        matches!(&outcome, StopOutcome::NoChangesNeeded { work_item_id } if work_item_id == &followup_id),
        "assigned description-only follow-up must complete without a new PR; got {outcome:?}"
    );
    assert!(task_row(&db, &followup_id).pr_url.is_none());
    let ids = db.assigned_review_finding_ids(&execution_id).unwrap();
    assert_eq!(ids, vec!["C1".to_owned()]);
    let verdict_id: String = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT id FROM pr_review_verdicts WHERE revision_task_id = ?1",
            rusqlite::params![followup_id],
            |row| row.get(0),
        )
        .unwrap();
    let outcomes = db.review_finding_outcomes(&verdict_id).unwrap();
    assert!(
        outcomes
            .iter()
            .any(|proposal| proposal.state == boss_protocol::ProposalState::Applied),
        "verified completion must record applied review outcomes; got {outcomes:?}"
    );
}

/// A stale guide capture must not let an unedited origin PR pass.
#[tokio::test]
async fn stale_guide_capture_does_not_accept_unedited_origin() {
    let workspace = tempdir().unwrap();
    let (_dir, db, followup_id, execution_id) = metadata_followup_fixture(workspace.path(), description_only_brief());
    let origin_id = origin_id(&db, &followup_id);
    persist_capture(
        &db,
        &origin_id,
        REVIEWED_TITLE,
        "older capture body",
        "old-base",
        "old-head",
    );
    db.connect()
        .unwrap()
        .execute(
            "DELETE FROM pr_metadata_followup_baselines WHERE work_item_id = ?1",
            rusqlite::params![followup_id],
        )
        .unwrap();
    db.pin_pr_metadata_followup_baseline(&followup_id, REVIEWED_TITLE, OFFENDING_BODY)
        .unwrap();
    declare_no_changes_needed(&db, &execution_id);

    let TestHarness { handler, probes, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let handler = handler.with_branch_verifier(live_origin(REVIEWED_TITLE, OFFENDING_BODY).await);
    let outcome = handler.on_stop(&execution_id).await;
    assert_eq!(outcome, StopOutcome::AwaitingInput, "{outcome:?}");
    let queued = probes.snapshot();
    assert!(
        queued[0].1.contains("gh pr edit"),
        "unedited origin must be refused even when a stale capture differs:\n{}",
        queued[0].1
    );
}

/// A capture written during the follow-up must not change the pinned baseline.
#[tokio::test]
async fn capture_change_during_followup_does_not_reject_a_valid_edit() {
    let workspace = tempdir().unwrap();
    let (_dir, db, followup_id, execution_id) = metadata_followup_fixture(workspace.path(), description_only_brief());
    let origin_id = origin_id(&db, &followup_id);
    persist_capture(&db, &origin_id, REVIEWED_TITLE, EDITED_BODY, "later-base", "later-head");
    declare_no_changes_needed(&db, &execution_id);

    let TestHarness { handler, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let handler = handler.with_branch_verifier(live_origin(REVIEWED_TITLE, EDITED_BODY).await);
    let outcome = handler.on_stop(&execution_id).await;
    assert!(
        matches!(&outcome, StopOutcome::NoChangesNeeded { work_item_id } if work_item_id == &followup_id),
        "valid origin edit must still close when a later capture differs; got {outcome:?}"
    );
}

/// Mixed follow-up with a bound PR and no capture: unedited origin is refused.
#[tokio::test]
async fn mixed_bound_pr_unedited_origin_is_refused_without_using_followup_snapshot() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _followup_id, execution_id) = metadata_followup_fixture(workspace.path(), mixed_brief());
    db.set_execution_pr_title_before(&execution_id, "Follow-up PR title")
        .unwrap();
    db.set_execution_pr_body_before(&execution_id, "Follow-up PR body that is not the origin")
        .unwrap();
    declare_delivered(&db, &execution_id);

    let TestHarness { handler, probes, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(Some(FOLLOWUP_PR)));
    let handler = handler.with_branch_verifier(live_origin(REVIEWED_TITLE, REVIEWED_BODY).await);
    let outcome = handler
        .finalize_declared_run_done(&execution_id, boss_protocol::RunDoneOutcome::Delivered)
        .await;
    assert_eq!(outcome, StopOutcome::AwaitingInput, "{outcome:?}");
    let queued = probes.snapshot();
    assert_eq!(queued.len(), 1, "{queued:?}");
    assert!(
        queued[0].1.contains("propose done --outcome delivered"),
        "mixed origin-unedited probe must re-declare delivered:\n{}",
        queued[0].1
    );
    assert!(
        queued[0].1.contains("Keep this follow-up's PR"),
        "mixed origin-unedited probe must keep the follow-up PR:\n{}",
        queued[0].1
    );
    assert!(
        !queued[0].1.contains("Do not open a new PR"),
        "mixed origin-unedited probe must not forbid the existing follow-up PR:\n{}",
        queued[0].1
    );
}

/// Mixed follow-up with a bound PR and a verified origin edit is accepted.
#[tokio::test]
async fn mixed_bound_pr_verified_origin_edit_is_accepted() {
    let workspace = tempdir().unwrap();
    let (_dir, db, followup_id, execution_id) = metadata_followup_fixture(workspace.path(), mixed_brief());
    declare_delivered(&db, &execution_id);

    let TestHarness { handler, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(Some(FOLLOWUP_PR)));
    let handler = handler.with_branch_verifier(live_origin(REVIEWED_TITLE, EDITED_BODY).await);
    let outcome = handler
        .finalize_declared_run_done(&execution_id, boss_protocol::RunDoneOutcome::Delivered)
        .await;
    assert!(
        matches!(
            outcome,
            StopOutcome::PrDetected { .. } | StopOutcome::ReviewerEnqueued { .. }
        ),
        "mixed follow-up with a PR and verified origin edit must proceed; got {outcome:?}"
    );
    assert_eq!(task_row(&db, &followup_id).pr_url.as_deref(), Some(FOLLOWUP_PR));
}

/// An origin body that still contains quoted offending text is refused.
#[tokio::test]
async fn description_only_followup_is_refused_when_quoted_span_remains() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _followup_id, execution_id) = metadata_followup_fixture(workspace.path(), quoted_span_brief());
    db.pin_pr_metadata_followup_baseline(
        &db.get_execution(&execution_id).unwrap().work_item_id,
        REVIEWED_TITLE,
        REVIEWED_BODY,
    )
    .unwrap();
    declare_no_changes_needed(&db, &execution_id);

    let still_quoted = format!("{QUOTED_OFFENDING}\nPlus a new sentence.");
    let TestHarness { handler, probes, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let handler = handler.with_branch_verifier(live_origin(REVIEWED_TITLE, &still_quoted).await);
    let outcome = handler.on_stop(&execution_id).await;
    assert_eq!(outcome, StopOutcome::AwaitingInput, "{outcome:?}");
    assert!(
        probes.snapshot()[0].1.contains("gh pr edit"),
        "quoted span remaining must be refused:\n{}",
        probes.snapshot()[0].1
    );
}

/// Flag off restores the previous chore no-op for `no-changes-needed`.
#[tokio::test]
async fn flag_off_restores_no_changes_needed_without_origin_verification() {
    let workspace = tempdir().unwrap();
    let (_dir, db, followup_id, execution_id) = metadata_followup_fixture(workspace.path(), description_only_brief());
    declare_no_changes_needed(&db, &execution_id);

    let flags = harness_flags(workspace.path());
    flags
        .set(
            boss_feature_flags::POST_MERGE_PR_METADATA_FOLLOWUP_COMPLETION_FLAG,
            false,
        )
        .unwrap();

    let TestHarness { handler, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let handler = handler
        .with_branch_verifier(live_origin(REVIEWED_TITLE, REVIEWED_BODY).await)
        .with_feature_flags(flags);
    let outcome = handler.on_stop(&execution_id).await;
    assert!(
        matches!(&outcome, StopOutcome::NoChangesNeeded { work_item_id } if work_item_id == &followup_id),
        "flag off must keep the old no-changes-needed path; got {outcome:?}"
    );
}

/// A dirty workspace after a verified origin edit must not ask for a new PR.
#[tokio::test]
async fn description_only_followup_dirty_workspace_asks_to_discard_stray_edits() {
    let workspace = tempdir().unwrap();
    let (_dir, db, followup_id, execution_id) = metadata_followup_fixture(workspace.path(), description_only_brief());
    declare_no_changes_needed(&db, &execution_id);

    let TestHarness { handler, probes, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let handler = handler
        .with_branch_verifier(live_origin(REVIEWED_TITLE, EDITED_BODY).await)
        .with_workspace_diff_verifier(StubWorkspaceDiffVerifier::dirty());
    let outcome = handler.on_stop(&execution_id).await;
    assert_eq!(outcome, StopOutcome::AwaitingInput, "{outcome:?}");
    let queued = probes.snapshot();
    assert_eq!(queued.len(), 1, "{queued:?}");
    assert!(
        queued[0].1.contains("Discard stray local edits"),
        "dirty workspace probe must ask to discard stray edits:\n{}",
        queued[0].1
    );
    assert!(
        queued[0].1.contains("Do not open a new PR"),
        "dirty workspace probe must not ask for a follow-up PR:\n{}",
        queued[0].1
    );
    assert!(
        queued[0]
            .1
            .contains("Why it was refused: the workspace still contains uncommitted or unpublished changes"),
        "the refusal must give its reason:\n{}",
        queued[0].1
    );
    assert_eq!(db.execution_run_done_outcome(&execution_id).unwrap(), None);
    assert!(db.owed_nudge(&execution_id).unwrap().is_some());
    assert_eq!(task_row(&db, &followup_id).status, TaskStatus::Active);
}

/// A missing pinned baseline can never verify: the engine consumes the
/// declaration, files an open attention item carrying the reason, leaves the
/// follow-up unparked/visible, and suppresses re-nudging while the item is open.
#[tokio::test]
async fn missing_pinned_baseline_files_attention_without_parking_or_probing() {
    let workspace = tempdir().unwrap();
    let (_dir, db, followup_id, execution_id) = metadata_followup_fixture(workspace.path(), description_only_brief());
    delete_baseline(&db, &followup_id);
    db.set_execution_pr_title_before(&execution_id, REVIEWED_TITLE).unwrap();
    db.set_execution_pr_body_before(&execution_id, REVIEWED_BODY).unwrap();
    declare_no_changes_needed(&db, &execution_id);

    let TestHarness { handler, probes, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let handler = handler.with_branch_verifier(live_origin(REVIEWED_TITLE, EDITED_BODY).await);
    let outcome = handler.on_stop(&execution_id).await;
    assert!(
        matches!(outcome, StopOutcome::EscalationPending { .. }),
        "expected EscalationPending, got {outcome:?}"
    );
    assert!(probes.snapshot().is_empty(), "worker must not be asked to edit again");
    let followup = task_row(&db, &followup_id);
    assert!(followup.parked_at.is_none(), "follow-up must stay visible, not parked");
    let attentions = db.list_attention_items(&execution_id).unwrap();
    let missing_baseline = attentions
        .iter()
        .find(|item| {
            item.kind == boss_engine_storage_values::attention_kinds::PR_METADATA_BASELINE_MISSING_ATTENTION_KIND
                && item.status != "resolved"
        })
        .expect("missing-baseline attention item must be open");
    assert!(
        missing_baseline.body_markdown.contains("cannot verify"),
        "{}",
        missing_baseline.body_markdown
    );

    // A later stop without a declaration must not nudge the worker while the
    // missing-baseline attention item stays open.
    let second_outcome = handler.on_stop(&execution_id).await;
    assert!(
        matches!(second_outcome, StopOutcome::EscalationPending { .. }),
        "expected EscalationPending on repeat stop, got {second_outcome:?}"
    );
    assert!(
        probes.snapshot().is_empty(),
        "worker must stay suppressed while the attention item is open"
    );
}

/// Mixed follow-up with a code PR and a missing baseline: bind and finalize the
/// code PR as usual, keep the follow-up visible, and file an open attention item
/// for the unverified origin description edit.
#[tokio::test]
async fn mixed_bound_pr_missing_baseline_binds_pr_and_files_attention() {
    let workspace = tempdir().unwrap();
    let (_dir, db, followup_id, execution_id) = metadata_followup_fixture(workspace.path(), mixed_brief());
    delete_baseline(&db, &followup_id);
    declare_delivered(&db, &execution_id);

    let TestHarness { handler, probes, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(Some(FOLLOWUP_PR)));
    let handler = handler.with_branch_verifier(live_origin(REVIEWED_TITLE, EDITED_BODY).await);
    let outcome = handler
        .finalize_declared_run_done(&execution_id, boss_protocol::RunDoneOutcome::Delivered)
        .await;
    assert!(
        matches!(
            outcome,
            StopOutcome::PrDetected { .. } | StopOutcome::ReviewerEnqueued { .. }
        ),
        "mixed follow-up with a PR and missing baseline must finalize the PR; got {outcome:?}"
    );
    assert!(probes.snapshot().is_empty(), "worker must not be probed");
    let followup = task_row(&db, &followup_id);
    assert_eq!(followup.pr_url.as_deref(), Some(FOLLOWUP_PR));
    assert!(followup.parked_at.is_none(), "follow-up must not be parked");
    let attentions = db.list_attention_items(&execution_id).unwrap();
    let missing_baseline = attentions
        .iter()
        .find(|item| {
            item.kind == boss_engine_storage_values::attention_kinds::PR_METADATA_BASELINE_MISSING_ATTENTION_KIND
                && item.status != "resolved"
        })
        .expect("missing-baseline attention item must be open");
    assert!(
        missing_baseline.body_markdown.contains("cannot verify"),
        "{}",
        missing_baseline.body_markdown
    );
}

fn delete_baseline(db: &WorkDb, followup_id: &str) {
    db.connect()
        .unwrap()
        .execute(
            "DELETE FROM pr_metadata_followup_baselines WHERE work_item_id = ?1",
            rusqlite::params![followup_id],
        )
        .unwrap();
}

/// The production start hook pins the reviewed text once; a later start
/// after the live text changed does not overwrite it.
#[tokio::test]
async fn execution_start_pins_origin_text_once() {
    let workspace = tempdir().unwrap();
    let (_dir, db, followup_id, execution_id) = metadata_followup_fixture(workspace.path(), description_only_brief());
    delete_baseline(&db, &followup_id);
    let verifier = live_origin(REVIEWED_TITLE, REVIEWED_BODY).await;
    let TestHarness { handler, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let handler = handler.with_branch_verifier(verifier.clone());

    handler.on_execution_started(&execution_id).await;
    assert_eq!(
        db.get_pr_metadata_followup_baseline(&followup_id).unwrap(),
        Some((REVIEWED_TITLE.into(), REVIEWED_BODY.into()))
    );
    verifier.set_body(Ok(EDITED_BODY.to_owned())).await;
    handler.on_execution_started(&execution_id).await;
    assert_eq!(
        db.get_pr_metadata_followup_baseline(&followup_id).unwrap(),
        Some((REVIEWED_TITLE.into(), REVIEWED_BODY.into())),
        "second start must not overwrite the pin"
    );
    let (title, body): (Option<String>, Option<String>) = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT pr_title_before, pr_body_before FROM work_executions WHERE id = ?1",
            rusqlite::params![execution_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert!(
        title.is_none() && body.is_none(),
        "the origin PR text must not be stored as this execution's own PR text"
    );
}

#[tokio::test]
async fn execution_start_pins_nothing_with_the_flag_off() {
    let workspace = tempdir().unwrap();
    let (_dir, db, followup_id, execution_id) = metadata_followup_fixture(workspace.path(), description_only_brief());
    delete_baseline(&db, &followup_id);
    let flags = harness_flags(workspace.path());
    flags
        .set(
            boss_feature_flags::POST_MERGE_PR_METADATA_FOLLOWUP_COMPLETION_FLAG,
            false,
        )
        .unwrap();
    let TestHarness { handler, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let handler = handler
        .with_branch_verifier(live_origin(REVIEWED_TITLE, REVIEWED_BODY).await)
        .with_feature_flags(flags);
    handler.on_execution_started(&execution_id).await;
    assert_eq!(db.get_pr_metadata_followup_baseline(&followup_id).unwrap(), None);
}

/// A failed first fetch leaves no pin, and a later execution after the first
/// reached a worker must not pin text that may already hold the worker's edit.
#[tokio::test]
async fn failed_first_pin_is_not_replaced_by_a_later_executions_live_text() {
    let workspace = tempdir().unwrap();
    let (_dir, db, followup_id, first_id) = metadata_followup_fixture(workspace.path(), description_only_brief());
    delete_baseline(&db, &followup_id);
    let verifier = live_origin(REVIEWED_TITLE, REVIEWED_BODY).await;
    verifier.set_body(Err("gh unavailable".to_owned())).await;
    let TestHarness { handler, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let handler = handler.with_branch_verifier(verifier.clone());
    handler.on_execution_started(&first_id).await;
    assert_eq!(db.get_pr_metadata_followup_baseline(&followup_id).unwrap(), None);

    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET driver = 'claude', model = 'claude-sonnet-4-6' WHERE id = ?1",
            rusqlite::params![first_id],
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
            rusqlite::params![first_id],
        )
        .unwrap();
    let second = create_ready_chore_execution(&db, followup_id.clone());
    verifier.set_body(Ok(EDITED_BODY.to_owned())).await;
    handler.on_execution_started(&second.id).await;
    assert_eq!(
        db.get_pr_metadata_followup_baseline(&followup_id).unwrap(),
        None,
        "post-edit text must never become the baseline"
    );
}

/// An earlier execution that only stamped `driver` at allocation (empty/NULL
/// `model`) never launched a worker, so the next execution start must still pin.
#[tokio::test]
async fn failed_first_pin_still_pins_after_pre_start_failure_without_model() {
    let workspace = tempdir().unwrap();
    let (_dir, db, followup_id, first_id) = metadata_followup_fixture(workspace.path(), description_only_brief());
    delete_baseline(&db, &followup_id);
    let verifier = live_origin(REVIEWED_TITLE, REVIEWED_BODY).await;
    verifier.set_body(Err("gh unavailable".to_owned())).await;
    let TestHarness { handler, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let handler = handler.with_branch_verifier(verifier.clone());
    handler.on_execution_started(&first_id).await;
    assert_eq!(db.get_pr_metadata_followup_baseline(&followup_id).unwrap(), None);

    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET driver = 'claude', model = '', status = 'failed' WHERE id = ?1",
            rusqlite::params![first_id],
        )
        .unwrap();
    let second = create_ready_chore_execution(&db, followup_id.clone());
    verifier.set_body(Ok(REVIEWED_BODY.to_owned())).await;
    handler.on_execution_started(&second.id).await;
    assert_eq!(
        db.get_pr_metadata_followup_baseline(&followup_id).unwrap(),
        Some((REVIEWED_TITLE.into(), REVIEWED_BODY.into())),
        "pre-start failure without a launched model must not block the first pin"
    );
}
