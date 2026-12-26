//! Map a work-db [`ReviewGuideSnapshot`] onto phone `BoardService` types.
//!
//! This module does not query storage. Callers load a snapshot and pass it
//! here. Markdown above [`MAX_REVIEW_GUIDE_MARKDOWN_BYTES`] is refused with
//! `RESOURCE_EXHAUSTED` rather than truncated.

use boss_protocol_client::v1::{
    GetReviewGuideResponse, ReviewGuide, ReviewGuideFindings, ReviewGuideState, ReviewGuideSummary, WorkItem,
};
use boss_work_db::{ReviewGuideLookupError, ReviewGuideSnapshot};
use tonic::Status;

use crate::limits::TONIC_DEFAULT_MAX_RECV_MESSAGE_SIZE;

/// Unary `GetReviewGuide` markdown cap. Leaves 1 MiB of the 4 MiB tonic/iOS
/// default receive size for state, findings, and envelope so the whole reply
/// fits without raising the client receive window.
pub const MAX_REVIEW_GUIDE_MARKDOWN_BYTES: usize = TONIC_DEFAULT_MAX_RECV_MESSAGE_SIZE - (1024 * 1024);

/// Map a stored lifecycle string onto the phone enum. Unknown values log and
/// become `UNSPECIFIED`.
pub fn review_guide_state(lifecycle: &str) -> ReviewGuideState {
    match lifecycle {
        "" => ReviewGuideState::None,
        "idle" => ReviewGuideState::Idle,
        "queued" => ReviewGuideState::Queued,
        "generating" => ReviewGuideState::Generating,
        "ready" => ReviewGuideState::Ready,
        "failed" => ReviewGuideState::Failed,
        other => {
            tracing::warn!(
                lifecycle = other,
                "unknown review guide lifecycle; mapping to UNSPECIFIED"
            );
            ReviewGuideState::Unspecified
        }
    }
}

/// Compact `WorkItem.review_guide` from a snapshot. `None` when the item has
/// no series.
pub fn summary_from_snapshot(snapshot: &ReviewGuideSnapshot) -> Option<ReviewGuideSummary> {
    let summary = snapshot.summary.as_ref()?;
    Some(ReviewGuideSummary {
        state: review_guide_state(&summary.lifecycle).into(),
        readable_version_id: summary.readable_version_id.clone(),
        current: snapshot.current,
    })
}

/// Attach `WorkItem.review_guide` when a series exists.
pub fn attach_review_guide_summary(item: &mut WorkItem, snapshot: &ReviewGuideSnapshot) {
    item.review_guide = summary_from_snapshot(snapshot);
}

/// Successful `GetReviewGuide` payload. Oversized markdown is `RESOURCE_EXHAUSTED`.
pub fn response_from_snapshot(snapshot: &ReviewGuideSnapshot) -> Result<GetReviewGuideResponse, Box<Status>> {
    let state = match snapshot.summary.as_ref() {
        Some(summary) => review_guide_state(&summary.lifecycle),
        None => ReviewGuideState::None,
    };
    let guide = match snapshot.version.as_ref() {
        Some(version) => {
            if version.markdown.len() > MAX_REVIEW_GUIDE_MARKDOWN_BYTES {
                return Err(Box::new(Status::resource_exhausted(format!(
                    "review guide markdown is {} bytes; the unary limit is {MAX_REVIEW_GUIDE_MARKDOWN_BYTES}",
                    version.markdown.len()
                ))));
            }
            Some(ReviewGuide {
                version_id: version.id.clone(),
                markdown: version.markdown.clone(),
                generated_at: version.generated_at.clone(),
                current: snapshot.current,
            })
        }
        None => None,
    };
    if let Some(error) = snapshot.findings_error.as_deref() {
        tracing::error!(error, work_item_id = %snapshot.root_task_id, "review guide findings unavailable");
        return Err(Box::new(Status::internal("review guide storage is unavailable")));
    }
    let findings = snapshot.findings.as_ref().map(|findings| ReviewGuideFindings {
        status_text: findings.status_text.clone(),
        addendum_markdown: findings.addendum_markdown.clone(),
    });
    let error = snapshot
        .summary
        .as_ref()
        .and_then(|summary| summary.error.clone())
        .filter(|text| !text.is_empty());
    Ok(GetReviewGuideResponse {
        state: state.into(),
        guide,
        findings,
        error,
    })
}

/// Map a lookup error onto the phone RPC status.
pub fn status_from_lookup(work_item_id: &str, error: ReviewGuideLookupError) -> Box<Status> {
    match error {
        ReviewGuideLookupError::NotFound => Box::new(Status::not_found(format!("work item {work_item_id} not found"))),
        ReviewGuideLookupError::Storage(error) => {
            tracing::error!(%error, work_item_id, "review guide storage operation failed");
            Box::new(Status::internal("review guide storage is unavailable"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_protocol::ReviewGuideFindings as WireFindings;
    use boss_work_db::{PrReviewGuideSummary, PrReviewGuideVersion};

    fn version(markdown: String) -> PrReviewGuideVersion {
        PrReviewGuideVersion {
            id: "ver-1".into(),
            series_id: "series-1".into(),
            comparison_id: "cmp-1".into(),
            attempt_id: "att-1".into(),
            markdown,
            raw_output: "raw".into(),
            content_hash: "hash".into(),
            prompt_version: "review-guide-v1".into(),
            generated_at: "2026-12-26T00:00:00Z".into(),
        }
    }

    fn ready_snapshot(markdown: String) -> ReviewGuideSnapshot {
        ReviewGuideSnapshot {
            root_task_id: "task_root".into(),
            summary: Some(PrReviewGuideSummary {
                series_id: "series-1".into(),
                root_task_id: "task_root".into(),
                canonical_pr_url: "https://github.com/acme/widget/pull/9".into(),
                lifecycle: "ready".into(),
                request_epoch: 1,
                selected_comparison_id: Some("cmp-1".into()),
                readable_version_id: Some("ver-1".into()),
                error: None,
            }),
            version: Some(version(markdown)),
            current: true,
            findings: Some(WireFindings {
                status_text: "No open findings".into(),
                addendum_markdown: "- none".into(),
            }),
            head_sha: Some("abc".into()),
            findings_error: None,
        }
    }

    #[test]
    fn known_lifecycles_map_to_the_enum() {
        assert_eq!(review_guide_state(""), ReviewGuideState::None);
        assert_eq!(review_guide_state("idle"), ReviewGuideState::Idle);
        assert_eq!(review_guide_state("queued"), ReviewGuideState::Queued);
        assert_eq!(review_guide_state("generating"), ReviewGuideState::Generating);
        assert_eq!(review_guide_state("ready"), ReviewGuideState::Ready);
        assert_eq!(review_guide_state("failed"), ReviewGuideState::Failed);
        assert_eq!(review_guide_state("unexpected"), ReviewGuideState::Unspecified);
    }

    #[test]
    fn none_snapshot_is_a_successful_typed_response() {
        let snapshot = ReviewGuideSnapshot {
            root_task_id: "task_root".into(),
            summary: None,
            version: None,
            current: false,
            findings: None,
            head_sha: None,
            findings_error: None,
        };
        let response = response_from_snapshot(&snapshot).unwrap();
        assert_eq!(response.state, i32::from(ReviewGuideState::None));
        assert!(response.guide.is_none());
        assert!(summary_from_snapshot(&snapshot).is_none());
    }

    #[test]
    fn generating_and_failed_keep_state_without_a_guide() {
        for (lifecycle, expected, error) in [
            ("generating", ReviewGuideState::Generating, None),
            ("failed", ReviewGuideState::Failed, Some("model refused")),
        ] {
            let snapshot = ReviewGuideSnapshot {
                root_task_id: "task_root".into(),
                summary: Some(PrReviewGuideSummary {
                    series_id: "series-1".into(),
                    root_task_id: "task_root".into(),
                    canonical_pr_url: "https://github.com/acme/widget/pull/9".into(),
                    lifecycle: lifecycle.into(),
                    request_epoch: 1,
                    selected_comparison_id: Some("cmp-1".into()),
                    readable_version_id: None,
                    error: error.map(str::to_owned),
                }),
                version: None,
                current: false,
                findings: None,
                head_sha: None,
                findings_error: None,
            };
            let response = response_from_snapshot(&snapshot).unwrap();
            assert_eq!(response.state, i32::from(expected));
            assert!(response.guide.is_none());
            assert_eq!(response.error.as_deref(), error);
        }
    }

    #[test]
    fn markdown_at_the_bound_arrives_whole() {
        let markdown = "a".repeat(MAX_REVIEW_GUIDE_MARKDOWN_BYTES);
        let response = response_from_snapshot(&ready_snapshot(markdown.clone())).unwrap();
        let guide = response.guide.expect("guide");
        assert_eq!(guide.markdown, markdown);
        assert_eq!(guide.version_id, "ver-1");
        assert!(guide.current);
        assert_eq!(
            response.findings.as_ref().map(|f| f.status_text.as_str()),
            Some("No open findings")
        );
    }

    #[test]
    fn markdown_above_the_bound_is_refused_not_truncated() {
        let markdown = "a".repeat(MAX_REVIEW_GUIDE_MARKDOWN_BYTES + 1);
        let error = response_from_snapshot(&ready_snapshot(markdown)).unwrap_err();
        assert_eq!(error.code(), tonic::Code::ResourceExhausted);
        assert!(!error.message().contains("aaaa"));
    }

    #[test]
    fn unknown_lifecycle_is_unspecified() {
        let snapshot = ReviewGuideSnapshot {
            root_task_id: "task_root".into(),
            summary: Some(PrReviewGuideSummary {
                series_id: "series-1".into(),
                root_task_id: "task_root".into(),
                canonical_pr_url: "https://github.com/acme/widget/pull/9".into(),
                lifecycle: "mystery".into(),
                request_epoch: 1,
                selected_comparison_id: None,
                readable_version_id: None,
                error: None,
            }),
            version: None,
            current: false,
            findings: None,
            head_sha: None,
            findings_error: None,
        };
        let response = response_from_snapshot(&snapshot).unwrap();
        assert_eq!(response.state, i32::from(ReviewGuideState::Unspecified));
    }

    #[test]
    fn findings_error_is_internal_not_omitted() {
        let mut snapshot = ready_snapshot("guide".into());
        snapshot.findings = None;
        snapshot.findings_error = Some("no such table: pr_review_verdicts".into());
        let error = response_from_snapshot(&snapshot).unwrap_err();
        assert_eq!(error.code(), tonic::Code::Internal);
    }
}
