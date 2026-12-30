//! What the `bossctl review` reads render, and how it is read from the
//! engine's API. The `state.db` reads used while `client_operator_api` is off
//! fill the same views, in [`super::review`].

use anyhow::{Context, Result};
use boss_engine::pr_review::{ReviewerReport, SupervisorVerdict};
use boss_protocol::{ProposalState, ReviewBatch, ReviewBatchMember, ReviewScopeStatsReport};
use boss_protocol_client_convert::review::{
    proposal_state_from_proto, review_batch_from_proto, review_batch_member_from_proto, review_scope_stats_from_proto,
};
use boss_protocol_client_operator::v1 as proto;
use boss_protocol_client_operator::v1::list_review_batches_request::Selector;
use boss_protocol_client_operator::v1::merge_review_service_client::MergeReviewServiceClient;
use boss_protocol_client_operator::v1::submitted_document::Content;
use tonic::transport::Channel;

use crate::api_client::{ApiClient, MAX_REPLY_BYTES, request};

const GET_REVIEW_SUMMARY_PATH: &str = "/boss.client.v1.MergeReviewService/GetReviewSummary";
const LIST_REVIEW_BATCHES_PATH: &str = "/boss.client.v1.MergeReviewService/ListReviewBatches";
const GET_REVIEWER_REPORT_PATH: &str = "/boss.client.v1.MergeReviewService/GetReviewerReport";
const GET_REVIEW_SCOPE_STATS_PATH: &str = "/boss.client.v1.MergeReviewService/GetReviewScopeStats";

/// The PR status the engine last recorded for a work item.
pub(crate) struct PrStatusView {
    pub(crate) pr_url: Option<String>,
    pub(crate) head_sha: Option<String>,
    pub(crate) observed_at: Option<String>,
}

/// One recorded review verdict.
#[derive(bon::Builder)]
#[builder(on(String, into))]
pub(crate) struct VerdictView {
    pub(crate) id: String,
    pub(crate) execution_id: String,
    pub(crate) work_item_id: String,
    pub(crate) head_sha: Option<String>,
    pub(crate) findings_count: i64,
    pub(crate) held_back_finding_ids: Vec<String>,
    pub(crate) revision_warranted: bool,
    pub(crate) gate_outcome: String,
    pub(crate) revision_task_id: Option<String>,
    pub(crate) created_at: String,
    /// Whether the pass reached a conclusion about the PR, rather than being
    /// skipped or giving up.
    pub(crate) informative: bool,
}

/// What `review show` prints.
pub(crate) struct ReviewSummary {
    pub(crate) work_item_id: String,
    /// `None` when the work item is unknown or deleted; nothing below is read.
    pub(crate) pr_status: Option<PrStatusView>,
    /// Newest first.
    pub(crate) history: Vec<VerdictView>,
    /// The batches that staged a verdict.
    pub(crate) batch_verdicts: Vec<(ReviewBatch, BatchVerdict)>,
    pub(crate) finding_outcomes: Vec<serde_json::Value>,
}

/// The consolidated verdict a batch staged, if any. `Ok(None)` means none was
/// staged; `Err` carries why a staged one could not be read, so an unreadable
/// verdict never looks like an absent one.
pub(crate) type BatchVerdict = Result<Option<SupervisorVerdict>, String>;

/// A review-batch member's stored report: both the verbatim `report` JSON
/// value from `ReviewReportProposalPayload` (emitted unchanged under `--json`)
/// and the typed `ReviewerReport` used for human formatting.
pub(crate) struct LoadedMemberReport {
    pub(crate) raw: serde_json::Value,
    pub(crate) parsed: ReviewerReport,
}

/// The report a batch member submitted, if any. `Ok(None)` means the member
/// has not submitted a report yet; `Err` carries why a linked report proposal
/// could not be read or parsed, so an unreadable report never looks absent.
pub(crate) type MemberReport = Result<Option<LoadedMemberReport>, String>;

pub(crate) struct RenderedBatchMember {
    pub(crate) member: ReviewBatchMember,
    /// `None` when `--reports` was not requested; `Some(...)` when loaded.
    pub(crate) report: Option<MemberReport>,
}

pub(crate) struct RenderedBatch {
    pub(crate) batch: ReviewBatch,
    pub(crate) members: Vec<RenderedBatchMember>,
    pub(crate) verdict: BatchVerdict,
}

/// What `review batches` prints.
pub(crate) struct BatchListing {
    /// The resolved work item the caller named.
    pub(crate) work_item_id: String,
    pub(crate) cycle_root_id: String,
    pub(crate) batches: Vec<RenderedBatch>,
}

/// What `review report` prints.
pub(crate) struct ReviewerReportView {
    pub(crate) proposal_id: String,
    pub(crate) member: Option<ReviewBatchMember>,
    pub(crate) report: LoadedMemberReport,
}

/// Type a report proposal's `report` value.
pub(crate) fn member_report_from_value(
    proposal_id: &str,
    report: serde_json::Value,
) -> Result<LoadedMemberReport, String> {
    let parsed: ReviewerReport = serde_json::from_value(report.clone())
        .map_err(|err| format!("parsing report proposal {proposal_id}: {err}"))?;
    Ok(LoadedMemberReport { raw: report, parsed })
}

/// Type a verdict proposal's `verdict` value.
pub(crate) fn verdict_from_value(proposal_id: &str, verdict: serde_json::Value) -> BatchVerdict {
    serde_json::from_value(verdict)
        .map(Some)
        .map_err(|err| format!("parsing verdict proposal {proposal_id}: {err}"))
}

/// One submission of finding outcomes, decoded from its stored payload.
pub(crate) fn finding_outcome_json(
    execution_id: &str,
    proposal_id: &str,
    state: ProposalState,
    submitted_at: &str,
    payload_json: &str,
) -> Result<serde_json::Value> {
    let stored: serde_json::Value = serde_json::from_str(payload_json)?;
    Ok(serde_json::json!({
        "execution_id": execution_id,
        "proposal_id": proposal_id,
        "state": state,
        "submitted_at": submitted_at,
        "pr_url": stored["pr_url"],
        "outcomes": stored["submission"]["outcomes"],
    }))
}

/// The outcomes recorded against one verdict.
pub(crate) fn finding_outcomes_json(
    verdict_id: &str,
    records: Vec<serde_json::Value>,
    needs_outcomes: bool,
) -> serde_json::Value {
    serde_json::json!({
        "verdict_id": verdict_id,
        "records": records,
        "needs_outcomes": needs_outcomes,
    })
}

fn client(api: &ApiClient) -> MergeReviewServiceClient<Channel> {
    MergeReviewServiceClient::new(api.channel()).max_decoding_message_size(MAX_REPLY_BYTES)
}

/// `Ok(None)` when the engine has the operator API switched off; likewise for
/// the other fetches here.
pub(crate) async fn fetch_summary(api: &ApiClient, work_item: &str) -> Result<Option<ReviewSummary>> {
    let client = client(api);
    let response = api
        .read(GET_REVIEW_SUMMARY_PATH, || {
            let mut client = client.clone();
            let body = proto::GetReviewSummaryRequest {
                work_item: work_item.to_owned(),
            };
            async move { client.get_review_summary(request(body)).await }
        })
        .await?;
    response
        .map(|response| summary_from_proto(response.into_inner()))
        .transpose()
}

async fn list_batches(
    api: &ApiClient,
    selector: Selector,
    include_reports: bool,
) -> Result<Option<proto::ListReviewBatchesResponse>> {
    let client = client(api);
    let response = api
        .read(LIST_REVIEW_BATCHES_PATH, || {
            let mut client = client.clone();
            let body = proto::ListReviewBatchesRequest {
                selector: Some(selector.clone()),
                include_reports,
            };
            async move { client.list_review_batches(request(body)).await }
        })
        .await?;
    Ok(response.map(tonic::Response::into_inner))
}

pub(crate) async fn fetch_batches(
    api: &ApiClient,
    work_item: &str,
    include_reports: bool,
) -> Result<Option<BatchListing>> {
    let selector = Selector::WorkItem(work_item.to_owned());
    let Some(response) = list_batches(api, selector, include_reports).await? else {
        return Ok(None);
    };
    Ok(Some(BatchListing {
        work_item_id: response.work_item_id.context("the engine did not name the work item")?,
        cycle_root_id: response
            .cycle_root_id
            .context("the engine did not name the review cycle root")?,
        batches: rendered_batches(response.batches, include_reports)?,
    }))
}

pub(crate) async fn fetch_live_batches(
    api: &ApiClient,
    limit: u32,
    include_reports: bool,
) -> Result<Option<Vec<RenderedBatch>>> {
    let selector = Selector::Live(proto::LiveReviewBatches { limit });
    list_batches(api, selector, include_reports)
        .await?
        .map(|response| rendered_batches(response.batches, include_reports))
        .transpose()
}

pub(crate) async fn fetch_report(api: &ApiClient, id: &str) -> Result<Option<ReviewerReportView>> {
    let client = client(api);
    let response = api
        .read(GET_REVIEWER_REPORT_PATH, || {
            let mut client = client.clone();
            let body = proto::GetReviewerReportRequest {
                member_or_proposal_id: id.to_owned(),
            };
            async move { client.get_reviewer_report(request(body)).await }
        })
        .await?;
    let Some(response) = response.map(tonic::Response::into_inner) else {
        return Ok(None);
    };
    let document = response.report.context("the engine sent no report")?;
    let proposal_id = document.proposal_id.clone();
    Ok(Some(ReviewerReportView {
        report: report_from_document(document).map_err(|err| anyhow::anyhow!("{err}"))?,
        member: response.member.map(review_batch_member_from_proto).transpose()?,
        proposal_id,
    }))
}

pub(crate) async fn fetch_scope_stats(
    api: &ApiClient,
    body: proto::GetReviewScopeStatsRequest,
) -> Result<Option<ReviewScopeStatsReport>> {
    let client = client(api);
    let response = api
        .read(GET_REVIEW_SCOPE_STATS_PATH, || {
            let mut client = client.clone();
            let body = body.clone();
            async move { client.get_review_scope_stats(request(body)).await }
        })
        .await?;
    response
        .map(|response| review_scope_stats_from_proto(response.into_inner()).map_err(Into::into))
        .transpose()
}

fn summary_from_proto(response: proto::GetReviewSummaryResponse) -> Result<ReviewSummary> {
    let batch_verdicts = response
        .batches
        .into_iter()
        .filter_map(|detail| detail.verdict.map(|verdict| (detail.batch, verdict)))
        .map(|(batch, verdict)| {
            let batch = review_batch_from_proto(batch.context("the engine sent a batch without its record")?)?;
            Ok((batch, verdict_from_document(verdict)))
        })
        .collect::<Result<_>>()?;
    let finding_outcomes = response
        .finding_outcomes
        .into_iter()
        .map(|entry| {
            let records = entry
                .records
                .iter()
                .map(|record| {
                    finding_outcome_json(
                        &record.execution_id,
                        &record.proposal_id,
                        proposal_state_from_proto(record.state)?,
                        &record.submitted_at,
                        &record.payload_json,
                    )
                })
                .collect::<Result<_>>()?;
            Ok(finding_outcomes_json(&entry.verdict_id, records, entry.needs_outcomes))
        })
        .collect::<Result<_>>()?;
    Ok(ReviewSummary {
        work_item_id: response.work_item_id,
        pr_status: response.pr_status.map(|status| PrStatusView {
            pr_url: status.pr_url,
            head_sha: status.head_sha,
            observed_at: status.observed_at,
        }),
        history: response.verdicts.into_iter().map(verdict_view).collect(),
        batch_verdicts,
        finding_outcomes,
    })
}

fn verdict_view(verdict: proto::ReviewVerdict) -> VerdictView {
    VerdictView {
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
        informative: verdict.informative,
    }
}

/// A batch's members carry a report only when one was asked for, so an absent
/// document then means the member has not submitted one.
fn rendered_batches(batches: Vec<proto::ReviewBatchDetail>, include_reports: bool) -> Result<Vec<RenderedBatch>> {
    batches
        .into_iter()
        .map(|detail| {
            let members = detail
                .members
                .into_iter()
                .map(|entry| {
                    let member = entry.member.context("the engine sent a member without its record")?;
                    Ok(RenderedBatchMember {
                        member: review_batch_member_from_proto(member)?,
                        report: include_reports.then(|| entry.report.map(report_from_document).transpose()),
                    })
                })
                .collect::<Result<_>>()?;
            let batch = detail.batch.context("the engine sent a batch without its record")?;
            Ok(RenderedBatch {
                batch: review_batch_from_proto(batch)?,
                members,
                verdict: detail.verdict.map_or(Ok(None), verdict_from_document),
            })
        })
        .collect()
}

/// The JSON a submitted document holds, or why the engine could not read it.
fn document_value(document: proto::SubmittedDocument, kind: &str) -> Result<serde_json::Value, String> {
    let proposal_id = document.proposal_id;
    match document.content {
        Some(Content::Json(json)) => {
            serde_json::from_str(&json).map_err(|err| format!("parsing {kind} proposal {proposal_id}: {err}"))
        }
        Some(Content::Error(error)) => Err(error),
        None => Err(format!("the engine sent nothing for {kind} proposal {proposal_id}")),
    }
}

fn report_from_document(document: proto::SubmittedDocument) -> Result<LoadedMemberReport, String> {
    let proposal_id = document.proposal_id.clone();
    member_report_from_value(&proposal_id, document_value(document, "report")?)
}

fn verdict_from_document(document: proto::SubmittedDocument) -> BatchVerdict {
    let proposal_id = document.proposal_id.clone();
    verdict_from_value(&proposal_id, document_value(document, "verdict")?)
}
