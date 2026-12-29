//! Tests for automatic document-comment revision creation, orphaned-anchor
//! revision creation, failure recording, and per-comment retry.

use super::tests::{dispatch_ctx, make_session_sink};
use super::*;
use boss_engine_storage_values::attention_kinds::COMMENT_REVISION_UNCREATED_ATTENTION_KIND;
use boss_protocol::{
    COMMENT_STATUS_IN_REVISION, COMMENT_STATUS_ORPHANED, CommentAnchor, CreateCommentInput, CreateProductInput,
    CreateProjectInput, SetProjectDesignDocInput, TaskKind, WorkItemPatch,
};
use boss_work_db::WorkDbTestCreators;

const REPO: &str = "git@github.com:spinyfin/mono.git";
const DOC_PATH: &str = "tools/boss/docs/designs/merge-manager.md";

fn open_checker() -> Arc<dyn boss_work_db::PrStateChecker> {
    Arc::new(boss_work_db::FakePrStateChecker::always(
        boss_work_db::PrOpenState::Open,
    ))
}

fn seed_open_design_doc(work_db: &Arc<WorkDb>) -> (String, String) {
    let product = work_db
        .create_product(CreateProductInput::builder().name("Boss").repo_remote_url(REPO).build())
        .unwrap();
    let project = work_db
        .create_project(
            CreateProjectInput::builder()
                .product_id(product.id.clone())
                .name("Merge Manager")
                .build(),
        )
        .unwrap();
    work_db
        .set_project_design_doc(SetProjectDesignDocInput {
            project_id: project.id.clone(),
            design_doc_repo_remote_url: Some(REPO.to_owned()),
            design_doc_branch: Some("main".to_owned()),
            design_doc_path: Some(DOC_PATH.to_owned()),
            unset: false,
        })
        .unwrap();
    let design = work_db
        .list_tasks(&product.id, Some(&project.id), None, false)
        .unwrap()
        .into_iter()
        .find(|t| t.kind == TaskKind::Design)
        .expect("auto-created design task");
    work_db
        .update_work_item(
            &design.id,
            WorkItemPatch {
                status: Some("in_review".to_owned()),
                pr_url: Some("https://github.com/spinyfin/mono/pull/5683".to_owned()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();
    (design.id, format!("pr_doc:{REPO}:main:{DOC_PATH}"))
}

#[tokio::test]
async fn orphaned_design_comment_still_creates_revision_with_original_quote_and_does_not_auto_start_old_stuck_comments()
{
    let (server_state, _dir) = crate::app::tests::test_server_state_with_pr_state_checker(open_checker());
    let work_db = server_state.work_db.clone();
    let sink = make_session_sink();
    let (_design_id, artifact_id) = seed_open_design_doc(&work_db);

    // Pre-existing old stuck comment on the same design doc: must NOT be
    // swept into the new comment's automatic revision.
    let old_stuck = work_db
        .create_comment(CreateCommentInput {
            artifact_kind: "pr_doc".into(),
            artifact_id: artifact_id.clone(),
            doc_version: "v0".into(),
            anchor: CommentAnchor {
                exact: "earlier unaddressed quote".into(),
                prefix: String::new(),
                suffix: String::new(),
            },
            body: "Old stuck revision request.".into(),
            author: "user:reviewer".into(),
            plain_text_projection_version: 1,
        })
        .unwrap();
    work_db.set_comment_intent(&old_stuck.id, INTENT_REVISION, 0.8).unwrap();

    // New comment whose selected text has since been removed from the document
    // (`CommentsResolve` orphans it before classification/dispatch finishes).
    let removed_comment = work_db
        .create_comment(CreateCommentInput {
            artifact_kind: "pr_doc".into(),
            artifact_id: artifact_id.clone(),
            doc_version: "v1".into(),
            anchor: CommentAnchor {
                exact: "Unix-socket daemon placement first".into(),
                prefix: "Decision S2 (ship local ".into(),
                suffix: ", proven alongside remote spoke execution)".into(),
            },
            body: "Split local socket lifecycle from remote spoke transport.".into(),
            author: "user:reviewer".into(),
            plain_text_projection_version: 1,
        })
        .unwrap();
    handle_comments_resolve(
        dispatch_ctx(&server_state, &work_db, &sink),
        FrontendRequest::CommentsResolve {
            guide_version_id: None,
            artifact_kind: "pr_doc".into(),
            artifact_id: artifact_id.clone(),
            plain_text: "Updated rollout text after the quoted clause was deleted.".into(),
            plain_text_projection_version: 1,
        },
    )
    .await;
    let _ = sink.next().await;
    assert_eq!(
        work_db.get_comment(&removed_comment.id).unwrap().unwrap().status,
        COMMENT_STATUS_ORPHANED
    );

    let classified = work_db
        .set_comment_intent(&removed_comment.id, INTENT_REVISION, 0.88)
        .unwrap();
    revision_dispatch::dispatch_auto_comment_revision(
        &server_state,
        &work_db,
        "session-1",
        "req-1",
        &classified,
        boss_protocol::LAST_STATUS_ACTOR_ENGINE,
    )
    .await;

    let updated = work_db.get_comment(&removed_comment.id).unwrap().unwrap();
    assert_eq!(updated.status, COMMENT_STATUS_IN_REVISION);
    let revise_task_id = updated
        .revise_task_id
        .expect("orphaned comment must still produce a revision");

    let task = match work_db.get_work_item(&revise_task_id).unwrap() {
        boss_work_db::WorkItem::Task(t) | boss_work_db::WorkItem::Chore(t) => t,
        other => panic!("expected task/chore, got {other:?}"),
    };
    assert!(task.description.contains("Unix-socket daemon placement first"));
    assert!(
        task.description
            .contains("Split local socket lifecycle from remote spoke transport.")
    );
    assert!(
        task.description
            .contains("exact place could not be found in the current document")
    );
    assert!(
        !task.description.contains("Old stuck revision request."),
        "old stuck comments must not be auto-started when a new comment creates its revision"
    );
    assert!(
        work_db
            .get_comment(&old_stuck.id)
            .unwrap()
            .unwrap()
            .revise_task_id
            .is_none(),
        "old stuck comment must remain unclaimed until explicitly retried"
    );
}

#[tokio::test]
async fn failed_revision_records_reason_on_comment_and_can_be_retried() {
    let (server_state, _dir) = crate::app::tests::test_server_state_with_pr_state_checker(open_checker());
    let work_db = server_state.work_db.clone();
    let sink = make_session_sink();

    // Document artifact has NO design/investigation owner yet, so revision
    // creation fails with `NotApplicable`.
    let artifact_id = format!("pr_doc:{REPO}:main:{DOC_PATH}");
    let comment = work_db
        .create_comment(CreateCommentInput {
            artifact_kind: "pr_doc".into(),
            artifact_id: artifact_id.clone(),
            doc_version: "v1".into(),
            anchor: CommentAnchor {
                exact: "Unix-socket daemon placement first".into(),
                prefix: String::new(),
                suffix: String::new(),
            },
            body: "Clarify local socket restart guarantees.".into(),
            author: "user:reviewer".into(),
            plain_text_projection_version: 1,
        })
        .unwrap();
    let classified = work_db.set_comment_intent(&comment.id, INTENT_REVISION, 0.9).unwrap();

    revision_dispatch::dispatch_auto_comment_revision(
        &server_state,
        &work_db,
        "session-1",
        "req-1",
        &classified,
        boss_protocol::LAST_STATUS_ACTOR_ENGINE,
    )
    .await;

    let failed = work_db.get_comment(&comment.id).unwrap().unwrap();
    assert!(failed.revise_task_id.is_none());
    assert!(failed.revise_failed_at.is_some());
    let err_msg = failed
        .revise_error
        .as_deref()
        .expect("failed revision creation must record its reason on the comment");
    assert!(
        err_msg.contains("not a design/investigation-owned document"),
        "got: {err_msg}"
    );

    // Comment-scoped attention is filed when no owning work item exists yet.
    assert!(
        work_db
            .list_attention_items_for_work_item(&comment.id)
            .unwrap()
            .iter()
            .any(|a| a.kind == COMMENT_REVISION_UNCREATED_ATTENTION_KIND && a.status == "open")
    );

    // Once the design doc owner is wired up, retrying this comment via
    // `CommentsReviseDoc` creates the revision, clears `revise_error`, and
    // resolves the attention item.
    let (design_id, _) = seed_open_design_doc(&work_db);
    handle_comments_revise_doc(
        dispatch_ctx(&server_state, &work_db, &sink),
        FrontendRequest::CommentsReviseDoc {
            input: boss_work_db::ReviseDocInput {
                artifact_kind: "pr_doc".into(),
                artifact_id: artifact_id.clone(),
                comment_ids: Some(vec![comment.id.clone()]),
            },
        },
    )
    .await;
    let envelope = sink.next().await.expect("retry response");
    assert!(
        matches!(
            envelope.payload,
            FrontendEvent::CommentsReviseDocResult {
                outcome: ReviseDocOutcome::Created { .. }
            }
        ),
        "expected Created on retry, got {:?}",
        envelope.payload
    );

    let recovered = work_db.get_comment(&comment.id).unwrap().unwrap();
    assert_eq!(recovered.status, COMMENT_STATUS_IN_REVISION);
    assert!(recovered.revise_task_id.is_some());
    assert!(recovered.revise_error.is_none());
    assert!(recovered.revise_failed_at.is_none());
    assert!(
        !work_db
            .list_attention_items_for_work_item(&comment.id)
            .unwrap()
            .iter()
            .any(|a| a.kind == COMMENT_REVISION_UNCREATED_ATTENTION_KIND && a.status == "open")
    );
    assert!(
        !work_db
            .list_attention_items_for_work_item(&design_id)
            .unwrap()
            .iter()
            .any(|a| a.kind == COMMENT_REVISION_UNCREATED_ATTENTION_KIND && a.status == "open")
    );
}
