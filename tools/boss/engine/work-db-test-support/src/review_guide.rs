//! Review-guide source and comment fixtures over production [`WorkDb`].

use boss_pr_review_sources::SourcePacket;
use boss_protocol::{CommentAnchor, CreateCommentInput, WorkComment, WorkItemPatch};
use boss_work_db::{PrSourceCapturePersistOutcome, PrSourceCaptureTrigger, PublishReviewGuideOutcome, WorkDb};

use crate::fixtures::{create_active_chore, create_product};

/// Minimal source packet used by review-guide series fixtures.
pub fn review_guide_source_packet(base: &str, head: &str) -> SourcePacket {
    SourcePacket {
        schema_version: 2,
        canonical_pr_url: "https://github.com/acme/widget/pull/9".to_owned(),
        pr_number: 9,
        title: "Fix retry".to_owned(),
        body: None,
        base_repository: "acme/widget".to_owned(),
        head_repository: "acme/widget".to_owned(),
        observed_base_sha: base.to_owned(),
        probe_base_sha: None,
        merge_base_sha: base.to_owned(),
        head_sha: head.to_owned(),
        files: Vec::new(),
        omissions: Vec::new(),
        commits: None,
    }
}

/// Persist a source capture for `pr_url` on `root` and return `(series_id, comparison_id)`.
pub fn seed_review_guide_series_for_pr(
    db: &WorkDb,
    root: &str,
    pr_url: &str,
    base: &str,
    head: &str,
) -> (String, String) {
    let mut packet = review_guide_source_packet(base, head);
    packet.canonical_pr_url = pr_url.to_owned();
    packet.pr_number = pr_url
        .rsplit('/')
        .next()
        .and_then(|n| n.parse().ok())
        .expect("pr_url must end in /<number>");
    let stored = db
        .persist_pr_review_guide_source_capture(root, 1, PrSourceCaptureTrigger::Creation, &packet)
        .unwrap();
    let PrSourceCapturePersistOutcome::Stored(capture) = stored else {
        panic!("capture must persist")
    };
    (capture.series_id, capture.comparison_id)
}

/// Persist a source capture for the default fixture PR (`acme/widget#9`).
pub fn seed_review_guide_series(db: &WorkDb, root: &str) -> (String, String) {
    seed_review_guide_series_for_pr(db, root, "https://github.com/acme/widget/pull/9", "base", "head")
}

/// Create an in-review chore with a published review-guide version.
///
/// Returns `(root_task_id, series_id)`. The published markdown includes the
/// quote `Original quote` so [`add_guide_comment`] can anchor on it.
pub fn seed_published_guide(db: &WorkDb, pr_number: u32) -> (String, String) {
    let root = create_active_chore(db, &create_product(db), "impl");
    let pr_url = format!("https://github.com/acme/widget/pull/{pr_number}");
    db.update_work_item(
        &root,
        WorkItemPatch {
            status: Some("in_review".to_owned()),
            pr_url: Some(pr_url.clone()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    let (series, comparison) = seed_review_guide_series_for_pr(db, &root, &pr_url, "base", "head");
    let attempt = db
        .create_pr_review_guide_attempt(&series, &comparison, "review-guide-v1")
        .unwrap();
    let PublishReviewGuideOutcome::Published(_) = db
        .publish_pr_review_guide_version(&attempt.id, "# Guide\n\nOriginal quote", "raw")
        .unwrap()
    else {
        panic!("expected published guide")
    };
    (root, series)
}

/// Add a comment anchored on the published `Original quote` of `series`.
pub fn add_guide_comment(db: &WorkDb, series: &str, body: &str) -> WorkComment {
    let root = db
        .root_task_id_for_review_guide_series(series)
        .unwrap()
        .expect("series root");
    let version_id = db
        .get_pr_review_guide_summary_for_root(&root)
        .unwrap()
        .expect("summary")
        .readable_version_id
        .expect("readable version");
    db.create_comment_with_guide_version(
        CreateCommentInput::builder()
            .artifact_kind("pr_review_guide")
            .artifact_id(series)
            .anchor(CommentAnchor {
                exact: "Original quote".into(),
                ..Default::default()
            })
            .body(body)
            .author("user:test")
            .doc_version("hash")
            .plain_text_projection_version(1)
            .build(),
        Some(&version_id),
    )
    .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::open_db;

    #[test]
    fn published_guide_accepts_an_anchored_comment() {
        let (_dir, db) = open_db();
        let (root, series) = seed_published_guide(&db, 9);
        let comment = add_guide_comment(&db, &series, "why does this retry forever?");
        assert_eq!(comment.body, "why does this retry forever?");
        assert_eq!(
            db.root_task_id_for_review_guide_series(&series).unwrap().as_deref(),
            Some(root.as_str())
        );
    }
}
