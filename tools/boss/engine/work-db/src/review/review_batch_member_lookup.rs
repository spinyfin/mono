//! Read-only lookups for individual `pr_review_batch_members` rows by member
//! id or linked report proposal id.

use boss_protocol::ReviewBatchMember;

use crate::review_batches::map_review_batch_member;
use crate::*;

#[work_db_boundary::instrument]
impl WorkDb {
    /// Look up one review-batch member by its durable `rvm_…` id.
    pub fn review_batch_member(&self, member_id: &str) -> Result<Option<ReviewBatchMember>> {
        let conn = self.connect()?;
        conn.prepare_cached(
            "SELECT id, batch_id, attempt, created_at, provider_effort,
                    requested_driver, resolved_model, role, status, updated_at,
                    execution_id, report_proposal_id, terminal_at
             FROM pr_review_batch_members
             WHERE id = ?1",
        )?
        .query_row(params![member_id], map_review_batch_member)
        .optional()
        .map_err(Into::into)
    }

    /// Look up the review-batch member linked to a `review_report` proposal id.
    pub fn review_batch_member_for_report_proposal(&self, proposal_id: &str) -> Result<Option<ReviewBatchMember>> {
        let conn = self.connect()?;
        conn.prepare_cached(
            "SELECT id, batch_id, attempt, created_at, provider_effort,
                    requested_driver, resolved_model, role, status, updated_at,
                    execution_id, report_proposal_id, terminal_at
             FROM pr_review_batch_members
             WHERE report_proposal_id = ?1
             ORDER BY attempt DESC, id DESC
             LIMIT 1",
        )?
        .query_row(params![proposal_id], map_review_batch_member)
        .optional()
        .map_err(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use boss_protocol::{
        ProposalKind, ReviewBatchMemberRole, ReviewBatchMemberStatus, ReviewBatchPhase, ReviewClassification,
        ReviewLanguageBucket, ReviewProfile,
    };

    use super::*;

    #[test]
    fn review_batch_member_looks_up_by_member_id_and_report_proposal_id() {
        let db = WorkDb::open_in_memory().unwrap();
        let product = db
            .create_product(
                CreateProductInput::builder()
                    .name("Lookup Test")
                    .repo_remote_url("https://github.com/org/repo")
                    .build(),
            )
            .unwrap();
        let chore = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(product.id)
                    .name("Chore")
                    .autostart(false)
                    .build(),
            )
            .unwrap();
        let execution = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(chore.id.clone())
                    .kind(ExecutionKind::PrReview)
                    .status(ExecutionStatus::Running)
                    .build(),
            )
            .unwrap();
        let classification = ReviewClassification::builder()
            .changed_files(vec!["src/lib.rs".to_owned()])
            .complexity_flags(vec![])
            .has_production_code(true)
            .metadata_missing(vec![])
            .production_languages(vec![ReviewLanguageBucket::Rust])
            .profile(ReviewProfile::Light)
            .subsystem_buckets(vec!["tools/boss".to_owned()])
            .additions(10)
            .deletions(2)
            .build();
        let (batch, members) = db
            .create_review_batch(
                ReviewBatchCreateInput::builder()
                    .cycle_root_id(chore.id.clone())
                    .base_sha("base_sha")
                    .classification(classification)
                    .phase(ReviewBatchPhase::PreMerge)
                    .pr_number(10)
                    .pr_url("https://github.com/org/repo/pull/10")
                    .target_sha("head_sha")
                    .build(),
                &[ReviewBatchMemberCreateInput::builder()
                    .attempt(1)
                    .provider_effort("high")
                    .requested_driver("codex")
                    .resolved_model("gpt-5.4")
                    .role(ReviewBatchMemberRole::CodexReviewer)
                    .status(ReviewBatchMemberStatus::Running)
                    .execution_id(execution.id.clone())
                    .build()],
            )
            .unwrap();
        let member = &members[0];
        let payload_json = serde_json::json!({
            "batch_id": batch.id,
            "target_sha": "head_sha",
            "report": {
                "batch_id": batch.id,
                "pr_url": "https://github.com/org/repo/pull/10",
                "target_sha": "head_sha",
                "phase": "pre_merge",
                "summary": "Clean.",
                "coverage": {
                    "files_inspected": ["src/lib.rs"],
                    "files_omitted": [],
                    "limitations": []
                },
                "findings": []
            }
        })
        .to_string();
        let outcome = db
            .submit_worker_proposal(SubmitWorkerProposalInput {
                execution_id: &execution.id,
                work_item_id: &chore.id,
                kind: ProposalKind::ReviewReport,
                payload_json: &payload_json,
                idempotency_key: "lookup-test-1",
            })
            .unwrap()
            .unwrap();
        let proposal_id = outcome.proposal.id;

        let by_id = db.review_batch_member(&member.id).unwrap().expect("member found");
        assert_eq!(by_id.id, member.id);
        assert_eq!(by_id.report_proposal_id.as_deref(), Some(proposal_id.as_str()));

        let by_proposal = db
            .review_batch_member_for_report_proposal(&proposal_id)
            .unwrap()
            .expect("member found by proposal");
        assert_eq!(by_proposal.id, member.id);

        let found_proposal = db.find_worker_proposal(&proposal_id).unwrap().expect("proposal found");
        assert_eq!(found_proposal.id, proposal_id);

        assert!(db.review_batch_member("rvm_missing").unwrap().is_none());
        assert!(
            db.review_batch_member_for_report_proposal("prp_missing")
                .unwrap()
                .is_none()
        );
        assert!(db.find_worker_proposal("prp_missing").unwrap().is_none());
    }
}
