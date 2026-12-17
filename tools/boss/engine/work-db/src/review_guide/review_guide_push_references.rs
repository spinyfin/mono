//! Immutable observed push boundaries supplied to guide generators.
use anyhow::Result;
use rusqlite::{Connection, params};

/// `commits_of` lists the commits a stored comparison holds, which is the
/// evidence that a later head still contains an earlier one. The list is
/// size-capped, so absence only means the relationship is not established.
pub(super) fn load(
    conn: &Connection,
    root_task_id: &str,
    pr_url: &str,
    head_sha: &str,
    root_title: &str,
    commits_of: impl Fn(&str) -> Vec<String>,
) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT c.id, c.merge_base_sha, c.head_sha, t.name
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
        .query_map(params![root_task_id, pr_url, head_sha], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let repository = pr_url.split("/pull/").next().unwrap_or(pr_url);
    let mut previous: Option<(String, String)> = None;
    Ok(rows
        .into_iter()
        .filter_map(|(comparison, base, head, title)| {
            if previous.as_ref().is_some_and(|(_, earlier)| *earlier == head) {
                return None;
            }
            let earlier = previous.replace((base.clone(), head.clone()));
            // Only the first observed comparison is known to be the original work.
            let title = title.unwrap_or_else(|| match earlier {
                None => root_title.to_owned(),
                Some(_) => "Unattributed push".to_owned(),
            });
            let observed = match earlier {
                None => format!("observed comparison {base}..{head}"),
                Some((earlier_base, earlier)) if earlier_base == base && commits_of(&comparison).contains(&earlier) => {
                    format!("observed comparison {earlier}..{head}")
                }
                Some((_, earlier)) => format!(
                    "observed head {head} against merge base {base}; its relationship to the earlier head {earlier} is not established"
                ),
            };
            Some(format!("{title}: {observed}; commit {repository}/commit/{head}"))
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use crate::test_support::{create_product, open_db, review_guide_source_packet};
    use crate::{CreateChoreInput, PrSourceCaptureTrigger};

    fn packet(base: &str, head: &str, commits: &[&str]) -> boss_pr_review_sources::SourcePacket {
        let mut packet = review_guide_source_packet(base, head);
        packet.schema_version = 4;
        packet.commits = Some(
            commits
                .iter()
                .map(|sha| {
                    boss_pr_review_sources::PrCommit::builder()
                        .sha(*sha)
                        .headline("change")
                        .build()
                })
                .collect(),
        );
        packet
    }

    /// Capture `packets` in order, attribute `revised` heads to one revision,
    /// and return the references pinned at `head`.
    fn references(packets: &[boss_pr_review_sources::SourcePacket], revised: &[&str], head: &str) -> String {
        let (_dir, db) = open_db();
        let product = create_product(&db);
        let chore = |name: &str| {
            db.create_chore(CreateChoreInput::builder().product_id(&product).name(name).build())
                .unwrap()
        };
        let root = chore("Fix timing");
        let revision = chore("Assert disconnect duration");
        let pr = &packets[0].canonical_pr_url;
        for (sequence, packet) in (1..).zip(packets) {
            db.persist_pr_review_guide_source_capture(&root.id, sequence, PrSourceCaptureTrigger::Creation, packet)
                .unwrap();
            if revised.contains(&packet.head_sha.as_str()) {
                db.record_review_guide_revision_head(&root.id, pr, &packet.head_sha, &revision.id, sequence)
                    .unwrap();
            }
        }
        db.review_guide_task_context(&root.id, pr, head)
            .unwrap()
            .push_references
            .join("\n")
    }

    #[test]
    fn pinned_context_names_pushes_and_excludes_later_changes() {
        let packets = [
            packet("base", "first", &["first"]),
            packet("base", "second", &["first", "second"]),
            packet("base", "later", &["first", "second", "later"]),
        ];
        let references = references(&packets, &["second"], "second");
        assert!(references.contains("Fix timing: observed comparison base..first"));
        assert!(references.contains("Assert disconnect duration: observed comparison first..second"));
        assert!(references.contains("/commit/second"));
        assert!(!references.contains("later"));
    }

    #[test]
    fn rewritten_history_is_not_shown_as_a_range() {
        // An amend keeps the merge base; a rebase moves it.
        for base in ["base", "newer-base"] {
            let packets = [
                packet("base", "first", &["first"]),
                packet(base, "rewritten", &["rewritten"]),
            ];
            let references = references(&packets, &["rewritten"], "rewritten");
            assert!(!references.contains("first..rewritten"), "{references}");
            assert!(references.contains(&format!("observed head rewritten against merge base {base}")));
            assert!(references.contains("earlier head first is not established"));
        }
    }

    #[test]
    fn an_unattributed_intermediate_head_is_not_credited_to_the_original_work() {
        let packets = [
            packet("base", "first", &["first"]),
            packet("base", "manual", &["first", "manual"]),
            packet("base", "second", &["first", "manual", "second"]),
        ];
        let references = references(&packets, &["second"], "second");
        assert!(references.contains("Unattributed push: observed comparison first..manual"));
        assert!(references.contains("Assert disconnect duration: observed comparison manual..second"));
        assert_eq!(references.matches("Fix timing").count(), 1);
    }
}
