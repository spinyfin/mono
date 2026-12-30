//! `boss.client.v1.AttentionService` handlers and caller policies.

use std::sync::Arc;

use boss_client_grpc::MethodPolicy;
use boss_protocol::AnswerAgentRun;
use boss_protocol_client_convert::comments::{
    answer_run_to_proto, comment_to_proto, comment_with_thread_to_proto, thread_entry_to_proto,
};
use boss_protocol_client_operator::v1 as proto;
use boss_protocol_client_operator::v1::attention_service_server::AttentionService;
use boss_work_db::WorkDb;
use tonic::{Request, Response, Status};

use crate::OperatorRuntime;
use crate::read::{read, read_failed, read_policy};

/// Per-operation caller policies for `AttentionService`.
pub const POLICIES: &[MethodPolicy] = &[
    read_policy("/boss.client.v1.AttentionService/ListComments"),
    read_policy("/boss.client.v1.AttentionService/GetComment"),
    read_policy("/boss.client.v1.AttentionService/ListCommentAnswerRuns"),
];

#[derive(Clone)]
pub struct AttentionServiceImpl {
    runtime: Arc<dyn OperatorRuntime>,
}

impl AttentionServiceImpl {
    pub fn new(runtime: Arc<dyn OperatorRuntime>) -> Self {
        Self { runtime }
    }
}

#[tonic::async_trait]
impl AttentionService for AttentionServiceImpl {
    async fn list_comments(
        &self,
        request: Request<proto::ListCommentsRequest>,
    ) -> Result<Response<proto::ListCommentsResponse>, Status> {
        let request = request.into_inner();
        read(&self.runtime, move |db| list_comments(&db, request))
            .await
            .map_err(|error| *error)
    }

    async fn get_comment(
        &self,
        request: Request<proto::GetCommentRequest>,
    ) -> Result<Response<proto::GetCommentResponse>, Status> {
        let comment_id = request.into_inner().comment_id;
        read(&self.runtime, move |db| {
            let comment = existing_comment(&db, &comment_id)?;
            let thread = db
                .list_comment_thread_entries(&comment_id)
                .map_err(read_failed("listing comment thread entries"))?;
            Ok(proto::GetCommentResponse {
                comment: Some(comment),
                thread_entries: thread.iter().map(thread_entry_to_proto).collect(),
                answer_runs: answer_runs(&db, &comment_id)?,
            })
        })
        .await
        .map_err(|error| *error)
    }

    async fn list_comment_answer_runs(
        &self,
        request: Request<proto::ListCommentAnswerRunsRequest>,
    ) -> Result<Response<proto::ListCommentAnswerRunsResponse>, Status> {
        let comment_id = request.into_inner().comment_id;
        read(&self.runtime, move |db| {
            existing_comment(&db, &comment_id)?;
            Ok(proto::ListCommentAnswerRunsResponse {
                answer_runs: answer_runs(&db, &comment_id)?,
            })
        })
        .await
        .map_err(|error| *error)
    }
}

fn list_comments(db: &WorkDb, request: proto::ListCommentsRequest) -> Result<proto::ListCommentsResponse, Box<Status>> {
    let include_resolved = request.include_resolved;
    let Some(proto::CommentArtifact { kind, id }) = request.artifact else {
        let comments = db
            .list_all_comments_with_thread(include_resolved)
            .map_err(read_failed("listing comments across all artifacts"))?;
        return Ok(proto::ListCommentsResponse {
            artifact: None,
            comments: comments.iter().map(comment_with_thread_to_proto).collect(),
            pr_doc_hint: None,
        });
    };
    // `pr_doc` ids are stored with the repository spelled as a remote URL,
    // while callers routinely use the `owner/repo` slug.
    let is_pr_doc = kind == "pr_doc";
    let id = if is_pr_doc {
        db.resolve_pr_doc_artifact_id(&id)
            .map_err(read_failed("resolving pr_doc artifact id"))?
    } else {
        id
    };
    let comments = db
        .list_comments_with_thread(&kind, &id, include_resolved)
        .map_err(read_failed("listing comments"))?;
    let pr_doc_hint = if is_pr_doc {
        db.pr_doc_artifact_hint(&id)
            .map_err(read_failed("looking up pr_doc artifact hint"))?
    } else {
        None
    };
    Ok(proto::ListCommentsResponse {
        artifact: Some(proto::CommentArtifact { kind, id }),
        comments: comments.iter().map(comment_with_thread_to_proto).collect(),
        pr_doc_hint,
    })
}

fn existing_comment(db: &WorkDb, comment_id: &str) -> Result<proto::Comment, Box<Status>> {
    db.get_comment(comment_id)
        .map_err(read_failed("fetching comment"))?
        .map(|comment| comment_to_proto(&comment))
        .ok_or_else(|| Box::new(Status::not_found(format!("unknown comment: {comment_id}"))))
}

fn answer_runs(db: &WorkDb, comment_id: &str) -> Result<Vec<proto::CommentAnswerRun>, Box<Status>> {
    let runs = db
        .list_answer_agent_runs_for_comment(comment_id)
        .map_err(read_failed("listing answer-agent runs"))?;
    Ok(runs.iter().map(|run| answer_run(db, run)).collect())
}

/// A run with the workspace its execution used. A run whose execution cannot be
/// read is still listed, carrying the reason.
fn answer_run(db: &WorkDb, run: &AnswerAgentRun) -> proto::CommentAnswerRun {
    use proto::comment_answer_run::Workspace;

    let workspace = run
        .execution_id
        .as_deref()
        .and_then(|execution_id| match db.get_execution(execution_id) {
            Ok(execution) => execution.cube_workspace_id.map(Workspace::WorkspaceId),
            Err(error) => Some(Workspace::WorkspaceError(format!("{error:#}"))),
        });
    proto::CommentAnswerRun {
        run: Some(answer_run_to_proto(run)),
        workspace,
    }
}
