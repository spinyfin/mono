//! Integration test: drive the Phase-2 `comments_*` RPCs through the wire
//! layer against an in-process engine, and confirm the
//! `comments.artifact.*` subscription topic fires on a mutation. Mirrors
//! the harness in `work_crud.rs`. Design:
//! `tools/boss/docs/designs/comments-in-markdown-viewer.md`.

use std::time::Duration;

use anyhow::{Result, anyhow};
use boss_client::BossClient;
use boss_protocol::{
    CommentAnchor, CommentWithThread, CreateCommentInput, FrontendEvent, FrontendRequest, ResolvedComment,
    TopicEventPayload, WorkComment, comment_topic,
};

mod common;
mod guide_comments_crud;
mod watcher_support;
use common::TestEngine;
use watcher_support::subscribe_watcher;

fn anchor(exact: &str, prefix: &str, suffix: &str) -> CommentAnchor {
    CommentAnchor {
        exact: exact.to_owned(),
        prefix: prefix.to_owned(),
        suffix: suffix.to_owned(),
    }
}

async fn create_comment(client: &mut BossClient, input: CreateCommentInput) -> Result<WorkComment> {
    match client
        .send_request(&FrontendRequest::CommentsCreate {
            input,
            guide_version_id: None,
        })
        .await?
    {
        FrontendEvent::CommentResult { comment } => Ok(comment),
        other => Err(unexpected("comments_create", other)),
    }
}

async fn list_comments(
    client: &mut BossClient,
    artifact_kind: &str,
    artifact_id: &str,
    include_resolved: bool,
) -> Result<Vec<CommentWithThread>> {
    match client
        .send_request(&FrontendRequest::CommentsList {
            artifact_kind: artifact_kind.to_owned(),
            artifact_id: artifact_id.to_owned(),
            include_resolved,
        })
        .await?
    {
        FrontendEvent::CommentsList { comments, .. } => Ok(comments),
        other => Err(unexpected("comments_list", other)),
    }
}

async fn resolve_comments(
    client: &mut BossClient,
    artifact_kind: &str,
    artifact_id: &str,
    plain_text: &str,
) -> Result<Vec<ResolvedComment>> {
    match client
        .send_request(&FrontendRequest::CommentsResolve {
            guide_version_id: None,
            artifact_kind: artifact_kind.to_owned(),
            artifact_id: artifact_id.to_owned(),
            plain_text: plain_text.to_owned(),
            plain_text_projection_version: 1,
        })
        .await?
    {
        FrontendEvent::CommentsResolved { comments, .. } => Ok(comments),
        other => Err(unexpected("comments_resolve", other)),
    }
}

async fn dismiss_comment(client: &mut BossClient, comment_id: &str) -> Result<WorkComment> {
    match client
        .send_request(&FrontendRequest::CommentsDismiss {
            comment_id: comment_id.to_owned(),
            actor: Some("user:me".to_owned()),
        })
        .await?
    {
        FrontendEvent::CommentResult { comment } => Ok(comment),
        other => Err(unexpected("comments_dismiss", other)),
    }
}

fn unexpected(context: &str, event: FrontendEvent) -> anyhow::Error {
    anyhow!(
        "unexpected engine event for {context}: {}",
        serde_json::to_string(&event).unwrap_or_else(|_| "<unserializable>".to_owned())
    )
}

#[tokio::test]
async fn design_comment_requires_selected_quote() -> Result<()> {
    let engine = TestEngine::spawn().await?;
    let mut client = BossClient::connect_socket(engine.socket_str()).await?;
    for quote in ["", "selected design text"] {
        let result = create_comment(
            &mut client,
            CreateCommentInput {
                artifact_kind: "pr_doc".to_owned(),
                artifact_id: "pr_doc:test:main:design.md".to_owned(),
                doc_version: "v0".to_owned(),
                anchor: anchor(quote, "", ""),
                body: "A design comment".to_owned(),
                author: "user:test".to_owned(),
                plain_text_projection_version: 1,
            },
        )
        .await;
        if quote.is_empty() {
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("comment anchor.exact may not be empty")
            );
        } else {
            assert_eq!(result?.anchor.exact, quote);
        }
    }
    assert_eq!(
        list_comments(&mut client, "pr_doc", "pr_doc:test:main:design.md", false)
            .await?
            .len(),
        1
    );
    Ok(())
}

#[tokio::test]
async fn comments_create_list_resolve_dismiss_round_trip() -> Result<()> {
    let engine = TestEngine::spawn().await?;
    let mut client = BossClient::connect_socket(engine.socket_str()).await?;

    let kind = "work_item";
    let id = "task_round_trip";
    let doc = "Alpha beta gamma. The sample span sits here. Delta epsilon.";

    let c1 = create_comment(
        &mut client,
        CreateCommentInput {
            artifact_kind: kind.to_owned(),
            artifact_id: id.to_owned(),
            doc_version: "v0".to_owned(),
            anchor: anchor("sample span", "The ", " sits here"),
            body: "first comment".to_owned(),
            author: "user:test@example.com".to_owned(),
            plain_text_projection_version: 1,
        },
    )
    .await?;
    assert_eq!(c1.status, "active");
    assert_eq!(c1.anchor.exact, "sample span");

    let _c2 = create_comment(
        &mut client,
        CreateCommentInput {
            artifact_kind: kind.to_owned(),
            artifact_id: id.to_owned(),
            doc_version: "v0".to_owned(),
            anchor: anchor("Delta epsilon", "here. ", ""),
            body: "second comment".to_owned(),
            author: "user:test@example.com".to_owned(),
            plain_text_projection_version: 1,
        },
    )
    .await?;

    // List returns both active comments.
    assert_eq!(list_comments(&mut client, kind, id, false).await?.len(), 2);

    // Resolve against the current doc: the first anchor exact-matches.
    let resolved = resolve_comments(&mut client, kind, id, doc).await?;
    assert_eq!(resolved.len(), 2);
    let first = resolved
        .iter()
        .find(|r| r.comment.id == c1.id)
        .expect("c1 present in resolution");
    assert_eq!(first.resolution.kind, "exact");
    let start = first.resolution.start.unwrap() as usize;
    let length = first.resolution.length.unwrap() as usize;
    let span: String = doc.chars().skip(start).take(length).collect();
    assert_eq!(span, "sample span");

    // Resolve against a doc where the first span is gone → orphan.
    let edited = "Alpha beta gamma. Delta epsilon. Nothing else remains in this body.";
    let reresolved = resolve_comments(&mut client, kind, id, edited).await?;
    let first_again = reresolved.iter().find(|r| r.comment.id == c1.id).expect("c1 present");
    assert_eq!(first_again.resolution.kind, "orphan");

    // Soft-dismiss the first comment: hidden by default, revealed with the
    // include_resolved toggle.
    let dismissed = dismiss_comment(&mut client, &c1.id).await?;
    assert_eq!(dismissed.status, "resolved");
    let default_list = list_comments(&mut client, kind, id, false).await?;
    assert!(default_list.iter().all(|c| c.comment.id != c1.id));
    let full_list = list_comments(&mut client, kind, id, true).await?;
    assert!(
        full_list
            .iter()
            .any(|c| c.comment.id == c1.id && c.comment.status == "resolved")
    );

    Ok(())
}

#[tokio::test]
async fn comment_topic_invalidation_reaches_subscriber() -> Result<()> {
    let engine = TestEngine::spawn().await?;
    let mut writer = BossClient::connect_socket(engine.socket_str()).await?;

    let kind = "work_item";
    let id = "task_sub";
    let topic = comment_topic(kind, id);
    let watcher = subscribe_watcher(engine.socket_str(), topic.clone()).await?;

    let _c = create_comment(
        &mut writer,
        CreateCommentInput {
            artifact_kind: kind.to_owned(),
            artifact_id: id.to_owned(),
            doc_version: "v0".to_owned(),
            anchor: anchor("anything", "", ""),
            body: "watch me".to_owned(),
            author: "user:test@example.com".to_owned(),
            plain_text_projection_version: 1,
        },
    )
    .await?;

    let invalidation = watcher.next_invalidation(Duration::from_secs(2)).await?;
    assert_eq!(invalidation.topic, topic);
    match invalidation.event {
        TopicEventPayload::WorkInvalidated { reason, item_ids, .. } => {
            assert_eq!(reason, "comment_created");
            assert_eq!(item_ids, vec![id.to_owned()]);
        }
        TopicEventPayload::ExecutionInvalidated { .. } => {
            panic!("unexpected execution invalidation on comment topic")
        }
        TopicEventPayload::WorkEditorialAction { .. } => {
            panic!("unexpected editorial action on comment topic")
        }
        TopicEventPayload::ResyncRequired => {
            panic!("unexpected resync marker on comment topic")
        }
        TopicEventPayload::WorkerPaneCapture { .. } => {
            panic!("unexpected pane capture on comment topic")
        }
        TopicEventPayload::CoordinatorChat { .. } => {
            panic!("unexpected coordinator chat update on comment topic")
        }
        TopicEventPayload::WorkerConversation { .. } => {
            panic!("unexpected worker conversation update on comment topic")
        }
    }

    Ok(())
}

/// Read-only detail RPCs: `CommentsGet` returns the comment + empty
/// thread/runs for a freshly created comment; `ListAnswerAgentRuns`
/// returns the same empty runs vector. An unknown id is a WorkError.
#[tokio::test]
async fn comments_get_and_list_answer_agent_runs() -> Result<()> {
    let engine = TestEngine::spawn().await?;
    let mut client = BossClient::connect_socket(engine.socket_str()).await?;

    let created = create_comment(
        &mut client,
        CreateCommentInput {
            artifact_kind: "work_item".to_owned(),
            artifact_id: "task_readonly".to_owned(),
            doc_version: "v0".to_owned(),
            anchor: anchor("span", "", ""),
            body: "why does this fail?".to_owned(),
            author: "user:test@example.com".to_owned(),
            plain_text_projection_version: 1,
        },
    )
    .await?;

    match client
        .send_request(&FrontendRequest::CommentsGet {
            comment_id: created.id.clone(),
        })
        .await?
    {
        FrontendEvent::CommentsGetResult {
            comment,
            thread_entries,
            answer_agent_runs,
        } => {
            assert_eq!(comment.id, created.id);
            assert_eq!(comment.body, "why does this fail?");
            assert!(thread_entries.is_empty(), "fresh comment has no thread entries");
            assert!(answer_agent_runs.is_empty(), "fresh comment has no answer-agent runs");
        }
        other => return Err(unexpected("comments_get", other)),
    }

    match client
        .send_request(&FrontendRequest::ListAnswerAgentRuns {
            comment_id: created.id.clone(),
        })
        .await?
    {
        FrontendEvent::AnswerAgentRunsList {
            comment_id,
            answer_agent_runs,
        } => {
            assert_eq!(comment_id, created.id);
            assert!(answer_agent_runs.is_empty());
        }
        other => return Err(unexpected("list_answer_agent_runs", other)),
    }

    match client
        .send_request(&FrontendRequest::CommentsGet {
            comment_id: "cmt_does_not_exist".to_owned(),
        })
        .await?
    {
        FrontendEvent::WorkError { message } => {
            assert!(
                message.contains("unknown comment"),
                "expected unknown-comment WorkError, got: {message}"
            );
        }
        other => return Err(unexpected("comments_get unknown", other)),
    }

    match client
        .send_request(&FrontendRequest::ListAnswerAgentRuns {
            comment_id: "cmt_does_not_exist".to_owned(),
        })
        .await?
    {
        FrontendEvent::WorkError { message } => {
            assert!(
                message.contains("unknown comment"),
                "expected unknown-comment WorkError, got: {message}"
            );
        }
        other => return Err(unexpected("list_answer_agent_runs unknown", other)),
    }

    Ok(())
}
