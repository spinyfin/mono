//! `MergeReviewService` handlers over one seeded database.

use std::sync::Arc;

use boss_client_operator::MergeReviewServiceImpl;
use boss_client_operator_test_support::TestRuntime;
use boss_client_operator_test_support::review_fixture::{self, PR_URL, ReviewFixture};
use boss_protocol_client_operator::v1 as proto;
use boss_protocol_client_operator::v1::list_review_batches_request::Selector;
use boss_protocol_client_operator::v1::merge_review_service_server::MergeReviewService;
use boss_protocol_client_operator::v1::submitted_document::Content;
use tonic::{Code, Request, Status};

struct Setup {
    _dir: tempfile::TempDir,
    fixture: ReviewFixture,
    service: MergeReviewServiceImpl,
}

fn setup() -> Setup {
    let dir = tempfile::tempdir().unwrap();
    let fixture = review_fixture::seed(dir.path());
    let service = MergeReviewServiceImpl::new(Arc::new(TestRuntime { db: fixture.db.clone() }));
    Setup {
        _dir: dir,
        fixture,
        service,
    }
}

impl Setup {
    async fn summary(&self, work_item: &str) -> Result<proto::GetReviewSummaryResponse, Box<Status>> {
        let request = proto::GetReviewSummaryRequest {
            work_item: work_item.to_owned(),
        };
        Ok(self
            .service
            .get_review_summary(Request::new(request))
            .await?
            .into_inner())
    }

    async fn batches(&self, selector: Selector, include_reports: bool) -> proto::ListReviewBatchesResponse {
        let request = proto::ListReviewBatchesRequest {
            selector: Some(selector),
            include_reports,
        };
        self.service
            .list_review_batches(Request::new(request))
            .await
            .unwrap()
            .into_inner()
    }

    async fn report(&self, id: &str) -> Result<proto::GetReviewerReportResponse, Box<Status>> {
        let request = proto::GetReviewerReportRequest {
            member_or_proposal_id: id.to_owned(),
        };
        Ok(self
            .service
            .get_reviewer_report(Request::new(request))
            .await?
            .into_inner())
    }

    async fn stats(&self, request: proto::GetReviewScopeStatsRequest) -> proto::GetReviewScopeStatsResponse {
        self.service
            .get_review_scope_stats(Request::new(request))
            .await
            .unwrap()
            .into_inner()
    }
}

fn json(document: &proto::SubmittedDocument) -> serde_json::Value {
    match document.content.as_ref().unwrap() {
        Content::Json(text) => serde_json::from_str(text).unwrap(),
        Content::Error(error) => panic!("unreadable document: {error}"),
    }
}

fn error(document: &proto::SubmittedDocument) -> &str {
    match document.content.as_ref().unwrap() {
        Content::Error(error) => error,
        Content::Json(text) => panic!("expected an unreadable document, got {text}"),
    }
}

#[tokio::test]
async fn summary_carries_status_history_batches_and_outcomes() {
    let setup = setup();
    let response = setup.summary(&setup.fixture.task_id).await.unwrap();
    assert_eq!(response.work_item_id, setup.fixture.task_id);
    let status = response.pr_status.unwrap();
    assert_eq!(status.pr_url.as_deref(), Some(PR_URL));
    assert_eq!(status.head_sha.as_deref(), Some("head_new"));

    let verdicts: Vec<_> = response
        .verdicts
        .iter()
        .map(|verdict| (verdict.id.as_str(), verdict.informative))
        .collect();
    assert_eq!(verdicts, [("rvv_dropped", false), ("rvv_informative", true)]);

    assert_eq!(response.batches.len(), 2);
    for batch in &response.batches {
        assert!(batch.members.is_empty());
        let document = batch.verdict.as_ref().unwrap();
        if document.proposal_id == "wp_missing" {
            assert!(error(document).starts_with("reading verdict proposal wp_missing: "));
        } else {
            assert_eq!(json(document)["summary"], "One high finding.");
        }
    }

    let outcomes = &response.finding_outcomes;
    assert_eq!(outcomes[0].verdict_id, "rvv_dropped");
    assert!(outcomes[0].records.is_empty());
    assert!(!outcomes[0].needs_outcomes);
    assert_eq!(outcomes[1].verdict_id, "rvv_informative");
    assert!(outcomes[1].needs_outcomes);
    assert_eq!(outcomes[1].records[0].proposal_id, "wp_outcomes");
    assert!(outcomes[1].records[0].payload_json.contains("Indexes len - 1."));
}

#[tokio::test]
async fn summary_of_an_unknown_work_item_is_refused_or_empty() {
    let setup = setup();
    let refused = setup.summary("not-a-reference").await.unwrap_err();
    assert!(
        matches!(refused.code(), Code::NotFound | Code::InvalidArgument),
        "{refused:?}"
    );
}

#[tokio::test]
async fn batches_for_a_work_item_name_the_cycle_root() {
    let setup = setup();
    let task_id = setup.fixture.task_id.clone();
    let response = setup.batches(Selector::WorkItem(task_id.clone()), false).await;
    assert_eq!(response.work_item_id.as_deref(), Some(task_id.as_str()));
    assert_eq!(response.cycle_root_id.as_deref(), Some(task_id.as_str()));
    assert_eq!(response.batches.len(), 2);
    let members: Vec<_> = response.batches.iter().flat_map(|batch| &batch.members).collect();
    assert_eq!(members.len(), 3);
    assert!(members.iter().all(|member| member.report.is_none()));
}

#[tokio::test]
async fn live_batches_return_each_members_report_or_why_it_cannot_be_read() {
    let setup = setup();
    let response = setup
        .batches(Selector::Live(proto::LiveReviewBatches { limit: 20 }), true)
        .await;
    assert_eq!(response.work_item_id, None);
    assert_eq!(response.cycle_root_id, None);
    assert_eq!(response.batches.len(), 1);
    let report = response.batches[0].members[0].report.as_ref().unwrap();
    assert_eq!(
        error(report),
        format!(
            "proposal {} has kind blocked, expected review_report",
            setup.fixture.blocked_proposal_id
        )
    );

    let none = setup
        .batches(Selector::Live(proto::LiveReviewBatches { limit: 0 }), true)
        .await;
    assert!(none.batches.is_empty());
}

#[tokio::test]
async fn reviewer_report_resolves_a_member_or_proposal_id() {
    let setup = setup();
    let by_member = setup.report(&setup.fixture.reported_member_id).await.unwrap();
    let by_proposal = setup.report(&setup.fixture.report_proposal_id).await.unwrap();
    assert_eq!(by_member, by_proposal);
    assert_eq!(by_member.member.unwrap().id, setup.fixture.reported_member_id);
    assert_eq!(json(&by_member.report.unwrap())["summary"], "Found one bounds bug.");
}

#[tokio::test]
async fn reviewer_report_explains_what_it_cannot_return() {
    let setup = setup();

    let pending = setup.report(&setup.fixture.pending_member_id).await.unwrap_err();
    assert_eq!(pending.code(), Code::FailedPrecondition);
    assert_eq!(
        pending.message(),
        format!(
            "review batch member {} (claude_reviewer, status=pending) has not submitted a report yet",
            setup.fixture.pending_member_id
        )
    );

    let wrong_kind = setup.report(&setup.fixture.blocked_proposal_id).await.unwrap();
    assert_eq!(
        wrong_kind.member.unwrap().role(),
        proto::ReviewBatchMemberRole::GrokReviewer
    );
    assert!(error(&wrong_kind.report.unwrap()).contains("expected review_report"));

    let unknown = setup.report("nope").await.unwrap_err();
    assert_eq!(unknown.code(), Code::NotFound);
    assert_eq!(
        unknown.message(),
        "no review batch member or proposal found for id nope"
    );
}

#[tokio::test]
async fn scope_stats_apply_the_product_and_window_filters() {
    let setup = setup();
    let all = setup.stats(proto::GetReviewScopeStatsRequest::default()).await;
    assert_eq!(all.products.len(), 1);
    assert_eq!(all.rows.len(), 2);

    let later = setup
        .stats(proto::GetReviewScopeStatsRequest {
            product: None,
            since_epoch_s: Some(1_700_000_750),
            until_epoch_s: None,
        })
        .await;
    assert_eq!(later.since_epoch_s, Some(1_700_000_750));
    assert_eq!(later.rows.len(), 1);

    let elsewhere = setup
        .stats(proto::GetReviewScopeStatsRequest {
            product: Some("prod_elsewhere".into()),
            since_epoch_s: None,
            until_epoch_s: None,
        })
        .await;
    assert!(elsewhere.rows.is_empty());
}
