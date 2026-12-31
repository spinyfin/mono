//! Live review findings, kept separate from immutable guide versions.

use crate::*;
use boss_protocol::{OpenMergeRevision, ReviewGuideFindings};

#[work_db_boundary::instrument]
impl WorkDb {
    pub fn review_guide_findings(&self, root_id: &str, pr_url: &str) -> Result<Option<ReviewGuideFindings>> {
        let conn = self.connect()?;
        query_findings(&conn, root_id, pr_url)
    }

    /// Read at merge-click time, including revisions below legacy nested or
    /// deleted parents. Counts only revisions that can still add commits
    /// (`todo` / `active` / `blocked`). The client never infers this gate
    /// from cached cards.
    pub fn open_merge_revisions(&self, task_id: &str) -> Result<Vec<OpenMergeRevision>> {
        let conn = self.connect()?;
        open_merge_revisions_on(&conn, task_id)
    }
}

pub(crate) fn open_merge_revisions_on(conn: &Connection, task_id: &str) -> Result<Vec<OpenMergeRevision>> {
    let root = chain_root(conn, task_id)?;
    let mut revisions = Vec::new();
    for id in chain_helpers::collect_chain_revision_ids_including_deleted(conn, &root)? {
        if let Some(task) = query_task(conn, &id)?
            && task.deleted_at.is_none()
            && task.archived_at.is_none()
            && task.archived_by.is_none()
            && task.status.can_still_change_pr()
        {
            revisions.push(OpenMergeRevision {
                // Only the friendly id is user-facing; the row id is
                // still carried separately in `id`.
                label: boss_protocol::short_id_label(task.short_id).unwrap_or_else(|| "a revision".to_owned()),
                id,
                status: task.status.to_string(),
                status_label: task.status.display_label().to_owned(),
            });
        }
    }
    revisions.sort_by(|a, b| a.id.cmp(&b.id));
    revisions.dedup_by(|a, b| a.id == b.id);
    Ok(revisions)
}

/// Bind the supplement to its PR, so replacing a root's PR cannot show
/// findings belonging to its previous PR. The durable verdict link includes
/// both revisions and post-merge follow-up items.
fn query_findings(conn: &Connection, root_id: &str, pr_url: &str) -> Result<Option<ReviewGuideFindings>> {
    let mut reviewed_ids = chain_helpers::collect_chain_revision_ids_including_deleted(conn, root_id)?;
    reviewed_ids.push(root_id.to_owned());
    let placeholders = vec!["?"; reviewed_ids.len()].join(", ");
    let mut stmt = conn.prepare(&format!(
        "SELECT p.payload_json, t.id, t.short_id, t.status, t.deleted_at, t.description, v.id, t.kind
         FROM pr_review_verdicts v
         LEFT JOIN worker_proposals p ON p.id = v.proposal_id
         LEFT JOIN pr_review_batches b ON b.id = v.batch_id
         LEFT JOIN work_executions e ON e.id = v.execution_id
         LEFT JOIN tasks t ON t.id = v.revision_task_id
         WHERE COALESCE(b.pr_url, e.pr_url) = ? AND v.work_item_id IN ({placeholders})
         ORDER BY v.created_at, v.id"
    ))?;
    let params = std::iter::once(pr_url).chain(reviewed_ids.iter().map(String::as_str));
    let rows = stmt.query_map(rusqlite::params_from_iter(params), |row| {
        Ok((
            row.get::<_, Option<String>>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, Option<i64>>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, Option<String>>(4)?,
            row.get::<_, Option<String>>(5)?,
            row.get::<_, String>(6)?,
            row.get::<_, Option<String>>(7)?,
        ))
    })?;
    let mut text = FindingsText::default();
    for row in rows {
        let (payload, id, short_id, status, deleted_at, description, verdict_id, kind) = row?;
        let has_structured_payload = payload.is_some();
        let findings: Vec<_> = if let Some(payload) = payload {
            let verdict = serde_json::from_str::<boss_protocol::ReviewVerdictProposalPayload>(&payload)
                .and_then(|payload| serde_json::from_value::<boss_pr_review::SupervisorVerdict>(payload.verdict));
            let verdict = match verdict {
                Ok(verdict) => verdict,
                Err(error) => {
                    tracing::warn!(tracker_id = ?id, %error, "skipping unparseable review findings payload");
                    continue;
                }
            };
            text.rejected.extend(
                rejected_finding_lines(&verdict)
                    .into_iter()
                    .map(|line| format!("{line} — reviewed head {}", escape_markdown_line(&verdict.target_sha))),
            );
            verdict
                .findings
                .into_iter()
                .map(|finding| (finding.severity.as_str().to_owned(), finding.title, finding.id))
                .collect()
        } else {
            legacy_finding_titles(description.as_deref().unwrap_or_default())
                .into_iter()
                .map(|(severity, title)| (severity, title, None))
                .collect()
        };
        if findings.is_empty() {
            continue;
        }
        let verdict_tracker = id.map(|task_id| FindingDestination {
            id: task_id,
            short_id,
            status,
            deleted_at,
            kind,
        });
        let routed_destinations = routed_destinations_for_verdict(conn, &verdict_id)?;
        let outcomes = crate::review_outcomes::outcomes_on_pr(conn, &verdict_id, pr_url)?;
        let mut resolved_cache: std::collections::HashMap<String, bool> = std::collections::HashMap::new();
        for (idx, (severity, title, finding_id)) in findings.into_iter().enumerate() {
            let route_key = finding_id
                .as_deref()
                .map(str::to_owned)
                .or_else(|| has_structured_payload.then(|| format!("legacy-{}", idx + 1)));
            let tracker = route_key
                .as_deref()
                .and_then(|key| routed_destinations.get(key))
                .or(verdict_tracker.as_ref());
            // Only the friendly id is user-facing; never fall back to the row id.
            let label = tracker.and_then(|t| boss_protocol::short_id_label(t.short_id));
            // Two separate facts. The live badge uses recorded outcomes (legacy
            // findings use task status). "Resolved" is stricter: the revision
            // completed successfully (not reopened) and the published guide's
            // head actually contains the head it produced.
            let resolved = match tracker {
                Some(t) if t.deleted_at.is_none() && matches!(t.status.as_deref(), Some("in_review" | "done")) => {
                    if let Some(&cached) = resolved_cache.get(&t.id) {
                        cached
                    } else {
                        let contained = published_guide_contains_revision(conn, &t.id, pr_url)?;
                        resolved_cache.insert(t.id.clone(), contained);
                        contained
                    }
                }
                _ => false,
            };
            let status = match tracker {
                Some(t) if t.deleted_at.is_some() => None,
                Some(t) if t.status.as_deref() == Some("in_review") && t.kind.as_deref() != Some("revision") => {
                    // Follow-ups have their own PR and still need to finish before the finding is fixed.
                    Some("active")
                }
                Some(t) => t.status.as_deref(),
                None => None,
            };
            let is_followup = tracker.and_then(|t| t.kind.as_deref()) == Some("followup");
            if let Some(finding_id) = finding_id {
                let outcome = outcomes.iter().find(|outcome| outcome.finding_id == finding_id);
                // Follow-ups carry their own PR, so a remediation outcome is
                // recorded against that PR and is not visible to the origin
                // PR's guide. A completed follow-up is the origin PR's signal
                // that the finding is fixed; all other tracked work uses the
                // structured outcome.
                let fixed = outcome
                    .as_ref()
                    .is_some_and(|outcome| outcome.outcome == boss_protocol::ReviewFindingDisposition::Fixed)
                    || (outcome.is_none() && is_followup && status == Some("done"));
                let tracked_status = if fixed {
                    Some("in_review")
                } else {
                    status.filter(|status| !matches!(*status, "in_review" | "done"))
                };
                text.push(&severity, &title, label.as_deref(), tracked_status, fixed && resolved);
                if let Some(outcome) = outcome {
                    let detail = match outcome.outcome {
                        boss_protocol::ReviewFindingDisposition::Fixed => {
                            format!("fixed at {}", outcome.commit_sha.as_deref().unwrap_or_default())
                        }
                        boss_protocol::ReviewFindingDisposition::NotFixed => {
                            format!("not fixed: {}", outcome.reason.as_deref().unwrap_or_default())
                        }
                        boss_protocol::ReviewFindingDisposition::NotApplicable => {
                            format!("not applicable: {}", outcome.reason.as_deref().unwrap_or_default())
                        }
                    };
                    text.lines
                        .last_mut()
                        .unwrap()
                        .push_str(&format!(" — {}", escape_markdown_line(&detail)));
                } else {
                    text.lines
                        .last_mut()
                        .unwrap()
                        .push_str(" — outcome not submitted for this PR");
                }
            } else {
                text.push(&severity, &title, label.as_deref(), status, resolved);
            }
        }
    }
    let update = crate::review_guide_jobs::guide_updates::status(conn, root_id, pr_url)?;
    let mut findings = (!text.lines.is_empty() || !text.rejected.is_empty()).then(|| text.finish());
    if let Some(update) = update {
        if let Some(findings) = &mut findings {
            findings.status_text = format!("{update} — {}", findings.status_text);
        } else {
            findings = Some(ReviewGuideFindings {
                status_text: update,
                addendum_markdown: String::new(),
            });
        }
    }
    Ok(findings)
}

struct FindingDestination {
    id: String,
    short_id: Option<i64>,
    status: Option<String>,
    deleted_at: Option<String>,
    kind: Option<String>,
}

fn routed_destinations_for_verdict(
    conn: &Connection,
    verdict_id: &str,
) -> Result<std::collections::HashMap<String, FindingDestination>> {
    let mut stmt = conn.prepare(
        "SELECT r.finding_id, t.id, t.short_id, t.status, t.deleted_at, t.kind
         FROM pr_review_finding_routes r
         JOIN tasks t ON t.id = r.destination_task_id
         WHERE r.verdict_id = ?1 AND t.deleted_at IS NULL",
    )?;
    let rows = stmt.query_map(params![verdict_id], |row| {
        Ok((
            row.get::<_, String>(0)?,
            FindingDestination {
                id: row.get(1)?,
                short_id: row.get(2)?,
                status: row.get(3)?,
                deleted_at: row.get(4)?,
                kind: row.get(5)?,
            },
        ))
    })?;
    let mut out = std::collections::HashMap::new();
    for row in rows {
        let (finding_id, dest) = row?;
        out.insert(finding_id, dest);
    }
    Ok(out)
}

/// True when the revision's head is the published guide's comparison head, or
/// an ancestor of it per the recorded push ancestry. Observation order alone
/// proves only that a probe is fresh, never that a fix is included.
fn published_guide_contains_revision(conn: &Connection, revision_id: &str, pr_url: &str) -> Result<bool> {
    Ok(conn.query_row(
        "WITH RECURSIVE published(root_task_id, sha) AS (
             SELECT s.root_task_id, c.head_sha FROM pr_review_guide_source_series s
             JOIN pr_review_guide_versions v ON v.id = s.readable_version_id
             JOIN pr_review_guide_source_comparisons c ON c.id = v.comparison_id
             WHERE s.canonical_pr_url = ?2
             UNION
             SELECT p.root_task_id, a.parent_sha FROM published p
             JOIN pr_review_guide_head_ancestry a
               ON a.root_task_id = p.root_task_id AND a.pr_url = ?2 AND a.child_sha = p.sha
         )
         SELECT EXISTS(SELECT 1 FROM pr_review_guide_revision_heads r
             JOIN published p ON p.root_task_id = r.root_task_id AND p.sha = r.head_sha
             WHERE r.revision_task_id = ?1 AND r.pr_url = ?2)",
        params![revision_id, pr_url],
        |row| row.get(0),
    )?)
}

#[derive(Default, bon::Builder)]
#[builder(on(String, into))]
struct FindingsText {
    lines: Vec<String>,
    rejected: Vec<String>,
    fixed: usize,
    resolved: usize,
    in_progress: usize,
    open: usize,
}

impl FindingsText {
    fn push(&mut self, severity: &str, title: &str, label: Option<&str>, status: Option<&str>, resolved: bool) {
        let finding = format!("[{}] {}", severity, escape_markdown_line(title));
        let tracker = label
            .map(|label| format!(" — ID {}", escape_markdown_line(label)))
            .unwrap_or_default();
        let line = match status {
            Some("in_review" | "done") => {
                self.fixed += 1;
                if resolved {
                    self.resolved += 1;
                    format!("- ✓ ~~{finding}~~{tracker} — resolved in published guide")
                } else {
                    format!("- ✓ ~~{finding}~~{tracker}")
                }
            }
            // Task rows use todo/active; accept the queue/run vocabulary too.
            Some("todo" | "active" | "queued" | "blocked" | "running") => {
                self.in_progress += 1;
                format!("- ◷ {finding}{tracker} — in progress")
            }
            _ => {
                self.open += 1;
                format!("- {finding}{tracker}")
            }
        };
        self.lines.push(line);
    }

    fn finish(self) -> ReviewGuideFindings {
        let resolved = if self.resolved > 0 {
            format!(" ({} resolved in published guide)", self.resolved)
        } else {
            String::new()
        };
        let rejected_count = self.rejected.len();
        let mut markdown = self.lines.join("\n");
        if rejected_count > 0 {
            markdown.push_str("\n\n### Rejected leaf findings\n\n");
            markdown.push_str(&self.rejected.join("\n"));
        }
        let rejected_status = if rejected_count > 0 {
            format!(
                ", {rejected_count} rejected leaf finding{}",
                if rejected_count == 1 { "" } else { "s" }
            )
        } else {
            String::new()
        };
        ReviewGuideFindings {
            status_text: format!(
                "{} finding{}: {} fixed on PR, {} in progress, {} open{resolved}{rejected_status}",
                self.lines.len(),
                if self.lines.len() == 1 { "" } else { "s" },
                self.fixed,
                self.in_progress,
                self.open,
            ),
            // The viewer supplies the title in its disclosure label.
            addendum_markdown: markdown,
        }
    }
}

/// Informational disposition ledger; never included in revision instructions.
pub(crate) fn rejected_finding_lines(verdict: &boss_pr_review::SupervisorVerdict) -> Vec<String> {
    verdict
        .rejected
        .iter()
        .map(|finding| {
            // Name the reviewer, not the internal `<role>-<n>` leaf id.
            let reviewer = boss_pr_review::leaf_finding_role(&finding.leaf_finding_id)
                .map(|role| format!("{} reviewer", role.as_str()))
                .unwrap_or_else(|| "reviewer".to_owned());
            format!("- {reviewer}: {}", escape_markdown_line(&finding.reason))
        })
        .collect()
}

/// Finding titles are untrusted prose, not Markdown instructions or links.
fn escape_markdown_line(value: &str) -> String {
    let value = value.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut escaped = String::new();
    for ch in value.chars() {
        if ch.is_ascii_punctuation() {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}

/// Before consolidated proposals, the durable finding titles lived in the
/// engine-rendered revision instructions (pr-review::render_revision_instructions).
/// Only read that renderer's finding headings, never the free-form detail.
fn legacy_finding_titles(description: &str) -> Vec<(String, String)> {
    description
        .lines()
        .filter_map(|line| {
            let (severity, title) = line.strip_prefix("### [")?.split_once("] ")?;
            matches!(severity, "critical" | "high" | "medium" | "low").then(|| (severity.to_owned(), title.to_owned()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::FindingsText;

    #[test]
    fn status_mapping_covers_missing_and_execution_statuses() {
        for (status, prefix, counts) in [
            (Some("queued"), "- ◷ ", "0 fixed on PR, 1 in progress, 0 open"),
            (Some("running"), "- ◷ ", "0 fixed on PR, 1 in progress, 0 open"),
            (Some("failed"), "- [high]", "0 fixed on PR, 0 in progress, 1 open"),
            (Some("cancelled"), "- [high]", "0 fixed on PR, 0 in progress, 1 open"),
            (None, "- [high]", "0 fixed on PR, 0 in progress, 1 open"),
        ] {
            let mut text = FindingsText::default();
            text.push("high", "Finding", None, status, false);
            let result = text.finish();
            assert_eq!(result.status_text, format!("1 finding: {counts}"));
            assert!(result.addendum_markdown.lines().last().unwrap().starts_with(prefix));
        }
    }
}
