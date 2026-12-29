//! Tests for automatic document-comment revision creation, orphaned-anchor
//! revision creation, failure recording, per-comment retry, and
//! classification-to-revision routing.

use super::super::tests::{dispatch_ctx, make_session_sink, test_server_state};
use super::*;
use crate::app::tests::test_server_state_with_overrides;
use boss_engine_storage_values::attention_kinds::COMMENT_REVISION_UNCREATED_ATTENTION_KIND;
use boss_engine_utility_model::{CallMeter, UtilityCall, UtilityModel, UtilityModelError, UtilityTask};
use boss_protocol::{
    COMMENT_STATUS_IN_REVISION, COMMENT_STATUS_ORPHANED, CommentAnchor, CreateCommentInput, CreateProductInput,
    CreateProjectInput, SetProjectDesignDocInput, TaskKind, WorkItemPatch,
};
use boss_work_db::WorkDbTestCreators;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const REPO: &str = "git@github.com:spinyfin/mono.git";
const DOC_PATH: &str = "tools/boss/docs/designs/merge-manager.md";

fn open_checker() -> Arc<dyn boss_work_db::PrStateChecker> {
    Arc::new(boss_work_db::FakePrStateChecker::always(
        boss_work_db::PrOpenState::Open,
    ))
}

fn seed_open_design_doc(work_db: &Arc<WorkDb>) -> (String, String, String) {
    let product = work_db
        .create_product(
            CreateProductInput::builder()
                .name("Boss")
                .repo_remote_url(REPO)
                .docs_repo(REPO)
                .build(),
        )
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
    (design.id, product.id, format!("pr_doc:{REPO}:main:{DOC_PATH}"))
}

#[derive(Debug)]
struct StubClassifierModel {
    endpoint: String,
}

impl UtilityModel for StubClassifierModel {
    fn provider_id(&self) -> &str {
        "stub-classifier"
    }

    fn resolve(&self, task: UtilityTask) -> Result<UtilityCall, UtilityModelError> {
        Ok(UtilityCall {
            provider: "stub-classifier".to_owned(),
            endpoint: self.endpoint.clone(),
            model: task.default_model().to_owned(),
            api_key: "stub-key".to_owned(),
            meter: CallMeter::unmetered(task),
        })
    }
}

async fn spawn_stub_classifier(intent_json: &'static str) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        if let Ok((mut stream, _)) = listener.accept().await {
            let mut buf = [0u8; 8192];
            let _ = stream.read(&mut buf).await;
            let body = serde_json::json!({
                "id": "msg_stub",
                "type": "message",
                "role": "assistant",
                "content": [{ "type": "text", "text": intent_json }],
                "stop_reason": "end_turn",
                "usage": { "input_tokens": 10, "output_tokens": 10 }
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            let _ = stream.flush().await;
        }
    });
    format!("http://{addr}/v1/messages")
}

#[tokio::test]
async fn auto_comment_revision_flag_gates_auto_dispatch_but_keeps_explicit_revise_working() {
    let (server_state, _dir) = test_server_state_with_overrides(ServerStateOverrides {
        pr_state_checker: Some(open_checker()),
        ..Default::default()
    });
    let work_db = server_state.work_db.clone();
    let (_design_id, product_id, artifact_id) = seed_open_design_doc(&work_db);
    let sink = make_session_sink();

    let comment_off = work_db
        .create_comment(CreateCommentInput {
            artifact_id: artifact_id.clone(),
            anchor: CommentAnchor {
                exact: "first phrase".into(),
                prefix: String::new(),
                suffix: String::new(),
            },
            artifact_kind: "pr_doc".into(),
            author: "human".into(),
            body: "Change first phrase.".into(),
            doc_version: "v1".into(),
            plain_text_projection_version: 1,
        })
        .unwrap();
    let classified_off = work_db
        .set_comment_intent(&comment_off.id, INTENT_REVISION, 0.95)
        .unwrap();

    server_state
        .feature_flags
        .set(boss_feature_flags::AUTO_COMMENT_REVISION_FLAG, false)
        .unwrap();
    let tasks_before = work_db.list_tasks(&product_id, None, None, true).unwrap().len();
    dispatch_auto_comment_revision(
        &server_state,
        &work_db,
        "sess_1",
        "req_off",
        &classified_off,
        boss_protocol::LAST_STATUS_ACTOR_ENGINE,
    )
    .await;
    assert_eq!(
        work_db.list_tasks(&product_id, None, None, true).unwrap().len(),
        tasks_before,
        "no work item may be created when auto_comment_revision is disabled",
    );
    let still_active = work_db.get_comment(&comment_off.id).unwrap().unwrap();
    assert_eq!(still_active.status, COMMENT_STATUS_ACTIVE);
    assert!(still_active.revise_task_id.is_none());
    assert!(still_active.revise_error.is_none());

    // Banner read exposes auto_revise_enabled = false.
    handle_comments_banner_state(
        dispatch_ctx(&server_state, &work_db, &sink),
        FrontendRequest::CommentsBannerState {
            artifact_kind: "pr_doc".into(),
            artifact_id: artifact_id.clone(),
        },
    )
    .await;
    let banner_off = sink.next().await.expect("banner response");
    match banner_off.payload {
        FrontendEvent::CommentsBannerState { state, .. } => assert!(!state.auto_revise_enabled),
        other => panic!("expected CommentsBannerState, got {other:?}"),
    }

    // Explicit Revise still works while the kill switch is off.
    handle_comments_revise_doc(
        dispatch_ctx(&server_state, &work_db, &sink),
        FrontendRequest::CommentsReviseDoc {
            input: boss_work_db::ReviseDocInput {
                artifact_kind: "pr_doc".into(),
                artifact_id: artifact_id.clone(),
                comment_ids: Some(vec![comment_off.id.clone()]),
            },
        },
    )
    .await;
    let explicit_reply = sink.next().await.expect("explicit revise response");
    assert!(
        matches!(
            explicit_reply.payload,
            FrontendEvent::CommentsReviseDocResult {
                outcome: ReviseDocOutcome::Created { .. }
            }
        ),
        "expected Created outcome, got {:?}",
        explicit_reply.payload,
    );

    // With the flag back on, automatic dispatch creates a revision.
    server_state
        .feature_flags
        .set(boss_feature_flags::AUTO_COMMENT_REVISION_FLAG, true)
        .unwrap();
    let comment_on = work_db
        .create_comment(CreateCommentInput {
            artifact_id: artifact_id.clone(),
            anchor: CommentAnchor {
                exact: "second phrase".into(),
                prefix: String::new(),
                suffix: String::new(),
            },
            artifact_kind: "pr_doc".into(),
            author: "human".into(),
            body: "Change second phrase.".into(),
            doc_version: "v1".into(),
            plain_text_projection_version: 1,
        })
        .unwrap();
    let classified_on = work_db
        .set_comment_intent(&comment_on.id, INTENT_REVISION, 0.95)
        .unwrap();
    dispatch_auto_comment_revision(
        &server_state,
        &work_db,
        "sess_1",
        "req_on",
        &classified_on,
        boss_protocol::LAST_STATUS_ACTOR_ENGINE,
    )
    .await;
    let after_on = work_db.get_comment(&comment_on.id).unwrap().unwrap();
    assert_eq!(after_on.status, COMMENT_STATUS_IN_REVISION);
    assert!(after_on.revise_task_id.is_some());
}

#[tokio::test]
async fn captured_selection_fixture_creates_persisted_exact_revision() {
    #[derive(serde::Deserialize)]
    struct SelectionFixture {
        plain_text: String,
        comment_body: String,
        expected_anchor: CommentAnchor,
    }

    let fixture: SelectionFixture = serde_json::from_str(include_str!(
        "../../../../../../comment_anchor/testdata/selection_revision_fixture.json"
    ))
    .expect("parse selection fixture");

    let endpoint = spawn_stub_classifier(r#"{"intent":"revision","confidence":0.96}"#).await;
    let (server_state, _dir) = test_server_state_with_overrides(ServerStateOverrides {
        pr_state_checker: Some(open_checker()),
        utility_model: Some(Arc::new(StubClassifierModel { endpoint })),
        ..Default::default()
    });
    let work_db = server_state.work_db.clone();
    let sink = make_session_sink();
    let (_design_id, _product_id, artifact_id) = seed_open_design_doc(&work_db);

    // Exercise the real CommentsCreate -> spawn_comment_classifier ->
    // Some(INTENT_REVISION) -> dispatch_auto_comment_revision pipeline.
    handle_comments_create(
        dispatch_ctx(&server_state, &work_db, &sink),
        FrontendRequest::CommentsCreate {
            input: CreateCommentInput {
                artifact_id: artifact_id.clone(),
                anchor: fixture.expected_anchor.clone(),
                artifact_kind: "pr_doc".into(),
                author: "user:test".into(),
                body: fixture.comment_body.clone(),
                doc_version: "fixture-v1".into(),
                plain_text_projection_version: 2,
            },
            guide_version_id: None,
        },
    )
    .await;
    let created = match sink.next().await.expect("comment create response").payload {
        FrontendEvent::CommentResult { comment } => comment,
        other => panic!("expected CommentResult, got {other:?}"),
    };

    let settled = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            if let Some(comment) = work_db.get_comment(&created.id).unwrap()
                && (comment.status == COMMENT_STATUS_IN_REVISION || comment.revise_error.is_some())
            {
                return comment;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("detached classifier did not route comment to revision in time");

    assert_eq!(settled.intent.as_deref(), Some(INTENT_REVISION));
    assert_eq!(
        settled.status, COMMENT_STATUS_IN_REVISION,
        "expected in_revision, got {:?} (revise_error={:?})",
        settled.status, settled.revise_error,
    );

    let resolved = work_db
        .resolve_comments(
            "pr_doc",
            &artifact_id,
            &fixture.plain_text,
            2,
            &boss_comment_anchor::CommentFuzzyConfig::default(),
        )
        .unwrap();
    let entry = resolved
        .iter()
        .find(|r| r.comment.id == created.id)
        .expect("created comment in resolved list");
    assert_eq!(entry.resolution.kind, "exact");

    let task_id = settled
        .revise_task_id
        .expect("auto dispatch must persist a revision task id");
    let task = work_db.get_work_item(&task_id).unwrap();
    let desc = match task {
        boss_protocol::WorkItem::Task(t) | boss_protocol::WorkItem::Chore(t) => t.description,
        other => panic!("expected revision task or chore, got {other:?}"),
    };
    assert!(
        desc.contains(&fixture.expected_anchor.exact),
        "revision description missing quote: {desc}"
    );
    assert!(
        desc.contains(&fixture.comment_body),
        "revision description missing comment body: {desc}"
    );
}

#[tokio::test]
async fn orphaned_design_comment_still_creates_revision_with_original_quote_and_does_not_auto_start_old_stuck_comments()
{
    let (server_state, _dir) = test_server_state_with_overrides(ServerStateOverrides {
        pr_state_checker: Some(open_checker()),
        ..Default::default()
    });
    let work_db = server_state.work_db.clone();
    let sink = make_session_sink();
    let (_design_id, _product_id, artifact_id) = seed_open_design_doc(&work_db);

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
    dispatch_auto_comment_revision(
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
    let (server_state, _dir) = test_server_state_with_overrides(ServerStateOverrides {
        pr_state_checker: Some(open_checker()),
        ..Default::default()
    });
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

    dispatch_auto_comment_revision(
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
    let (design_id, _product_id, _) = seed_open_design_doc(&work_db);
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

#[test]
fn interrupted_dispatch_on_startup_and_reactivation_mark_needs_attention_with_reason() {
    let (server_state, _dir) = test_server_state();
    let work_db = server_state.work_db.clone();
    let (_design_id, product_id, artifact_id) = seed_open_design_doc(&work_db);

    let interrupted = work_db
        .create_comment(CreateCommentInput {
            artifact_id: artifact_id.clone(),
            anchor: CommentAnchor {
                exact: "interrupted quote".into(),
                prefix: String::new(),
                suffix: String::new(),
            },
            artifact_kind: "pr_doc".into(),
            author: "user:test".into(),
            body: "Please revise.".into(),
            doc_version: "v1".into(),
            plain_text_projection_version: 1,
        })
        .unwrap();
    work_db
        .set_comment_intent(&interrupted.id, INTENT_REVISION, 0.9)
        .unwrap();
    let tasks_before = work_db.list_tasks(&product_id, None, None, true).unwrap().len();

    // When auto-revise is disabled, startup does not flag active waiting comments.
    work_db.flag_interrupted_revision_comments_on_startup(false).unwrap();
    let waiting = work_db.get_comment(&interrupted.id).unwrap().unwrap();
    assert!(!waiting.revise_needs_attention);
    assert!(waiting.revise_error.is_none());

    // When auto-revise is enabled, startup flags the interrupted comment
    // with a reason and does not start a revision.
    work_db.flag_interrupted_revision_comments_on_startup(true).unwrap();
    let flagged = work_db.get_comment(&interrupted.id).unwrap().unwrap();
    assert!(flagged.revise_needs_attention);
    assert!(flagged.revise_error.as_deref().is_some_and(|s| !s.is_empty()));
    assert!(flagged.revise_task_id.is_none());
    assert_eq!(
        work_db.list_tasks(&product_id, None, None, true).unwrap().len(),
        tasks_before,
    );

    // Resolving then setting back to active also marks it needing attention
    // with a reason rather than falling back to "Starting revision…".
    work_db
        .set_comment_status(&interrupted.id, COMMENT_STATUS_RESOLVED, Some("user:test"))
        .unwrap();
    let reactivated = work_db
        .set_comment_status(&interrupted.id, COMMENT_STATUS_ACTIVE, Some("user:test"))
        .unwrap();
    assert!(reactivated.revise_needs_attention);
    assert!(reactivated.revise_error.as_deref().is_some_and(|s| !s.is_empty()));
    assert!(reactivated.revise_task_id.is_none());
}

#[tokio::test]
async fn work_item_auto_dispatch_records_plain_language_not_available_reason() {
    let (server_state, _dir) = test_server_state();
    let work_db = server_state.work_db.clone();
    let product = work_db
        .create_product(
            CreateProductInput::builder()
                .name("Test Product")
                .repo_remote_url(REPO)
                .build(),
        )
        .unwrap();
    let task = work_db
        .create_chore(
            boss_protocol::CreateChoreInput::builder()
                .product_id(product.id)
                .name("Some task")
                .build(),
        )
        .unwrap();
    let comment = work_db
        .create_comment(CreateCommentInput {
            artifact_id: task.id.clone(),
            anchor: CommentAnchor {
                exact: "task detail".into(),
                prefix: String::new(),
                suffix: String::new(),
            },
            artifact_kind: "work_item".into(),
            author: "user:test".into(),
            body: "Update this.".into(),
            doc_version: "v1".into(),
            plain_text_projection_version: 1,
        })
        .unwrap();
    let classified = work_db.set_comment_intent(&comment.id, INTENT_REVISION, 0.9).unwrap();

    dispatch_auto_comment_revision(
        &server_state,
        &work_db,
        "sess_1",
        "req_wi",
        &classified,
        boss_protocol::LAST_STATUS_ACTOR_ENGINE,
    )
    .await;

    let failed = work_db.get_comment(&comment.id).unwrap().unwrap();
    assert_eq!(
        failed.revise_error.as_deref(),
        Some("Revisions are not available for task description comments. You can dismiss this comment."),
    );
}
