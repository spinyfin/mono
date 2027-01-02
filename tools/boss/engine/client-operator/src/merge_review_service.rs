//! `boss.client.v1.MergeReviewService` handlers and caller policies.

use std::sync::Arc;

use boss_client_grpc::MethodPolicy;
use boss_protocol::{
    ProposalKind, ReviewBatch, ReviewReportProposalPayload, ReviewScopeStatsFilter, ReviewVerdictProposalPayload,
    WorkerProposal,
};
use boss_protocol_client_convert::review::{
    proposal_state_to_proto, review_batch_member_to_proto, review_batch_to_proto, review_scope_stats_to_proto,
};
use boss_protocol_client_operator::v1 as proto;
use boss_protocol_client_operator::v1::merge_review_service_server::MergeReviewService;
use boss_work_db::{ReviewVerdict, WorkDb, is_informative_gate_outcome};
use tonic::{Request, Response, Status};

use crate::OperatorRuntime;
use crate::read::{read, read_failed, read_policy, resolve_work_item};

/// Per-operation caller policies for `MergeReviewService`.
pub const POLICIES: &[MethodPolicy] = &[
    read_policy("/boss.client.v1.MergeReviewService/GetReviewSummary"),
    read_policy("/boss.client.v1.MergeReviewService/ListReviewBatches"),
    read_policy("/boss.client.v1.MergeReviewService/GetReviewerReport"),
    read_policy("/boss.client.v1.MergeReviewService/GetReviewScopeStats"),
];

#[derive(Clone)]
pub struct MergeReviewServiceImpl {
    runtime: Arc<dyn OperatorRuntime>,
}

impl MergeReviewServiceImpl {
    pub fn new(runtime: Arc<dyn OperatorRuntime>) -> Self {
        Self { runtime }
    }
}

#[tonic::async_trait]
impl MergeReviewService for MergeReviewServiceImpl {
    async fn get_review_summary(
        &self,
        request: Request<proto::GetReviewSummaryRequest>,
    ) -> Result<Response<proto::GetReviewSummaryResponse>, Status> {
        let work_item = request.into_inner().work_item;
        read(&self.runtime, move |db| review_summary(&db, &work_item))
            .await
            .map_err(|error| *error)
    }

    async fn list_review_batches(
        &self,
        request: Request<proto::ListReviewBatchesRequest>,
    ) -> Result<Response<proto::ListReviewBatchesResponse>, Status> {
        let request = request.into_inner();
        let Some(selector) = request.selector else {
            return Err(Status::invalid_argument("a work item or the live selector is required"));
        };
        let include_reports = request.include_reports;
        read(&self.runtime, move |db| review_batches(&db, selector, include_reports))
            .await
            .map_err(|error| *error)
    }

    async fn get_reviewer_report(
        &self,
        request: Request<proto::GetReviewerReportRequest>,
    ) -> Result<Response<proto::GetReviewerReportResponse>, Status> {
        let id = request.into_inner().member_or_proposal_id;
        read(&self.runtime, move |db| reviewer_report(&db, &id))
            .await
            .map_err(|error| *error)
    }

    async fn get_review_scope_stats(
        &self,
        request: Request<proto::GetReviewScopeStatsRequest>,
    ) -> Result<Response<proto::GetReviewScopeStatsResponse>, Status> {
        let request = request.into_inner();
        let filter = ReviewScopeStatsFilter {
            product: request.product,
            since_epoch_s: request.since_epoch_s,
            until_epoch_s: request.until_epoch_s,
        };
        read(&self.runtime, move |db| {
            let report = db
                .review_scope_stats(&filter)
                .map_err(read_failed("reading review scope-gate stats"))?;
            Ok(review_scope_stats_to_proto(&report))
        })
        .await
        .map_err(|error| *error)
    }
    async fn read_ci_job_log(
        &self,
        request: Request<proto::ReadCiJobLogRequest>,
    ) -> Result<Response<proto::ReadCiJobLogResponse>, Status> {
        crate::merge_review_actions::read_ci_job_log(&self.runtime, request)
            .await
            .map_err(|error| *error)
    }

    async fn retry_ci_job(
        &self,
        request: Request<proto::RetryCiJobRequest>,
    ) -> Result<Response<proto::RetryCiJobResponse>, Status> {
        crate::merge_review_actions::retry_ci_job(&self.runtime, request)
            .await
            .map_err(|error| *error)
    }

    async fn trigger_pr_review(
        &self,
        request: Request<proto::TriggerPrReviewRequest>,
    ) -> Result<Response<proto::TriggerPrReviewResponse>, Status> {
        crate::merge_review_actions::trigger_pr_review(&self.runtime, request)
            .await
            .map_err(|error| *error)
    }

    async fn get_review_drivers(
        &self,
        request: Request<proto::GetReviewDriversRequest>,
    ) -> Result<Response<proto::ReviewDriversResponse>, Status> {
        crate::merge_review_actions::get_review_drivers(&self.runtime, request)
            .await
            .map_err(|error| *error)
    }

    async fn set_review_drivers(
        &self,
        request: Request<proto::SetReviewDriversRequest>,
    ) -> Result<Response<proto::ReviewDriversResponse>, Status> {
        crate::merge_review_actions::set_review_drivers(&self.runtime, request)
            .await
            .map_err(|error| *error)
    }

    async fn list_merge_clicks(
        &self,
        request: Request<proto::ListMergeClicksRequest>,
    ) -> Result<Response<proto::ListMergeClicksResponse>, Status> {
        crate::merge_review_actions::list_merge_clicks(&self.runtime, request)
            .await
            .map_err(|error| *error)
    }
}

fn review_summary(db: &WorkDb, work_item: &str) -> Result<proto::GetReviewSummaryResponse, Box<Status>> {
    let work_item_id = resolve_work_item(db, work_item)?;
    let Some(pr_status) = db
        .get_pr_status_snapshot(&work_item_id)
        .map_err(read_failed("reading PR status snapshot"))?
    else {
        return Ok(proto::GetReviewSummaryResponse {
            work_item_id,
            ..Default::default()
        });
    };
    let history = db
        .review_verdicts_for_work_item(&work_item_id)
        .map_err(read_failed("reading review verdict history"))?;
    let cycle_root_id = db
        .resolve_review_cycle_root(&work_item_id)
        .map_err(read_failed("resolving review cycle root"))?;
    let batches = db
        .review_batches_for_cycle_root(&cycle_root_id)
        .map_err(read_failed("reading review batches"))?
        .iter()
        .map(|batch| batch_detail(db, batch, Vec::new()))
        .collect();
    let finding_outcomes = history
        .iter()
        .map(|verdict| finding_outcomes(db, &verdict.id))
        .collect::<Result<_, _>>()?;
    Ok(proto::GetReviewSummaryResponse {
        work_item_id,
        pr_status: Some(proto::PrStatus {
            pr_url: pr_status.pr_url,
            mergeable: pr_status.mergeable,
            merge_state_status: pr_status.merge_state_status,
            head_sha: pr_status.head_sha,
            observed_at: pr_status.observed_at,
        }),
        verdicts: history.into_iter().map(verdict_to_proto).collect(),
        batches,
        finding_outcomes,
    })
}

fn verdict_to_proto(verdict: ReviewVerdict) -> proto::ReviewVerdict {
    proto::ReviewVerdict {
        informative: is_informative_gate_outcome(&verdict.gate_outcome),
        id: verdict.id,
        execution_id: verdict.execution_id,
        work_item_id: verdict.work_item_id,
        head_sha: verdict.head_sha,
        findings_count: verdict.findings_count,
        held_back_finding_ids: verdict.held_back_finding_ids,
        revision_warranted: verdict.revision_warranted,
        gate_outcome: verdict.gate_outcome,
        revision_task_id: verdict.revision_task_id,
        created_at: verdict.created_at,
    }
}

fn finding_outcomes(db: &WorkDb, verdict_id: &str) -> Result<proto::ReviewFindingOutcomes, Box<Status>> {
    let records = db
        .review_finding_outcomes(verdict_id)
        .map_err(read_failed("reading review finding outcomes"))?
        .into_iter()
        .map(|record| proto::ReviewFindingOutcomeRecord {
            execution_id: record.execution_id,
            proposal_id: record.id,
            state: proposal_state_to_proto(record.state).into(),
            submitted_at: record.created_at,
            payload_json: record.payload_json,
        })
        .collect();
    let finding_ids = db
        .review_verdict_finding_ids(verdict_id)
        .map_err(read_failed("reading review verdict findings"))?;
    Ok(proto::ReviewFindingOutcomes {
        verdict_id: verdict_id.to_owned(),
        records,
        needs_outcomes: !finding_ids.is_empty(),
    })
}

fn review_batches(
    db: &WorkDb,
    selector: proto::list_review_batches_request::Selector,
    include_reports: bool,
) -> Result<proto::ListReviewBatchesResponse, Box<Status>> {
    use proto::list_review_batches_request::Selector;

    let (work_item_id, cycle_root_id, batches) = match selector {
        Selector::WorkItem(reference) => {
            let work_item_id = resolve_work_item(db, &reference)?;
            // A revision's batches are filed under the chain root that owns
            // the PR, so query the root.
            let cycle_root_id = db
                .resolve_review_cycle_root(&work_item_id)
                .map_err(read_failed("resolving review cycle root"))?;
            let batches = db
                .review_batches_for_cycle_root(&cycle_root_id)
                .map_err(read_failed("reading review batches"))?;
            (Some(work_item_id), Some(cycle_root_id), batches)
        }
        Selector::Live(live) => {
            let batches = db
                .list_live_review_batches(i64::from(live.limit))
                .map_err(read_failed("reading live review batches"))?;
            (None, None, batches)
        }
    };
    let batches = batches
        .iter()
        .map(|batch| {
            let members = db
                .review_batch_members(&batch.id)
                .map_err(|error| {
                    Box::new(Status::internal(format!(
                        "reading members for review batch {}: {error:#}",
                        batch.id
                    )))
                })?
                .into_iter()
                .map(|member| proto::ReviewBatchMemberDetail {
                    report: member
                        .report_proposal_id
                        .as_deref()
                        .filter(|_| include_reports)
                        .map(|proposal_id| report_document(db, proposal_id)),
                    member: Some(review_batch_member_to_proto(&member)),
                })
                .collect();
            Ok(batch_detail(db, batch, members))
        })
        .collect::<Result<_, Box<Status>>>()?;
    Ok(proto::ListReviewBatchesResponse {
        work_item_id,
        cycle_root_id,
        batches,
    })
}

fn reviewer_report(db: &WorkDb, id: &str) -> Result<proto::GetReviewerReportResponse, Box<Status>> {
    if let Some(member) = db
        .review_batch_member(id)
        .map_err(read_failed("looking up review batch member"))?
    {
        let Some(proposal_id) = member.report_proposal_id.as_deref() else {
            return Err(Box::new(Status::failed_precondition(format!(
                "review batch member {} ({}, status={}) has not submitted a report yet",
                member.id, member.role, member.status
            ))));
        };
        return Ok(proto::GetReviewerReportResponse {
            report: Some(report_document(db, proposal_id)),
            member: Some(review_batch_member_to_proto(&member)),
        });
    }

    if let Some(proposal) = db
        .find_worker_proposal(id)
        .map_err(read_failed("looking up worker proposal"))?
    {
        let member = db
            .review_batch_member_for_report_proposal(&proposal.id)
            .map_err(read_failed("looking up review batch member for report proposal"))?;
        return Ok(proto::GetReviewerReportResponse {
            member: member.as_ref().map(review_batch_member_to_proto),
            report: Some(document(&proposal.id, report_json(&proposal))),
        });
    }

    Err(Box::new(Status::not_found(format!(
        "no review batch member or proposal found for id {id}"
    ))))
}

/// A batch with its staged verdict, if any.
fn batch_detail(
    db: &WorkDb,
    batch: &ReviewBatch,
    members: Vec<proto::ReviewBatchMemberDetail>,
) -> proto::ReviewBatchDetail {
    proto::ReviewBatchDetail {
        batch: Some(review_batch_to_proto(batch)),
        verdict: batch
            .final_verdict_proposal_id
            .as_deref()
            .map(|proposal_id| document(proposal_id, verdict_json(db, proposal_id))),
        members,
    }
}

fn document(proposal_id: &str, content: Result<String, String>) -> proto::SubmittedDocument {
    use proto::submitted_document::Content;

    proto::SubmittedDocument {
        proposal_id: proposal_id.to_owned(),
        content: Some(match content {
            Ok(json) => Content::Json(json),
            Err(error) => Content::Error(error),
        }),
    }
}

fn report_document(db: &WorkDb, proposal_id: &str) -> proto::SubmittedDocument {
    let content = db
        .get_worker_proposal(proposal_id)
        .map_err(|error| format!("reading report proposal {proposal_id}: {error}"))
        .and_then(|proposal| report_json(&proposal));
    document(proposal_id, content)
}

fn report_json(proposal: &WorkerProposal) -> Result<String, String> {
    if proposal.kind != ProposalKind::ReviewReport {
        return Err(format!(
            "proposal {} has kind {}, expected {}",
            proposal.id,
            proposal.kind,
            ProposalKind::ReviewReport
        ));
    }
    let payload: ReviewReportProposalPayload = serde_json::from_str(&proposal.payload_json)
        .map_err(|error| format!("parsing report proposal {}: {error}", proposal.id))?;
    Ok(payload.report.to_string())
}

fn verdict_json(db: &WorkDb, proposal_id: &str) -> Result<String, String> {
    let proposal = db
        .get_worker_proposal(proposal_id)
        .map_err(|error| format!("reading verdict proposal {proposal_id}: {error}"))?;
    let payload: ReviewVerdictProposalPayload = serde_json::from_str(&proposal.payload_json)
        .map_err(|error| format!("parsing verdict proposal {proposal_id}: {error}"))?;
    Ok(payload.verdict.to_string())
}
