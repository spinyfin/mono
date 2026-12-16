//! What reached main despite review, per merged family: high-severity findings
//! of its post-merge review, and later work on main that fixed or reverted the
//! files it changed.
//!
//! The follow-up signals are proxies read from the ledger. They look at other
//! families that merged within [`FOLLOWUP_WINDOW_SECS`] of this one and touched
//! at least one of the same files in the same repository, and report two things
//! apart: a revert (the later root task name starts with "revert"), and a CI
//! repair (the later family launched a CI fix after this family merged). The CI
//! repair signal cannot tell breakage on main from the later PR's own pre-merge
//! repairs, so it is the noisier of the two.
//!
//! A revert or repair made outside Boss is not in the ledger. Changed files and
//! the repository are those recorded on review batches, so a family without
//! both is unmeasured.

use std::collections::{BTreeSet, HashMap};

use boss_github::pr_url::repo_from_pr_url;
use boss_pr_review::{ReviewFindingSeverity, SupervisorVerdict};

use super::*;

const FOLLOWUP_WINDOW_SECS: i64 = 7 * 24 * 60 * 60;

/// Fill the escape signals of the merged, included `records`. Replaces the
/// temporary family-root table, so call it after the other readers of it.
pub(super) fn attach(conn: &Connection, records: &mut [FamilyOutcomeRecord], now_epoch_s: i64) -> Result<()> {
    let merged: Vec<(&str, i64)> = records
        .iter()
        .filter(|family| family.merged && family.exclusion.is_none())
        .filter_map(|family| Some((family.family_root.as_str(), family.merged_at_epoch_s?)))
        .collect();
    if merged.is_empty() {
        return Ok(());
    }
    let roots: Vec<&str> = merged.iter().map(|(root, _)| *root).collect();
    let mut high_findings = post_merge_high_findings(conn, &roots)?;
    let mut followups = followups(conn, &merged, now_epoch_s)?;
    for family in records {
        family.post_merge_high_findings = high_findings.remove(&family.family_root);
        family.followup = followups.remove(&family.family_root);
    }
    Ok(())
}

/// High and critical findings of each family's readable post-merge verdicts.
/// A family with none readable is absent, not zero.
fn post_merge_high_findings(conn: &Connection, roots: &[&str]) -> Result<HashMap<String, u64>> {
    let accepted = review_verdicts::INFORMATIVE_GATE_OUTCOMES
        .iter()
        .map(|outcome| format!("'{outcome}'"))
        .collect::<Vec<_>>()
        .join(",");
    let mut statement = conn.prepare(&format!(
        "SELECT b.cycle_root_id, p.payload_json
         FROM pr_review_batches b
         JOIN pr_review_verdicts v ON v.batch_id = b.id
         JOIN worker_proposals p ON p.id = v.proposal_id
         WHERE b.phase = 'post_merge'
           AND v.gate_outcome IN ({accepted})
           AND b.cycle_root_id IN (SELECT value FROM json_each(?1))"
    ))?;
    let mut rows = statement.query([query_ensure::id_array(roots)])?;
    let mut counts = HashMap::new();
    while let Some(row) = rows.next()? {
        let payload: String = row.get(1)?;
        let Some(verdict) = serde_json::from_str::<boss_protocol::ReviewVerdictProposalPayload>(&payload)
            .ok()
            .and_then(|payload| serde_json::from_value::<SupervisorVerdict>(payload.verdict).ok())
        else {
            continue;
        };
        let high = verdict
            .findings
            .iter()
            .filter(|finding| {
                matches!(
                    finding.severity,
                    ReviewFindingSeverity::Critical | ReviewFindingSeverity::High
                )
            })
            .count() as u64;
        *counts.entry(row.get(0)?).or_insert(0) += high;
    }
    Ok(counts)
}

/// A merged family that could be a later fix of another.
struct Candidate {
    root: String,
    merged_at: i64,
    revert: bool,
}

/// What followed each family whose window has closed and whose files are known.
/// Each read narrows the next, so the family-tree walk for
/// CI-fix launches covers only later merges that touched the same files.
fn followups(conn: &Connection, merged: &[(&str, i64)], now_epoch_s: i64) -> Result<HashMap<String, FollowupSignals>> {
    let mut closed: Vec<(&str, i64)> = merged
        .iter()
        .copied()
        .filter(|(_, merged_at)| merged_at.saturating_add(FOLLOWUP_WINDOW_SECS) <= now_epoch_s)
        .collect();
    let mut files = changed_files(conn, &closed.iter().map(|(root, _)| *root).collect::<Vec<_>>())?;
    closed.retain(|(root, _)| files.contains_key(*root));
    let (Some(earliest), Some(latest)) = (
        closed.iter().map(|(_, at)| *at).min(),
        closed.iter().map(|(_, at)| *at).max(),
    ) else {
        return Ok(HashMap::new());
    };
    let candidates = candidates(conn, earliest, latest.saturating_add(FOLLOWUP_WINDOW_SECS))?;
    let unread: Vec<&str> = candidates
        .iter()
        .map(|candidate| candidate.root.as_str())
        .filter(|root| !files.contains_key(*root))
        .collect();
    let later_files = changed_files(conn, &unread)?;
    files.extend(later_files);

    let overlapping: Vec<(&str, i64, Vec<&Candidate>)> = closed
        .iter()
        .filter_map(|&(root, merged_at)| {
            let own = files.get(root)?;
            let first = candidates.partition_point(|candidate| candidate.merged_at <= merged_at);
            let later = candidates[first..]
                .iter()
                .take_while(|candidate| candidate.merged_at <= merged_at.saturating_add(FOLLOWUP_WINDOW_SECS))
                .filter(|candidate| {
                    candidate.root != root
                        && files
                            .get(&candidate.root)
                            .is_some_and(|theirs| !own.is_disjoint(theirs))
                })
                .collect();
            Some((root, merged_at, later))
        })
        .collect();
    let repair_roots: BTreeSet<&str> = overlapping
        .iter()
        .flat_map(|(_, _, later)| later)
        .filter(|candidate| !candidate.revert)
        .map(|candidate| candidate.root.as_str())
        .collect();
    let last_ci_fix = last_ci_fix_launches(conn, &repair_roots.into_iter().collect::<Vec<_>>())?;

    Ok(overlapping
        .into_iter()
        .map(|(root, merged_at, later)| {
            let signals = FollowupSignals {
                revert: later.iter().any(|candidate| candidate.revert),
                ci_repair: later.iter().any(|candidate| {
                    !candidate.revert && last_ci_fix.get(&candidate.root).is_some_and(|at| *at > merged_at)
                }),
            };
            (root.to_owned(), signals)
        })
        .collect())
}

/// Every family that merged in `(after, until]`, oldest merge first.
fn candidates(conn: &Connection, after: i64, until: i64) -> Result<Vec<Candidate>> {
    let candidates = conn
        .prepare(
            "SELECT o.work_item_id, CAST(o.merged_at AS INTEGER), LOWER(root.name) LIKE 'revert%'
             FROM pr_family_outcomes o JOIN tasks root ON root.id = o.work_item_id
             WHERE CAST(o.merged_at AS INTEGER) > ?1 AND CAST(o.merged_at AS INTEGER) <= ?2
             ORDER BY CAST(o.merged_at AS INTEGER)",
        )?
        .query_map(params![after, until], |row| {
            Ok(Candidate {
                root: row.get(0)?,
                merged_at: row.get(1)?,
                revert: row.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(candidates)
}

/// When each family last launched a CI-fix revision or `ci_remediation` run.
fn last_ci_fix_launches(conn: &Connection, roots: &[&str]) -> Result<HashMap<String, i64>> {
    if roots.is_empty() {
        return Ok(HashMap::new());
    }
    populate_temp_family_roots(conn, roots)?;
    let launches = conn
        .prepare(&format!(
            "SELECT roots.cycle_root_id, MAX(CAST(COALESCE(e.started_at, e.created_at) AS INTEGER))
             FROM {TEMP_ALL_ROOTS} roots
             JOIN tasks t ON t.id = roots.task_id
             JOIN work_executions e ON e.work_item_id = roots.task_id
             WHERE {LAUNCHED}
               AND ((t.kind = 'revision' AND t.created_via LIKE ?1) OR e.kind = 'ci_remediation')
             GROUP BY roots.cycle_root_id"
        ))?
        .query_map([format!("{CREATED_VIA_CI_FIX_PREFIX}%")], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(launches)
}

/// A path within a repository (`owner/repo`, lowercased), so equal paths in two
/// repositories never overlap.
type RepoPath = (String, String);

/// Every path recorded on any review batch of each family. A batch whose PR URL
/// does not name a repository contributes nothing.
fn changed_files(conn: &Connection, roots: &[&str]) -> Result<HashMap<String, BTreeSet<RepoPath>>> {
    let mut statement = conn.prepare(
        "SELECT cycle_root_id, classification_json, pr_url FROM pr_review_batches
         WHERE cycle_root_id IN (SELECT value FROM json_each(?1))",
    )?;
    let mut rows = statement.query([query_ensure::id_array(roots)])?;
    let mut files: HashMap<String, BTreeSet<RepoPath>> = HashMap::new();
    while let Some(row) = rows.next()? {
        let Ok(classification) = serde_json::from_str::<boss_protocol::ReviewClassification>(&row.get::<_, String>(1)?)
        else {
            continue;
        };
        let pr_url: String = row.get(2)?;
        let Some(repo) = repo_from_pr_url(&pr_url).map(str::to_ascii_lowercase) else {
            continue;
        };
        if !classification.changed_files.is_empty() {
            files.entry(row.get(0)?).or_default().extend(
                classification
                    .changed_files
                    .into_iter()
                    .map(|path| (repo.clone(), path)),
            );
        }
    }
    Ok(files)
}

#[cfg(test)]
#[path = "escape_signals_tests.rs"]
mod tests;
