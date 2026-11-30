//! Reads over the recorded review-finding dispositions: what the next review
//! round is told, what a work item shows, and the rejection statistics behind
//! `boss report findings`.

use std::collections::BTreeMap;

use super::finding_confirmation::{ANSWER_CONFIRMED, ANSWER_OVERTURNED};
use super::*;
use boss_pr_review::{RejectedFindingContext, parse_revision_findings};
use boss_protocol::{
    FindingConfirmationStats, FindingDispositionFilter, FindingDispositionReport, FindingDispositionRow,
    FindingDispositionStats, FindingRejectionGroup,
};

fn rate(numerator: i64, denominator: i64) -> Option<f64> {
    (denominator > 0).then(|| numerator as f64 / denominator as f64)
}

fn rows_matching(conn: &Connection, filter: &FindingDispositionFilter) -> Result<Vec<FindingDispositionRow>> {
    let mut stmt = conn.prepare(
        "SELECT d.id, d.work_item_id, t.short_id, t.name, t.product_id, d.pr_url, d.review_round,
                d.finding_id, d.severity, d.reviewer_sources_json, d.disposition, d.evidence,
                d.triggered_confirmation, d.confirmation_question_id, d.owner_answer,
                d.owner_answered_at, d.created_at
         FROM pr_review_finding_dispositions d JOIN tasks t ON t.id = d.work_item_id
         WHERE (?1 IS NULL OR d.work_item_id = ?1)
           AND (?2 IS NULL OR t.product_id = ?2)
           AND (?3 IS NULL OR CAST(d.created_at AS INTEGER) >= ?3)
           AND (?4 IS NULL OR CAST(d.created_at AS INTEGER) < ?4)
           AND (?5 IS NULL OR d.severity = ?5)
           AND (?6 IS NULL OR d.disposition = ?6)
         ORDER BY CAST(d.created_at AS INTEGER), d.id",
    )?;
    let rows = stmt.query_map(
        params![
            filter.work_item_id,
            filter.product_id,
            filter.since_epoch_secs,
            filter.until_epoch_secs,
            filter.severity,
            filter.disposition
        ],
        |row| {
            let sources_json: String = row.get(9)?;
            let reviewer_sources: Vec<String> = serde_json::from_str(&sources_json)
                .map_err(|err| rusqlite::Error::FromSqlConversionFailure(9, rusqlite::types::Type::Text, err.into()))?;
            Ok(FindingDispositionRow {
                id: row.get(0)?,
                work_item_id: row.get(1)?,
                work_item_short_id: row.get(2)?,
                work_item_name: row.get(3)?,
                product_id: row.get(4)?,
                pr_url: row.get(5)?,
                review_round: row.get(6)?,
                finding_id: row.get(7)?,
                severity: row.get(8)?,
                reviewer_sources,
                disposition: row.get(10)?,
                evidence: row.get(11)?,
                triggered_confirmation: row.get::<_, i64>(12)? != 0,
                confirmation_question_id: row.get(13)?,
                owner_answer: row.get(14)?,
                owner_answered_at: row.get(15)?,
                created_at: row.get(16)?,
            })
        },
    )?;
    let mut rows: Vec<FindingDispositionRow> = rows.collect::<rusqlite::Result<_>>()?;
    if let Some(source) = &filter.source {
        rows.retain(|row| row.reviewer_sources.contains(source));
    }
    Ok(rows)
}

/// Findings sent to revision workers in the window: the denominator of every
/// rejection rate. A review revision's description lists its findings, each
/// with its severity and the reviewer sources that raised it.
struct FindingsSent {
    by_product: BTreeMap<String, i64>,
    by_severity: BTreeMap<String, i64>,
    by_source: BTreeMap<String, i64>,
    total: i64,
}

fn findings_sent(conn: &Connection, filter: &FindingDispositionFilter) -> Result<FindingsSent> {
    let mut stmt = conn.prepare(
        "SELECT product_id, description FROM tasks
         WHERE kind = 'revision' AND created_via LIKE 'pr_review:%' AND deleted_at IS NULL
           AND (?1 IS NULL OR id = ?1)
           AND (?2 IS NULL OR product_id = ?2)
           AND (?3 IS NULL OR CAST(created_at AS INTEGER) >= ?3)
           AND (?4 IS NULL OR CAST(created_at AS INTEGER) < ?4)",
    )?;
    let revisions = stmt.query_map(
        params![
            filter.work_item_id,
            filter.product_id,
            filter.since_epoch_secs,
            filter.until_epoch_secs
        ],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
    )?;
    let mut sent = FindingsSent {
        by_product: BTreeMap::new(),
        by_severity: BTreeMap::new(),
        by_source: BTreeMap::new(),
        total: 0,
    };
    for revision in revisions {
        let (product_id, description) = revision?;
        for finding in parse_revision_findings(&description) {
            let severity = finding.severity.as_str();
            if filter.severity.as_deref().is_some_and(|wanted| wanted != severity)
                || filter
                    .source
                    .as_deref()
                    .is_some_and(|wanted| !finding.sources.iter().any(|source| source == wanted))
            {
                continue;
            }
            sent.total += 1;
            *sent.by_product.entry(product_id.clone()).or_default() += 1;
            *sent.by_severity.entry(severity.to_owned()).or_default() += 1;
            for source in &finding.sources {
                *sent.by_source.entry(source.clone()).or_default() += 1;
            }
        }
    }
    Ok(sent)
}

/// One group per key seen in either map, with the rate where findings were counted.
fn groups(sent: Option<&BTreeMap<String, i64>>, rejected: &BTreeMap<String, i64>) -> Vec<FindingRejectionGroup> {
    let mut keys: Vec<&String> = rejected
        .keys()
        .chain(sent.into_iter().flat_map(BTreeMap::keys))
        .collect();
    keys.sort();
    keys.dedup();
    keys.into_iter()
        .map(|key| {
            let rejected = rejected.get(key).copied().unwrap_or(0);
            let findings = sent.map(|sent| sent.get(key).copied().unwrap_or(0));
            FindingRejectionGroup {
                key: key.clone(),
                findings,
                rejected,
                rejection_rate: findings.and_then(|findings| rate(rejected, findings)),
            }
        })
        .collect()
}

fn confirmation_stats(rows: &[FindingDispositionRow]) -> FindingConfirmationStats {
    // One decision per work item; every rejection it covers carries the same answer.
    let mut decisions: BTreeMap<&str, Option<&str>> = BTreeMap::new();
    for row in rows.iter().filter(|row| row.triggered_confirmation) {
        let answer = decisions.entry(row.work_item_id.as_str()).or_insert(None);
        if answer.is_none() {
            *answer = row.owner_answer.as_deref();
        }
    }
    let count = |wanted: &str| decisions.values().filter(|answer| **answer == Some(wanted)).count() as i64;
    let (confirmed, overturned) = (count(ANSWER_CONFIRMED), count(ANSWER_OVERTURNED));
    FindingConfirmationStats {
        raised: decisions.len() as i64,
        confirmed,
        overturned,
        pending: decisions.len() as i64 - confirmed - overturned,
        overturn_rate: rate(overturned, confirmed + overturned),
    }
}

/// Count `key_of` over the rows, one count per (row, key).
fn count_rejections<'a, K: Iterator<Item = String>>(
    rows: &'a [FindingDispositionRow],
    key_of: impl Fn(&'a FindingDispositionRow) -> K,
) -> BTreeMap<String, i64> {
    let mut counts = BTreeMap::new();
    for row in rows {
        for key in key_of(row) {
            *counts.entry(key).or_default() += 1;
        }
    }
    counts
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// The recorded dispositions matching `filter`, oldest first, and the
    /// rejection statistics over them.
    ///
    /// Rates divide by the findings sent to revision workers in the same
    /// window (read from the review revisions' descriptions), so a source or
    /// product with many findings and few rejections reads as low. Dispositions
    /// carry no such denominator: they are only recorded for a rejected
    /// finding.
    pub fn finding_disposition_report(&self, filter: &FindingDispositionFilter) -> Result<FindingDispositionReport> {
        let conn = self.connect()?;
        let rows = rows_matching(&conn, filter)?;
        let sent = findings_sent(&conn, filter)?;
        let rejected_total = i64::try_from(rows.len())?;
        let by_product = count_rejections(&rows, |row| std::iter::once(row.product_id.clone()));
        let by_severity = count_rejections(&rows, |row| std::iter::once(row.severity.clone()));
        let by_disposition = count_rejections(&rows, |row| std::iter::once(row.disposition.clone()));
        let by_source = count_rejections(&rows, |row| row.reviewer_sources.iter().cloned());
        let stats = FindingDispositionStats {
            findings_total: sent.total,
            rejected_total,
            rejection_rate: rate(rejected_total, sent.total),
            by_product: groups(Some(&sent.by_product), &by_product),
            by_severity: groups(Some(&sent.by_severity), &by_severity),
            by_disposition: groups(None, &by_disposition),
            by_source: groups(Some(&sent.by_source), &by_source),
            confirmations: confirmation_stats(&rows),
        };
        Ok(FindingDispositionReport {
            filter: filter.clone(),
            rows,
            stats,
        })
    }

    /// The findings workers rejected on `work_item_ids` (a PR's chain root and
    /// its revisions), as the next review round should see them: with the
    /// finding's title read back from the revision that carried it, and the
    /// rejections the owner overturned marked as such.
    pub fn rejected_findings_for_review(&self, work_item_ids: &[String]) -> Result<Vec<RejectedFindingContext>> {
        let conn = self.connect()?;
        let mut out = Vec::new();
        for work_item_id in work_item_ids {
            let rows = rows_matching(
                &conn,
                &FindingDispositionFilter {
                    work_item_id: Some(work_item_id.clone()),
                    ..FindingDispositionFilter::default()
                },
            )?;
            if rows.is_empty() {
                continue;
            }
            let findings = query_task(&conn, work_item_id)?
                .map(|task| parse_revision_findings(&task.description))
                .unwrap_or_default();
            for row in rows {
                let title = findings
                    .iter()
                    .find(|finding| finding.id == row.finding_id)
                    .map(|finding| finding.title.clone())
                    .filter(|title| !title.is_empty());
                out.push(
                    RejectedFindingContext::builder()
                        .finding_id(row.finding_id)
                        .maybe_title(title)
                        .severity(row.severity)
                        .disposition(row.disposition)
                        .evidence(row.evidence)
                        .sources(row.reviewer_sources)
                        .overturned(row.owner_answer.as_deref() == Some(ANSWER_OVERTURNED))
                        .build(),
                );
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::super::finding_dispositions::tests::fixture_with_revision;
    use super::*;
    use boss_protocol::{FindingDisposition, FindingDispositionProposalPayload, ProposalKind};

    fn reject(db: &WorkDb, revision_id: &str, execution_id: &str, finding_id: &str, disposition: FindingDisposition) {
        let payload = serde_json::to_string(&FindingDispositionProposalPayload {
            finding_id: finding_id.into(),
            disposition,
            evidence: "src/lib.rs:42 already guards the empty case".into(),
        })
        .unwrap();
        db.submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id,
            work_item_id: revision_id,
            kind: ProposalKind::FindingDisposition,
            payload_json: &payload,
            idempotency_key: &format!("reject-{finding_id}"),
        })
        .unwrap()
        .unwrap_or_else(|err| panic!("rejecting {finding_id} was refused: {err:?}"));
    }

    fn group<'a>(groups: &'a [FindingRejectionGroup], key: &str) -> &'a FindingRejectionGroup {
        groups
            .iter()
            .find(|group| group.key == key)
            .unwrap_or_else(|| panic!("no group `{key}` in {groups:?}"))
    }

    #[test]
    fn report_counts_rejections_and_rates_by_product_severity_disposition_and_source() {
        let (db, revision_id, execution_id, _) = fixture_with_revision("report");
        reject(
            &db,
            &revision_id,
            &execution_id,
            "f_1",
            FindingDisposition::RejectedPremise,
        );
        reject(
            &db,
            &revision_id,
            &execution_id,
            "f_2",
            FindingDisposition::AlreadyHandled,
        );

        let report = db
            .finding_disposition_report(&FindingDispositionFilter::default())
            .unwrap();
        let stats = &report.stats;
        assert_eq!((stats.findings_total, stats.rejected_total), (2, 2));
        assert_eq!(stats.rejection_rate, Some(1.0));
        assert_eq!(report.rows.len(), 2);
        assert_eq!(report.rows[0].finding_id, "f_1");
        assert_eq!(
            report.rows[0].reviewer_sources,
            vec!["claude_reviewer", "codex_reviewer"]
        );

        assert_eq!(stats.by_product.len(), 1);
        assert_eq!(
            (stats.by_product[0].findings, stats.by_product[0].rejected),
            (Some(2), 2)
        );
        assert_eq!(group(&stats.by_severity, "high").rejected, 1);
        assert_eq!(group(&stats.by_severity, "medium").findings, Some(1));
        assert_eq!(group(&stats.by_disposition, "already_handled").rejected, 1);
        assert_eq!(group(&stats.by_disposition, "already_handled").findings, None);
        assert_eq!(group(&stats.by_source, "claude_reviewer").rejection_rate, Some(1.0));
        assert_eq!(group(&stats.by_source, "grok_reviewer").rejected, 1);
        // The high-severity rejection raised a decision that no one has answered.
        assert_eq!(
            stats.confirmations,
            FindingConfirmationStats {
                raised: 1,
                confirmed: 0,
                overturned: 0,
                pending: 1,
                overturn_rate: None,
            }
        );
    }

    #[test]
    fn report_filters_by_severity_source_window_and_work_item() {
        let (db, revision_id, execution_id, _) = fixture_with_revision("filters");
        reject(
            &db,
            &revision_id,
            &execution_id,
            "f_1",
            FindingDisposition::RejectedPremise,
        );
        reject(
            &db,
            &revision_id,
            &execution_id,
            "f_2",
            FindingDisposition::NotReproducible,
        );

        let only = |filter: FindingDispositionFilter| db.finding_disposition_report(&filter).unwrap();
        let high = only(FindingDispositionFilter {
            severity: Some("high".into()),
            ..Default::default()
        });
        assert_eq!(high.rows.len(), 1);
        assert_eq!((high.stats.findings_total, high.stats.rejected_total), (1, 1));

        let grok = only(FindingDispositionFilter {
            source: Some("grok_reviewer".into()),
            ..Default::default()
        });
        assert_eq!(grok.rows[0].finding_id, "f_2");
        assert_eq!(grok.stats.findings_total, 1);

        let not_reproducible = only(FindingDispositionFilter {
            disposition: Some("not_reproducible".into()),
            ..Default::default()
        });
        assert_eq!(not_reproducible.rows.len(), 1);

        let future = only(FindingDispositionFilter {
            since_epoch_secs: Some(i64::MAX / 2),
            ..Default::default()
        });
        assert!(future.rows.is_empty() && future.stats.findings_total == 0);

        let other_item = only(FindingDispositionFilter {
            work_item_id: Some("task_other".into()),
            ..Default::default()
        });
        assert!(other_item.rows.is_empty());
    }

    #[test]
    fn overturn_rate_is_overturned_decisions_over_answered_decisions() {
        let (db, revision_id, execution_id, _) = fixture_with_revision("overturn-rate");
        reject(
            &db,
            &revision_id,
            &execution_id,
            "f_1",
            FindingDisposition::RejectedPremise,
        );
        db.connect()
            .unwrap()
            .execute(
                "UPDATE pr_review_finding_dispositions SET owner_answer = ?1, owner_answered_at = '1700000000'",
                [ANSWER_OVERTURNED],
            )
            .unwrap();

        let confirmations = db
            .finding_disposition_report(&FindingDispositionFilter::default())
            .unwrap()
            .stats
            .confirmations;
        assert_eq!(
            (confirmations.raised, confirmations.overturned, confirmations.pending),
            (1, 1, 0)
        );
        assert_eq!(confirmations.overturn_rate, Some(1.0));
    }

    #[test]
    fn next_review_round_gets_rejections_with_titles_and_overturned_ones_flagged() {
        let (db, revision_id, execution_id, _) = fixture_with_revision("review-context");
        reject(
            &db,
            &revision_id,
            &execution_id,
            "f_1",
            FindingDisposition::RejectedPremise,
        );
        reject(
            &db,
            &revision_id,
            &execution_id,
            "f_2",
            FindingDisposition::AlreadyHandled,
        );
        db.connect()
            .unwrap()
            .execute(
                "UPDATE pr_review_finding_dispositions SET owner_answer = ?1 WHERE finding_id = 'f_1'",
                [ANSWER_OVERTURNED],
            )
            .unwrap();

        let context = db
            .rejected_findings_for_review(&[revision_id.clone(), "task_none".into()])
            .unwrap();
        assert_eq!(context.len(), 2);
        assert_eq!(context[0].finding_id, "f_1");
        assert_eq!(context[0].title.as_deref(), Some("Missing null guard"));
        assert!(context[0].overturned);
        assert_eq!(context[1].title.as_deref(), Some("Missing edge test"));
        assert!(!context[1].overturned);
        assert_eq!(context[1].disposition, "already_handled");
        assert!(context[1].evidence.contains("src/lib.rs:42"));
    }
}
