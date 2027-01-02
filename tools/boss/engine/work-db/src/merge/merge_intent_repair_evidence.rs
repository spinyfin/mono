//! Durable evidence that an automatic repair pushed the commit a merge
//! request is asked to continue with.
//!
//! A repair attempt row keeps one `head_sha_after`, written once. A repair
//! revision that runs again after its attempt has ended records each later
//! push only on that run's own execution: the merge poller retired the
//! attempt at an earlier push, or a failed run was retried on the same
//! revision. The attempt-level check never looked there, so mono#5153 lost a
//! merge request to "changed beyond what the automatic fixes account for"
//! although every commit since approval was pushed by a repair run.
//!
//! This module reads the run's own record instead. A run accounts for a commit
//! only when it completed and its record shows the PR moving from a different
//! starting commit to that one, and that start connects to approval through
//! durable repair receipts, completed `pr_review:` findings revisions, or other
//! verified runs. Archiving a repair revision afterwards does not hide what it
//! pushed: the run row remains. Findings-revision links still require the
//! revision task itself.
//! Timing, branch names and the mere existence of a repair prove nothing: a
//! run that cannot show its own push leaves the review gate in place and
//! [`MergeIntentRepairEvidenceGap`] names the record that is missing.
//!
//! Accounting for a commit is not approval. The caller still compares the
//! repaired patch with the approved one before it merges anything.

use crate::*;
use boss_protocol::MergeIntent;

const ATTEMPT_TABLES: [&str; 2] = ["conflict_resolutions", "ci_remediations"];

/// Repair attempts that belong to this merge request: started for its PR
/// since the merge was requested. Binds `?1` work item, `?2` PR URL and `?3`
/// the request time.
const ATTEMPT_IN_REQUEST: &str = "a.work_item_id = ?1 AND a.pr_url = ?2
     AND CAST(a.created_at AS INTEGER) >= CAST(?3 AS INTEGER)";

/// Findings-revision tasks that belong to this merge request: child
/// `pr_review:` revisions created since the merge was requested, excluding
/// scope follow-ups and post-merge reviews. Binds `?1` parent work item and
/// `?2` the request time.
pub(crate) fn findings_revision_in_request() -> String {
    format!(
        "t.parent_task_id = ?1
           AND t.kind = 'revision'
           AND t.deleted_at IS NULL
           AND t.archived_at IS NULL
           AND t.created_via LIKE '{pr_review}%'
           AND t.created_via NOT LIKE 'pr_review:scope%'
           AND t.created_via NOT LIKE '{post_merge}%'
           AND CAST(t.created_at AS INTEGER) >= CAST(?2 AS INTEGER)",
        pr_review = boss_protocol::CREATED_VIA_PR_REVIEW_PREFIX,
        post_merge = boss_protocol::CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX,
    )
}

/// An attempt that was only predicted or deferred never started a repair, so
/// it is not part of the chain a missing link is reported against.
const STARTED: &str = "a.status NOT IN ('deferred', 'predicted')";

#[work_db_boundary::instrument]
impl WorkDb {
    /// Which record is missing when repairs ran for this request and none of
    /// them accounts for `head`. `None` when a repair does account for it,
    /// or when no repair was started (there is no chain to have a gap in).
    pub fn merge_intent_repair_evidence_gap(
        &self,
        intent: &MergeIntent,
        head: &str,
    ) -> Result<Option<MergeIntentRepairEvidenceGap>> {
        let conn = self.connect()?;
        // Match automatic continuation: a receipt cannot conceal a run with
        // a recorded but untrusted start. Only receipts without a run baseline
        // retain the legacy accounting path.
        if run_pushed_head(&conn, intent, head)? || legacy_receipt_without_run_baseline(&conn, intent, head)? {
            return Ok(None);
        }
        gap(&conn, intent, head)
    }
}

/// The record missing between a merge request's approved commit and the PR's
/// current one. Ordered from the closest miss to the furthest: when several
/// repair runs recorded the commit, the closest miss is the one reported.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum MergeIntentRepairEvidenceGap {
    /// A completed repair run finished at the commit, but a push the engine
    /// could not attribute to this run arrived while it was working. This
    /// includes legacy rows whose starting commit was overwritten.
    RunStartReplaced,
    /// A completed repair run finished at the commit and recorded no commit
    /// it started from.
    RunStartMissing,
    /// The run started at a commit outside the approved repair chain.
    RunStartUnaccounted { start: String },
    /// A completed repair run finished at the commit, which its record says
    /// the PR was already at when the run started.
    RunDidNotMoveHead,
    /// The only record of a fix pushing the commit is older than the PR's
    /// last removal from the merge queue (or than the merge request).
    RecordOutdated,
    /// A repair run recorded the commit and did not complete.
    RunNotCompleted,
    /// Only a repair attempt that failed recorded the commit.
    AttemptFailed,
    /// No repair recorded the commit at all.
    Unrecorded {
        /// The newest commit any repair for this request did record.
        last_recorded: Option<String>,
        /// Repair runs that ended without recording a commit.
        runs_without_commit: u32,
    },
}

impl MergeIntentRepairEvidenceGap {
    /// A stable name for logs.
    pub fn code(&self) -> &'static str {
        match self {
            Self::RunStartReplaced => "run_start_replaced",
            Self::RunStartMissing => "run_start_missing",
            Self::RunStartUnaccounted { .. } => "run_start_unaccounted",
            Self::RunDidNotMoveHead => "run_did_not_move_head",
            Self::RecordOutdated => "record_outdated",
            Self::RunNotCompleted => "run_not_completed",
            Self::AttemptFailed => "attempt_failed",
            Self::Unrecorded { .. } => "unrecorded",
        }
    }

    /// The sentence stored with the ended request, after the one that says
    /// the PR changed beyond what the automatic fixes account for.
    pub fn sentence(&self, head: &str) -> String {
        let head = short(head);
        match self {
            Self::RunStartReplaced => format!(
                "Missing link: a repair run finished at {head}, but a push from outside that run arrived while it was working, so its record no longer covers every commit up to {head}."
            ),
            Self::RunStartUnaccounted { start } => format!(
                "Missing link: a repair run finished at {head}, but its starting commit {} is not connected to the approved commit by recorded automatic fixes.",
                short(start)
            ),
            Self::RunStartMissing => format!(
                "Missing link: a repair run finished at {head} but recorded no starting commit, so nothing shows that the run pushed it."
            ),
            Self::RunDidNotMoveHead => format!(
                "Missing link: a repair run finished at {head}, but the PR was already at that commit when the run started, so nothing shows what pushed it."
            ),
            Self::RecordOutdated => format!(
                "Missing link: the only record of a fix pushing {head} is older than the PR's last removal from the merge queue, so it cannot cover a push made since."
            ),
            Self::RunNotCompleted => format!(
                "Missing link: a repair run recorded {head} but did not finish successfully, so that push was never confirmed."
            ),
            Self::AttemptFailed => format!(
                "Missing link: the only fix that recorded {head} was marked failed, and no completed repair run shows pushing it."
            ),
            Self::Unrecorded {
                last_recorded,
                runs_without_commit,
            } => {
                let mut sentence = format!("Missing link: no automatic fix recorded pushing {head}.");
                if let Some(last) = last_recorded {
                    sentence.push_str(&format!(" The last commit a fix recorded is {}.", short(last)));
                }
                match runs_without_commit {
                    0 => {}
                    1 => sentence.push_str(" 1 repair run ended without recording a commit."),
                    runs => sentence.push_str(&format!(" {runs} repair runs ended without recording a commit.")),
                }
                sentence
            }
        }
    }
}

fn short(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

/// Whether a run of a repair revision for this request shows pushing `head`
/// itself.
pub(crate) fn run_pushed_head(conn: &Connection, intent: &MergeIntent, head: &str) -> Result<bool> {
    for run in runs_naming(conn, intent, head)? {
        if run.missing().is_none()
            && connected(
                conn,
                intent,
                run.start.as_deref().unwrap(),
                &mut std::collections::HashSet::new(),
            )?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Old repair receipts predate pinned run baselines. Keep their existing
/// scope-review path; a run with a baseline must instead prove its whole chain.
pub(crate) fn legacy_receipt_without_run_baseline(conn: &Connection, intent: &MergeIntent, head: &str) -> Result<bool> {
    Ok(
        crate::merge_intent_continuation::attempt_recorded_head(conn, intent, head)?
            && !runs_naming(conn, intent, head)?.iter().any(|run| run.start.is_some()),
    )
}

/// Walk durable links backwards; cycles cannot manufacture an approved root.
fn connected(
    conn: &Connection,
    intent: &MergeIntent,
    head: &str,
    visiting: &mut std::collections::HashSet<String>,
) -> Result<bool> {
    Ok(matches!(
        chain_break(conn, intent, head, visiting)?,
        ChainBreak::Connected
    ))
}

#[derive(Debug)]
enum ChainBreak {
    Connected,
    Broken { run: Option<RunRecord>, depth: usize },
}

fn deeper(best: &mut Option<ChainBreak>, candidate: ChainBreak) {
    let candidate_depth = match &candidate {
        ChainBreak::Broken { depth, .. } => *depth,
        ChainBreak::Connected => return,
    };
    let replace = match best {
        None => true,
        Some(ChainBreak::Connected) => false,
        Some(ChainBreak::Broken { depth, .. }) => candidate_depth > *depth,
    };
    if replace {
        *best = Some(candidate);
    }
}

fn chain_break(
    conn: &Connection,
    intent: &MergeIntent,
    head: &str,
    visiting: &mut std::collections::HashSet<String>,
) -> Result<ChainBreak> {
    if intent.approved_head_sha.as_deref() == Some(head)
        || crate::merge_intent_continuation::attempt_recorded_head(conn, intent, head)?
        || (crate::merge_intent_continuation::review_fix_settlement_enabled_in(conn)?
            && crate::merge_intent_continuation::merge_intent_review_fix_head_accounted_in(conn, intent, head)?)
    {
        return Ok(ChainBreak::Connected);
    }
    if !visiting.insert(head.to_owned()) {
        return Ok(ChainBreak::Broken { run: None, depth: 0 });
    }
    let mut best: Option<ChainBreak> = None;
    for run in runs_naming(conn, intent, head)? {
        if run.missing().is_some() {
            deeper(
                &mut best,
                ChainBreak::Broken {
                    run: Some(run),
                    depth: 1,
                },
            );
            continue;
        }
        match chain_break(conn, intent, run.start.as_deref().unwrap(), visiting)? {
            ChainBreak::Connected => {
                visiting.remove(head);
                return Ok(ChainBreak::Connected);
            }
            ChainBreak::Broken { run: deep, depth } => {
                let run = deep.or(Some(run));
                deeper(&mut best, ChainBreak::Broken { run, depth: depth + 1 });
            }
        }
    }
    visiting.remove(head);
    Ok(best.unwrap_or(ChainBreak::Broken { run: None, depth: 0 }))
}

/// What one run of a repair revision recorded about the commit it left the
/// PR at.
#[derive(Debug, bon::Builder)]
#[builder(on(String, into))]
struct RunRecord {
    execution_id: String,
    record_id: String,
    record_table: String,
    completed: bool,
    /// Finished since the merge was requested and since the PR last left the
    /// merge queue.
    current: bool,
    start: Option<String>,
    start_replaced: bool,
    finish: String,
}

impl RunRecord {
    /// Why this run does not show pushing the commit it finished at, or
    /// `None` when it does. The single rule both the accounting check and the
    /// reported gap are read from.
    fn missing(&self) -> Option<MergeIntentRepairEvidenceGap> {
        use MergeIntentRepairEvidenceGap as Gap;
        if !self.completed {
            return Some(Gap::RunNotCompleted);
        }
        if !self.current {
            return Some(Gap::RecordOutdated);
        }
        if self.start_replaced {
            return Some(Gap::RunStartReplaced);
        }
        match self.start.as_deref() {
            None => Some(Gap::RunStartMissing),
            Some(start) if start == self.finish => Some(Gap::RunDidNotMoveHead),
            Some(_) => None,
        }
    }
}

/// Every run of a repair revision for this request that recorded `head` as
/// the commit it left the PR at. A pending or running attempt is left out:
/// the request waits for it instead.
fn runs_naming(conn: &Connection, intent: &MergeIntent, head: &str) -> Result<Vec<RunRecord>> {
    let mut runs = Vec::new();
    for table in ATTEMPT_TABLES {
        let mut stmt = conn.prepare(&format!(
            "SELECT e.status = 'completed',
                    e.finished_at IS NOT NULL
                      AND CAST(e.finished_at AS INTEGER) >= CAST(?3 AS INTEGER)
                      AND NOT EXISTS (SELECT 1 FROM merge_intents mi WHERE mi.id = ?5
                          AND mi.last_dequeue_at IS NOT NULL
                          AND CAST(e.finished_at AS INTEGER) < mi.last_dequeue_at),
                    NULLIF(TRIM(e.pr_head_before), ''),
                    e.pr_head_baseline_absorbed != 0,
                    TRIM(e.pr_head_after), e.id, a.id
             FROM {table} a JOIN work_executions e ON e.work_item_id = a.revision_task_id
             WHERE {ATTEMPT_IN_REQUEST}
               AND a.status NOT IN ('pending', 'running', 'deferred', 'predicted')
               AND e.kind = 'revision_implementation'
               AND NULLIF(TRIM(e.pr_head_after), '') = ?4"
        ))?;
        let rows = stmt.query_map(
            params![
                intent.work_item_id,
                intent.pr_url,
                intent.requested_at,
                head.trim(),
                intent.id
            ],
            |row| {
                Ok(RunRecord {
                    completed: row.get(0)?,
                    current: row.get(1)?,
                    start: row.get(2)?,
                    start_replaced: row.get(3)?,
                    finish: row.get(4)?,
                    execution_id: row.get(5)?,
                    record_id: row.get(6)?,
                    record_table: table.into(),
                })
            },
        )?;
        for row in rows {
            runs.push(row?);
        }
    }
    let mut findings = conn.prepare(&format!(
        "SELECT e.status = 'completed',
                e.finished_at IS NOT NULL
                  AND CAST(e.finished_at AS INTEGER) >= CAST(?2 AS INTEGER)
                  AND NOT EXISTS (SELECT 1 FROM merge_intents mi WHERE mi.id = ?4
                      AND mi.last_dequeue_at IS NOT NULL
                      AND CAST(e.finished_at AS INTEGER) < mi.last_dequeue_at),
                NULLIF(TRIM(e.pr_head_before), ''),
                e.pr_head_baseline_absorbed != 0,
                TRIM(e.pr_head_after), e.id, t.id
         FROM tasks t JOIN work_executions e ON e.work_item_id = t.id
         WHERE {findings}
           AND e.kind = 'revision_implementation'
           AND e.status = 'completed'
           AND NULLIF(TRIM(e.pr_head_after), '') = ?3",
        findings = findings_revision_in_request(),
    ))?;
    let rows = findings.query_map(
        params![intent.work_item_id, intent.requested_at, head.trim(), intent.id],
        |row| {
            Ok(RunRecord {
                completed: row.get(0)?,
                current: row.get(1)?,
                start: row.get(2)?,
                start_replaced: row.get(3)?,
                finish: row.get(4)?,
                execution_id: row.get(5)?,
                record_id: row.get(6)?,
                record_table: "tasks".into(),
            })
        },
    )?;
    for row in rows {
        runs.push(row?);
    }
    Ok(runs)
}

fn gap(conn: &Connection, intent: &MergeIntent, head: &str) -> Result<Option<MergeIntentRepairEvidenceGap>> {
    let mut missing = Vec::new();
    for run in runs_naming(conn, intent, head)? {
        let reason = if let Some(reason) = run.missing() {
            Some(reason)
        } else if let Some(start) = run.start.as_ref()
            && !connected(conn, intent, start, &mut std::collections::HashSet::new())?
        {
            Some(MergeIntentRepairEvidenceGap::RunStartUnaccounted { start: start.clone() })
        } else {
            None
        };
        if let Some(reason) = reason {
            missing.push((reason, run));
        }
    }
    if let Some((closest, run)) = missing.into_iter().min_by(|(a, _), (b, _)| a.cmp(b)) {
        let mut broken = run;
        if matches!(&closest, MergeIntentRepairEvidenceGap::RunStartUnaccounted { .. })
            && let Some(start) = broken.start.clone()
            && let ChainBreak::Broken { run: Some(deeper), .. } =
                chain_break(conn, intent, &start, &mut std::collections::HashSet::new())?
        {
            broken = deeper;
        }
        tracing::warn!(
            merge_intent_id = %intent.id,
            execution_id = %broken.execution_id,
            record_table = %broken.record_table,
            record_id = %broken.record_id,
            start_head = ?broken.start,
            finish_head = %broken.finish,
            missing = closest.code(),
            "merge intent: repair record breaks the approved commit chain",
        );
        return Ok(Some(closest));
    }
    let scope = params![intent.work_item_id, intent.pr_url, intent.requested_at];
    let mut attempts = 0_u32;
    let mut naming_head = Vec::new();
    let mut recorded: Option<(i64, String)> = None;
    // One revision can serve more than one attempt; count each of its runs once.
    let mut runs_without_commit = std::collections::HashSet::new();
    let mut candidate_attempts = Vec::new();
    let mut candidate_executions = Vec::new();
    for table in ATTEMPT_TABLES {
        let mut stmt = conn.prepare(&format!(
            "SELECT a.id, a.status, NULLIF(TRIM(a.head_sha_after), ''), COALESCE(CAST(a.finished_at AS INTEGER), 0)
             FROM {table} a WHERE {ATTEMPT_IN_REQUEST} AND {STARTED}"
        ))?;
        let rows = stmt.query_map(scope, |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })?;
        for row in rows {
            let (attempt_id, status, after, finished) = row?;
            attempts += 1;
            candidate_attempts.push((table, attempt_id, status.clone(), after.clone()));
            if after.as_deref() == Some(head.trim()) {
                naming_head.push(status);
            } else if let Some(after) = after {
                newest(&mut recorded, finished, after);
            }
        }
        let mut stmt = conn.prepare(&format!(
            "SELECT e.id, NULLIF(TRIM(e.pr_head_after), ''), COALESCE(CAST(e.finished_at AS INTEGER), 0)
             FROM {table} a JOIN work_executions e ON e.work_item_id = a.revision_task_id
             WHERE {ATTEMPT_IN_REQUEST} AND {STARTED}
               AND e.kind = 'revision_implementation' AND e.finished_at IS NOT NULL"
        ))?;
        let rows = stmt.query_map(scope, |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;
        for row in rows {
            match row? {
                (run, Some(after), finished) => {
                    candidate_executions.push(run);
                    newest(&mut recorded, finished, after);
                }
                (run, None, _) => {
                    candidate_executions.push(run.clone());
                    runs_without_commit.insert(run);
                }
            }
        }
    }
    if attempts == 0 {
        return Ok(None);
    }
    let outcome = match naming_head.as_slice() {
        [] => MergeIntentRepairEvidenceGap::Unrecorded {
            last_recorded: recorded.map(|(_, sha)| sha),
            runs_without_commit: u32::try_from(runs_without_commit.len()).unwrap_or(u32::MAX),
        },
        statuses if statuses.iter().all(|status| status == "failed") => MergeIntentRepairEvidenceGap::AttemptFailed,
        // An attempt that did not fail names the commit and still does not
        // account for it only when its receipt is older than the PR's last
        // departure from the merge queue.
        _ => MergeIntentRepairEvidenceGap::RecordOutdated,
    };
    tracing::warn!(
        merge_intent_id = %intent.id,
        head,
        missing = outcome.code(),
        attempt_records = ?candidate_attempts
            .iter()
            .map(|(table, id, status, after)| format!(
                "{table}:{id} status={status} head={}",
                after.as_deref().unwrap_or("-"),
            ))
            .collect::<Vec<_>>(),
        attempt_id = ?candidate_attempts
            .iter()
            .map(|(_, id, _, _)| id)
            .collect::<Vec<_>>(),
        execution_id = ?candidate_executions,
        "merge intent: no repair run or attempt record accounts for the PR head",
    );
    Ok(Some(outcome))
}

fn newest(recorded: &mut Option<(i64, String)>, finished: i64, sha: String) {
    if recorded.as_ref().is_none_or(|(at, _)| finished >= *at) {
        *recorded = Some((finished, sha));
    }
}

#[cfg(test)]
#[path = "merge_intent_repair_evidence_tests.rs"]
mod tests;
