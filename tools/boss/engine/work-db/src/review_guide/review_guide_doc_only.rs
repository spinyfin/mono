//! File-based eligibility shared by automatic scheduling and card projections.
use super::*;

fn packet_is_doc_only(packet: &SourcePacket) -> bool {
    use crate::is_doc_only_path as markdown;
    !packet.files.is_empty()
        && packet
            .files
            .iter()
            .all(|file| markdown(&file.path) && file.previous_path.as_deref().is_none_or(markdown))
}

pub(super) fn record(conn: &Connection, comparison: &str, packet: &SourcePacket) -> Result<()> {
    conn.execute(
        "UPDATE pr_review_guide_source_comparisons SET doc_only = ?2 WHERE id = ?1 AND doc_only IS NULL",
        params![comparison, packet_is_doc_only(packet)],
    )?;
    Ok(())
}

impl WorkDb {
    /// Check the exact comparison the ready trigger is about to enqueue.
    /// Legacy captures are classified from their local packet once, without
    /// another GitHub request or full-packet reads on the board path.
    pub fn review_guide_comparison_is_doc_only(&self, comparison: &str) -> Result<bool> {
        let conn = self.connect()?;
        let classified: Option<bool> = conn.query_row(
            "SELECT doc_only FROM pr_review_guide_source_comparisons WHERE id = ?1",
            [comparison],
            |row| row.get(0),
        )?;
        drop(conn);
        if let Some(classified) = classified {
            return Ok(classified);
        }
        let capture = self
            .get_pr_review_guide_comparison_by_id(comparison)?
            .context("review-guide comparison disappeared")?;
        let conn = self.connect()?;
        record(&conn, comparison, &capture.packet)?;
        Ok(packet_is_doc_only(&capture.packet))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{create_active_chore, create_product, open_db, review_guide_source_packet};
    use boss_pr_review_sources::{ChangeKind, SourceFile};

    fn file(path: &str) -> SourceFile {
        SourceFile::builder()
            .path(path)
            .change_kind(ChangeKind::Modified)
            .additions(1)
            .deletions(0)
            .build()
    }

    #[test]
    fn review_guide_doc_only_requires_nonempty_markdown_paths_including_rename_sources() {
        let mut packet = review_guide_source_packet("base", "head");
        assert!(!packet_is_doc_only(&packet));
        packet.files = vec![file("README.md"), file("docs/guide.MD")];
        assert!(packet_is_doc_only(&packet));
        packet.files[1].previous_path = Some("src/guide.rs".into());
        packet.files[1].change_kind = ChangeKind::Renamed;
        assert!(!packet_is_doc_only(&packet));
        packet.files[1].previous_path = Some("docs/old.md".into());
        assert!(packet_is_doc_only(&packet));
        packet.files.push(file("Cargo.toml"));
        assert!(!packet_is_doc_only(&packet));
    }

    #[test]
    fn review_guide_doc_only_tracks_comparison_and_pr() {
        let (_dir, db) = open_db();
        let root = create_active_chore(&db, &create_product(&db), "documentation change");
        let mut packet = review_guide_source_packet("base", "docs-head");
        packet.files = vec![file("docs/guide.md")];
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_url = ?2 WHERE id = ?1",
                params![root, packet.canonical_pr_url],
            )
            .unwrap();
        db.persist_pr_review_guide_source_capture(&root, 1, PrSourceCaptureTrigger::Creation, &packet)
            .unwrap();
        let check = |eligible, reason| {
            let WorkItem::Chore(task) = db.get_work_item(&root).unwrap() else {
                panic!("chore expected")
            };
            assert_eq!(task.review_guide_eligible, Some(eligible));
            assert_eq!(task.review_guide_skip_reason.as_deref(), reason);
        };
        assert!(db.review_guide_root_is_doc_only(&root).unwrap());
        check(false, Some("No guide: doc-only PR"));
        packet.head_sha = "code-head".into();
        packet.files.push(file("src/lib.rs"));
        db.persist_pr_review_guide_source_capture(&root, 2, PrSourceCaptureTrigger::Poller, &packet)
            .unwrap();
        assert!(!db.review_guide_root_is_doc_only(&root).unwrap());
        check(true, None);
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_url = 'https://github.com/acme/widget/pull/10' WHERE id = ?1",
                [&root],
            )
            .unwrap();
        assert!(!db.review_guide_root_is_doc_only(&root).unwrap());
        check(true, None);
    }

    #[test]
    fn review_guide_doc_only_backfills_old_capture_from_local_packet() {
        let (_dir, db) = open_db();
        let root = create_active_chore(&db, &create_product(&db), "old capture");
        let mut packet = review_guide_source_packet("base", "head");
        packet.files = vec![file("README.md")];
        let PrSourceCapturePersistOutcome::Stored(capture) = db
            .persist_pr_review_guide_source_capture(&root, 1, PrSourceCaptureTrigger::Creation, &packet)
            .unwrap()
        else {
            panic!("capture expected")
        };
        db.connect()
            .unwrap()
            .execute(
                "UPDATE pr_review_guide_source_comparisons SET doc_only = NULL WHERE id = ?1",
                [&capture.comparison_id],
            )
            .unwrap();
        assert!(db.review_guide_comparison_is_doc_only(&capture.comparison_id).unwrap());
        let stored: bool = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT doc_only FROM pr_review_guide_source_comparisons WHERE id = ?1",
                [&capture.comparison_id],
                |row| row.get(0),
            )
            .unwrap();
        assert!(stored);
    }
}
