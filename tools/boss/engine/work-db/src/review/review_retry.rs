//! Shared attempt cap, backoff, and yes/no question insert for coordinator
//! review paths (deferred-scope triage and stored candidate review).
use crate::*;

/// Review attempts after which automatic retries stop.
pub(crate) const MAX_REVIEW_ATTEMPTS: i64 = 8;

pub(crate) const QUESTION_KIND_WORKER: &str = "worker";
pub(crate) const QUESTION_KIND_CANDIDATE_REVIEW: &str = "candidate_review";

/// Open/pending worker cards, including rows from before `question_kind`.
pub(crate) const WORKER_QUESTION_PREDICATE_SQL: &str = "COALESCE(question_kind, 'worker') = 'worker'";

/// SQL predicate: the prior event's `resolved_at` is old enough for another
/// attempt, using exponential backoff capped at one hour. Aliases `e` (event)
/// and `r` (review row with `attempts`).
pub(crate) const REVIEW_RETRY_BACKOFF_ELAPSED_SQL: &str = "\
CAST(e.resolved_at AS INTEGER) < CAST(strftime('%s', 'now') AS INTEGER) \
- MIN(3600, 60 * (1 << (MAX(COALESCE(r.attempts, 1), 1) - 1)))";

/// Seconds to wait after `attempts` completed tries before another enqueue.
pub(crate) fn backoff_secs(attempts: i64) -> i64 {
    let exp = attempts.saturating_sub(1).clamp(0, 30) as u32;
    60i64
        .saturating_mul(1i64.checked_shl(exp).unwrap_or(i64::MAX))
        .min(3600)
}

pub(crate) fn retry_allowed(attempts: i64, last_resolved_at: Option<i64>, now: i64) -> bool {
    if attempts >= MAX_REVIEW_ATTEMPTS {
        return false;
    }
    let Some(resolved) = last_resolved_at else {
        return true;
    };
    now.saturating_sub(resolved) >= backoff_secs(attempts)
}

pub(crate) fn insert_open_yes_no_question(
    tx: &Connection,
    work_item_id: &str,
    admitted: &boss_engine_proposal_validation::AdmittedRequest,
    now: &str,
    gatekeeper_event_id: &str,
    question_kind: &str,
) -> Result<String> {
    let id = next_id("oq");
    tx.execute(
        "INSERT INTO operator_questions
         (id, work_item_id, question_json, status, created_at, gatekeeper_event_id, question_kind,
          request_json, subject_kind, subject_key)
         VALUES (?1, ?2, ?3, 'open', ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            id,
            work_item_id,
            serde_json::to_string(admitted.question())?,
            now,
            gatekeeper_event_id,
            question_kind,
            admitted.request_json()?,
            admitted.subject_kind(),
            admitted.subject_key(),
        ],
    )?;
    Ok(id)
}
