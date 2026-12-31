//! Engine-level tests for the proposed-edit approve / dismiss handler.

use super::tests::{dispatch_ctx, make_session_sink, seed_answering_guide_question};
use super::*;
use boss_work_db::WorkDbTestCreators;

// ── Proposed-edit approve / dismiss handler ─────────────────────────────

fn guide_proposal() -> boss_protocol::ProposedEditInput {
    boss_protocol::ProposedEditInput {
        version: 1,
        title: "Clarify retries".into(),
        instruction: "Explain why the call retries three times.".into(),
        replacements: Vec::new(),
    }
}

/// An answered guide question carrying a `proposed` edit; returns the
/// thread entry id.
fn seed_answered_proposal(work_db: &Arc<WorkDb>) -> String {
    let (_series, comment_id, execution_id) = seed_answering_guide_question(work_db);
    work_db
        .apply_answer_agent_reply(
            &execution_id,
            "Because of flaky upstreams.",
            Some(guide_proposal()),
            None,
        )
        .unwrap();
    work_db.list_comment_thread_entries(&comment_id).unwrap()[0].id.clone()
}

fn proposal_state(work_db: &Arc<WorkDb>, entry_id: &str) -> boss_protocol::ProposedEditState {
    let comment = work_db.comment_for_proposed_edit(entry_id).unwrap();
    work_db.list_comment_thread_entries(&comment.id).unwrap()[0]
        .proposed_edit
        .as_ref()
        .unwrap()
        .state
}

fn task_rows(work_db: &Arc<WorkDb>) -> i64 {
    work_db
        .connect()
        .unwrap()
        .query_row("SELECT count(*) FROM tasks", [], |r| r.get(0))
        .unwrap()
}

fn open_checker() -> Arc<dyn boss_work_db::PrStateChecker> {
    Arc::new(boss_work_db::FakePrStateChecker::always(
        boss_work_db::PrOpenState::Open,
    ))
}

async fn approve(ctx: Dispatch, entry_id: &str) {
    handle_proposed_edit_request(
        ctx,
        FrontendRequest::CommentsApproveEdit {
            entry_id: entry_id.to_owned(),
            instruction: None,
        },
    )
    .await;
}

async fn handle_proposed_edit_request(ctx: Dispatch, req: FrontendRequest) {
    match req {
        FrontendRequest::CommentsApproveEdit { entry_id, instruction } => {
            proposed_edit::handle_comments_approve_edit(ctx, rpc::CommentsApproveEdit { entry_id, instruction }).await;
        }
        FrontendRequest::CommentsDismissEdit { entry_id } => {
            proposed_edit::handle_comments_dismiss_edit(ctx, rpc::CommentsDismissEdit { entry_id }).await;
        }
        other => panic!("unexpected proposed-edit request: {other:?}"),
    }
}

/// Subscribe a watcher session to every product's work topic.
async fn watch_products(server_state: &Arc<ServerState>, work_db: &Arc<WorkDb>) -> Arc<SessionSink> {
    let watcher = make_session_sink();
    server_state
        .topic_broker
        .register_session("session-watcher", watcher.clone())
        .await;
    let topics: Vec<String> = work_db
        .list_products()
        .unwrap()
        .iter()
        .map(|p| work_product_topic(&p.id))
        .collect();
    server_state.topic_broker.subscribe("session-watcher", &topics).await;
    watcher
}

async fn invalidated_items(watcher: &Arc<SessionSink>) -> Vec<String> {
    watcher.close();
    let mut ids = Vec::new();
    while let Some(envelope) = watcher.next().await {
        if let FrontendEvent::TopicEvent {
            event: boss_protocol::TopicEventPayload::WorkInvalidated { item_ids, .. },
            ..
        } = envelope.payload
        {
            ids.extend(item_ids);
        }
    }
    ids
}

#[tokio::test]
async fn proposed_edit_actions_refuse_a_peer_outside_app_or_boss_authority() {
    let (server_state, _dir) = crate::app::tests::test_server_state_with_pr_state_checker(open_checker());
    let work_db = server_state.work_db.clone();
    let entry_id = seed_answered_proposal(&work_db);
    let baseline_tasks = task_rows(&work_db);
    // With a Boss trust root registered, a caller without a verifiable pid is refused.
    server_state.set_boss_pid(std::process::id() as libc::pid_t);
    let sink = make_session_sink();
    approve(dispatch_ctx(&server_state, &work_db, &sink), &entry_id).await;
    let envelope = sink.next().await.expect("a response");
    assert!(
        matches!(envelope.payload, FrontendEvent::WorkError { ref message } if message.contains("authority")),
        "got {:?}",
        envelope.payload
    );
    assert_eq!(
        proposal_state(&work_db, &entry_id),
        boss_protocol::ProposedEditState::Proposed
    );
    assert_eq!(task_rows(&work_db), baseline_tasks);
}

#[tokio::test]
async fn approving_a_proposal_creates_one_revision_and_a_repeat_returns_the_same_one() {
    let (server_state, _dir) = crate::app::tests::test_server_state_with_pr_state_checker(open_checker());
    let work_db = server_state.work_db.clone();
    let entry_id = seed_answered_proposal(&work_db);
    let watcher = watch_products(&server_state, &work_db).await;

    let sink = make_session_sink();
    approve(dispatch_ctx(&server_state, &work_db, &sink), &entry_id).await;
    let envelope = sink.next().await.expect("a response");
    assert!(
        matches!(envelope.payload, FrontendEvent::CommentResult { .. }),
        "got {:?}",
        envelope.payload
    );
    assert_eq!(
        proposal_state(&work_db, &entry_id),
        boss_protocol::ProposedEditState::Approved
    );
    let tasks_after_first = task_rows(&work_db);
    let first_items = invalidated_items(&watcher).await;
    let revision_id = work_db
        .list_comment_thread_entries(&work_db.comment_for_proposed_edit(&entry_id).unwrap().id)
        .unwrap()[0]
        .proposed_edit
        .as_ref()
        .unwrap()
        .revision_id
        .clone()
        .expect("approval records the revision id");
    assert!(
        first_items.contains(&revision_id),
        "invalidation must carry the revision id; got {first_items:?}"
    );

    let watcher = watch_products(&server_state, &work_db).await;
    let sink = make_session_sink();
    approve(dispatch_ctx(&server_state, &work_db, &sink), &entry_id).await;
    let envelope = sink.next().await.expect("a response");
    assert!(
        matches!(envelope.payload, FrontendEvent::CommentResult { .. }),
        "got {:?}",
        envelope.payload
    );
    assert_eq!(
        task_rows(&work_db),
        tasks_after_first,
        "a repeat approval must not create a task"
    );
    assert!(invalidated_items(&watcher).await.contains(&revision_id));
}

#[tokio::test]
async fn approving_against_a_closed_pr_is_a_work_error_and_leaves_the_proposal_proposed() {
    let checker: Arc<dyn boss_work_db::PrStateChecker> = Arc::new(boss_work_db::FakePrStateChecker::always(
        boss_work_db::PrOpenState::ClosedUnmerged,
    ));
    let (server_state, _dir) = crate::app::tests::test_server_state_with_pr_state_checker(checker);
    let work_db = server_state.work_db.clone();
    let entry_id = seed_answered_proposal(&work_db);
    let baseline_tasks = task_rows(&work_db);
    let sink = make_session_sink();
    approve(dispatch_ctx(&server_state, &work_db, &sink), &entry_id).await;
    let envelope = sink.next().await.expect("a response");
    assert!(
        matches!(envelope.payload, FrontendEvent::WorkError { .. }),
        "got {:?}",
        envelope.payload
    );
    assert_eq!(
        proposal_state(&work_db, &entry_id),
        boss_protocol::ProposedEditState::Proposed
    );
    assert_eq!(task_rows(&work_db), baseline_tasks);
}

#[tokio::test]
async fn dismissing_a_proposal_replies_with_the_comment_and_marks_it_dismissed() {
    let (server_state, _dir) = crate::app::tests::test_server_state_with_pr_state_checker(open_checker());
    let work_db = server_state.work_db.clone();
    let entry_id = seed_answered_proposal(&work_db);
    let sink = make_session_sink();
    handle_proposed_edit_request(
        dispatch_ctx(&server_state, &work_db, &sink),
        FrontendRequest::CommentsDismissEdit {
            entry_id: entry_id.clone(),
        },
    )
    .await;
    let envelope = sink.next().await.expect("a response");
    assert!(
        matches!(envelope.payload, FrontendEvent::CommentResult { .. }),
        "got {:?}",
        envelope.payload
    );
    assert_eq!(
        proposal_state(&work_db, &entry_id),
        boss_protocol::ProposedEditState::Dismissed
    );
}

fn seed_document_answering(work_db: &Arc<WorkDb>) -> (String, String, String) {
    let product = work_db
        .create_product(
            boss_work_db::CreateProductInput::builder()
                .name("Document proposals")
                .repo_remote_url("git@github.com:o/r.git")
                .build(),
        )
        .unwrap();
    let task = work_db
        .create_investigation(
            boss_protocol::CreateInvestigationInput::builder()
                .product_id(product.id)
                .name("Investigate rollout")
                .build(),
        )
        .unwrap();
    work_db
        .set_task_doc_pointer(
            &task.id,
            Some("git@github.com:o/r.git"),
            Some("main"),
            Some("design.md"),
        )
        .unwrap();
    let artifact = "pr_doc:git@github.com:o/r.git:main:design.md".to_owned();
    let comment = work_db
        .create_comment(boss_protocol::CreateCommentInput {
            artifact_kind: "pr_doc".into(),
            artifact_id: artifact.clone(),
            doc_version: "v1".into(),
            anchor: boss_protocol::CommentAnchor {
                exact: "Rollout".into(),
                prefix: String::new(),
                suffix: String::new(),
            },
            body: "Should we clarify rollout?".into(),
            author: "user".into(),
            plain_text_projection_version: 0,
        })
        .unwrap();
    work_db
        .set_comment_intent(&comment.id, boss_protocol::INTENT_QUESTION, 0.9)
        .unwrap();
    work_db.transition_comment_to_answering(&comment.id).unwrap();
    let run = work_db
        .create_answer_agent_run(&comment.id, "pr_doc", &artifact, "v1", 0)
        .unwrap();
    let execution = work_db
        .create_answer_agent_execution(&comment.id, "git@github.com:o/r.git")
        .unwrap();
    work_db.bind_answer_agent_run_execution(&run.id, &execution.id).unwrap();
    (comment.id, execution.id, artifact)
}

#[tokio::test]
async fn document_approval_kill_switch_leaves_proposal_actionable_then_allows_retry() {
    let (server_state, _dir) = crate::app::tests::test_server_state_with_pr_state_checker(open_checker());
    let work_db = server_state.work_db.clone();
    let (comment_id, execution_id, _) = seed_document_answering(&work_db);
    work_db
        .apply_answer_agent_reply(
            &execution_id,
            "Clarify the rollout steps.",
            Some(guide_proposal()),
            None,
        )
        .unwrap();
    let entry = work_db.list_comment_thread_entries(&comment_id).unwrap()[0].id.clone();
    server_state
        .feature_flags
        .set(crate::flags::DOCUMENT_ANSWER_PROPOSALS.name, false)
        .unwrap();
    let baseline = task_rows(&work_db);
    let sink = make_session_sink();
    approve(dispatch_ctx(&server_state, &work_db, &sink), &entry).await;
    let reply = sink.next().await.unwrap();
    assert!(matches!(reply.payload, FrontendEvent::WorkError { message } if message.contains("temporarily disabled")));
    assert_eq!(
        proposal_state(&work_db, &entry),
        boss_protocol::ProposedEditState::Proposed
    );
    assert_eq!(task_rows(&work_db), baseline);
    assert!(
        work_db
            .get_comment(&comment_id)
            .unwrap()
            .unwrap()
            .revise_error
            .unwrap()
            .contains("temporarily disabled")
    );
    server_state
        .feature_flags
        .set(crate::flags::DOCUMENT_ANSWER_PROPOSALS.name, true)
        .unwrap();
    let sink = make_session_sink();
    approve(dispatch_ctx(&server_state, &work_db, &sink), &entry).await;
    assert!(matches!(
        sink.next().await.unwrap().payload,
        FrontendEvent::CommentResult { .. }
    ));
    assert_eq!(
        proposal_state(&work_db, &entry),
        boss_protocol::ProposedEditState::Approved
    );
    assert_eq!(task_rows(&work_db), baseline + 1);
    assert!(
        work_db
            .get_comment(&comment_id)
            .unwrap()
            .unwrap()
            .revise_error
            .is_none()
    );
}

#[tokio::test]
async fn kill_switch_keeps_document_prose_without_storing_a_proposal() {
    let (server_state, _dir) = crate::app::tests::test_server_state_with_pr_state_checker(open_checker());
    let work_db = server_state.work_db.clone();
    let (comment_id, execution_id, _) = seed_document_answering(&work_db);
    server_state
        .feature_flags
        .set(crate::flags::DOCUMENT_ANSWER_PROPOSALS.name, false)
        .unwrap();
    let sink = make_session_sink();
    handle_comments_post_answer(
        dispatch_ctx(&server_state, &work_db, &sink),
        rpc::CommentsPostAnswer {
            run_id: execution_id,
            body: "Clarify the rollout steps.".into(),
            proposed_edit: Some(guide_proposal()),
        },
    )
    .await;
    let envelope = sink.next().await.expect("post-answer reply");
    assert!(
        matches!(envelope.payload, FrontendEvent::CommentResult { .. }),
        "got {:?}",
        envelope.payload
    );
    let entries = work_db.list_comment_thread_entries(&comment_id).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].body, "Clarify the rollout steps.");
    assert!(entries[0].proposed_edit.is_none());
}

#[tokio::test]
async fn kill_switch_hides_stored_document_proposal_cards_on_list() {
    let (server_state, _dir) = crate::app::tests::test_server_state_with_pr_state_checker(open_checker());
    let work_db = server_state.work_db.clone();
    let (comment_id, execution_id, artifact) = seed_document_answering(&work_db);
    work_db
        .apply_answer_agent_reply(
            &execution_id,
            "Clarify the rollout steps.",
            Some(guide_proposal()),
            None,
        )
        .unwrap();
    assert!(
        work_db.list_comment_thread_entries(&comment_id).unwrap()[0]
            .proposed_edit
            .is_some()
    );
    server_state
        .feature_flags
        .set(crate::flags::DOCUMENT_ANSWER_PROPOSALS.name, false)
        .unwrap();
    let sink = make_session_sink();
    handle_comments_list(
        dispatch_ctx(&server_state, &work_db, &sink),
        rpc::CommentsList {
            artifact_kind: "pr_doc".into(),
            artifact_id: artifact,
            include_resolved: false,
        },
    )
    .await;
    let envelope = sink.next().await.expect("list reply");
    let FrontendEvent::CommentsList { comments, .. } = envelope.payload else {
        panic!("expected CommentsList, got {:?}", envelope.payload);
    };
    let listed = comments
        .iter()
        .find(|row| row.comment.id == comment_id)
        .expect("document comment listed");
    assert!(listed.thread_entries[0].proposed_edit.is_none());
}
