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
//! This module separates two questions: who pushed a commit and whether the
//! run finished cleanly. A run accounts for a commit when either:
//! - it completed and its execution record shows the PR moving from a
//!   different, unabsorbed starting commit to that one, or
//! - (with `merge_intent_failed_repair_push_evidence` enabled) a durable
//!   `execution_verified_pushes` record confirmed by the engine at push time
//!   shows that run moving the PR from a different, unabsorbed preceding
//!   commit to that one, even if the run was later marked failed.
//!
//! In either case, that preceding commit must connect to approval through
//! durable repair receipts, accounted `pr_review:` findings revisions, or other
//! verified runs. Archiving a repair revision afterwards does not hide what it
//! pushed: the run and verified-push rows remain. Findings-revision links still
//! require the revision task itself.
//!
//! Timing, branch names, worker claims, and the mere existence of a repair
//! prove nothing: a run that cannot show its own verified push leaves the
//! review gate in place and [`MergeIntentRepairEvidenceGap`] names the record
//! that is missing alongside the broken chain's run id and status.
//!
//! Accounting for a commit is not approval. Required checks, AI review on the
//! exact head, and the patch comparison still run before anything merges.

use crate::*;
use boss_protocol::MergeIntent;

const ATTEMPT_TABLES: [&str; 2] = ["conflict_resolutions", "ci_remediations"];
const TERMINAL_EXECUTION_SQL: &str =
    "e.status NOT IN ('queued', 'ready', 'waiting_dependency', 'claimed', 'running', 'waiting_human')";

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
        Ok(self
            .merge_intent_broken_repair_chain(intent, head)?
            .map(|broken| broken.gap))
    }

    /// Detailed diagnostic record when repairs ran for `intent` and none of
    /// them accounts for `head`, identifying the run id, its status, and the
    /// missing record where the chain broke.
    pub fn merge_intent_broken_repair_chain(
        &self,
        intent: &MergeIntent,
        head: &str,
    ) -> Result<Option<MergeIntentBrokenRepairChain>> {
        let conn = self.connect()?;
        if crate::merge_intent_continuation::merge_intent_repaired_head_in(&conn, intent, head)? {
            return Ok(None);
        }
        broken_chain(&conn, intent, head)
    }
}

/// Diagnostic details for a broken automatic-repair chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeIntentBrokenRepairChain {
    /// Closest missing record at the current PR head (used for the card
    /// explanation sentence).
    pub gap: MergeIntentRepairEvidenceGap,
    /// Execution id of the run where the chain broke, when a run row is
    /// implicated (directly at `head`, at an upstream `start` commit, or the
    /// latest unrecorded repair run).
    pub run_id: Option<String>,
    /// Stored status of `run_id` (for example `"failed"`, `"orphaned"`,
    /// `"completed"`).
    pub run_status: Option<String>,
    /// Missing record on `run_id` itself (differs from `gap` when `gap` is
    /// [`MergeIntentRepairEvidenceGap::RunStartUnaccounted`] and an upstream
    /// run recorded that starting commit with an incomplete link).
    pub broken_link_gap: MergeIntentRepairEvidenceGap,
    /// Commit where `broken_link_gap` occurred.
    pub broken_at_head: String,
}

/// The record missing between a merge request's approved commit and the PR's
/// current one. Ordered from the closest miss to the furthest: when several
/// repair runs recorded the commit, the closest miss is the one reported.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum MergeIntentRepairEvidenceGap {
    /// A repair run finished at the commit, but a push the engine attributed
    /// to another worker arrived during the run and replaced the commit it
    /// started from.
    RunStartReplaced,
    /// A repair run finished at the commit and recorded no commit it started
    /// from.
    RunStartMissing,
    /// The run started at a commit outside the approved repair chain.
    RunStartUnaccounted { start: String },
    /// A repair run finished at the commit, which its record says the PR was
    /// already at when the run started.
    RunDidNotMoveHead,
    /// The only record of a fix pushing the commit is older than the PR's
    /// last removal from the merge queue (or than the merge request).
    RecordOutdated,
    /// A repair run recorded the commit without completing or proving its push.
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
pub(crate) fn connected(
    conn: &Connection,
    intent: &MergeIntent,
    head: &str,
    visiting: &mut std::collections::HashSet<String>,
) -> Result<bool> {
    if !visiting.insert(head.to_owned()) {
        return Ok(false);
    }
    if intent.approved_head_sha.as_deref() == Some(head)
        || crate::merge_intent_continuation::attempt_recorded_head(conn, intent, head)?
        || (crate::merge_intent_continuation::review_fix_settlement_enabled_in(conn)?
            && crate::merge_intent_continuation::review_fix_head_connected_in(conn, intent, head, visiting)?)
    {
        visiting.remove(head);
        return Ok(true);
    }
    for run in runs_naming(conn, intent, head)? {
        if run.missing().is_none() && connected(conn, intent, run.start.as_deref().unwrap(), visiting)? {
            visiting.remove(head);
            return Ok(true);
        }
    }
    visiting.remove(head);
    Ok(false)
}

/// What one run of a repair revision recorded about a commit it moved (or left)
/// the PR at.
#[derive(bon::Builder)]
#[builder(on(String, into))]
struct RunRecord {
    run_id: String,
    run_status: String,
    /// True when the run completed cleanly OR when durable engine-verified
    /// push evidence proved this run pushed `finish` (with the kill switch on).
    push_proven: bool,
    /// Recorded since the merge was requested and since the PR last left the
    /// merge queue.
    current: bool,
    start: Option<String>,
    start_replaced: bool,
    finish: String,
}

impl RunRecord {
    /// Why this run does not show pushing `finish`, or `None` when it does.
    /// The single rule both the accounting check and the reported gap are read
    /// from.
    fn missing(&self) -> Option<MergeIntentRepairEvidenceGap> {
        use MergeIntentRepairEvidenceGap as Gap;
        if !self.push_proven {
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

fn map_run_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<RunRecord> {
    Ok(RunRecord::builder()
        .run_id(row.get::<_, String>(0)?)
        .run_status(row.get::<_, String>(1)?)
        .push_proven(row.get(2)?)
        .current(row.get(3)?)
        .maybe_start(row.get::<_, Option<String>>(4)?)
        .start_replaced(row.get(5)?)
        .finish(row.get::<_, String>(6)?)
        .build())
}

/// Every run (or engine-verified push record) of a repair revision for this
/// request that recorded `head` as the commit it placed the PR at. A pending
/// or running attempt is left out: the request waits for it instead.
fn runs_naming(conn: &Connection, intent: &MergeIntent, head: &str) -> Result<Vec<RunRecord>> {
    let head = head.trim();
    let failed_push_enabled = crate::flags::merge_intent_failed_repair_push_evidence_enabled(conn)?;
    let mut runs = Vec::new();
    for table in ATTEMPT_TABLES {
        let mut stmt = conn.prepare(&format!(
            "SELECT e.id,
                    e.status,
                    e.status = 'completed',
                    e.finished_at IS NOT NULL
                      AND CAST(e.finished_at AS INTEGER) >= CAST(?3 AS INTEGER)
                      AND NOT EXISTS (SELECT 1 FROM merge_intents mi WHERE mi.id = ?5
                          AND mi.last_dequeue_at IS NOT NULL
                          AND CAST(e.finished_at AS INTEGER) < mi.last_dequeue_at),
                    NULLIF(TRIM(e.pr_head_before), ''),
                    e.pr_head_baseline_absorbed != 0,
                    TRIM(e.pr_head_after)
             FROM {table} a JOIN work_executions e ON e.work_item_id = a.revision_task_id
             WHERE {ATTEMPT_IN_REQUEST}
               AND a.status NOT IN ('pending', 'running', 'deferred', 'predicted')
               AND e.kind = 'revision_implementation'
               AND NULLIF(TRIM(e.pr_head_after), '') = ?4"
        ))?;
        for row in stmt.query_map(
            params![intent.work_item_id, intent.pr_url, intent.requested_at, head, intent.id],
            map_run_record,
        )? {
            runs.push(row?);
        }

        if failed_push_enabled {
            let mut verified = conn.prepare(&format!(
                "SELECT e.id,
                        e.status,
                        1,
                        p.recorded_at >= CAST(?3 AS INTEGER)
                          AND NOT EXISTS (SELECT 1 FROM merge_intents mi WHERE mi.id = ?5
                              AND mi.last_dequeue_at IS NOT NULL
                              AND p.recorded_at < mi.last_dequeue_at),
                        NULLIF(TRIM(p.head_before), ''),
                        p.start_replaced != 0,
                        TRIM(p.head_after)
                 FROM {table} a
                 JOIN work_executions e ON e.work_item_id = a.revision_task_id
                 JOIN execution_verified_pushes p ON p.execution_id = e.id
                 WHERE {ATTEMPT_IN_REQUEST}
                   AND a.status NOT IN ('pending', 'running', 'deferred', 'predicted')
                   AND e.kind = 'revision_implementation'
                   AND {TERMINAL_EXECUTION_SQL}
                   AND p.pr_url = ?2
                   AND TRIM(p.head_after) = ?4"
            ))?;
            for row in verified.query_map(
                params![intent.work_item_id, intent.pr_url, intent.requested_at, head, intent.id],
                map_run_record,
            )? {
                runs.push(row?);
            }
        }
    }

    let findings_sql = findings_revision_in_request();
    let mut findings = conn.prepare(&format!(
        "SELECT e.id,
                e.status,
                e.status = 'completed',
                e.finished_at IS NOT NULL
                  AND CAST(e.finished_at AS INTEGER) >= CAST(?2 AS INTEGER)
                  AND NOT EXISTS (SELECT 1 FROM merge_intents mi WHERE mi.id = ?4
                      AND mi.last_dequeue_at IS NOT NULL
                      AND CAST(e.finished_at AS INTEGER) < mi.last_dequeue_at),
                NULLIF(TRIM(e.pr_head_before), ''),
                e.pr_head_baseline_absorbed != 0,
                TRIM(e.pr_head_after)
         FROM tasks t JOIN work_executions e ON e.work_item_id = t.id
         WHERE {findings_sql}
           AND e.kind = 'revision_implementation'
           AND {TERMINAL_EXECUTION_SQL}
           AND NULLIF(TRIM(e.pr_head_after), '') = ?3"
    ))?;
    for row in findings.query_map(
        params![intent.work_item_id, intent.requested_at, head, intent.id],
        map_run_record,
    )? {
        runs.push(row?);
    }

    if failed_push_enabled {
        let mut verified_findings = conn.prepare(&format!(
            "SELECT e.id,
                    e.status,
                    1,
                    p.recorded_at >= CAST(?2 AS INTEGER)
                      AND NOT EXISTS (SELECT 1 FROM merge_intents mi WHERE mi.id = ?4
                          AND mi.last_dequeue_at IS NOT NULL
                          AND p.recorded_at < mi.last_dequeue_at),
                    NULLIF(TRIM(p.head_before), ''),
                    p.start_replaced != 0,
                    TRIM(p.head_after)
             FROM tasks t
             JOIN work_executions e ON e.work_item_id = t.id
             JOIN execution_verified_pushes p ON p.execution_id = e.id
             WHERE {findings_sql}
               AND e.kind = 'revision_implementation'
               AND {TERMINAL_EXECUTION_SQL}
               AND p.pr_url = ?5
               AND TRIM(p.head_after) = ?3"
        ))?;
        for row in verified_findings.query_map(
            params![intent.work_item_id, intent.requested_at, head, intent.id, intent.pr_url],
            map_run_record,
        )? {
            runs.push(row?);
        }
    }
    Ok(runs)
}

#[derive(Clone)]
struct BrokenLinkCandidate {
    gap: MergeIntentRepairEvidenceGap,
    run_id: String,
    run_status: String,
    broken_link_gap: MergeIntentRepairEvidenceGap,
    broken_at_head: String,
}

fn deepest_unconnected_link(
    conn: &Connection,
    intent: &MergeIntent,
    start: &str,
    visiting: &mut std::collections::HashSet<String>,
) -> Result<Option<(String, String, MergeIntentRepairEvidenceGap, String)>> {
    if !visiting.insert(start.to_owned()) {
        return Ok(None);
    }
    let mut best: Option<(MergeIntentRepairEvidenceGap, String, String, String)> = None;
    for run in runs_naming(conn, intent, start)? {
        let candidate = if let Some(reason) = run.missing() {
            Some((reason, run.run_id, run.run_status, start.to_owned()))
        } else if let Some(prev) = run.start.as_deref() {
            if let Some((deep_id, deep_status, deep_gap, deep_head)) =
                deepest_unconnected_link(conn, intent, prev, visiting)?
            {
                Some((deep_gap, deep_id, deep_status, deep_head))
            } else {
                Some((
                    MergeIntentRepairEvidenceGap::RunStartUnaccounted { start: prev.to_owned() },
                    run.run_id,
                    run.run_status,
                    start.to_owned(),
                ))
            }
        } else {
            None
        };
        if let Some(cand) = candidate
            && best.as_ref().is_none_or(|cur| cand.0 < cur.0)
        {
            best = Some(cand);
        }
    }
    visiting.remove(start);
    Ok(best.map(|(gap, id, status, at_head)| (id, status, gap, at_head)))
}

fn broken_chain(conn: &Connection, intent: &MergeIntent, head: &str) -> Result<Option<MergeIntentBrokenRepairChain>> {
    let head_trimmed = head.trim();
    let mut candidates: Vec<BrokenLinkCandidate> = Vec::new();
    for run in runs_naming(conn, intent, head_trimmed)? {
        if let Some(reason) = run.missing() {
            candidates.push(BrokenLinkCandidate {
                gap: reason.clone(),
                run_id: run.run_id,
                run_status: run.run_status,
                broken_link_gap: reason,
                broken_at_head: head_trimmed.to_owned(),
            });
        } else if let Some(start) = run.start
            && !connected(conn, intent, &start, &mut std::collections::HashSet::new())?
        {
            let head_gap = MergeIntentRepairEvidenceGap::RunStartUnaccounted { start: start.clone() };
            let (run_id, run_status, broken_link_gap, broken_at_head) =
                match deepest_unconnected_link(conn, intent, &start, &mut std::collections::HashSet::new())? {
                    Some(deep) => deep,
                    None => (run.run_id, run.run_status, head_gap.clone(), head_trimmed.to_owned()),
                };
            candidates.push(BrokenLinkCandidate {
                gap: head_gap,
                run_id,
                run_status,
                broken_link_gap,
                broken_at_head,
            });
        }
    }
    if let Some(closest) = candidates
        .into_iter()
        .min_by(|a, b| (&a.gap, &a.broken_link_gap).cmp(&(&b.gap, &b.broken_link_gap)))
    {
        return Ok(Some(MergeIntentBrokenRepairChain {
            gap: closest.gap,
            run_id: Some(closest.run_id),
            run_status: Some(closest.run_status),
            broken_link_gap: closest.broken_link_gap,
            broken_at_head: closest.broken_at_head,
        }));
    }

    let failed_push_enabled = crate::flags::merge_intent_failed_repair_push_evidence_enabled(conn)?;
    let scope = params![intent.work_item_id, intent.pr_url, intent.requested_at];
    let mut attempts = 0_u32;
    let mut naming_head = Vec::new();
    let mut recorded: Option<(i64, String)> = None;
    let mut latest_run: Option<(i64, String, String)> = None;
    // One revision can serve more than one attempt; count each of its runs once.
    let mut runs_without_commit = std::collections::HashSet::new();
    for table in ATTEMPT_TABLES {
        let mut stmt = conn.prepare(&format!(
            "SELECT a.status, NULLIF(TRIM(a.head_sha_after), ''), COALESCE(CAST(a.finished_at AS INTEGER), 0)
             FROM {table} a WHERE {ATTEMPT_IN_REQUEST} AND {STARTED}"
        ))?;
        let rows = stmt.query_map(scope, |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;
        for row in rows {
            let (status, after, finished) = row?;
            attempts += 1;
            if after.as_deref() == Some(head_trimmed) {
                naming_head.push(status);
            } else if let Some(after) = after {
                newest(&mut recorded, finished, after);
            }
        }
        let verified_fallback = if failed_push_enabled {
            "(SELECT TRIM(p.head_after) FROM execution_verified_pushes p
               WHERE p.execution_id = e.id AND p.pr_url = ?2
               ORDER BY p.id DESC LIMIT 1)"
        } else {
            "NULL"
        };
        let mut stmt = conn.prepare(&format!(
            "SELECT e.id,
                    e.status,
                    COALESCE(NULLIF(TRIM(e.pr_head_after), ''), {verified_fallback}),
                    COALESCE(CAST(e.finished_at AS INTEGER), 0)
             FROM {table} a JOIN work_executions e ON e.work_item_id = a.revision_task_id
             WHERE {ATTEMPT_IN_REQUEST} AND {STARTED}
               AND e.kind = 'revision_implementation' AND e.finished_at IS NOT NULL"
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
            let (run_id, run_status, after, finished) = row?;
            if latest_run.as_ref().is_none_or(|(at, _, _)| finished >= *at) {
                latest_run = Some((finished, run_id.clone(), run_status));
            }
            match after {
                Some(after) => newest(&mut recorded, finished, after),
                None => {
                    runs_without_commit.insert(run_id);
                }
            }
        }
    }
    if attempts == 0 {
        return Ok(None);
    }
    let gap = match naming_head.as_slice() {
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
    let (run_id, run_status) = match latest_run {
        Some((_, id, status)) => (Some(id), Some(status)),
        None => (None, None),
    };
    Ok(Some(MergeIntentBrokenRepairChain {
        broken_link_gap: gap.clone(),
        gap,
        run_id,
        run_status,
        broken_at_head: head_trimmed.to_owned(),
    }))
}

fn newest(recorded: &mut Option<(i64, String)>, finished: i64, sha: String) {
    if recorded.as_ref().is_none_or(|(at, _)| finished >= *at) {
        *recorded = Some((finished, sha));
    }
}

#[cfg(test)]
#[path = "merge_intent_repair_evidence_tests.rs"]
mod tests;
