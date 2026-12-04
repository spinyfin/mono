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

fn resolve_work_item_scope(conn: &Connection, filter: &FindingDispositionFilter) -> Result<Option<Vec<String>>> {
    let Some(work_item_id) = &filter.work_item_id else {
        return Ok(None);
    };
    let mut ids = vec![work_item_id.clone()];
    if filter.include_chain_revisions {
        ids.extend(chain_helpers::collect_chain_revision_ids(conn, work_item_id)?);
        ids.sort();
        ids.dedup();
    }
    Ok(Some(ids))
}

fn scope_json(scope: Option<&[String]>) -> Option<String> {
    scope.map(id_array)
}

fn rows_matching(
    conn: &Connection,
    filter: &FindingDispositionFilter,
    scope: Option<&[String]>,
) -> Result<Vec<FindingDispositionRow>> {
    let scope_ids = scope_json(scope);
    let mut stmt = conn.prepare(
        "SELECT d.id, d.work_item_id, t.short_id, t.name, t.product_id, d.pr_url, d.review_round,
                d.finding_id, d.severity, d.reviewer_sources_json, d.disposition, d.evidence,
                d.triggered_confirmation, d.confirmation_question_id, d.owner_answer,
                d.owner_answered_at, d.created_at
         FROM pr_review_finding_dispositions d JOIN tasks t ON t.id = d.work_item_id
         WHERE t.deleted_at IS NULL
           AND (?1 IS NULL OR d.work_item_id IN (SELECT value FROM json_each(?1)))
           AND (?2 IS NULL OR t.product_id = ?2)
           AND (?3 IS NULL OR CAST(t.created_at AS INTEGER) >= ?3)
           AND (?4 IS NULL OR CAST(t.created_at AS INTEGER) < ?4)
           AND (?5 IS NULL OR d.severity = ?5)
         ORDER BY CAST(d.created_at AS INTEGER), d.id",
    )?;
    let rows = stmt.query_map(
        params![
            scope_ids,
            filter.product_id,
            filter.since_epoch_secs,
            filter.until_epoch_secs,
            filter.severity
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

fn findings_sent(
    conn: &Connection,
    filter: &FindingDispositionFilter,
    scope: Option<&[String]>,
) -> Result<FindingsSent> {
    let scope_ids = scope_json(scope);
    let mut stmt = conn.prepare(
        "SELECT id, product_id, description FROM tasks
         WHERE kind = 'revision' AND created_via LIKE 'pr_review:%' AND deleted_at IS NULL
           AND (?1 IS NULL OR id IN (SELECT value FROM json_each(?1)))
           AND (?2 IS NULL OR product_id = ?2)
           AND (?3 IS NULL OR CAST(created_at AS INTEGER) >= ?3)
           AND (?4 IS NULL OR CAST(created_at AS INTEGER) < ?4)",
    )?;
    let revisions = stmt.query_map(
        params![
            scope_ids,
            filter.product_id,
            filter.since_epoch_secs,
            filter.until_epoch_secs
        ],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        },
    )?;
    let mut sent = FindingsSent {
        by_product: BTreeMap::new(),
        by_severity: BTreeMap::new(),
        by_source: BTreeMap::new(),
        total: 0,
    };
    for revision in revisions {
        let (_task_id, product_id, description) = revision?;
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

/// One group per disposition seen in the cohort, using the cohort's total sent
/// findings as the denominator so each disposition's rate is its share of
/// reviewed findings.
fn disposition_groups(total_sent: i64, rejected: &BTreeMap<String, i64>) -> Vec<FindingRejectionGroup> {
    rejected
        .iter()
        .map(|(key, &rejected)| FindingRejectionGroup {
            key: key.clone(),
            findings: Some(total_sent),
            rejected,
            rejection_rate: rate(rejected, total_sent),
        })
        .collect()
}

/// Collapse repeated proposals for the same `(work_item_id, review_round,
/// finding_id)` to the latest (canonical effective) disposition so counts and
/// rates count each distinct rejected finding once while `rows` keeps history.
fn canonical_effective_rows(rows: &[FindingDispositionRow]) -> Vec<&FindingDispositionRow> {
    let mut by_finding: BTreeMap<(&str, i64, &str), &FindingDispositionRow> = BTreeMap::new();
    for row in rows {
        by_finding.insert(
            (row.work_item_id.as_str(), row.review_round, row.finding_id.as_str()),
            row,
        );
    }
    by_finding.into_values().collect()
}

fn confirmation_stats(rows: &[FindingDispositionRow]) -> FindingConfirmationStats {
    // Count only decisions that were actually raised (linked to an operator
    // question), grouped by question id so a revision with multiple sequential
    // decisions counts each one accurately and unlinked flags do not inflate
    // `raised` or `pending`.
    let mut decisions: BTreeMap<&str, Option<&str>> = BTreeMap::new();
    for row in rows
        .iter()
        .filter(|row| row.disposition != boss_protocol::SCOPE_DISPOSITION)
    {
        let Some(question_id) = row.confirmation_question_id.as_deref() else {
            continue;
        };
        let answer = decisions.entry(question_id).or_insert(None);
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

/// Count `key_of` over the canonical effective rows, one count per (finding, key).
fn count_rejections<'a, K: Iterator<Item = String>>(
    rows: &[&'a FindingDispositionRow],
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
    /// Both numerator (distinct rejected findings) and denominator (findings
    /// sent to revision workers) select the same non-deleted revision cohort
    /// created in the requested window. Each disposition bucket's rate divides
    /// by the cohort's total sent findings (its share of reviewed findings).
    ///
    /// `filter.rows_only` skips the sent-finding scan and returns empty
    /// statistics — use [`Self::finding_disposition_rows`] from `boss task show`.
    pub fn finding_disposition_report(&self, filter: &FindingDispositionFilter) -> Result<FindingDispositionReport> {
        if filter.rows_only {
            return self.finding_disposition_rows(filter);
        }
        let conn = self.connect()?;
        let scope = resolve_work_item_scope(&conn, filter)?;
        let unfiltered = rows_matching(&conn, filter, scope.as_deref())?;
        let sent = findings_sent(&conn, filter, scope.as_deref())?;
        let matches_disposition = |row: &FindingDispositionRow| {
            filter
                .disposition
                .as_ref()
                .is_none_or(|value| &row.disposition == value)
        };
        // Canonicalize first so a later amendment is the counted disposition;
        // then apply the disposition filter to those effective rows and to the
        // history shown in `rows`. Confirmation stats follow the same filter.
        let (rejected_total, by_product, by_severity, by_disposition, by_source) = {
            // A scope disposition resolves a finding the reviewer asked to have
            // recorded; it is not a rejection, so it is not a rejection stat.
            let effective: Vec<_> = canonical_effective_rows(&unfiltered)
                .into_iter()
                .filter(|row| row.disposition != boss_protocol::SCOPE_DISPOSITION)
                .filter(|row| matches_disposition(row))
                .collect();
            (
                i64::try_from(effective.len())?,
                count_rejections(&effective, |row| std::iter::once(row.product_id.clone())),
                count_rejections(&effective, |row| std::iter::once(row.severity.clone())),
                count_rejections(&effective, |row| std::iter::once(row.disposition.clone())),
                count_rejections(&effective, |row| row.reviewer_sources.iter().cloned()),
            )
        };
        let rows: Vec<_> = unfiltered.into_iter().filter(matches_disposition).collect();
        let stats = FindingDispositionStats {
            findings_total: sent.total,
            rejected_total,
            rejection_rate: rate(rejected_total, sent.total),
            by_product: groups(Some(&sent.by_product), &by_product),
            by_severity: groups(Some(&sent.by_severity), &by_severity),
            by_disposition: disposition_groups(sent.total, &by_disposition),
            by_source: groups(Some(&sent.by_source), &by_source),
            confirmations: confirmation_stats(&rows),
        };
        Ok(FindingDispositionReport {
            filter: filter.clone(),
            rows,
            stats,
        })
    }

    /// Disposition rows matching `filter`, without scanning revision
    /// descriptions for sent-finding statistics.
    pub fn finding_disposition_rows(&self, filter: &FindingDispositionFilter) -> Result<FindingDispositionReport> {
        let conn = self.connect()?;
        let scope = resolve_work_item_scope(&conn, filter)?;
        let unfiltered = rows_matching(&conn, filter, scope.as_deref())?;
        let matches_disposition = |row: &FindingDispositionRow| {
            filter
                .disposition
                .as_ref()
                .is_none_or(|value| &row.disposition == value)
        };
        let rows: Vec<_> = unfiltered.into_iter().filter(matches_disposition).collect();
        Ok(FindingDispositionReport {
            filter: filter.clone(),
            rows,
            stats: FindingDispositionStats::default(),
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
            let filter = FindingDispositionFilter {
                work_item_id: Some(work_item_id.clone()),
                ..FindingDispositionFilter::default()
            };
            let scope = vec![work_item_id.clone()];
            let rows = rows_matching(&conn, &filter, Some(&scope))?;
            if rows.is_empty() {
                continue;
            }
            let findings = query_task(&conn, work_item_id)?
                .map(|task| parse_revision_findings(&task.description))
                .unwrap_or_default();
            for row in rows {
                let matched = findings.iter().find(|finding| finding.id == row.finding_id);
                let title = matched
                    .map(|finding| finding.title.clone())
                    .filter(|title| !title.is_empty());
                let resolution_rationale = matched.and_then(|finding| finding.resolution_rationale.clone());
                let is_resolution = row.disposition == boss_protocol::SCOPE_DISPOSITION;
                out.push(
                    RejectedFindingContext::builder()
                        .finding_id(row.finding_id)
                        .maybe_title(title)
                        .severity(row.severity)
                        .disposition(row.disposition)
                        .evidence(row.evidence)
                        .sources(row.reviewer_sources)
                        .overturned(row.owner_answer.as_deref() == Some(ANSWER_OVERTURNED))
                        .scope_disposition(is_resolution)
                        .maybe_resolution_rationale(resolution_rationale)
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
        assert_eq!(group(&stats.by_disposition, "already_handled").findings, Some(2));
        assert_eq!(
            group(&stats.by_disposition, "already_handled").rejection_rate,
            Some(0.5)
        );
        assert_eq!(group(&stats.by_source, "claude_reviewer").rejection_rate, Some(1.0));
        assert_eq!(group(&stats.by_source, "grok_reviewer").rejected, 1);
        // No confirmation question has been linked yet, so raised/pending stay 0.
        assert_eq!(
            stats.confirmations,
            FindingConfirmationStats {
                raised: 0,
                confirmed: 0,
                overturned: 0,
                pending: 0,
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
    fn confirmation_stats_respect_disposition_filter() {
        let (db, revision_id, execution_id, _) = fixture_with_revision("confirm-filter");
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
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE pr_review_finding_dispositions
                 SET confirmation_question_id = 'oq_premise', owner_answer = ?1, owner_answered_at = '1700000000'
                 WHERE finding_id = 'f_1'",
                [ANSWER_CONFIRMED],
            )
            .unwrap();
            conn.execute(
                "UPDATE pr_review_finding_dispositions
                 SET confirmation_question_id = 'oq_not_repro', owner_answer = ?1, owner_answered_at = '1700000001'
                 WHERE finding_id = 'f_2'",
                [ANSWER_OVERTURNED],
            )
            .unwrap();
        }

        let all = db
            .finding_disposition_report(&FindingDispositionFilter::default())
            .unwrap()
            .stats
            .confirmations;
        assert_eq!((all.raised, all.confirmed, all.overturned), (2, 1, 1));

        let filtered = db
            .finding_disposition_report(&FindingDispositionFilter {
                disposition: Some("not_reproducible".into()),
                ..Default::default()
            })
            .unwrap()
            .stats
            .confirmations;
        assert_eq!(
            (
                filtered.raised,
                filtered.confirmed,
                filtered.overturned,
                filtered.pending
            ),
            (1, 0, 1, 0),
            "decision stats must follow the disposition filter"
        );
        assert_eq!(filtered.overturn_rate, Some(1.0));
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
                "UPDATE pr_review_finding_dispositions
                 SET confirmation_question_id = 'oq_1', owner_answer = ?1, owner_answered_at = '1700000000'",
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
    fn repeated_proposals_for_same_finding_are_counted_once_while_keeping_history() {
        let (db, revision_id, execution_id, _) = fixture_with_revision("dedup");
        let submit = |key: &str, disposition: FindingDisposition, evidence: &str| {
            let payload = serde_json::to_string(&FindingDispositionProposalPayload {
                finding_id: "f_1".into(),
                disposition,
                evidence: evidence.into(),
            })
            .unwrap();
            db.submit_worker_proposal(SubmitWorkerProposalInput {
                execution_id: &execution_id,
                work_item_id: &revision_id,
                kind: ProposalKind::FindingDisposition,
                payload_json: &payload,
                idempotency_key: key,
            })
            .unwrap()
            .unwrap();
        };
        submit("try-1", FindingDisposition::RejectedPremise, "first evidence");
        submit("try-2", FindingDisposition::AlreadyHandled, "amended evidence");

        let report = db
            .finding_disposition_report(&FindingDispositionFilter::default())
            .unwrap();
        assert_eq!(report.rows.len(), 2, "history keeps both proposal rows");
        assert_eq!(report.stats.findings_total, 2);
        assert_eq!(report.stats.rejected_total, 1, "distinct finding counted once");
        assert_eq!(report.stats.rejection_rate, Some(0.5));
        assert_eq!(group(&report.stats.by_severity, "high").rejected, 1);
        assert_eq!(report.stats.by_disposition.len(), 1);
        assert_eq!(report.stats.by_disposition[0].key, "already_handled");
        assert_eq!(report.stats.by_disposition[0].rejected, 1);
        assert_eq!(report.stats.by_disposition[0].findings, Some(2));
        assert_eq!(report.stats.by_disposition[0].rejection_rate, Some(0.5));
        for (disposition, expected) in [("rejected_premise", 0), ("already_handled", 1)] {
            let filtered = db
                .finding_disposition_report(&FindingDispositionFilter {
                    disposition: Some(disposition.into()),
                    ..Default::default()
                })
                .unwrap();
            assert_eq!(filtered.stats.rejected_total, expected);
        }
    }

    #[test]
    fn time_window_and_soft_delete_apply_to_both_numerator_and_denominator() {
        let (db, revision_id, execution_id, _) = fixture_with_revision("window-cohort");
        reject(
            &db,
            &revision_id,
            &execution_id,
            "f_1",
            FindingDisposition::RejectedPremise,
        );
        // Revision created at t=1000, disposition created at t=2000.
        {
            let conn = db.connect().unwrap();
            conn.execute("UPDATE tasks SET created_at = '1000' WHERE id = ?1", [&revision_id])
                .unwrap();
            conn.execute(
                "UPDATE pr_review_finding_dispositions SET created_at = '2000' WHERE work_item_id = ?1",
                [&revision_id],
            )
            .unwrap();
        }

        // Window [1500, 2500): revision was created before the window, so both
        // numerator and denominator exclude it (rate does not exceed 1.0).
        let after_start = db
            .finding_disposition_report(&FindingDispositionFilter {
                since_epoch_secs: Some(1500),
                until_epoch_secs: Some(2500),
                ..Default::default()
            })
            .unwrap();
        assert!(after_start.rows.is_empty());
        assert_eq!(
            (after_start.stats.findings_total, after_start.stats.rejected_total),
            (0, 0)
        );

        // Window [500, 1500): revision was created inside the window, so both
        // numerator and denominator include it even though the disposition landed later.
        let matching_cohort = db
            .finding_disposition_report(&FindingDispositionFilter {
                since_epoch_secs: Some(500),
                until_epoch_secs: Some(1500),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(matching_cohort.rows.len(), 1);
        assert_eq!(
            (
                matching_cohort.stats.findings_total,
                matching_cohort.stats.rejected_total
            ),
            (2, 1)
        );
        assert_eq!(matching_cohort.stats.rejection_rate, Some(0.5));

        // Soft-deleting the revision excludes it from both numerator and denominator.
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET deleted_at = '2100' WHERE id = ?1", [&revision_id])
            .unwrap();
        let after_delete = db
            .finding_disposition_report(&FindingDispositionFilter::default())
            .unwrap();
        assert!(after_delete.rows.is_empty());
        assert_eq!(
            (after_delete.stats.findings_total, after_delete.stats.rejected_total),
            (0, 0)
        );
    }

    #[test]
    fn include_chain_revisions_returns_rejections_from_revisions_under_chain_root() {
        let (db, revision_id, execution_id, _) = fixture_with_revision("chain-root");
        reject(
            &db,
            &revision_id,
            &execution_id,
            "f_1",
            FindingDisposition::RejectedPremise,
        );
        let parent_id: String = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT parent_task_id FROM tasks WHERE id = ?1",
                [&revision_id],
                |row| row.get(0),
            )
            .unwrap();

        let exact = db
            .finding_disposition_report(&FindingDispositionFilter {
                work_item_id: Some(parent_id.clone()),
                include_chain_revisions: false,
                ..Default::default()
            })
            .unwrap();
        assert!(exact.rows.is_empty());

        let with_chain = db
            .finding_disposition_report(&FindingDispositionFilter {
                work_item_id: Some(parent_id),
                include_chain_revisions: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(with_chain.rows.len(), 1);
        assert_eq!(with_chain.rows[0].finding_id, "f_1");
        assert_eq!(
            (with_chain.stats.findings_total, with_chain.stats.rejected_total),
            (2, 1)
        );
    }

    #[test]
    fn rows_only_skips_sent_finding_descriptions() {
        let (db, revision_id, execution_id, _) = fixture_with_revision("rows-only");
        reject(
            &db,
            &revision_id,
            &execution_id,
            "f_1",
            FindingDisposition::RejectedPremise,
        );
        let full = db
            .finding_disposition_report(&FindingDispositionFilter::default())
            .unwrap();
        assert_eq!(full.stats.findings_total, 2, "fixture description lists two findings");
        assert_eq!(full.rows.len(), 1);

        let rows_only = db
            .finding_disposition_rows(&FindingDispositionFilter {
                work_item_id: Some(revision_id.clone()),
                rows_only: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rows_only.rows.len(), 1);
        assert_eq!(rows_only.rows[0].finding_id, "f_1");
        assert_eq!(
            rows_only.stats,
            FindingDispositionStats::default(),
            "rows-only must not scan revision descriptions for sent findings"
        );

        let via_filter = db
            .finding_disposition_report(&FindingDispositionFilter {
                rows_only: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(via_filter.stats.findings_total, 0);
        assert_eq!(via_filter.rows.len(), 1);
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

    #[test]
    fn recorded_scope_dispositions_are_not_rejection_stats_and_reach_the_next_round_as_satisfied() {
        let (db, revision_id, execution_id, _) = fixture_with_revision("resolution-report");
        reject(
            &db,
            &revision_id,
            &execution_id,
            "f_2",
            FindingDisposition::AlreadyHandled,
        );
        // `f_1` does not ask for a resolution, so record the row directly: the
        // report and review-context reads are what is under test here.
        db.connect()
            .unwrap()
            .execute(
                "INSERT INTO pr_review_finding_dispositions
                     (id, proposal_id, work_item_id, review_round, finding_id, severity,
                      disposition, evidence, triggered_confirmation, created_at, updated_at)
                 SELECT 'fdp_r', 'prop_r', ?1, 0, 'f_1', 'high', 'scope_disposition',
                        'mono#3780 landed it at src/lib.rs:42', 0, '9999999999', '9999999999'",
                [&revision_id],
            )
            .unwrap();

        let report = db
            .finding_disposition_report(&FindingDispositionFilter::default())
            .unwrap();
        assert_eq!(report.rows.len(), 2, "the resolution stays in the history");
        assert_eq!(report.stats.rejected_total, 1, "only the real rejection is counted");
        assert!(
            report
                .stats
                .by_disposition
                .iter()
                .all(|group| group.key != "scope_disposition"),
            "{:?}",
            report.stats.by_disposition
        );

        let context = db.rejected_findings_for_review(&[revision_id]).unwrap();
        let resolved = context.iter().find(|c| c.finding_id == "f_1").expect("f_1 listed");
        assert!(resolved.scope_disposition);
        assert!(
            !context
                .iter()
                .find(|c| c.finding_id == "f_2")
                .unwrap()
                .scope_disposition
        );
    }

    #[test]
    fn next_round_carries_the_requested_rationale_beside_recorded_evidence() {
        use super::super::finding_dispositions::tests::fixture_for_review;
        use boss_pr_review::{
            RegressionCheck, ReviewFinding, ReviewFindingCategory, ReviewFindingConfidence, ReviewFindingResolution,
            ReviewFindingSeverity, ReviewResult,
        };

        let review = ReviewResult {
            pr_url: "https://github.com/org/repo/pull/42".into(),
            head_sha: "cafebabe".into(),
            summary: "One deferral.".into(),
            revision_warranted: true,
            findings: vec![
                ReviewFinding::builder()
                    .id("C1")
                    .sources(vec!["claude_reviewer".into()])
                    .severity(ReviewFindingSeverity::High)
                    .category(ReviewFindingCategory::DeferredScope)
                    .file("src/lib.rs")
                    .title("Case left without a hunk")
                    .detail("Record that the work was handled by an earlier PR.")
                    .confidence(ReviewFindingConfidence::High)
                    .required_resolution(ReviewFindingResolution::ScopeDisposition)
                    .resolution_rationale("The hunk already landed in mono#3780")
                    .build(),
            ],
            regression_check: RegressionCheck {
                performed: true,
                suspected_deletions: vec![],
            },
        };
        let (db, revision_id, execution_id, _) = fixture_for_review("rationale-carry", &review);
        let payload = serde_json::to_string(&FindingDispositionProposalPayload {
            finding_id: "C1".into(),
            disposition: FindingDisposition::ScopeDisposition,
            evidence: "`git log` shows mono#3780 landed the hunk at src/lib.rs:42".into(),
        })
        .unwrap();
        db.submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id: &execution_id,
            work_item_id: &revision_id,
            kind: ProposalKind::FindingDisposition,
            payload_json: &payload,
            idempotency_key: "key-carry",
        })
        .unwrap()
        .expect("matching evidence is accepted");

        let context = db.rejected_findings_for_review(&[revision_id]).unwrap();
        assert_eq!(context.len(), 1);
        assert!(context[0].scope_disposition);
        assert_eq!(
            context[0].resolution_rationale.as_deref(),
            Some("The hunk already landed in mono#3780")
        );
        assert!(context[0].evidence.contains("mono#3780"));
    }
}
