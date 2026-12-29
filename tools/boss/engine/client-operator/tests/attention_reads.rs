//! `AttentionService` handlers over one seeded database.

use std::sync::Arc;

use boss_client_operator::AttentionServiceImpl;
use boss_client_operator_test_support::TestRuntime;
use boss_client_operator_test_support::review_fixture::{
    self, DOC_ARTIFACT, DOC_ARTIFACT_OTHER_HOST, DOC_ARTIFACT_SLUG, ReviewFixture,
};
use boss_protocol_client_operator::v1 as proto;
use boss_protocol_client_operator::v1::attention_service_server::AttentionService;
use boss_protocol_client_operator::v1::comment_answer_run::Workspace;
use tonic::{Code, Request};

struct Setup {
    _dir: tempfile::TempDir,
    fixture: ReviewFixture,
    service: AttentionServiceImpl,
}

fn setup() -> Setup {
    let dir = tempfile::tempdir().unwrap();
    let fixture = review_fixture::seed(dir.path());
    let service = AttentionServiceImpl::new(Arc::new(TestRuntime { db: fixture.db.clone() }));
    Setup {
        _dir: dir,
        fixture,
        service,
    }
}

impl Setup {
    async fn list(&self, artifact: Option<(&str, &str)>, include_resolved: bool) -> proto::ListCommentsResponse {
        let request = proto::ListCommentsRequest {
            artifact: artifact.map(|(kind, id)| proto::CommentArtifact {
                kind: kind.to_owned(),
                id: id.to_owned(),
            }),
            include_resolved,
        };
        self.service
            .list_comments(Request::new(request))
            .await
            .unwrap()
            .into_inner()
    }
}

fn bodies(response: &proto::ListCommentsResponse) -> Vec<&str> {
    let mut bodies: Vec<_> = response
        .comments
        .iter()
        .map(|entry| entry.comment.as_ref().unwrap().body.as_str())
        .collect();
    bodies.sort_unstable();
    bodies
}

#[tokio::test]
async fn comments_list_across_artifacts_or_within_one() {
    let setup = setup();
    let open = setup.list(None, false).await;
    assert_eq!(open.artifact, None);
    assert_eq!(bodies(&open), ["Name the flag here.", "Why is this retried?"]);
    assert_eq!(bodies(&setup.list(None, true).await).len(), 3);

    let task = setup.list(Some(("work_item", &setup.fixture.task_id)), true).await;
    assert_eq!(bodies(&task), ["Fix the typo.", "Why is this retried?"]);
    assert_eq!(task.artifact.unwrap().id, setup.fixture.task_id);
    assert_eq!(task.pr_doc_hint, None);
}

#[tokio::test]
async fn a_pr_doc_slug_resolves_and_another_host_is_only_hinted() {
    let setup = setup();
    let resolved = setup.list(Some(("pr_doc", DOC_ARTIFACT_SLUG)), false).await;
    assert_eq!(resolved.artifact.as_ref().unwrap().id, DOC_ARTIFACT);
    assert_eq!(bodies(&resolved), ["Name the flag here."]);

    let elsewhere = setup.list(Some(("pr_doc", DOC_ARTIFACT_OTHER_HOST)), false).await;
    assert!(elsewhere.comments.is_empty());
    assert_eq!(elsewhere.pr_doc_hint.as_deref(), Some(DOC_ARTIFACT));
}

#[tokio::test]
async fn a_comment_comes_with_its_thread_and_runs() {
    let setup = setup();
    let comment_id = setup.fixture.question_comment_id.clone();
    let detail = setup
        .service
        .get_comment(Request::new(proto::GetCommentRequest {
            comment_id: comment_id.clone(),
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(detail.comment.unwrap().id, comment_id);
    let entries: Vec<_> = detail.thread_entries.iter().map(|entry| entry.id.as_str()).collect();
    assert_eq!(entries, ["cte_answer", "cte_followup"]);

    let runs = setup
        .service
        .list_comment_answer_runs(Request::new(proto::ListCommentAnswerRunsRequest { comment_id }))
        .await
        .unwrap()
        .into_inner()
        .answer_runs;
    assert_eq!(runs, detail.answer_runs);
    assert_eq!(runs.len(), 3);
    assert_eq!(runs[0].workspace, Some(Workspace::WorkspaceId("mono-agent-007".into())));
    assert_eq!(runs[1].workspace, None);
    assert!(
        matches!(&runs[2].workspace, Some(Workspace::WorkspaceError(error)) if error.contains("exec_missing")),
        "{:?}",
        runs[2].workspace
    );
}

#[tokio::test]
async fn an_unknown_comment_is_not_found() {
    let setup = setup();
    let get = setup
        .service
        .get_comment(Request::new(proto::GetCommentRequest {
            comment_id: "nope".into(),
        }))
        .await
        .unwrap_err();
    let runs = setup
        .service
        .list_comment_answer_runs(Request::new(proto::ListCommentAnswerRunsRequest {
            comment_id: "nope".into(),
        }))
        .await
        .unwrap_err();
    for refused in [get, runs] {
        assert_eq!(refused.code(), Code::NotFound);
        assert_eq!(refused.message(), "unknown comment: nope");
    }
}
