//! Immutable observed push boundaries supplied to guide generators.
use anyhow::Result;
use rusqlite::{Connection, params};

pub(super) fn load(
    conn: &Connection,
    root_task_id: &str,
    pr_url: &str,
    head_sha: &str,
    root_title: &str,
) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT c.merge_base_sha, c.head_sha, COALESCE(t.name, ?4)
                 FROM pr_review_guide_source_comparisons c
                 JOIN pr_review_guide_source_series s ON s.id = c.series_id
                 LEFT JOIN pr_review_guide_revision_heads r
                   ON r.root_task_id = s.root_task_id AND r.pr_url = s.canonical_pr_url AND r.head_sha = c.head_sha
                 LEFT JOIN tasks t ON t.id = r.revision_task_id
                 WHERE s.root_task_id = ?1 AND s.canonical_pr_url = ?2
                   AND c.observation_sequence <= (
                     SELECT MAX(p.observation_sequence) FROM pr_review_guide_source_comparisons p
                     WHERE p.series_id = s.id AND p.head_sha = ?3)
                 ORDER BY c.observation_sequence",
    )?;
    let rows = stmt
        .query_map(params![root_task_id, pr_url, head_sha, root_title], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut previous = None;
    Ok(rows
        .into_iter()
        .filter_map(|(base, head, title)| {
            if previous.as_ref() == Some(&head) {
                return None;
            }
            let start = previous.replace(head.clone()).unwrap_or(base);
            Some(format!(
                "{title}: observed comparison {start}..{head}; commit {}/commit/{head}",
                pr_url.split("/pull/").next().unwrap_or(pr_url)
            ))
        })
        .collect::<Vec<_>>())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{create_product, open_db, review_guide_source_packet};
    use crate::{CreateChoreInput, PrSourceCaptureTrigger};

    #[test]
    fn pinned_context_names_pushes_and_excludes_later_changes() {
        let (_dir, db) = open_db();
        let product = create_product(&db);
        let root = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(&product)
                    .name("Fix timing")
                    .build(),
            )
            .unwrap();
        let revision = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(&product)
                    .name("Assert disconnect duration")
                    .build(),
            )
            .unwrap();
        let first = review_guide_source_packet("base", "first");
        let pr = &first.canonical_pr_url;
        db.persist_pr_review_guide_source_capture(&root.id, 1, PrSourceCaptureTrigger::Creation, &first)
            .unwrap();
        let mut second = first.clone();
        second.head_sha = "second".into();
        db.persist_pr_review_guide_source_capture(&root.id, 2, PrSourceCaptureTrigger::Creation, &second)
            .unwrap();
        db.record_review_guide_revision_head(&root.id, pr, "second", &revision.id, 2)
            .unwrap();
        let mut later = first.clone();
        later.head_sha = "later".into();
        db.persist_pr_review_guide_source_capture(&root.id, 3, PrSourceCaptureTrigger::Creation, &later)
            .unwrap();
        let conn = db.connect().unwrap();
        let references = load(&conn, &root.id, pr, "second", &root.name).unwrap().join("\n");
        assert!(references.contains("Fix timing: observed comparison base..first"));
        assert!(references.contains("Assert disconnect duration: observed comparison first..second"));
        assert!(references.contains("/commit/second"));
        assert!(!references.contains("later"));
    }
}
