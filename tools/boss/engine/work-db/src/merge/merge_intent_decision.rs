//! Child decision chores for standing merge requests that need the repo owner's call.
//!
//! When an automatic repair changes a PR after merge was requested and the diff
//! check cannot confirm behavior stayed identical (or another merge-continuation
//! check needs a human judgment), the standing `merge_intents` row is held at
//! `status = 'active', reason = 'awaiting_owner_decision'` rather than silently
//! ending as `no_decision`. A child decision chore (`pr_url = NULL`,
//! `autostart = false`, parked at `status = 'blocked', blocked_reason =
//! 'awaiting_operator_answer'`) surfaces a plain-language question in Decisions
//! while keeping the PR's own card in `Review` so polling, revisions, and Merge
//! clicks continue unimpeded.

use crate::board_notifications::stage_task_board_change;
use crate::merge_intent::{MergeIntentEnd, record_merge_intent_in_tx_keeping_decision};
use crate::*;
use boss_engine_storage_values::work_item_history::{
    QUESTION_CARD_ARCHIVE_RETIRED_CAUSE, QUESTION_CARD_ARCHIVE_SUPERSEDED_CAUSE,
};
use boss_protocol::{
    ChoiceDisposition, CreateChoreInput, CreateExecutionInput, ExecutionKind, ExecutionStatus, MERGE_INTENT_ACTIVE,
    MERGE_INTENT_NEEDS_REVIEW, MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW, MERGE_INTENT_REASON_AWAITING_OWNER_DECISION,
    MERGE_INTENT_REASON_OWNER_DECLINED, MergeIntent, OperatorAnswerType, OperatorChoiceOption, OperatorQuestion,
    OperatorQuestionError, TaskStatus, WorkItemPatch,
};

/// `created_via` prefix for merge-intent owner decision chores.
/// Excluded from `binds_pr_lifecycle_sql` and question deduplication.
pub const CREATED_VIA_PREFIX: &str = boss_engine_storage_values::work_item_history::QUESTION_CARD_MERGE_DECISION_PREFIX;

/// Active-intent `reason` stamped once the repo owner explicitly approves
/// merging `decided_head_sha` via a merge-intent decision card. Cleared when
/// `record_merge_intent_rearm` records the resulting GitHub submission.
pub const OWNER_APPROVED_REMERGE_REASON: &str = "owner_approved";

/// `merge_intent_review_attempts.error_class` marker for an owner question
/// raised specifically because the repair genuinely needs owner judgement
/// (e.g. out-of-scope files or reversed owner decision) rather than a routine
/// diff-check flag. Recovery skips rows with this error class.
pub const OWNER_JUDGEMENT_ERROR_CLASS: &str = "owner_judgement_required";

/// Significance-review holds must never be replaced by a routine delta review.
pub const REVIEW_FIX_OWNER_DECISION_ERROR_CLASS: &str = "review_fix_owner_decision";

pub const CHOICE_MERGE_PR: &str = "Merge this pull request";
pub const CHOICE_LEAVE_IN_REVIEW: &str = "Leave in review without merging";

const PROPOSAL_ID: &str = "merge_intent_decision";
const UNRECORDED_HEAD_KEY: &str = "unrecorded";
const TITLE_NAME_MAX_CHARS: usize = 72;

pub(crate) fn head_key(head_sha: Option<&str>) -> &str {
    head_sha
        .map(str::trim)
        .filter(|sha| !sha.is_empty())
        .unwrap_or(UNRECORDED_HEAD_KEY)
}

pub(crate) fn created_via_for_decision(work_item_id: &str, intent_id: &str, head_sha: Option<&str>) -> String {
    format!("{CREATED_VIA_PREFIX}{work_item_id}:{intent_id}:{}", head_key(head_sha))
}

pub fn is_merge_intent_decision_item(task: &Task) -> bool {
    task.created_via.starts_with(CREATED_VIA_PREFIX)
}

/// Returns `(work_item_id, intent_id, Option<head_sha>)`.
pub(crate) fn parse_decision_provenance(created_via: &str) -> Option<(&str, &str, Option<&str>)> {
    let rest = created_via.strip_prefix(CREATED_VIA_PREFIX)?;
    let (prefix, raw_head) = rest.rsplit_once(':')?;
    let (work_item_id, intent_id) = prefix.rsplit_once(':')?;
    if work_item_id.is_empty() || intent_id.is_empty() || raw_head.is_empty() {
        return None;
    }
    let head = (raw_head != UNRECORDED_HEAD_KEY).then_some(raw_head);
    Some((work_item_id, intent_id, head))
}

fn decision_title(pr_number: Option<i64>, raw_title: &str) -> String {
    let trimmed = raw_title.split_whitespace().collect::<Vec<_>>().join(" ");
    let lead = match pr_number.filter(|n| *n > 0) {
        Some(n) => format!("Merge decision for PR #{n}"),
        None => "Merge decision".to_owned(),
    };
    if trimmed.is_empty() {
        return lead;
    }
    let truncated = if trimmed.chars().count() > TITLE_NAME_MAX_CHARS {
        let prefix: String = trimmed.chars().take(TITLE_NAME_MAX_CHARS).collect();
        format!("{prefix}…")
    } else {
        trimmed
    };
    format!("{lead}: {truncated}")
}

pub(crate) fn question_text(pr_number: Option<i64>) -> String {
    match pr_number.filter(|n| *n > 0) {
        Some(n) => format!("PR #{n} needs confirmation before merging. What should happen to the merge request?"),
        None => {
            "This pull request needs confirmation before merging. What should happen to the merge request?".to_owned()
        }
    }
}

/// Typed cause for holding a standing merge request for owner confirmation.
/// Selects the plain-language question context without parsing free-form detail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeDecisionCause {
    /// An automatic conflict/CI repair changed the PR and diff review flagged changes.
    RepairDiffFlagged,
    /// An automatic repair diff check could not finish (transient failures or unconfigured).
    RepairReviewUnavailable,
    /// An automatic PR review-finding fix changed the PR and significance review flagged changes.
    ReviewFixDiffFlagged,
    /// Significance review of an automatic review-finding fix could not finish.
    ReviewFixReviewUnavailable,
    /// The PR left the merge queue on failed checks and no automatic CI fix started.
    QueueCiFixNotStarted,
    /// The commit originally approved for merge was not recorded.
    ApprovedHeadUnrecorded,
}

impl MergeDecisionCause {
    pub(crate) fn context(self) -> &'static str {
        match self {
            Self::RepairDiffFlagged => {
                "An automatic fix updated this pull request after merge was requested, and the diff check flagged changes to confirm before merging."
            }
            Self::RepairReviewUnavailable => {
                "An automatic fix updated this pull request after merge was requested, and the automatic diff check could not run to confirm that behavior stayed the same."
            }
            Self::ReviewFixDiffFlagged => {
                "An automatic review-finding fix updated this pull request after merge was requested, and the significance review flagged changes to confirm before merging."
            }
            Self::ReviewFixReviewUnavailable => {
                "An automatic review-finding fix updated this pull request after merge was requested, and the automatic significance review could not finish."
            }
            Self::QueueCiFixNotStarted => {
                "This pull request left the merge queue on failed checks earlier without an automatic repair, and its checks are now passing again."
            }
            Self::ApprovedHeadUnrecorded => {
                "The commit originally approved for merge was not recorded, so the engine cannot verify on its own that the pull request is unchanged."
            }
        }
    }
}

fn build_explanation_with_context(
    context: &str,
    raw_detail: &str,
    pr_url: &str,
    approved_head: Option<&str>,
    current_head: Option<&str>,
) -> String {
    let mut details = vec![format!("Summary: {}", raw_detail.trim())];
    if !pr_url.trim().is_empty() {
        details.push(format!("Pull request: {}", pr_url.trim()));
    }
    match (
        approved_head.filter(|s| !s.is_empty()),
        current_head.filter(|s| !s.is_empty()),
    ) {
        (Some(approved), Some(current)) => details.push(format!("Commits: {approved} -> {current}")),
        (None, Some(current)) => details.push(format!("Current commit: {current}")),
        _ => {}
    }
    format!(
        "Context:\n{context}\n\
         {CHOICE_MERGE_PR}:\nApproves the current pull request commit and merges it once checks pass.\n\
         {CHOICE_LEAVE_IN_REVIEW}:\nEnds the standing merge request and leaves the pull request in review.\n\
         Recommendation:\n{CHOICE_LEAVE_IN_REVIEW} until the updated diff has been checked.\n\
         Details:\n{}",
        details.join("\n")
    )
}

#[cfg(test)]
pub(crate) fn build_question(
    pr_number: Option<i64>,
    cause: MergeDecisionCause,
    raw_detail: &str,
    pr_url: &str,
    approved_head: Option<&str>,
    current_head: Option<&str>,
) -> OperatorQuestion {
    build_question_with_context(
        pr_number,
        cause.context(),
        raw_detail,
        pr_url,
        approved_head,
        current_head,
    )
}

fn build_question_with_context(
    pr_number: Option<i64>,
    context: &str,
    raw_detail: &str,
    pr_url: &str,
    approved_head: Option<&str>,
    current_head: Option<&str>,
) -> OperatorQuestion {
    OperatorQuestion {
        text: question_text(pr_number),
        answer_type: OperatorAnswerType::multiple_choice(vec![
            OperatorChoiceOption::resume(CHOICE_MERGE_PR),
            OperatorChoiceOption::archive(CHOICE_LEAVE_IN_REVIEW),
        ]),
        explanation: build_explanation_with_context(context, raw_detail, pr_url, approved_head, current_head),
    }
}

pub(crate) fn format_card_review_detail(raw_detail: &str) -> String {
    let trimmed = raw_detail.trim();
    if trimmed.starts_with("Review before merging")
        || trimmed.starts_with(crate::merge_intent_continuation::REVIEW_FIX_REVIEW_PREFIX)
    {
        trimmed.to_owned()
    } else {
        format!("Review before merging: {trimmed}")
    }
}

fn recorded_pr_title(conn: &Connection, work_item_id: &str) -> Result<Option<String>> {
    conn.query_row(
        "SELECT pr_title_before FROM work_executions
         WHERE work_item_id = ?1 AND pr_title_before IS NOT NULL AND TRIM(pr_title_before) <> ''
         ORDER BY created_at DESC, id DESC LIMIT 1",
        params![work_item_id],
        |row| row.get(0),
    )
    .optional()
    .map_err(Into::into)
}

fn live_decision_chore_id(conn: &Connection, created_via: &str) -> Result<Option<String>> {
    conn.query_row(
        "SELECT id FROM tasks
         WHERE created_via = ?1 AND deleted_at IS NULL AND status NOT IN ('done', 'archived')
         ORDER BY created_at ASC, id ASC LIMIT 1",
        params![created_via],
        |row| row.get(0),
    )
    .optional()
    .map_err(Into::into)
}

fn retire_decision_chore_in_tx(
    conn: &Connection,
    pending: Option<&mut PendingEvents>,
    chore_id: &str,
    now: &str,
    archived_by: &str,
    reason: &str,
) -> Result<()> {
    conn.execute(
        "UPDATE operator_questions
         SET status = 'withdrawn', withdrawn_reason = ?2
         WHERE work_item_id = ?1 AND status = 'open'",
        params![chore_id, reason],
    )?;
    crate::task_status_audit::execute(
        conn,
        archived_by,
        boss_protocol::LAST_STATUS_ACTOR_ENGINE,
        "UPDATE tasks
         SET status = 'archived', blocked_reason = NULL, blocked_detail = NULL,
             archived_at = COALESCE(archived_at, ?2), archived_by = ?3,
             archived_reason = ?4, autostart = 0, last_status_actor = ?5, updated_at = ?2
         WHERE id = ?1 AND deleted_at IS NULL AND status NOT IN ('done', 'archived')",
        params![
            chore_id,
            now,
            archived_by,
            reason,
            boss_protocol::LAST_STATUS_ACTOR_ENGINE
        ],
    )?;
    if let Some(pending) = pending {
        stage_task_board_change(pending, conn, chore_id)?;
    }
    Ok(())
}

/// Withdraw any open merge-intent decision questions and archive their child
/// chores for `work_item_id`, optionally keeping `keep_created_via` intact.
pub(crate) fn retire_decisions_for_item_in_tx(
    conn: &Connection,
    mut pending: Option<&mut PendingEvents>,
    work_item_id: &str,
    keep_created_via: Option<&str>,
    reason: &str,
) -> Result<Vec<String>> {
    let like_pattern = format!("{CREATED_VIA_PREFIX}{work_item_id}:%");
    let mut stmt = conn.prepare(
        "SELECT id, created_via FROM tasks
         WHERE created_via LIKE ?1 AND deleted_at IS NULL AND status NOT IN ('done', 'archived')
         ORDER BY created_at ASC, id ASC",
    )?;
    let rows: Vec<(String, String)> =
        collect_rows(stmt.query_map([&like_pattern], |row| Ok((row.get(0)?, row.get(1)?)))?)?;
    drop(stmt);

    let now = now_string();
    let mut retired = Vec::new();
    for (chore_id, created_via) in rows {
        if keep_created_via == Some(created_via.as_str()) {
            continue;
        }
        retire_decision_chore_in_tx(
            conn,
            pending.as_deref_mut(),
            &chore_id,
            &now,
            QUESTION_CARD_ARCHIVE_RETIRED_CAUSE,
            reason,
        )?;
        retired.push(chore_id);
    }
    Ok(retired)
}

/// Called when `pr_head_sha` is observed on `work_item_id`: if an active merge
/// intent was waiting for an owner decision on an older head (`!= current_head`),
/// withdraw that stale decision chore and clear the hold so the standing intent
/// can be re-evaluated against `current_head`. Also retires any decision chores
/// whose intent is no longer active.
pub(crate) fn reconcile_head_move_in_tx(
    conn: &Connection,
    mut pending: Option<&mut PendingEvents>,
    work_item_id: &str,
    current_head: Option<&str>,
) -> Result<bool> {
    let current_head = current_head.map(str::trim).filter(|sha| !sha.is_empty());
    let mut progressed = false;

    if let Some(head) = current_head {
        let cleared = conn.execute(
            "UPDATE merge_intents
             SET reason = NULL,
                 detail = 'Merge requested: checking updated commit',
                 decided_head_sha = NULL
             WHERE work_item_id = ?1
               AND status = ?2
               AND reason = ?3
               AND decided_head_sha IS NOT NULL
               AND decided_head_sha != ?4",
            params![
                work_item_id,
                MERGE_INTENT_ACTIVE,
                MERGE_INTENT_REASON_AWAITING_OWNER_DECISION,
                head,
            ],
        )?;
        if cleared > 0 {
            progressed = true;
        }
    }

    // Restore the original question without re-judging or forgetting the hold.
    // In particular, an owed CI fix may already have been cleared when held.
    struct HeldDecision {
        intent_id: String,
        decided_head: Option<String>,
        pr_url: String,
        approved_head: Option<String>,
        detail: String,
    }
    let awaiting_intents: Vec<HeldDecision> = {
        let mut stmt = conn.prepare(
            "SELECT id, decided_head_sha, pr_url, approved_head_sha, COALESCE(detail, '')
             FROM merge_intents WHERE work_item_id = ?1 AND status = ?2 AND reason = ?3",
        )?;
        collect_rows(stmt.query_map(
            params![
                work_item_id,
                MERGE_INTENT_ACTIVE,
                MERGE_INTENT_REASON_AWAITING_OWNER_DECISION
            ],
            |row| {
                Ok(HeldDecision {
                    intent_id: row.get(0)?,
                    decided_head: row.get(1)?,
                    pr_url: row.get(2)?,
                    approved_head: row.get(3)?,
                    detail: row.get(4)?,
                })
            },
        )?)?
    };
    for HeldDecision {
        intent_id,
        decided_head,
        pr_url,
        approved_head,
        detail,
    } in awaiting_intents
    {
        let created_via = created_via_for_decision(work_item_id, &intent_id, decided_head.as_deref());
        if live_decision_chore_id(conn, &created_via)?.is_none()
            && let Some(owner) = query_task(conn, work_item_id)?
        {
            let stored_question: Option<String> = conn
                .query_row(
                    "SELECT q.question_json FROM operator_questions q JOIN tasks t ON t.id = q.work_item_id
                 WHERE t.created_via = ?1 ORDER BY q.created_at DESC, q.id DESC LIMIT 1",
                    [&created_via],
                    |row| row.get(0),
                )
                .optional()?;
            let pr_number = stored_pr_number(&pr_url).or(owner.origin_pr_number);
            let question = match stored_question {
                Some(json) => serde_json::from_str(&json)?,
                None => build_question_with_context(
                    pr_number,
                    "The standing merge request still requires owner confirmation.",
                    &detail,
                    &pr_url,
                    approved_head.as_deref(),
                    decided_head.as_deref(),
                ),
            };
            let mut orphan_pending = PendingEvents::new();
            create_decision_chore_in_tx(conn, &mut orphan_pending, &owner, &pr_url, &created_via, &question)?;
            if let Some(events) = pending.as_deref_mut() {
                events.append(orphan_pending);
            }
            progressed = true;
        }
    }

    let like_pattern = format!("{CREATED_VIA_PREFIX}{work_item_id}:%");
    let mut stmt = conn.prepare(
        "SELECT id, created_via FROM tasks
         WHERE created_via LIKE ?1 AND deleted_at IS NULL AND status NOT IN ('done', 'archived')
         ORDER BY created_at ASC, id ASC",
    )?;
    let open_chores: Vec<(String, String)> =
        collect_rows(stmt.query_map([&like_pattern], |row| Ok((row.get(0)?, row.get(1)?)))?)?;
    drop(stmt);

    let now = now_string();
    for (chore_id, created_via) in open_chores {
        let Some((_, intent_id, chore_head)) = parse_decision_provenance(&created_via) else {
            continue;
        };
        let intent_active: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM merge_intents WHERE id = ?1 AND status = ?2)",
            params![intent_id, MERGE_INTENT_ACTIVE],
            |row| row.get(0),
        )?;
        let head_moved = match (chore_head, current_head) {
            (Some(decided), Some(current)) => decided != current,
            _ => false,
        };
        if !intent_active || head_moved {
            let why = if head_moved {
                "superseded by newer pull request commit"
            } else {
                "standing merge request ended"
            };
            retire_decision_chore_in_tx(
                conn,
                pending.as_deref_mut(),
                &chore_id,
                &now,
                QUESTION_CARD_ARCHIVE_SUPERSEDED_CAUSE,
                why,
            )?;
            progressed = true;
        }
    }

    if progressed && let Some(pending) = pending {
        stage_task_board_change(pending, conn, work_item_id)?;
    }
    Ok(progressed)
}

pub(crate) fn try_resubmit_trunk_on_approval(conn: &Connection, parent: &Task, pr_url: &str) -> Result<bool> {
    let mechanism: Option<String> = conn
        .query_row(
            "SELECT merge_mechanism FROM products WHERE id = ?1",
            [&parent.product_id],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    let Ok(boss_engine_storage_values::merge_mechanism::MergeMechanism::TrunkQueue { target_branch }) =
        boss_engine_storage_values::merge_mechanism::MergeMechanism::parse(mechanism.as_deref())
    else {
        return Ok(false);
    };
    let Some((owner, repo, number)) = boss_github::pr_url::parse_pr_url_parts(pr_url) else {
        return Ok(false);
    };
    // A submission held for a review fix is left to the settle step, which
    // submits it again once its cancel is confirmed and the gates pass.
    let held: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM trunk_merge_intents
          WHERE work_item_id = ?1 AND status = 'active' AND last_trunk_state IN (?2, ?3))",
        params![
            parent.id,
            crate::trunk_merge_intents::TRUNK_INTENT_HELD_FOR_REVIEW,
            crate::trunk_merge_intents::TRUNK_INTENT_HELD_CANCELLED
        ],
        |row| row.get(0),
    )?;
    if held {
        return Ok(false);
    }
    let now = now_string();
    let updated = conn.execute(
        "UPDATE trunk_merge_intents
         SET last_trunk_state = ?2, last_trunk_state_at = ?3
         WHERE work_item_id = ?1 AND status = 'active'",
        params![
            parent.id,
            crate::trunk_merge_intents::TRUNK_INTENT_AWAITING_RESUBMIT,
            now
        ],
    )?;
    if updated == 0 {
        let input = crate::trunk_merge_intents::TrunkMergeIntentInsertInput::builder()
            .work_item_id(&parent.id)
            .pr_url(pr_url)
            .pr_number(i64::try_from(number).unwrap_or(0))
            .repo(format!("{owner}/{repo}"))
            .target_branch(target_branch)
            .initial_trunk_state(crate::trunk_merge_intents::TRUNK_INTENT_AWAITING_RESUBMIT)
            .build();
        let _ = crate::trunk_merge_intents::insert_trunk_merge_intent_in_tx(conn, &input, 0)?;
    }
    Ok(true)
}

pub(crate) enum ReviewAttemptUpdate<'a> {
    None,
    AwaitingDecision(&'a str),
    StructuredReviewJson(&'a str),
    ReviewFixOwnerDecision(&'a str),
    OwnerJudgement { detail: &'a str },
}

pub(crate) fn hold_merge_intent_for_owner_decision_with_attempt(
    db: &WorkDb,
    intent_id: &str,
    head_sha: Option<&str>,
    cause: MergeDecisionCause,
    raw_detail: &str,
    attempt_update: ReviewAttemptUpdate<'_>,
) -> Result<bool> {
    let attempt_update = if matches!(
        cause,
        MergeDecisionCause::ReviewFixDiffFlagged | MergeDecisionCause::ReviewFixReviewUnavailable
    ) {
        let detail = match attempt_update {
            ReviewAttemptUpdate::StructuredReviewJson(detail) | ReviewAttemptUpdate::AwaitingDecision(detail) => detail,
            _ => raw_detail,
        };
        ReviewAttemptUpdate::ReviewFixOwnerDecision(detail)
    } else {
        attempt_update
    };
    hold_merge_intent_for_owner_decision_inner(
        db,
        intent_id,
        head_sha,
        cause.context(),
        raw_detail,
        raw_detail,
        attempt_update,
    )
}

fn hold_merge_intent_for_owner_decision_inner(
    db: &WorkDb,
    intent_id: &str,
    head_sha: Option<&str>,
    explicit_context: &str,
    card_summary: &str,
    question_detail: &str,
    attempt_update: ReviewAttemptUpdate<'_>,
) -> Result<bool> {
    let mut conn = db.connect()?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut pending = PendingEvents::new();

    let Some((work_item_id, pr_url, approved_head)): Option<(String, String, Option<String>)> = tx
        .query_row(
            "SELECT work_item_id, pr_url, approved_head_sha
             FROM merge_intents WHERE id = ?1 AND status = ?2",
            params![intent_id, MERGE_INTENT_ACTIVE],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?
    else {
        return Ok(false);
    };

    let Some(owner) =
        query_task(&tx, &work_item_id)?.filter(|task| task.deleted_at.is_none() && !task.status.is_terminal())
    else {
        return Ok(false);
    };

    let clean_head = head_sha.map(str::trim).filter(|s| !s.is_empty());
    if let Some(head) = clean_head {
        match attempt_update {
            ReviewAttemptUpdate::None => {}
            ReviewAttemptUpdate::AwaitingDecision(detail) => {
                tx.execute(
                    "UPDATE merge_intent_review_attempts
                     SET error_class = 'awaiting_decision', detail = ?3
                     WHERE intent_id = ?1 AND head_sha = ?2",
                    params![intent_id, head, detail],
                )?;
            }
            ReviewAttemptUpdate::StructuredReviewJson(detail) => {
                tx.execute(
                    "UPDATE merge_intent_review_attempts
                     SET error_class = NULL, detail = ?3
                     WHERE intent_id = ?1 AND head_sha = ?2",
                    params![intent_id, head, detail],
                )?;
            }
            ReviewAttemptUpdate::ReviewFixOwnerDecision(detail) => {
                tx.execute(
                    "INSERT INTO merge_intent_review_attempts(intent_id, head_sha, attempts, last_attempt, error_class, detail)
                     VALUES (?1, ?2, 1, unixepoch(), ?3, ?4)
                     ON CONFLICT(intent_id, head_sha) DO UPDATE SET error_class = ?3, detail = ?4",
                    params![intent_id, head, REVIEW_FIX_OWNER_DECISION_ERROR_CLASS, detail],
                )?;
            }
            ReviewAttemptUpdate::OwnerJudgement { detail } => {
                tx.execute(
                    "INSERT INTO merge_intent_review_attempts(intent_id, head_sha, attempts, last_attempt, error_class, detail)
                     VALUES (?1, ?2, 1, unixepoch(), ?3, ?4)
                     ON CONFLICT(intent_id, head_sha) DO UPDATE
                     SET error_class = ?3, detail = ?4, last_attempt = unixepoch()",
                    params![intent_id, head, OWNER_JUDGEMENT_ERROR_CLASS, detail],
                )?;
            }
        }
    }

    let card_detail = format_card_review_detail(card_summary);
    let updated = tx.execute(
        "UPDATE merge_intents
         SET reason = ?2,
             detail = ?3,
             decided_head_sha = ?4,
             fix_owed_since = NULL
         WHERE id = ?1 AND status = ?5",
        params![
            intent_id,
            MERGE_INTENT_REASON_AWAITING_OWNER_DECISION,
            card_detail,
            clean_head,
            MERGE_INTENT_ACTIVE,
        ],
    )?;
    if updated == 0 {
        return Ok(false);
    }

    let created_via = created_via_for_decision(&work_item_id, intent_id, clean_head);
    retire_decisions_for_item_in_tx(
        &tx,
        Some(&mut pending),
        &work_item_id,
        Some(&created_via),
        "superseded by newer merge review check",
    )?;

    if live_decision_chore_id(&tx, &created_via)?.is_none() {
        let pr_number = stored_pr_number(&pr_url).or(owner.origin_pr_number);
        let question = build_question_with_context(
            pr_number,
            explicit_context,
            question_detail,
            &pr_url,
            approved_head.as_deref(),
            clean_head,
        );
        create_decision_chore_in_tx(&tx, &mut pending, &owner, &pr_url, &created_via, &question)?;
    }

    stage_task_board_change(&mut pending, &tx, &work_item_id)?;
    commit_and_publish(tx, pending, db.event_bus())?;
    Ok(true)
}

fn create_decision_chore_in_tx(
    conn: &Connection,
    pending: &mut PendingEvents,
    owner: &Task,
    pr_url: &str,
    created_via: &str,
    question: &OperatorQuestion,
) -> Result<()> {
    let pr_number = stored_pr_number(pr_url).or(owner.origin_pr_number);
    let pr_title = recorded_pr_title(conn, &owner.id)?;
    let name = decision_title(pr_number, pr_title.as_deref().unwrap_or(&owner.name));
    question
        .answer_type
        .validate_for_creation()
        .map_err(anyhow::Error::msg)?;

    let chore = insert_chore_with_project_in_tx(
        conn,
        CreateChoreInput::builder()
            .product_id(owner.product_id.clone())
            .name(name)
            .description(format!(
                "Standing merge request requires owner confirmation before merging.\n\n{}",
                question.explanation
            ))
            .created_via(created_via.to_owned())
            .autostart(false)
            .force_duplicate(true)
            .maybe_origin_task_short_id(owner.short_id)
            .maybe_origin_pr_number(pr_number)
            .maybe_repo_remote_url(owner.repo_remote_url.clone())
            .build(),
        owner.project_id.as_deref(),
        boss_protocol::CreationTrigger::StandingMergeRequest {
            pr: crate::creation_triggers::trigger_pull_request(pr_url),
        },
    )?;

    let now = now_string();
    let execution = insert_execution(
        conn,
        CreateExecutionInput::builder()
            .work_item_id(chore.id.clone())
            .kind(ExecutionKind::ChoreImplementation)
            .status(ExecutionStatus::Cancelled)
            .finished_at(now.clone())
            .build(),
    )?;

    let _ = crate::gatekeeper::clear_pending_gatekeeper_for_item_in_tx(conn, &chore.id, Some(&execution.id), &now)?;
    conn.execute(
            "INSERT INTO operator_questions
             (id, work_item_id, execution_id, proposal_id, question_json, status, withdrawn_reason, created_at, stuck_classification)
             VALUES (?1, ?2, ?3, ?4, ?5, 'open', NULL, ?6, 'S8_operator_question')",
            params![
                next_id("oq"),
                chore.id,
                execution.id,
                PROPOSAL_ID,
                serde_json::to_string(question)?,
                now,
            ],
        )?;
    crate::task_status_audit::execute(
        conn,
        "merge_intent_decision",
        boss_protocol::LAST_STATUS_ACTOR_ENGINE,
        "UPDATE tasks
             SET status = 'blocked', blocked_reason = 'awaiting_operator_answer', blocked_detail = ?2,
                 blocked_attempt_id = NULL, autostart = 0, pr_url = NULL,
                 dispatch_failed_reason = NULL, dispatch_failed_error = NULL, dispatch_failed_at = NULL,
                 last_status_actor = ?4, updated_at = ?3
             WHERE id = ?1 AND deleted_at IS NULL AND status NOT IN ('done', 'archived')",
        params![
            chore.id,
            question.text,
            now_string(),
            boss_protocol::LAST_STATUS_ACTOR_ENGINE
        ],
    )?;
    crate::dispatch_admission::resolve_deliberate_park_attention(conn, &chore.id)?;
    stage_task_board_change(pending, conn, &chore.id)?;
    Ok(())
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// True when `intent_id` is already held awaiting an owner decision for `head_sha`
    /// and its decision chore is still open.
    pub fn is_merge_intent_awaiting_owner_decision(&self, intent_id: &str, head_sha: Option<&str>) -> Result<bool> {
        let conn = self.connect()?;
        let Some((work_item_id, reason, decided)): Option<(String, Option<String>, Option<String>)> = conn
            .query_row(
                "SELECT work_item_id, reason, decided_head_sha
                 FROM merge_intents WHERE id = ?1 AND status = ?2",
                params![intent_id, MERGE_INTENT_ACTIVE],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?
        else {
            return Ok(false);
        };
        if reason.as_deref() != Some(MERGE_INTENT_REASON_AWAITING_OWNER_DECISION) {
            return Ok(false);
        }
        let target_head = head_sha.map(str::trim).filter(|s| !s.is_empty());
        if decided.as_deref() != target_head {
            return Ok(false);
        }
        let created_via = created_via_for_decision(&work_item_id, intent_id, target_head);
        Ok(live_decision_chore_id(&conn, &created_via)?.is_some())
    }

    /// Reconcile any stale merge-intent decision chores for `work_item_id`
    /// against `current_head` (clearing an older head's hold when the PR moved on).
    pub fn reconcile_merge_intent_decisions_for_head(
        &self,
        work_item_id: &str,
        current_head: Option<&str>,
    ) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut pending = PendingEvents::new();
        let progressed = reconcile_head_move_in_tx(&tx, Some(&mut pending), work_item_id, current_head)?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(progressed)
    }

    /// Hold `intent_id` at `status = 'active', reason = 'awaiting_owner_decision'`
    /// for `head_sha` and ensure a plain-language child decision chore is open
    /// on the Decisions surface. Rolls back atomically if any write fails.
    pub fn hold_merge_intent_for_owner_decision(
        &self,
        intent_id: &str,
        head_sha: Option<&str>,
        cause: MergeDecisionCause,
        raw_detail: &str,
        update_review_attempt: bool,
    ) -> Result<bool> {
        let attempt_update = if update_review_attempt {
            ReviewAttemptUpdate::AwaitingDecision(raw_detail)
        } else {
            ReviewAttemptUpdate::None
        };
        hold_merge_intent_for_owner_decision_with_attempt(self, intent_id, head_sha, cause, raw_detail, attempt_update)
    }

    /// Hold `intent_id` awaiting owner judgement with a concrete explanation of
    /// what changed and why it needs the owner's call (e.g. out-of-scope files
    /// beyond conflict resolution, or reversing a recorded owner decision).
    /// Marked `owner_judgement_required` so delta-review recovery leaves it for
    /// the owner.
    pub fn hold_merge_intent_for_owner_judgement(
        &self,
        intent_id: &str,
        head_sha: &str,
        summary: &str,
        concrete_context: &str,
        detail: &str,
        structured_review: Option<&boss_protocol::MergeRepairReview>,
    ) -> Result<bool> {
        let attempt_detail = match structured_review {
            Some(review) => {
                anyhow::ensure!(review.is_valid(), "invalid compact repair review");
                serde_json::to_string(review)?
            }
            None => detail.to_owned(),
        };
        hold_merge_intent_for_owner_decision_inner(
            self,
            intent_id,
            Some(head_sha),
            concrete_context,
            summary,
            detail,
            ReviewAttemptUpdate::OwnerJudgement {
                detail: &attempt_detail,
            },
        )
    }

    /// True when `intent` is parked on a legacy diff-check owner question for
    /// `current_head` that should be recovered into an automatic delta AI
    /// review (e.g. items parked before delta AI review rolled out).
    ///
    /// Returns `false` for non-repair holds (missing baseline head, no CI fix
    /// started), review-fix significance holds, and explicit owner-judgement escalations.
    pub fn is_merge_intent_recoverable_diff_check_hold(
        &self,
        intent: &MergeIntent,
        current_head: Option<&str>,
    ) -> Result<bool> {
        if !intent.is_active() || intent.reason.as_deref() != Some(MERGE_INTENT_REASON_AWAITING_OWNER_DECISION) {
            return Ok(false);
        }
        let Some(current) = current_head.map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(false);
        };
        if intent.decided_head_sha.as_deref() != Some(current) {
            return Ok(false);
        }
        let Some(approved) = intent
            .approved_head_sha
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Ok(false);
        };
        if approved == current {
            return Ok(false);
        }
        let detail_lower = intent.detail.as_deref().unwrap_or("").to_ascii_lowercase();
        if detail_lower.contains("no ci fix was started") || detail_lower.contains("could not be confirmed unchanged") {
            return Ok(false);
        }
        let error_class: Option<Option<String>> = self.query_opt(
            "SELECT error_class FROM merge_intent_review_attempts
                 WHERE intent_id = ?1 AND head_sha = ?2",
            params![intent.id, current],
            |row| row.get(0),
        )?;
        if matches!(
            error_class.flatten().as_deref(),
            Some(OWNER_JUDGEMENT_ERROR_CLASS | REVIEW_FIX_OWNER_DECISION_ERROR_CLASS)
        ) {
            return Ok(false);
        }
        Ok(true)
    }

    /// Atomically retire the stale diff-check owner decision chore for
    /// `intent_id` and transition the standing merge request to
    /// `reason = 'awaiting_delta_review'`. `decided_head_sha` is cleared so the
    /// next settle runs the same repair assessment (out-of-scope and
    /// reversed-owner-decision checks) as a newly flagged hold.
    pub fn recover_owner_decision_to_delta_review(&self, intent_id: &str, head_sha: &str) -> Result<bool> {
        let head = head_sha.trim();
        if head.is_empty() {
            return Ok(false);
        }
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut pending = PendingEvents::new();

        let Some(work_item_id): Option<String> = tx
            .query_row(
                "SELECT work_item_id FROM merge_intents
                 WHERE id = ?1 AND status = ?2 AND reason = ?3 AND decided_head_sha = ?4",
                params![
                    intent_id,
                    MERGE_INTENT_ACTIVE,
                    MERGE_INTENT_REASON_AWAITING_OWNER_DECISION,
                    head,
                ],
                |row| row.get(0),
            )
            .optional()?
        else {
            return Ok(false);
        };

        let _ = retire_decisions_for_item_in_tx(
            &tx,
            Some(&mut pending),
            &work_item_id,
            None,
            "superseded by automatic delta AI review",
        )?;

        let updated = tx.execute(
            "UPDATE merge_intents
             SET reason = ?2,
                 detail = ?3,
                 decided_head_sha = NULL,
                 fix_owed_since = NULL
             WHERE id = ?1 AND status = ?4 AND reason = ?5",
            params![
                intent_id,
                MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW,
                crate::merge_intent_continuation::DELTA_REVIEW_IN_PROGRESS_DETAIL,
                MERGE_INTENT_ACTIVE,
                MERGE_INTENT_REASON_AWAITING_OWNER_DECISION,
            ],
        )?;
        if updated == 0 {
            return Ok(false);
        }

        tx.execute(
            "INSERT INTO merge_intent_review_attempts(intent_id, head_sha, attempts, last_attempt, error_class, detail)
             VALUES (?1, ?2, 0, unixepoch(), ?3, '')
             ON CONFLICT(intent_id, head_sha) DO UPDATE
             SET attempts = 0, last_attempt = unixepoch(), error_class = ?3, detail = ''",
            params![
                intent_id,
                head,
                crate::merge_intent_continuation::DELTA_REVIEW_ERROR_CLASS,
            ],
        )?;

        stage_task_board_change(&mut pending, &tx, &work_item_id)?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(true)
    }

    pub(crate) fn answer_merge_intent_decision_in_tx(
        &self,
        pending: &mut PendingEvents,
        tx: &rusqlite::Transaction<'_>,
        decision_task: &Task,
        disposition: Option<ChoiceDisposition>,
    ) -> Result<Vec<String>> {
        let (work_item_id, intent_id, decision_head) = parse_decision_provenance(&decision_task.created_via)
            .ok_or_else(|| anyhow::anyhow!("merge-intent decision chore is missing provenance"))?;

        let mut touched = Vec::new();
        let Some(parent) = query_task(tx, work_item_id)?.filter(|t| t.deleted_at.is_none()) else {
            return Ok(touched);
        };
        if parent.status.is_terminal() {
            return Ok(touched);
        }

        let pr_url = parent.pr_url.clone().unwrap_or_default();
        let current_pr_head: Option<String> = tx
            .query_row(
                "SELECT NULLIF(pr_head_sha, '') FROM tasks WHERE id = ?1",
                [work_item_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();

        match disposition {
            Some(ChoiceDisposition::Resume) => {
                if let (Some(decided), Some(current)) = (decision_head, current_pr_head.as_deref())
                    && decided != current
                {
                    return Err(OperatorQuestionError::ValidationFailed {
                        message: "The pull request moved to a newer commit since this question was asked; review or merge the current commit on the pull request card instead.".to_owned(),
                    }
                    .into());
                }
                let approved_target = decision_head.or(current_pr_head.as_deref());
                let active_id: Option<String> = tx
                    .query_row(
                        "SELECT id FROM merge_intents WHERE work_item_id = ?1 AND status = ?2",
                        params![work_item_id, MERGE_INTENT_ACTIVE],
                        |row| row.get(0),
                    )
                    .optional()?;
                let target_intent_id = match active_id {
                    Some(id) => id,
                    None if !pr_url.is_empty() && parent.status == TaskStatus::InReview => {
                        record_merge_intent_in_tx_keeping_decision(
                            tx,
                            work_item_id,
                            &pr_url,
                            approved_target,
                            Some(&decision_task.created_via),
                        )?
                        .id
                    }
                    None => return Ok(touched),
                };
                let trunk_resubmitted = if !pr_url.is_empty() {
                    try_resubmit_trunk_on_approval(tx, &parent, &pr_url)?
                } else {
                    false
                };
                let next_reason = if trunk_resubmitted {
                    None
                } else {
                    Some(OWNER_APPROVED_REMERGE_REASON)
                };
                tx.execute(
                    "UPDATE merge_intents
                     SET approved_head_sha = COALESCE(NULLIF(approved_head_sha, ''), ?2),
                         decided_head_sha = COALESCE(?2, decided_head_sha),
                         reason = ?3,
                         detail = 'Merge requested: approved by the repo owner',
                         fix_owed_since = NULL,
                         automatic_merges = 0,
                         head_bounce = NULL
                     WHERE id = ?1 AND status = ?4",
                    params![target_intent_id, approved_target, next_reason, MERGE_INTENT_ACTIVE],
                )?;
                if let Some(head) = approved_target {
                    tx.execute(
                        "UPDATE merge_intent_review_attempts
                         SET error_class = NULL, detail = 'Approved by the repo owner'
                         WHERE intent_id = ?1 AND head_sha = ?2",
                        params![target_intent_id, head],
                    )?;
                }
                stage_task_board_change(pending, tx, work_item_id)?;
                if !pr_url.is_empty() {
                    pending.push(boss_event_bus::Event::PrReconcileRequested { pr_url: pr_url.clone() });
                }
                touched.push(work_item_id.to_owned());
            }
            _ => {
                let ended = crate::merge_intent::end_by_id_without_decision_retirement(
                    tx,
                    intent_id,
                    &MergeIntentEnd {
                        status: MERGE_INTENT_NEEDS_REVIEW,
                        reason: MERGE_INTENT_REASON_OWNER_DECLINED,
                        detail: Some(
                            "Merge paused: left in review by the repo owner. Merge again when ready.".to_owned(),
                        ),
                        decided_head_sha: decision_head.or(current_pr_head.as_deref()).map(str::to_owned),
                    },
                )?;
                if ended {
                    stage_task_board_change(pending, tx, work_item_id)?;
                    touched.push(work_item_id.to_owned());
                }
            }
        }
        let _ = retire_decisions_for_item_in_tx(
            tx,
            Some(pending),
            work_item_id,
            Some(&decision_task.created_via),
            "answered by repo owner",
        )?;
        Ok(touched)
    }

    pub(crate) fn dismiss_merge_intent_decision_in_tx(
        &self,
        pending: &mut PendingEvents,
        tx: &rusqlite::Transaction<'_>,
        decision_task: &Task,
        actor: &str,
        provenance: Option<&str>,
    ) -> Result<Vec<String>> {
        let touched =
            self.answer_merge_intent_decision_in_tx(pending, tx, decision_task, Some(ChoiceDisposition::Archive))?;
        let cause = boss_engine_storage_values::work_item_history::QUESTION_CARD_ARCHIVE_WITHDRAWN_CAUSE;
        let provenance = match provenance.map(str::trim).filter(|value| !value.is_empty()) {
            Some(provenance) => format!("{cause} {provenance}"),
            None => cause.to_owned(),
        };
        self.update_task_in_tx(
            tx,
            pending,
            &decision_task.id,
            WorkItemPatch::builder()
                .status("archived")
                .archived_reason("merge-intent decision dismissed")
                .build(),
            crate::task_status_audit::WriteAttribution {
                actor,
                provenance: Some(&provenance),
            },
        )?;
        Ok(touched)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_protocol::{ProposalKind, owner_handoff_wording, owner_voiced_label};

    #[test]
    fn provenance_round_trips_work_item_intent_and_head() {
        let via = created_via_for_decision("chore_abc", "mi_123", Some("72498e1e"));
        assert_eq!(via, "merge_intent:decision:chore_abc:mi_123:72498e1e");
        assert_eq!(
            parse_decision_provenance(&via),
            Some(("chore_abc", "mi_123", Some("72498e1e")))
        );

        let unrecorded = created_via_for_decision("chore_abc", "mi_123", None);
        assert_eq!(
            parse_decision_provenance(&unrecorded),
            Some(("chore_abc", "mi_123", None))
        );
    }

    #[test]
    fn generated_question_passes_cold_reader_and_handoff_validators() {
        for (cause, raw_detail) in [
            (
                MergeDecisionCause::RepairDiffFlagged,
                "tools/boss/engine/core/src/foo.rs removed two assertions (observed in exec_123 on task_abc)",
            ),
            (
                MergeDecisionCause::RepairReviewUnavailable,
                "repair review failed three times: provider unavailable",
            ),
            (
                MergeDecisionCause::ReviewFixDiffFlagged,
                "Review updated commits before merging: The review fix changed public behavior.",
            ),
            (
                MergeDecisionCause::ReviewFixReviewUnavailable,
                "significance review of the review fix failed three times: provider unavailable",
            ),
            (
                MergeDecisionCause::QueueCiFixNotStarted,
                "Review before merging again: the merge left the queue on failed checks and no CI fix was started.",
            ),
            (
                MergeDecisionCause::ApprovedHeadUnrecorded,
                "Review before merging again: the merge ended and the PR could not be confirmed unchanged.",
            ),
        ] {
            let q = build_question(
                Some(4027),
                cause,
                raw_detail,
                "https://github.com/spinyfin/mono/pull/4027",
                Some("e0049071"),
                Some("72498e1e"),
            );
            assert!(
                q.explanation.contains(cause.context()),
                "explanation must include typed context for {cause:?}: {}",
                q.explanation
            );
            assert_eq!(owner_handoff_wording(&q.text), None, "{}", q.text);
            if let OperatorAnswerType::MultipleChoice { options, .. } = &q.answer_type {
                for opt in options {
                    assert_eq!(owner_voiced_label(&opt.label), None, "{}", opt.label);
                    assert_eq!(owner_handoff_wording(&opt.label), None, "{}", opt.label);
                }
            }
            let payload = serde_json::json!({
                "outcome": "blocked",
                "summary": "Merge confirmation needed",
                "question": q,
            });
            let validated = boss_engine_proposal_validation::validate_payload(ProposalKind::RunDone, &payload);
            assert!(
                validated.is_ok(),
                "merge decision question must pass cold-reader proposal validation for {cause:?}: {validated:?}"
            );
        }
    }
}
