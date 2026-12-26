//! Map work-db review-guide rows onto the phone `BoardService` types.
//!
//! Opening a guide on the phone never starts generation. Callers that want
//! the Mac `on_open` marker (metrics + viewed audit) apply it after a
//! successful load.

use boss_protocol_client::v1::{ReviewGuide, ReviewGuideSummary, WorkItem};
use boss_work_db::{ItemKind, WorkDb, classify_id};
use tonic::Status;

/// Load the compact series summary for `root_task_id`, including live findings.
pub fn summary_for_root(db: &WorkDb, root_task_id: &str) -> Result<Option<ReviewGuideSummary>, Box<Status>> {
    let summary = db.get_pr_review_guide_summary_for_root(root_task_id).map_err(storage)?;
    let Some(summary) = summary else {
        return Ok(None);
    };
    let current = db.review_guide_is_current(root_task_id).map_err(storage)?;
    let findings = db
        .review_guide_findings(&summary.root_task_id, &summary.canonical_pr_url)
        .map_err(storage)
        .unwrap_or_else(|error| {
            tracing::warn!(
                root_task_id,
                error = %error.message(),
                "review guide findings unavailable for phone client"
            );
            None
        });
    Ok(Some(ReviewGuideSummary {
        lifecycle: summary.lifecycle,
        readable_version_id: summary.readable_version_id,
        current,
        error: summary.error,
        findings_status_text: findings.as_ref().map(|findings| findings.status_text.clone()),
        findings_addendum_markdown: findings.as_ref().map(|findings| findings.addendum_markdown.clone()),
    }))
}

/// Attach `WorkItem.review_guide` when a series exists. Lookup failures are
/// logged and leave the field unset so GetWorkItem still returns the brief.
pub fn attach_review_guide_summary(db: &WorkDb, item: &mut WorkItem, root_task_id: &str) {
    match summary_for_root(db, root_task_id) {
        Ok(summary) => item.review_guide = summary,
        Err(error) => {
            tracing::warn!(
                root_task_id,
                work_item_id = %item.work_item_id,
                error = %error.message(),
                "review guide summary unavailable for phone client"
            );
        }
    }
}

/// Successful `GetReviewGuide` payload plus the identities the Mac open
/// marker needs.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct LoadedReviewGuide {
    pub wire: ReviewGuide,
    pub current: bool,
    pub root_task_id: String,
    pub version_id: String,
    pub series_id: String,
    pub comparison_id: String,
    pub pr_url: Option<String>,
    pub head_sha: Option<String>,
}

/// Fetch a readable guide body. Does not create attempts, capture sources,
/// or start generation.
pub fn load_review_guide(db: &WorkDb, work_item_id: &str) -> Result<LoadedReviewGuide, Box<Status>> {
    let kind = classify_id(work_item_id).map_err(|_| not_found(work_item_id))?;
    if !matches!(kind, ItemKind::Task) {
        return Err(not_found(work_item_id));
    }
    let item = db.get_work_item(work_item_id).map_err(|error| {
        if matches!(db.work_item_row_missing(work_item_id), Ok(true)) {
            not_found(work_item_id)
        } else {
            tracing::error!(%error, work_item_id, "failed to load work item for GetReviewGuide");
            Box::new(Status::internal("work item storage is unavailable"))
        }
    })?;
    let task = match item {
        boss_protocol::WorkItem::Task(task) | boss_protocol::WorkItem::Chore(task) => task,
        boss_protocol::WorkItem::Product(_) | boss_protocol::WorkItem::Project(_) => {
            return Err(not_found(work_item_id));
        }
    };
    let root_task_id = {
        let conn = db.connect().map_err(storage)?;
        boss_work_db::chain_root(&conn, &task.id).map_err(storage)?
    };
    let summary = db
        .get_pr_review_guide_summary_for_root(&root_task_id)
        .map_err(storage)?
        .ok_or_else(|| {
            Box::new(Status::not_found(format!(
                "work item {work_item_id} has no review guide"
            )))
        })?;
    let version_id = summary.readable_version_id.clone().ok_or_else(|| {
        Box::new(Status::not_found(format!(
            "work item {work_item_id} has no readable review guide"
        )))
    })?;
    let version = db
        .get_pr_review_guide_version(&version_id)
        .map_err(storage)?
        .ok_or_else(|| {
            Box::new(Status::not_found(format!(
                "review guide version {version_id} not found"
            )))
        })?;
    let current = db.review_guide_is_current(&root_task_id).map_err(storage)?;
    let findings = db
        .review_guide_findings(&summary.root_task_id, &summary.canonical_pr_url)
        .map_err(storage)
        .unwrap_or(None);
    let head_sha = db
        .get_pr_review_guide_comparison_by_id(&version.comparison_id)
        .ok()
        .flatten()
        .map(|capture| capture.packet.head_sha);
    Ok(LoadedReviewGuide::builder()
        .wire(ReviewGuide {
            version_id: version.id.clone(),
            markdown: version.markdown,
            generated_at: version.generated_at,
            current,
            findings_status_text: findings.as_ref().map(|findings| findings.status_text.clone()),
            findings_addendum_markdown: findings.as_ref().map(|findings| findings.addendum_markdown.clone()),
        })
        .current(current)
        .root_task_id(root_task_id)
        .version_id(version.id)
        .series_id(version.series_id)
        .comparison_id(version.comparison_id)
        .maybe_pr_url(Some(summary.canonical_pr_url).filter(|url| !url.is_empty()))
        .maybe_head_sha(head_sha)
        .build())
}

fn not_found(work_item_id: &str) -> Box<Status> {
    Box::new(Status::not_found(format!("work item {work_item_id} not found")))
}

fn storage(error: impl std::fmt::Display) -> Box<Status> {
    tracing::error!(%error, "review guide storage operation failed");
    Box::new(Status::internal("review guide storage is unavailable"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_work_db::WorkItemPatch;
    use boss_work_db::test_support::{
        create_active_chore, create_product, open_db, seed_published_guide, seed_review_guide_series,
        seed_review_guide_series_for_pr,
    };

    fn attempt_count(db: &WorkDb, series_id: &str) -> i64 {
        db.connect()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM pr_review_guide_attempts WHERE series_id = ?1",
                [series_id],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn bind_generating(db: &WorkDb, series_id: &str, comparison_id: &str) {
        let attempt = db
            .create_pr_review_guide_attempt(series_id, comparison_id, "review-guide-v1")
            .unwrap();
        let execution = db
            .create_pr_review_guide_execution(comparison_id, "acme/widget")
            .unwrap();
        db.bind_pr_review_guide_attempt_execution(&attempt.id, &execution.id)
            .unwrap();
    }

    #[test]
    fn current_guide_summary_and_body() {
        let (_dir, db) = open_db();
        let (root, series) = seed_published_guide(&db, 9);
        let summary = summary_for_root(&db, &root).unwrap().unwrap();
        assert_eq!(summary.lifecycle, "ready");
        assert!(summary.current);
        assert!(summary.readable_version_id.is_some());

        let loaded = load_review_guide(&db, &root).unwrap();
        assert!(loaded.current);
        assert!(loaded.wire.markdown.contains("Original quote"));
        assert_eq!(loaded.root_task_id, root);
        assert_eq!(attempt_count(&db, &series), 1, "loading must not start generation");
    }

    #[test]
    fn outdated_guide_is_readable_and_not_current() {
        let (_dir, db) = open_db();
        let (root, _series) = seed_published_guide(&db, 9);
        let pr_url = "https://github.com/acme/widget/pull/9";
        seed_review_guide_series_for_pr(&db, &root, pr_url, "base", "head-2");
        let summary = summary_for_root(&db, &root).unwrap().unwrap();
        assert!(summary.readable_version_id.is_some());
        assert!(!summary.current);
        let loaded = load_review_guide(&db, &root).unwrap();
        assert!(!loaded.current);
        assert!(!loaded.wire.current);
    }

    #[test]
    fn generating_summary_has_no_readable_body() {
        let (_dir, db) = open_db();
        let product = create_product(&db);
        let root = create_active_chore(&db, &product, "generating");
        db.update_work_item(
            &root,
            WorkItemPatch {
                pr_url: Some("https://github.com/acme/widget/pull/11".into()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();
        let (series, comparison) = seed_review_guide_series(&db, &root);
        bind_generating(&db, &series, &comparison);
        let summary = summary_for_root(&db, &root).unwrap().unwrap();
        assert_eq!(summary.lifecycle, "generating");
        assert!(summary.readable_version_id.is_none());
        let error = load_review_guide(&db, &root).unwrap_err();
        assert_eq!(error.code(), tonic::Code::NotFound);
        assert_eq!(attempt_count(&db, &series), 1);
    }

    #[test]
    fn failed_guide_without_readable_version() {
        let (_dir, db) = open_db();
        let product = create_product(&db);
        let root = create_active_chore(&db, &product, "failed");
        db.update_work_item(
            &root,
            WorkItemPatch {
                pr_url: Some("https://github.com/acme/widget/pull/12".into()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();
        let (series, comparison) = seed_review_guide_series(&db, &root);
        let attempt = db
            .create_pr_review_guide_attempt(&series, &comparison, "review-guide-v1")
            .unwrap();
        db.fail_pr_review_guide_attempt(&attempt.id, "model refused").unwrap();
        let summary = summary_for_root(&db, &root).unwrap().unwrap();
        assert_eq!(summary.lifecycle, "failed");
        assert_eq!(summary.error.as_deref(), Some("model refused"));
        let error = load_review_guide(&db, &root).unwrap_err();
        assert_eq!(error.code(), tonic::Code::NotFound);
    }

    #[test]
    fn item_with_no_series_has_no_summary() {
        let (_dir, db) = open_db();
        let root = create_active_chore(&db, &create_product(&db), "none");
        assert!(summary_for_root(&db, &root).unwrap().is_none());
        let error = load_review_guide(&db, &root).unwrap_err();
        assert_eq!(error.code(), tonic::Code::NotFound);
    }

    #[test]
    fn unknown_item_is_not_found() {
        let (_dir, db) = open_db();
        let error = load_review_guide(&db, "task_missing").unwrap_err();
        assert_eq!(error.code(), tonic::Code::NotFound);
        let error = load_review_guide(&db, "prod_missing").unwrap_err();
        assert_eq!(error.code(), tonic::Code::NotFound);
    }

    #[test]
    fn published_guide_survives_a_failed_refresh() {
        let (_dir, db) = open_db();
        let (root, series) = seed_published_guide(&db, 13);
        let summary = db.get_pr_review_guide_summary_for_root(&root).unwrap().unwrap();
        let comparison = summary.selected_comparison_id.unwrap();
        let attempt = db
            .create_pr_review_guide_attempt(&series, &comparison, "review-guide-v1")
            .unwrap();
        db.fail_pr_review_guide_attempt(&attempt.id, "later fail").unwrap();
        let loaded = load_review_guide(&db, &root).unwrap();
        assert!(loaded.wire.markdown.contains("Original quote"));
        assert_eq!(attempt_count(&db, &series), 2);
    }

    #[test]
    fn attach_leaves_markdown_off_the_work_item() {
        let (_dir, db) = open_db();
        let (root, _) = seed_published_guide(&db, 14);
        let mut item = WorkItem {
            work_item_id: root.clone(),
            root_id: root.clone(),
            ..Default::default()
        };
        attach_review_guide_summary(&db, &mut item, &root);
        let summary = item.review_guide.unwrap();
        assert_eq!(summary.lifecycle, "ready");
        assert!(summary.readable_version_id.is_some());
    }

    #[test]
    fn loading_does_not_publish_a_new_version() {
        let (_dir, db) = open_db();
        let (root, series) = seed_published_guide(&db, 15);
        let before = attempt_count(&db, &series);
        let _ = load_review_guide(&db, &root).unwrap();
        let _ = load_review_guide(&db, &root).unwrap();
        assert_eq!(attempt_count(&db, &series), before);
        let versions: i64 = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM pr_review_guide_versions WHERE series_id = ?1",
                [&series],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(versions, 1);
    }
}
