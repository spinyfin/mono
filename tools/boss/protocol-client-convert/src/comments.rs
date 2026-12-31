//! Conversions for the comment reads.

use boss_protocol::{
    AnswerAgentRun, AnswerProposedEdit, CommentAnchor, CommentThreadEntry, CommentWithThread, GuideCommentContext,
    ProposedEditInput, ProposedEditState, ProposedTextReplacement, WorkComment,
};
use boss_protocol_client_operator::v1 as proto;

use crate::ConvertError;

proto_enum!(
    edit_state_to_proto,
    edit_state_from_proto,
    ProposedEditState,
    ProposedEditState,
    [Proposed, Approved, Dismissed, Superseded]
);

pub fn comment_to_proto(value: &WorkComment) -> proto::Comment {
    proto::Comment {
        id: value.id.clone(),
        artifact_kind: value.artifact_kind.clone(),
        artifact_id: value.artifact_id.clone(),
        doc_version: value.doc_version.clone(),
        plain_text_projection_version: value.plain_text_projection_version,
        anchor: Some(proto::CommentAnchor {
            exact: value.anchor.exact.clone(),
            prefix: value.anchor.prefix.clone(),
            suffix: value.anchor.suffix.clone(),
        }),
        guide_context: value.guide_context.as_ref().map(|context| proto::GuideCommentContext {
            version_id: context.version_id.clone(),
            comparison_id: context.comparison_id.clone(),
            packet_hash: context.packet_hash.clone(),
            base_sha: context.base_sha.clone(),
            merge_base_sha: context.merge_base_sha.clone(),
            head_sha: context.head_sha.clone(),
        }),
        author: value.author.clone(),
        body: value.body.clone(),
        status: value.status.clone(),
        created_at: value.created_at.clone(),
        updated_at: value.updated_at.clone(),
        dismissed_at: value.dismissed_at.clone(),
        last_resolved_with: value.last_resolved_with.clone(),
        status_actor: value.status_actor.clone(),
        intent: value.intent.clone(),
        intent_confidence: value.intent_confidence,
        intent_classified_at: value.intent_classified_at.clone(),
        intent_overridden_by: value.intent_overridden_by.clone(),
        revise_task_id: value.revise_task_id.clone(),
        intent_classification_failed_at: value.intent_classification_failed_at.clone(),
        intent_classification_error: value.intent_classification_error.clone(),
        reopened_at: value.reopened_at.clone(),
        revise_failed_at: value.revise_failed_at.clone(),
        revise_error: value.revise_error.clone(),
        revise_needs_attention: value.revise_needs_attention,
    }
}

pub fn comment_from_proto(value: proto::Comment) -> Result<WorkComment, ConvertError> {
    let anchor = value.anchor.ok_or(ConvertError::MissingField("anchor"))?;
    Ok(WorkComment {
        id: value.id,
        artifact_kind: value.artifact_kind,
        artifact_id: value.artifact_id,
        doc_version: value.doc_version,
        plain_text_projection_version: value.plain_text_projection_version,
        anchor: CommentAnchor {
            exact: anchor.exact,
            prefix: anchor.prefix,
            suffix: anchor.suffix,
        },
        guide_context: value.guide_context.map(|context| GuideCommentContext {
            version_id: context.version_id,
            comparison_id: context.comparison_id,
            packet_hash: context.packet_hash,
            base_sha: context.base_sha,
            merge_base_sha: context.merge_base_sha,
            head_sha: context.head_sha,
        }),
        author: value.author,
        body: value.body,
        status: value.status,
        created_at: value.created_at,
        updated_at: value.updated_at,
        dismissed_at: value.dismissed_at,
        last_resolved_with: value.last_resolved_with,
        status_actor: value.status_actor,
        intent: value.intent,
        intent_confidence: value.intent_confidence,
        intent_classified_at: value.intent_classified_at,
        intent_overridden_by: value.intent_overridden_by,
        revise_task_id: value.revise_task_id,
        intent_classification_failed_at: value.intent_classification_failed_at,
        intent_classification_error: value.intent_classification_error,
        reopened_at: value.reopened_at,
        revise_failed_at: value.revise_failed_at,
        revise_error: value.revise_error,
        revise_needs_attention: value.revise_needs_attention,
    })
}

fn proposed_edit_to_proto(value: &AnswerProposedEdit) -> proto::AnswerProposedEdit {
    proto::AnswerProposedEdit {
        proposal: Some(proto::ProposedEditInput {
            version: value.proposal.version,
            title: value.proposal.title.clone(),
            instruction: value.proposal.instruction.clone(),
            replacements: value
                .proposal
                .replacements
                .iter()
                .map(|replacement| proto::ProposedTextReplacement {
                    path: replacement.path.clone(),
                    old_text: replacement.old_text.clone(),
                    new_text: replacement.new_text.clone(),
                })
                .collect(),
        }),
        state: edit_state_to_proto(value.state).into(),
        revision_id: value.revision_id.clone(),
        revision_status: value.revision_status.clone(),
        revision_product_id: value.revision_product_id.clone(),
    }
}

fn proposed_edit_from_proto(value: proto::AnswerProposedEdit) -> Result<AnswerProposedEdit, ConvertError> {
    let proposal = value.proposal.ok_or(ConvertError::MissingField("proposal"))?;
    Ok(AnswerProposedEdit {
        proposal: ProposedEditInput {
            version: proposal.version,
            title: proposal.title,
            instruction: proposal.instruction,
            replacements: proposal
                .replacements
                .into_iter()
                .map(|replacement| ProposedTextReplacement {
                    path: replacement.path,
                    old_text: replacement.old_text,
                    new_text: replacement.new_text,
                })
                .collect(),
        },
        state: edit_state_from_proto(value.state)?,
        revision_id: value.revision_id,
        revision_status: value.revision_status,
        revision_product_id: value.revision_product_id,
    })
}

pub fn thread_entry_to_proto(value: &CommentThreadEntry) -> proto::CommentThreadEntry {
    proto::CommentThreadEntry {
        id: value.id.clone(),
        comment_id: value.comment_id.clone(),
        entry_kind: value.entry_kind.clone(),
        author: value.author.clone(),
        body: value.body.clone(),
        revise_task_id: value.revise_task_id.clone(),
        answer_agent_run_id: value.answer_agent_run_id.clone(),
        created_at: value.created_at.clone(),
        proposed_edit: value.proposed_edit.as_ref().map(proposed_edit_to_proto),
    }
}

pub fn thread_entry_from_proto(value: proto::CommentThreadEntry) -> Result<CommentThreadEntry, ConvertError> {
    Ok(CommentThreadEntry {
        id: value.id,
        comment_id: value.comment_id,
        entry_kind: value.entry_kind,
        author: value.author,
        body: value.body,
        revise_task_id: value.revise_task_id,
        answer_agent_run_id: value.answer_agent_run_id,
        created_at: value.created_at,
        proposed_edit: value.proposed_edit.map(proposed_edit_from_proto).transpose()?,
    })
}

pub fn comment_with_thread_to_proto(value: &CommentWithThread) -> proto::CommentWithThread {
    proto::CommentWithThread {
        comment: Some(comment_to_proto(&value.comment)),
        thread_entries: value.thread_entries.iter().map(thread_entry_to_proto).collect(),
        answer_agent_running: value.answer_agent_running,
        answer_agent_failed: value.answer_agent_failed,
    }
}

pub fn comment_with_thread_from_proto(value: proto::CommentWithThread) -> Result<CommentWithThread, ConvertError> {
    Ok(CommentWithThread {
        comment: comment_from_proto(value.comment.ok_or(ConvertError::MissingField("comment"))?)?,
        thread_entries: value
            .thread_entries
            .into_iter()
            .map(thread_entry_from_proto)
            .collect::<Result<_, _>>()?,
        answer_agent_running: value.answer_agent_running,
        answer_agent_failed: value.answer_agent_failed,
    })
}

pub fn answer_run_to_proto(value: &AnswerAgentRun) -> proto::AnswerAgentRun {
    proto::AnswerAgentRun {
        id: value.id.clone(),
        comment_id: value.comment_id.clone(),
        artifact_kind: value.artifact_kind.clone(),
        artifact_id: value.artifact_id.clone(),
        doc_version: value.doc_version.clone(),
        thread_turn: value.thread_turn,
        status: value.status.clone(),
        created_at: value.created_at.clone(),
        execution_id: value.execution_id.clone(),
        workspace_lease_id: value.workspace_lease_id.clone(),
        reply_body: value.reply_body.clone(),
        error_kind: value.error_kind.clone(),
        completed_at: value.completed_at.clone(),
        workspace_positioned: value.workspace_positioned,
    }
}

pub fn answer_run_from_proto(value: proto::AnswerAgentRun) -> AnswerAgentRun {
    AnswerAgentRun {
        id: value.id,
        comment_id: value.comment_id,
        artifact_kind: value.artifact_kind,
        artifact_id: value.artifact_id,
        doc_version: value.doc_version,
        thread_turn: value.thread_turn,
        status: value.status,
        created_at: value.created_at,
        execution_id: value.execution_id,
        workspace_lease_id: value.workspace_lease_id,
        reply_body: value.reply_body,
        error_kind: value.error_kind,
        completed_at: value.completed_at,
        workspace_positioned: value.workspace_positioned,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assert_enum_round_trips;

    #[test]
    fn every_enum_value_round_trips() {
        assert_enum_round_trips(edit_state_from_proto, edit_state_to_proto);
    }

    #[test]
    fn a_comment_thread_and_run_round_trip_with_every_field_set() {
        let comment = CommentWithThread {
            comment: WorkComment {
                id: "cmt_1".into(),
                artifact_kind: "pr_doc".into(),
                artifact_id: "pr_doc:a/b:main:x.md".into(),
                doc_version: "v1".into(),
                plain_text_projection_version: 2,
                anchor: CommentAnchor {
                    exact: "exact".into(),
                    prefix: "prefix".into(),
                    suffix: "suffix".into(),
                },
                guide_context: Some(GuideCommentContext {
                    version_id: "ver".into(),
                    comparison_id: "cmp".into(),
                    packet_hash: "hash".into(),
                    base_sha: "base".into(),
                    merge_base_sha: "merge-base".into(),
                    head_sha: "head".into(),
                }),
                author: "human".into(),
                body: "body".into(),
                status: "active".into(),
                created_at: "1".into(),
                updated_at: "2".into(),
                dismissed_at: Some("3".into()),
                last_resolved_with: Some("edit".into()),
                status_actor: Some("human".into()),
                intent: Some("question".into()),
                intent_confidence: Some(0.5),
                intent_classified_at: Some("4".into()),
                intent_overridden_by: Some("human".into()),
                revise_task_id: Some("task_1".into()),
                intent_classification_failed_at: Some("5".into()),
                intent_classification_error: Some("error".into()),
                reopened_at: Some("6".into()),
                revise_failed_at: Some("7".into()),
                revise_error: Some("revise failed".into()),
                revise_needs_attention: true,
            },
            thread_entries: vec![CommentThreadEntry {
                id: "cte_1".into(),
                comment_id: "cmt_1".into(),
                entry_kind: "answer".into(),
                author: "agent".into(),
                body: "answer".into(),
                revise_task_id: Some("task_2".into()),
                answer_agent_run_id: Some("aar_1".into()),
                created_at: "7".into(),
                proposed_edit: Some(AnswerProposedEdit {
                    proposal: ProposedEditInput {
                        version: 1,
                        title: "title".into(),
                        instruction: "instruction".into(),
                        replacements: vec![ProposedTextReplacement {
                            path: "x.md".into(),
                            old_text: "old".into(),
                            new_text: "new".into(),
                        }],
                    },
                    state: ProposedEditState::Approved,
                    revision_id: Some("task_3".into()),
                    revision_status: Some("done".into()),
                    revision_product_id: Some("prod_1".into()),
                }),
            }],
            answer_agent_running: true,
            answer_agent_failed: true,
        };
        assert_eq!(
            comment_with_thread_from_proto(comment_with_thread_to_proto(&comment)).unwrap(),
            comment
        );

        let run = AnswerAgentRun {
            id: "aar_1".into(),
            comment_id: "cmt_1".into(),
            artifact_kind: "work_item".into(),
            artifact_id: "task_1".into(),
            doc_version: "v1".into(),
            thread_turn: 1,
            status: "done".into(),
            created_at: "1".into(),
            execution_id: Some("exec_1".into()),
            workspace_lease_id: Some("lease".into()),
            reply_body: Some("reply".into()),
            error_kind: Some("kind".into()),
            completed_at: Some("2".into()),
            workspace_positioned: Some(false),
        };
        assert_eq!(answer_run_from_proto(answer_run_to_proto(&run)), run);
    }
}
