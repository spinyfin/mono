use super::super::tests::{dispatch_ctx, make_session_sink, test_server_state};
use super::*;
use boss_work_db::WorkDbTestCreators;

fn seed_design_doc_artifact(work_db: &WorkDb) -> (boss_protocol::Task, String, String) {
    const REPO: &str = "git@github.com:spinyfin/mono.git";
    const BRANCH: &str = "boss/test-doc-branch";
    const PATH: &str = "tools/boss/docs/designs/test-doc.md";
    let product = work_db
        .create_product(
            boss_protocol::CreateProductInput::builder()
                .name("Test Product")
                .repo_remote_url(REPO)
                .docs_repo(REPO)
                .build(),
        )
        .unwrap();
    let design = work_db
        .create_investigation(
            boss_protocol::CreateInvestigationInput::builder()
                .product_id(product.id.clone())
                .name("Test Design")
                .build(),
        )
        .unwrap();
    work_db
        .set_task_doc_pointer(&design.id, Some(REPO), Some(BRANCH), Some(PATH))
        .unwrap();
    let artifact_id = format!("pr_doc:{REPO}:{BRANCH}:{PATH}");
    (design, product.id, artifact_id)
}

#[tokio::test]
async fn auto_comment_revision_flag_gates_auto_dispatch_but_keeps_explicit_revise_working() {
    let (server_state, _dir) = test_server_state();
    let work_db = server_state.work_db.clone();
    let (_design, product_id, artifact_id) = seed_design_doc_artifact(&work_db);
    let sink = make_session_sink();

    let comment_off = work_db
        .create_comment(boss_protocol::CreateCommentInput {
            artifact_id: artifact_id.clone(),
            anchor: boss_protocol::CommentAnchor {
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
        .create_comment(boss_protocol::CreateCommentInput {
            artifact_id: artifact_id.clone(),
            anchor: boss_protocol::CommentAnchor {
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
        comment_body: String,
        expected_anchor: boss_protocol::CommentAnchor,
    }

    let fixture: SelectionFixture = serde_json::from_str(include_str!(
        "../../../../../../comment_anchor/testdata/selection_revision_fixture.json"
    ))
    .expect("parse selection fixture");
    let plain_text = "Merge ManagerKeep merge poller authoritative while dark-launching queue shadows.Gate cutover per product behind an explicit merge mechanism setting.Stage daemon topology and placement carefully:Keep spoke workers stateless across queue handoffs.Decision S2 (ship local Unix-socket daemon placement first, proven alongside remote spoke execution) so local restarts stay sub-second.";

    let (server_state, _dir) = test_server_state();
    let work_db = server_state.work_db.clone();
    let (_design, _product_id, artifact_id) = seed_design_doc_artifact(&work_db);

    let created = work_db
        .create_comment(boss_protocol::CreateCommentInput {
            artifact_id: artifact_id.clone(),
            anchor: fixture.expected_anchor.clone(),
            artifact_kind: "pr_doc".into(),
            author: "user:test".into(),
            body: fixture.comment_body.clone(),
            doc_version: "fixture-v1".into(),
            plain_text_projection_version: 2,
        })
        .unwrap();
    let resolved = work_db
        .resolve_comments(
            "pr_doc",
            &artifact_id,
            plain_text,
            2,
            &boss_comment_anchor::CommentFuzzyConfig::default(),
        )
        .unwrap();
    let entry = resolved
        .iter()
        .find(|r| r.comment.id == created.id)
        .expect("created comment in resolved list");
    assert_eq!(entry.resolution.kind, "exact");

    // Controlled classifier output -> real automatic revision dispatch.
    let classified = work_db.set_comment_intent(&created.id, INTENT_REVISION, 0.96).unwrap();
    dispatch_auto_comment_revision(
        &server_state,
        &work_db,
        "sess_1",
        "req_fixture",
        &classified,
        boss_protocol::LAST_STATUS_ACTOR_ENGINE,
    )
    .await;

    let settled = work_db.get_comment(&created.id).unwrap().unwrap();
    assert_eq!(
        settled.status, COMMENT_STATUS_IN_REVISION,
        "expected in_revision, got {:?} (revise_error={:?})",
        settled.status, settled.revise_error,
    );
    assert_eq!(settled.last_resolved_with.as_deref(), Some("exact"));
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

#[test]
fn interrupted_dispatch_on_startup_and_reactivation_mark_needs_attention_with_reason() {
    let (server_state, _dir) = test_server_state();
    let work_db = server_state.work_db.clone();
    let (_design, product_id, artifact_id) = seed_design_doc_artifact(&work_db);

    let interrupted = work_db
        .create_comment(boss_protocol::CreateCommentInput {
            artifact_id: artifact_id.clone(),
            anchor: boss_protocol::CommentAnchor {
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
            boss_protocol::CreateProductInput::builder()
                .name("Test Product")
                .repo_remote_url("git@github.com:spinyfin/mono.git")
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
        .create_comment(boss_protocol::CreateCommentInput {
            artifact_id: task.id.clone(),
            anchor: boss_protocol::CommentAnchor {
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
