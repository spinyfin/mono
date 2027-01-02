//! Doc-only classification shared by review-guide skipping and doc-link
//! auto-population, plus the storage mirror of the `doc_link_doc_only_prs`
//! kill switch (read by the detector, which has a `WorkDb` but no flag store).
use crate::*;

/// The single doc-only rule lives in `boss-pr-review`, which both this crate
/// and the reviewer classifier depend on. Re-exported here so the review
/// guide, doc link, and reviewer cannot disagree.
pub use boss_pr_review::{
    has_sibling_attentions_manifest, is_attentions_manifest_beside_markdown, is_doc_only_change_set,
    is_doc_only_changed_path, is_doc_only_path,
};

impl WorkDb {
    /// Mirror the runtime `doc_link_doc_only_prs` flag at startup and on
    /// set/unset. An unmirrored database reads as enabled, matching the
    /// flag's default.
    pub fn set_doc_link_doc_only_prs(&self, enabled: bool) -> Result<()> {
        self.connect()?.execute(
            "INSERT INTO metadata(key, value) VALUES ('doc_link_doc_only_prs', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [if enabled { "true" } else { "false" }],
        )?;
        Ok(())
    }

    /// Whether a doc-only PR's changed doc may be attached as the work
    /// item's doc link.
    pub fn doc_link_doc_only_prs_enabled(&self) -> Result<bool> {
        Ok(self.connect()?.query_row(
            "SELECT COALESCE((SELECT value != 'false' FROM metadata WHERE key = 'doc_link_doc_only_prs'), 1)",
            [],
            |row| row.get(0),
        )?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{create_active_chore, create_product, open_db, review_guide_source_packet};

    #[test]
    fn doc_only_paths_are_markdown_in_any_case() {
        assert!(is_doc_only_path("README.md"));
        assert!(is_doc_only_path("tools/boss/docs/guide.MD"));
        assert!(!is_doc_only_path("src/lib.rs"));
        assert!(!is_doc_only_path("docs/notes.markdown"));
        assert!(!is_doc_only_path("docs/md"));
    }

    #[test]
    fn doc_only_change_set_pairs_attentions_manifest_only_with_same_name_markdown() {
        assert!(is_doc_only_change_set(&["README.md"]));
        assert!(is_doc_only_change_set(&[
            "tools/boss/docs/designs/foo.md",
            "tools/boss/docs/designs/foo.attentions.json",
        ]));
        assert!(!is_doc_only_change_set(&[
            "tools/boss/docs/designs/foo.attentions.json"
        ]));
        assert!(!is_doc_only_change_set(&[
            "tools/boss/docs/designs/foo.md",
            "tools/boss/docs/designs/foo.questions.json",
        ]));
        assert!(!is_doc_only_change_set(&[
            "tools/boss/docs/designs/foo.md",
            "tools/boss/docs/designs/bar.attentions.json",
        ]));
        assert!(!is_doc_only_change_set(&[
            "tools/boss/docs/designs/foo.md",
            "tools/boss/other/foo.attentions.json",
        ]));
    }

    fn in_review_chore_with_pr(db: &WorkDb, product: &str, name: &str, pr_url: &str, files: &[&str]) -> String {
        use boss_pr_review_sources::{ChangeKind, SourceFile};

        let id = create_active_chore(db, product, name);
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = 'in_review', pr_url = ?2 WHERE id = ?1",
                params![id, pr_url],
            )
            .unwrap();
        let mut packet = review_guide_source_packet("base", "head");
        packet.canonical_pr_url = pr_url.to_owned();
        packet.files = files
            .iter()
            .map(|path| {
                SourceFile::builder()
                    .path(*path)
                    .change_kind(ChangeKind::Modified)
                    .additions(1)
                    .deletions(0)
                    .build()
            })
            .collect();
        db.persist_pr_review_guide_source_capture(&id, 1, PrSourceCaptureTrigger::Creation, &packet)
            .unwrap();
        id
    }

    #[test]
    fn startup_backfill_selects_only_pointerless_doc_only_prs_when_enabled() {
        let (_dir, db) = open_db();
        let product = create_product(&db);
        let doc_only = in_review_chore_with_pr(
            &db,
            &product,
            "docs only",
            "https://github.com/acme/widget/pull/10",
            &["docs/guide.md", "README.md"],
        );
        let mixed = in_review_chore_with_pr(
            &db,
            &product,
            "docs and code",
            "https://github.com/acme/widget/pull/11",
            &["docs/guide.md", "src/lib.rs"],
        );
        let ids = |include| {
            db.list_in_review_tasks_for_doc_branch_backfill(include)
                .unwrap()
                .into_iter()
                .map(|candidate| candidate.task_id)
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(true), vec![doc_only.clone()]);
        assert!(!ids(true).contains(&mixed));
        assert!(ids(false).is_empty(), "disabled: no doc-only candidates");

        db.set_task_doc_pointer(&doc_only, None, Some("boss/exec_x"), Some("docs/guide.md"))
            .unwrap();
        assert!(
            ids(true).is_empty(),
            "a task that already has a pointer is not rescanned"
        );
    }

    #[test]
    fn kill_switch_defaults_on_and_follows_the_mirror() {
        let (_dir, db) = open_db();
        assert!(db.doc_link_doc_only_prs_enabled().unwrap());
        db.set_doc_link_doc_only_prs(false).unwrap();
        assert!(!db.doc_link_doc_only_prs_enabled().unwrap());
        db.set_doc_link_doc_only_prs(true).unwrap();
        assert!(db.doc_link_doc_only_prs_enabled().unwrap());
    }
}
