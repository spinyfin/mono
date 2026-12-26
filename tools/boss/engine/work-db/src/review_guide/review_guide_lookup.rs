//! Shared review-guide lookup used by the Mac frontend handlers and the
//! phone `GetReviewGuide` RPC. Root resolution, series summary, readable
//! version, currentness, and live findings live here so neither transport
//! copies table queries.

use anyhow::Error as AnyhowError;

use crate::*;

/// One lookup of a work item's review-guide series.
///
/// `summary` is `None` when the item exists but has no series. `version` is
/// `None` when there is no readable version yet (none / generating / failed).
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct ReviewGuideSnapshot {
    pub root_task_id: String,
    pub summary: Option<PrReviewGuideSummary>,
    pub version: Option<PrReviewGuideVersion>,
    pub current: bool,
    pub findings: Option<boss_protocol::ReviewGuideFindings>,
    pub head_sha: Option<String>,
    /// Set when live findings could not be loaded. The rest of the snapshot
    /// is still present so Mac summary can stay available; the phone RPC
    /// maps this to an internal error instead of omitting findings.
    pub findings_error: Option<String>,
}

/// Lookup failed because the id is not a task or does not exist, or because
/// storage did.
#[derive(Debug)]
pub enum ReviewGuideLookupError {
    NotFound,
    Storage(AnyhowError),
}

impl ReviewGuideLookupError {
    fn storage(error: impl Into<AnyhowError>) -> Self {
        Self::Storage(error.into())
    }
}

impl std::fmt::Display for ReviewGuideLookupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => f.write_str("work item not found"),
            Self::Storage(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for ReviewGuideLookupError {}

impl WorkDb {
    /// Resolve `work_item_id` to its chain root and load the series, readable
    /// version, currentness, and live findings. `series_id` scopes the series
    /// the same way [`Self::get_pr_review_guide_summary_for_root_scoped`] does.
    ///
    /// Findings errors propagate. Unknown or non-task ids are [`ReviewGuideLookupError::NotFound`].
    pub fn lookup_review_guide(
        &self,
        work_item_id: &str,
        series_id: Option<&str>,
    ) -> Result<ReviewGuideSnapshot, ReviewGuideLookupError> {
        let kind = classify_id(work_item_id).map_err(|_| ReviewGuideLookupError::NotFound)?;
        if !matches!(kind, ItemKind::Task) {
            return Err(ReviewGuideLookupError::NotFound);
        }
        let item = self.get_work_item(work_item_id).map_err(|error| {
            if matches!(self.work_item_row_missing(work_item_id), Ok(true)) {
                ReviewGuideLookupError::NotFound
            } else {
                ReviewGuideLookupError::storage(error)
            }
        })?;
        let task = match item {
            boss_protocol::WorkItem::Task(task) | boss_protocol::WorkItem::Chore(task) => task,
            boss_protocol::WorkItem::Product(_) | boss_protocol::WorkItem::Project(_) => {
                return Err(ReviewGuideLookupError::NotFound);
            }
        };
        let root_task_id = {
            let conn = self.connect().map_err(ReviewGuideLookupError::storage)?;
            chain_root(&conn, &task.id).map_err(ReviewGuideLookupError::storage)?
        };
        let summary = self
            .get_pr_review_guide_summary_for_root_scoped(&root_task_id, series_id)
            .map_err(ReviewGuideLookupError::storage)?;
        let Some(summary) = summary else {
            return Ok(ReviewGuideSnapshot {
                root_task_id,
                summary: None,
                version: None,
                current: false,
                findings: None,
                head_sha: None,
                findings_error: None,
            });
        };
        let current = self
            .review_guide_is_current(&root_task_id)
            .map_err(ReviewGuideLookupError::storage)?;
        let (findings, findings_error) =
            match self.review_guide_findings(&summary.root_task_id, &summary.canonical_pr_url) {
                Ok(findings) => (findings, None),
                Err(error) => {
                    tracing::warn!(
                        %error,
                        root_task_id = %root_task_id,
                        "review guide findings unavailable"
                    );
                    (None, Some(error.to_string()))
                }
            };
        let version = match summary.readable_version_id.as_deref() {
            Some(version_id) => self
                .get_pr_review_guide_version(version_id)
                .map_err(ReviewGuideLookupError::storage)?,
            None => None,
        };
        let head_sha = version.as_ref().and_then(|version| {
            self.get_pr_review_guide_comparison_by_id(&version.comparison_id)
                .ok()
                .flatten()
                .map(|capture| capture.packet.head_sha)
        });
        Ok(ReviewGuideSnapshot {
            root_task_id,
            summary: Some(summary),
            version,
            current,
            findings,
            head_sha,
            findings_error,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{
        create_active_chore, create_product, open_db, seed_published_guide, seed_review_guide_series,
    };
    use crate::{CreateRevisionInput, FakePrStateChecker, PrOpenState, WorkItemPatch};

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
    fn current_guide_snapshot() {
        let (_dir, db) = open_db();
        let (root, series) = seed_published_guide(&db, 9);
        let snapshot = db.lookup_review_guide(&root, None).unwrap();
        assert_eq!(snapshot.root_task_id, root);
        let summary = snapshot.summary.as_ref().unwrap();
        assert_eq!(summary.lifecycle, "ready");
        assert!(snapshot.current);
        assert!(snapshot.version.as_ref().unwrap().markdown.contains("Original quote"));
        assert_eq!(attempt_count(&db, &series), 1, "loading must not start generation");
    }

    #[test]
    fn generating_has_state_and_no_readable_version() {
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
        let snapshot = db.lookup_review_guide(&root, None).unwrap();
        assert_eq!(snapshot.summary.as_ref().unwrap().lifecycle, "generating");
        assert!(snapshot.version.is_none());
        assert_eq!(attempt_count(&db, &series), 1);
    }

    #[test]
    fn failed_without_readable_version() {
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
        let snapshot = db.lookup_review_guide(&root, None).unwrap();
        let summary = snapshot.summary.as_ref().unwrap();
        assert_eq!(summary.lifecycle, "failed");
        assert_eq!(summary.error.as_deref(), Some("model refused"));
        assert!(snapshot.version.is_none());
    }

    #[test]
    fn item_with_no_series_is_empty_not_missing() {
        let (_dir, db) = open_db();
        let root = create_active_chore(&db, &create_product(&db), "none");
        let snapshot = db.lookup_review_guide(&root, None).unwrap();
        assert!(snapshot.summary.is_none());
        assert!(snapshot.version.is_none());
        assert_eq!(snapshot.root_task_id, root);
    }

    #[test]
    fn unknown_item_is_not_found() {
        let (_dir, db) = open_db();
        assert!(matches!(
            db.lookup_review_guide("task_missing", None),
            Err(ReviewGuideLookupError::NotFound)
        ));
        assert!(matches!(
            db.lookup_review_guide("prod_missing", None),
            Err(ReviewGuideLookupError::NotFound)
        ));
    }

    #[test]
    fn revision_returns_the_root_guide() {
        let (_dir, db) = open_db();
        let (root, _) = seed_published_guide(&db, 31);
        let revision = db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(&root)
                    .description("fix from review")
                    .build(),
                &FakePrStateChecker::always(PrOpenState::Open),
            )
            .unwrap();
        let from_root = db.lookup_review_guide(&root, None).unwrap();
        let from_revision = db.lookup_review_guide(&revision.id, None).unwrap();
        assert_eq!(from_revision.root_task_id, root);
        assert_eq!(
            from_revision.version.as_ref().map(|v| v.id.as_str()),
            from_root.version.as_ref().map(|v| v.id.as_str())
        );
        assert_eq!(
            from_revision.version.as_ref().map(|v| v.markdown.as_str()),
            from_root.version.as_ref().map(|v| v.markdown.as_str())
        );
        assert_eq!(from_revision.current, from_root.current);
        assert_eq!(from_revision.findings, from_root.findings);
    }

    #[test]
    fn findings_storage_error_keeps_the_rest_of_the_snapshot() {
        let (_dir, db) = open_db();
        let (root, _) = seed_published_guide(&db, 32);
        db.connect()
            .unwrap()
            .execute("DROP TABLE pr_review_verdicts", [])
            .unwrap();
        let snapshot = db.lookup_review_guide(&root, None).unwrap();
        assert!(snapshot.version.is_some());
        assert!(snapshot.findings.is_none());
        assert!(snapshot.findings_error.is_some());
    }
}
