//! File-based eligibility shared by automatic scheduling and card projections.
use super::*;

fn packet_is_doc_only_with_pairing(packet: &SourcePacket, pairing: bool) -> bool {
    let paths: Vec<&str> = packet
        .files
        .iter()
        .flat_map(|file| std::iter::once(file.path.as_str()).chain(file.previous_path.as_deref()))
        .collect();
    if pairing {
        crate::is_doc_only_change_set(&paths)
    } else {
        !paths.is_empty() && paths.iter().all(|path| crate::is_doc_only_path(path))
    }
}

pub(super) fn record(conn: &Connection, comparison: &str, packet: &SourcePacket) -> Result<()> {
    conn.execute(
        "UPDATE pr_review_guide_source_comparisons SET doc_only = ?2 WHERE id = ?1",
        params![
            comparison,
            packet_is_doc_only_with_pairing(
                packet,
                crate::placement_switch::enabled(conn, crate::flags::DOC_ONLY_MANIFEST_PAIRING.name)?
            )
        ],
    )?;
    Ok(())
}

#[cfg(test)]
fn packet_is_doc_only(packet: &SourcePacket) -> bool {
    packet_is_doc_only_with_pairing(packet, true)
}

/// SQL predicate shared by card and phone summary reads; aliases are selected
/// comparison `c` and readable version `v`. Explicit clicks can adopt an
/// automatic attempt, so both request tokens and its original token matter.
pub(crate) fn obsolete_automatic_guide_sql() -> String {
    format!("(COALESCE(c.doc_only, 0) = 1
        AND COALESCE((SELECT value != 'false' FROM metadata WHERE key = '{}'), 1)
        AND EXISTS (SELECT 1 FROM pr_review_guide_automatic_attempts m WHERE m.attempt_id = v.attempt_id)
        AND NOT EXISTS (SELECT 1 FROM pr_review_guide_request_tokens t WHERE t.attempt_id = v.attempt_id)
        AND EXISTS (SELECT 1 FROM pr_review_guide_attempts a WHERE a.id = v.attempt_id AND a.idempotency_token IS NULL))", crate::flags::DOC_ONLY_MANIFEST_PAIRING.name)
}

impl WorkDb {
    pub fn doc_only_manifest_pairing_enabled(&self) -> Result<bool> {
        let conn = self.connect()?;
        crate::placement_switch::enabled(&conn, crate::flags::DOC_ONLY_MANIFEST_PAIRING.name)
    }

    /// Mirror runtime changes and reclassify local captures before invalidating board projections.
    pub fn set_doc_only_manifest_pairing(&self, enabled: bool) -> Result<()> {
        if self.doc_only_manifest_pairing_enabled()? == enabled {
            return Ok(());
        }
        let ids = {
            let conn = self.connect()?;
            let mut stmt = conn.prepare("SELECT id FROM pr_review_guide_source_comparisons")?;
            stmt.query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let captures = ids
            .iter()
            .map(|id| self.get_pr_review_guide_comparison_by_id(id))
            .collect::<Result<Vec<_>>>()?;
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO metadata(key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![crate::flags::DOC_ONLY_MANIFEST_PAIRING.name, enabled.to_string()],
        )?;
        for capture in captures.into_iter().flatten() {
            record(&tx, &capture.comparison_id, &capture.packet)?;
        }
        tx.execute("INSERT INTO board_changes(source) VALUES ('metadata')", [])?;
        tx.commit()?;
        Ok(())
    }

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
        Ok(packet_is_doc_only_with_pairing(
            &capture.packet,
            crate::placement_switch::enabled(&conn, crate::flags::DOC_ONLY_MANIFEST_PAIRING.name)?,
        ))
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
    fn review_guide_doc_only_pairs_attentions_manifest_with_its_design_markdown() {
        let mut packet = review_guide_source_packet("base", "head");
        packet.files = vec![file("tools/boss/docs/designs/foo.md")];
        assert!(packet_is_doc_only(&packet));
        packet.files.push(file("tools/boss/docs/designs/foo.attentions.json"));
        assert!(packet_is_doc_only(&packet));
        packet.files = vec![file("tools/boss/docs/designs/foo.attentions.json")];
        assert!(!packet_is_doc_only(&packet), "a questions file alone is not docs-only");
        packet.files = vec![
            file("tools/boss/docs/designs/foo.md"),
            file("tools/boss/docs/designs/foo.questions.json"),
        ];
        assert!(
            !packet_is_doc_only(&packet),
            "another sibling JSON file still counts as code"
        );
    }

    #[test]
    fn review_guide_skips_design_pr_with_questions_manifest_and_records_reason() {
        let (_dir, db) = open_db();
        let root = create_active_chore(&db, &create_product(&db), "design with questions");
        let mut packet = review_guide_source_packet("base", "design-head");
        packet.files = vec![
            file("tools/boss/docs/designs/foo.md"),
            file("tools/boss/docs/designs/foo.attentions.json"),
        ];
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_url = ?2 WHERE id = ?1",
                params![root, packet.canonical_pr_url],
            )
            .unwrap();
        let PrSourceCapturePersistOutcome::Stored(capture) = db
            .persist_pr_review_guide_source_capture(&root, 1, PrSourceCaptureTrigger::Creation, &packet)
            .unwrap()
        else {
            panic!("capture expected")
        };
        let stored: bool = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT doc_only FROM pr_review_guide_source_comparisons WHERE id = ?1",
                [&capture.comparison_id],
                |row| row.get(0),
            )
            .unwrap();
        assert!(stored, "comparison records doc-only");
        assert!(db.review_guide_root_is_doc_only(&root).unwrap());
        let WorkItem::Chore(task) = db.get_work_item(&root).unwrap() else {
            panic!("chore expected")
        };
        assert_eq!(task.review_guide_eligible, Some(false));
        assert_eq!(task.review_guide_skip_reason.as_deref(), Some("No guide: doc-only PR"));
    }

    #[test]
    fn review_guide_reclassifies_an_old_comparison_on_the_next_check() {
        let (_dir, db) = open_db();
        let root = create_active_chore(&db, &create_product(&db), "old classification");
        let mut packet = review_guide_source_packet("base", "design-head");
        packet.files = vec![
            file("tools/boss/docs/designs/foo.md"),
            file("tools/boss/docs/designs/foo.attentions.json"),
        ];
        let PrSourceCapturePersistOutcome::Stored(capture) = db
            .persist_pr_review_guide_source_capture(&root, 1, PrSourceCaptureTrigger::Creation, &packet)
            .unwrap()
        else {
            panic!("capture expected")
        };
        db.connect()
            .unwrap()
            .execute(
                "UPDATE pr_review_guide_source_comparisons SET doc_only = 0 WHERE id = ?1",
                [&capture.comparison_id],
            )
            .unwrap();
        let attempt = db
            .create_automatic_pr_review_guide_attempt(&capture.series_id, &capture.comparison_id)
            .unwrap();
        let PublishReviewGuideOutcome::Published(version) = db
            .publish_pr_review_guide_version(&attempt.id, "# Old automatic guide", "raw")
            .unwrap()
        else {
            panic!("version expected")
        };
        db.persist_pr_review_guide_source_capture(&root, 2, PrSourceCaptureTrigger::Poller, &packet)
            .unwrap();
        assert!(
            db.get_pr_review_guide_summary_for_root(&root)
                .unwrap()
                .unwrap()
                .readable_version_id
                .is_none()
        );
        // Switching off restores the old classification and guide immediately.
        db.set_doc_only_manifest_pairing(false).unwrap();
        assert!(!db.review_guide_comparison_is_doc_only(&capture.comparison_id).unwrap());
        assert_eq!(
            db.get_pr_review_guide_summary_for_root(&root)
                .unwrap()
                .unwrap()
                .readable_version_id
                .as_deref(),
            Some(version.id.as_str())
        );
        db.set_doc_only_manifest_pairing(true).unwrap();
        assert!(db.review_guide_comparison_is_doc_only(&capture.comparison_id).unwrap());
        assert!(
            db.get_pr_review_guide_version(&version.id).unwrap().is_some(),
            "stored version is preserved"
        );
        let manual = db
            .create_pr_review_guide_attempt(&capture.series_id, &capture.comparison_id, "test")
            .unwrap();
        db.publish_pr_review_guide_version(&manual.id, "# Requested guide", "raw")
            .unwrap();
        assert!(
            db.get_pr_review_guide_summary_for_root(&root)
                .unwrap()
                .unwrap()
                .readable_version_id
                .is_some()
        );
        let stored: bool = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT doc_only FROM pr_review_guide_source_comparisons WHERE id = ?1",
                [&capture.comparison_id],
                |row| row.get(0),
            )
            .unwrap();
        assert!(stored, "a stale old-rule classification corrects on re-check");
    }

    #[test]
    fn an_explicit_request_can_keep_a_running_automatic_doc_only_guide() {
        let (_dir, db) = open_db();
        let root = create_active_chore(&db, &create_product(&db), "explicit guide");
        let mut packet = review_guide_source_packet("base", "head");
        packet.files = vec![file("docs/design.md")];
        let PrSourceCapturePersistOutcome::Stored(capture) = db
            .persist_pr_review_guide_source_capture(&root, 1, PrSourceCaptureTrigger::Creation, &packet)
            .unwrap()
        else {
            panic!("capture expected")
        };
        let automatic = db
            .create_automatic_pr_review_guide_attempt(&capture.series_id, &capture.comparison_id)
            .unwrap();
        // A user request coalesces with the live automatic attempt.
        let requested = db
            .create_pr_review_guide_attempt(&capture.series_id, &capture.comparison_id, "test")
            .unwrap();
        assert_eq!(requested.id, automatic.id);
        db.publish_pr_review_guide_version(&automatic.id, "# Requested guide", "raw")
            .unwrap();
        assert!(
            db.get_pr_review_guide_summary_for_root(&root)
                .unwrap()
                .unwrap()
                .readable_version_id
                .is_some()
        );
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
