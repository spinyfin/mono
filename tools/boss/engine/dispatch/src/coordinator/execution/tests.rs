use super::pr_number_for_workspace_goto;
use crate::work::test_support::{create_active_chore, create_product, open_db, seed_review_guide_series};
use crate::work::{CreateCommentInput, WorkItemPatch};
use boss_protocol::{CommentAnchor, ExecutionKind, ExecutionStatus, WorkExecution, WorkItem};
use boss_work_db_test_support::WorkDbFixtures as _;

#[test]
fn answer_agent_on_open_guide_pr_positions_on_that_pr() {
    let (_dir, db) = open_db();
    let root = create_active_chore(&db, &create_product(&db), "impl");
    db.update_work_item(
        &root,
        WorkItemPatch {
            status: Some("in_review".to_owned()),
            pr_url: Some("https://github.com/acme/widget/pull/9".to_owned()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    let (series, comparison) = seed_review_guide_series(&db, &root);
    let attempt = db
        .create_pr_review_guide_attempt(&series, &comparison, "review-guide-v1")
        .unwrap();
    let crate::work::PublishReviewGuideOutcome::Published(version) = db
        .publish_pr_review_guide_version(&attempt.id, "# Guide\n\nquote", "raw")
        .unwrap()
    else {
        panic!("expected published guide")
    };
    let comment = db
        .create_comment_with_guide_version(
            CreateCommentInput::builder()
                .artifact_kind("pr_review_guide")
                .artifact_id(series)
                .anchor(CommentAnchor {
                    exact: "quote".into(),
                    ..Default::default()
                })
                .body("why retry?")
                .author("user:test")
                .doc_version("hash")
                .plain_text_projection_version(1)
                .build(),
            Some(&version.id),
        )
        .unwrap();
    let execution = WorkExecution::builder()
        .id("exec_answer")
        .work_item_id(comment.id)
        .kind(ExecutionKind::AnswerAgent)
        .status(ExecutionStatus::Ready)
        .repo_remote_url("https://github.com/acme/widget")
        .created_at("2026-01-01T00:00:00Z")
        .build();
    let work_item = db.get_work_item(&root).unwrap();
    assert_eq!(pr_number_for_workspace_goto(&db, &execution, &work_item), Some(9));
}

#[test]
fn answer_agent_on_merged_guide_pr_does_not_position() {
    let (_dir, db) = open_db();
    let root = create_active_chore(&db, &create_product(&db), "impl");
    db.update_work_item(
        &root,
        WorkItemPatch {
            status: Some("done".to_owned()),
            pr_url: Some("https://github.com/acme/widget/pull/9".to_owned()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    let (series, comparison) = seed_review_guide_series(&db, &root);
    let attempt = db
        .create_pr_review_guide_attempt(&series, &comparison, "review-guide-v1")
        .unwrap();
    let crate::work::PublishReviewGuideOutcome::Published(version) = db
        .publish_pr_review_guide_version(&attempt.id, "# Guide\n\nquote", "raw")
        .unwrap()
    else {
        panic!("expected published guide")
    };
    let comment = db
        .create_comment_with_guide_version(
            CreateCommentInput::builder()
                .artifact_kind("pr_review_guide")
                .artifact_id(series)
                .anchor(CommentAnchor {
                    exact: "quote".into(),
                    ..Default::default()
                })
                .body("why retry?")
                .author("user:test")
                .doc_version("hash")
                .plain_text_projection_version(1)
                .build(),
            Some(&version.id),
        )
        .unwrap();
    let execution = WorkExecution::builder()
        .id("exec_answer_merged")
        .work_item_id(comment.id)
        .kind(ExecutionKind::AnswerAgent)
        .status(ExecutionStatus::Ready)
        .repo_remote_url("https://github.com/acme/widget")
        .created_at("2026-01-01T00:00:00Z")
        .build();
    let work_item = db.get_work_item(&root).unwrap();
    assert_eq!(
        pr_number_for_workspace_goto(&db, &execution, &work_item),
        None,
        "a merged PR's target is never Open, so goto must not be attempted"
    );
}

#[test]
fn answer_agent_on_document_does_not_position_on_a_pr() {
    let (_dir, db) = open_db();
    let execution = WorkExecution::builder()
        .id("exec_doc")
        .work_item_id("cmt_missing")
        .kind(ExecutionKind::AnswerAgent)
        .status(ExecutionStatus::Ready)
        .repo_remote_url("https://github.com/acme/widget")
        .created_at("2026-01-01T00:00:00Z")
        .build();
    let work_item = WorkItem::Chore(
        boss_protocol::Task::builder()
            .id("task_x")
            .product_id("prod")
            .kind(boss_protocol::TaskKind::Chore)
            .name("x")
            .description("x")
            .status(boss_protocol::TaskStatus::Active)
            .created_at("2026-01-01T00:00:00Z")
            .updated_at("2026-01-01T00:00:00Z")
            .build(),
    );
    assert_eq!(pr_number_for_workspace_goto(&db, &execution, &work_item), None);
}

#[test]
fn revision_review_positions_on_chain_root_pr() {
    let (_dir, db) = open_db();
    let root = create_active_chore(&db, &create_product(&db), "root");
    db.update_work_item(
        &root,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some("https://github.com/acme/widget/pull/9".into()),
            ..Default::default()
        },
    )
    .unwrap();
    let revision = db
        .fixture_revision(
            boss_protocol::CreateRevisionInput::builder()
                .parent_task_id(&root)
                .description("Fix review findings")
                .build(),
            &crate::work::FakePrStateChecker::always(crate::work::PrOpenState::Open),
        )
        .unwrap();
    let execution = WorkExecution::builder()
        .id("exec_revision_review")
        .work_item_id(&revision.id)
        .kind(ExecutionKind::PrReview)
        .status(ExecutionStatus::Ready)
        .repo_remote_url("https://github.com/acme/widget")
        .created_at("2026-01-01T00:00:00Z")
        .build();
    assert!(execution.pr_url.is_none());
    assert!(revision.pr_url.is_none());
    assert_eq!(
        pr_number_for_workspace_goto(&db, &execution, &db.get_work_item(&revision.id).unwrap()),
        Some(9)
    );
}

#[test]
fn a_returned_design_positions_on_the_pr_it_already_opened() {
    use crate::work::WorkDbTestCreators as _;
    use boss_protocol::{
        CreateProjectInput, EffortLevel, GatekeeperOutcome, GatekeeperResolution, ProjectPlan, ProjectPlanEntry,
        ProjectPlanProposalPayload, ProjectPlanReviewVerdict, ProposalKind, TaskKind,
    };

    let (_dir, db) = open_db();
    let product = create_product(&db);
    let project = db
        .create_project(CreateProjectInput {
            product_id: product.clone(),
            name: "Project plan".to_owned(),
            description: None,
            goal: None,
            autostart: true,
            no_design_task: false,
            design_reasoning_effort_xhigh: false,
        })
        .unwrap();
    let design = db
        .list_tasks(&product, Some(&project.id), None, false)
        .unwrap()
        .into_iter()
        .find(|task| task.kind == TaskKind::Design)
        .unwrap()
        .id;
    let pr_url = "https://github.com/acme/widget/pull/7";
    db.update_work_item(
        &design,
        WorkItemPatch {
            pr_url: Some(pr_url.to_owned()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    let execution = db
        .create_execution(
            crate::work::CreateExecutionInput::builder()
                .work_item_id(design.clone())
                .kind(ExecutionKind::ProjectDesign)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    let work_item = db.get_work_item(&design).unwrap();
    assert_eq!(pr_number_for_workspace_goto(&db, &execution, &work_item), None);

    let payload = ProjectPlanProposalPayload {
        design_task_id: design.clone(),
        submitted_execution_id: execution.id.clone(),
        pr_url: Some(pr_url.to_owned()),
        pr_head_sha: Some("head-1".to_owned()),
        plan: ProjectPlan {
            entries: vec![ProjectPlanEntry {
                target_repo_remote_url: None,
                handle: None,
                id: None,
                title: "Capability".to_owned(),
                kind: TaskKind::ProjectTask,
                deliverables: vec!["Ship it".to_owned()],
                likely_changed_files: vec!["src/lib.rs".to_owned()],
                estimated_changed_files: 1,
                estimated_changed_lines: 100,
                generated_deletions: None,
                effort: EffortLevel::Small,
                reasoning: "One reviewable unit.".to_owned(),
                description: "Implement it.".to_owned(),
                ordinal: None,
                deferred: false,
                human_step: None,
            }],
            edges: vec![],
            merge_order_hints: vec![],
            confidence: Default::default(),
            notes: "One bounded unit.".to_owned(),
        },
        continues: vec![],
    };
    db.submit_worker_proposal_with_apply_flags(
        crate::work::SubmitWorkerProposalInput {
            execution_id: &execution.id,
            work_item_id: &design,
            kind: ProposalKind::ProjectPlan,
            payload_json: &serde_json::to_string(&payload).unwrap(),
            idempotency_key: "plan-1",
        },
        crate::work::ProposalApplyFlags::default().with_background_coordinator(true),
    )
    .unwrap()
    .unwrap();
    let event = db.get_active_gatekeeper_event_for_item(&design).unwrap().unwrap();
    db.mark_gatekeeper_event_evaluating(&event.id, Some("tok"))
        .unwrap()
        .unwrap();
    db.resolve_structured_gatekeeper_event(
        &crate::work::gatekeeper_guard::GatekeeperBinding {
            event_id: event.id,
            spawn_token: "tok".to_owned(),
        },
        &GatekeeperOutcome {
            situation: "A plan was submitted.".into(),
            decision: "Return it.".into(),
            reason: "Too large.".into(),
            actions: vec!["Recorded the verdict.".into()],
        },
        GatekeeperResolution::ProjectPlanReview {
            verdict: ProjectPlanReviewVerdict::RequestChanges,
            findings: vec!["Split it.".into()],
            question: None,
        },
    )
    .unwrap();

    assert_eq!(pr_number_for_workspace_goto(&db, &execution, &work_item), Some(7));
}
