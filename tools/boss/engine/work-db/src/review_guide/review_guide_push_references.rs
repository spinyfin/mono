//! Immutable push references supplied to guide generators.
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
            // Only the first stored comparison is known to be the original work.
            let title = title.or_else(|| earlier.is_none().then(|| root_title.to_owned()));
            let head_link = commit_link(repository, &head);
            let body = match earlier {
                None => head_link,
                Some((earlier_base, earlier)) if earlier_base == base && commits_of(&comparison).contains(&earlier) => {
                    format!("on top of {}, now {head_link}", commit_link(repository, &earlier))
                }
                Some(_) => head_link,
            };
            Some(match title {
                Some(title) => format!("{title}: {body}"),
                None => body,
            })
        })
        .collect())
}

/// Markdown commit link whose text is the short hash and whose URL keeps the
/// full SHA.
fn commit_link(repository: &str, sha: &str) -> String {
    format!("[{}]({repository}/commit/{sha})", short_sha(sha))
}

fn short_sha(sha: &str) -> &str {
    let end = sha.len().min(7);
    sha.get(..end).unwrap_or(sha)
}

#[cfg(test)]
mod tests {
    use crate::WorkDbTestCreators;
    use crate::test_support::{create_product, open_db, review_guide_source_packet};
    use crate::{CreateChoreInput, PrSourceCaptureTrigger};

    const BASE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const FIRST: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const SECOND: &str = "cccccccccccccccccccccccccccccccccccccccc";
    const LATER: &str = "dddddddddddddddddddddddddddddddddddddddd";
    const REWRITTEN: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
    const MANUAL: &str = "ffffffffffffffffffffffffffffffffffffffff";
    const NEWER_BASE: &str = "1111111111111111111111111111111111111111";
    const REPO: &str = "https://github.com/acme/widget";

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

    fn link(sha: &str) -> String {
        format!("[{}]({REPO}/commit/{sha})", &sha[..7])
    }

    /// Capture `packets` in order, attribute `revised` heads to one revision,
    /// and return the references pinned at `head`.
    fn references(packets: &[boss_pr_review_sources::SourcePacket], revised: &[&str], head: &str) -> String {
        context(packets, revised, head).push_references.join("\n")
    }

    fn context(
        packets: &[boss_pr_review_sources::SourcePacket],
        revised: &[&str],
        head: &str,
    ) -> boss_review_guide::GuideContext {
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
        db.review_guide_task_context(&root.id, pr, head).unwrap()
    }

    fn assert_reader_facing(text: &str) {
        for term in boss_review_guide::CAPTURE_TERMS {
            let pattern = regex::Regex::new(&format!("(?i){term}")).expect("capture term");
            assert!(!pattern.is_match(text), "{term} leaked into {text}");
        }
        assert!(
            !text.to_ascii_lowercase().contains("unattributed push"),
            "unattributed push leaked into {text}"
        );
        let mut rest = text;
        loop {
            let (before, after) = match rest.find("https://") {
                Some(start) => {
                    let url_end = rest[start..]
                        .find(|c: char| c.is_whitespace() || "<>)]`'\" ".contains(c))
                        .map_or(rest.len(), |offset| start + offset);
                    (&rest[..start], &rest[url_end..])
                }
                None => (rest, ""),
            };
            for run in before.split(|c: char| !c.is_ascii_hexdigit()) {
                assert_ne!(run.len(), 40, "full hash outside a URL in {text}");
            }
            if after.is_empty() {
                break;
            }
            rest = after;
        }
    }

    #[test]
    fn pinned_context_names_pushes_and_excludes_later_changes() {
        let packets = [
            packet(BASE, FIRST, &[FIRST]),
            packet(BASE, SECOND, &[FIRST, SECOND]),
            packet(BASE, LATER, &[FIRST, SECOND, LATER]),
        ];
        let references = references(&packets, &[SECOND], SECOND);
        assert!(references.contains(&format!("Fix timing: {}", link(FIRST))));
        assert!(references.contains(&format!(
            "Assert disconnect duration: on top of {}, now {}",
            link(FIRST),
            link(SECOND)
        )));
        assert!(!references.contains(LATER));
        let rendered = boss_review_guide::render_guide_context(&context(&packets, &[SECOND], SECOND));
        assert_reader_facing(&rendered);
        assert!(
            rendered
                .contains("When a line does not say it is on top of another, do not write the pushes as a sequence.")
        );
    }

    #[test]
    fn rewritten_history_is_not_shown_as_a_range() {
        // An amend keeps the merge base; a rebase moves it.
        for base in [BASE, NEWER_BASE] {
            let packets = [packet(BASE, FIRST, &[FIRST]), packet(base, REWRITTEN, &[REWRITTEN])];
            let references = references(&packets, &[REWRITTEN], REWRITTEN);
            assert!(!references.contains(&format!("{FIRST}..{REWRITTEN}")), "{references}");
            assert!(!references.contains("on top of"), "{references}");
            assert!(references.contains(&format!("Assert disconnect duration: {}", link(REWRITTEN))));
            let rendered = boss_review_guide::render_guide_context(&context(&packets, &[REWRITTEN], REWRITTEN));
            assert_reader_facing(&rendered);
        }
    }

    #[test]
    fn an_unattributed_intermediate_head_is_not_credited_to_the_original_work() {
        let packets = [
            packet(BASE, FIRST, &[FIRST]),
            packet(BASE, MANUAL, &[FIRST, MANUAL]),
            packet(BASE, SECOND, &[FIRST, MANUAL, SECOND]),
        ];
        let references = references(&packets, &[SECOND], SECOND);
        assert!(references.contains(&format!("on top of {}, now {}", link(FIRST), link(MANUAL))));
        assert!(references.contains(&format!(
            "Assert disconnect duration: on top of {}, now {}",
            link(MANUAL),
            link(SECOND)
        )));
        assert_eq!(references.matches("Fix timing").count(), 1);
        assert!(!references.contains("Unattributed push"));
        let rendered = boss_review_guide::render_guide_context(&context(&packets, &[SECOND], SECOND));
        assert_reader_facing(&rendered);
    }

    #[test]
    fn a_single_push_is_the_named_work_and_a_short_link() {
        let packets = [packet(BASE, FIRST, &[FIRST])];
        let rendered = boss_review_guide::render_guide_context(&context(&packets, &[], FIRST));
        assert!(rendered.contains(&format!("Fix timing: {}", link(FIRST))));
        assert_reader_facing(&rendered);
    }
}
