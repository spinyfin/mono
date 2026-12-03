//! Deduplication of open owner questions across items of the same PR or parent.
//!
//! When an item is about to ask an owner question and another item of the same
//! pull request or parent chain already has an open owner question with the
//! same blocking cause, the engine links the new item to the existing open
//! question instead of asking the owner a second time. Answering (or
//! dismissing) the canonical question resolves both items in the same
//! transaction.

use std::collections::HashSet;

use super::*;
use crate::pr_flow::{
    authorization_block, choice_block, declined_block, file_count_bypass_authorization_block, restart_after_answer_from,
};
use crate::prerequisite_question::RestartOptions;
use boss_protocol::{
    ChoiceDisposition, LAST_STATUS_ACTOR_HUMAN, OperatorAnswer, OperatorAnswerType, OperatorQuestion,
    OperatorQuestionRecord,
};

pub(super) const MIGRATION_ID: &str = "20261202_0725_operator_question_links";

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS operator_question_links (
            id TEXT PRIMARY KEY,
            canonical_question_id TEXT NOT NULL REFERENCES operator_questions(id),
            work_item_id TEXT NOT NULL REFERENCES tasks(id),
            execution_id TEXT NOT NULL,
            proposal_id TEXT NOT NULL,
            question_json TEXT,
            status TEXT NOT NULL CHECK (status IN ('open', 'answered', 'withdrawn')),
            created_at TEXT NOT NULL,
            resolved_at TEXT,
            withdrawn_reason TEXT
        );
        CREATE UNIQUE INDEX IF NOT EXISTS operator_question_links_one_open_per_item
            ON operator_question_links(work_item_id) WHERE status = 'open';
        CREATE INDEX IF NOT EXISTS operator_question_links_by_canonical
            ON operator_question_links(canonical_question_id, status);
        CREATE TRIGGER IF NOT EXISTS operator_question_links_task_override
        AFTER UPDATE OF status, blocked_reason, deleted_at ON tasks
        WHEN NEW.deleted_at IS NOT OLD.deleted_at
          OR NEW.status IS NOT OLD.status
          OR NEW.blocked_reason IS NOT OLD.blocked_reason
        BEGIN
            UPDATE operator_question_links
            SET status = 'withdrawn', withdrawn_reason = CASE
                WHEN NEW.deleted_at IS NOT NULL THEN 'task_deleted'
                WHEN NEW.status != 'blocked' THEN 'status_edited'
                ELSE 'reason_edited' END
            WHERE work_item_id = NEW.id AND status = 'open'
              AND (NEW.deleted_at IS NOT NULL
                OR (NEW.status IS NOT OLD.status AND NEW.status != 'blocked')
                OR (NEW.blocked_reason IS NOT OLD.blocked_reason
                    AND NEW.blocked_reason IS NOT 'awaiting_operator_answer'));
        END;
        CREATE TRIGGER IF NOT EXISTS operator_question_links_canonical_withdrawn
        AFTER UPDATE OF status ON operator_questions
        WHEN OLD.status = 'open'
          AND NEW.status = 'withdrawn'
          AND COALESCE(NEW.withdrawn_reason, '') != 'dismissed'
        BEGIN
            UPDATE operator_question_links
            SET status = 'withdrawn',
                withdrawn_reason = 'canonical_withdrawn',
                resolved_at = strftime('%s', 'now')
            WHERE canonical_question_id = NEW.id
              AND status = 'open'
              AND NOT EXISTS (
                  SELECT 1 FROM tasks t
                  WHERE t.id = operator_question_links.work_item_id
                    AND t.deleted_at IS NULL
                    AND t.status NOT IN ('done', 'archived')
              );

            INSERT INTO operator_questions
                (id, work_item_id, execution_id, proposal_id, question_json, status, withdrawn_reason, created_at, stuck_classification)
            SELECT
                'oq_prom_' || l.id,
                l.work_item_id,
                l.execution_id,
                l.proposal_id,
                COALESCE(l.question_json, NEW.question_json),
                'open',
                NULL,
                l.created_at,
                NEW.stuck_classification
            FROM operator_question_links l
            WHERE l.canonical_question_id = NEW.id
              AND l.status = 'open'
              AND NOT EXISTS (
                  SELECT 1 FROM operator_questions q2
                  WHERE q2.work_item_id = l.work_item_id AND q2.status = 'open'
              )
            ORDER BY l.created_at ASC, l.id ASC
            LIMIT 1;

            UPDATE operator_question_links
            SET status = 'withdrawn',
                withdrawn_reason = 'promoted_to_canonical',
                resolved_at = strftime('%s', 'now')
            WHERE canonical_question_id = NEW.id
              AND status = 'open'
              AND EXISTS (
                  SELECT 1 FROM operator_questions q
                  WHERE q.id = 'oq_prom_' || operator_question_links.id
              );

            UPDATE operator_question_links
            SET canonical_question_id = (
                SELECT q.id FROM operator_questions q
                JOIN operator_question_links pl ON q.id = 'oq_prom_' || pl.id
                WHERE pl.canonical_question_id = NEW.id
                  AND pl.withdrawn_reason = 'promoted_to_canonical'
                  AND q.status = 'open'
                ORDER BY pl.created_at ASC, pl.id ASC
                LIMIT 1
            )
            WHERE canonical_question_id = NEW.id
              AND status = 'open'
              AND EXISTS (
                  SELECT 1 FROM operator_questions q
                  JOIN operator_question_links pl ON q.id = 'oq_prom_' || pl.id
                  WHERE pl.canonical_question_id = NEW.id
                    AND pl.withdrawn_reason = 'promoted_to_canonical'
                    AND q.status = 'open'
              );

            UPDATE tasks
            SET blocked_detail = (
                SELECT json_extract(q.question_json, '$.text')
                FROM operator_questions q
                WHERE q.work_item_id = tasks.id AND q.status = 'open'
                ORDER BY q.created_at DESC, q.id DESC
                LIMIT 1
            )
            WHERE status = 'blocked'
              AND blocked_reason = 'awaiting_operator_answer'
              AND id IN (
                  SELECT pl.work_item_id FROM operator_question_links pl
                  WHERE pl.canonical_question_id = NEW.id
                    AND pl.withdrawn_reason = 'promoted_to_canonical'
              );

            UPDATE tasks
            SET blocked_detail = (
                SELECT 'Waiting on shared question on \"' || COALESCE(NULLIF(TRIM(ct.name), ''), 'another item') || '\": ' || json_extract(q.question_json, '$.text')
                FROM operator_question_links l
                JOIN operator_questions q ON q.id = l.canonical_question_id
                JOIN tasks ct ON ct.id = q.work_item_id
                WHERE l.work_item_id = tasks.id AND l.status = 'open' AND q.status = 'open'
                ORDER BY l.created_at DESC, l.id DESC
                LIMIT 1
            )
            WHERE status = 'blocked'
              AND blocked_reason = 'awaiting_operator_answer'
              AND id IN (
                  SELECT l.work_item_id FROM operator_question_links l
                  JOIN operator_question_links pl ON l.canonical_question_id = 'oq_prom_' || pl.id
                  WHERE pl.canonical_question_id = NEW.id
                    AND pl.withdrawn_reason = 'promoted_to_canonical'
                    AND l.status = 'open'
              );

            UPDATE operator_question_links
            SET status = 'withdrawn',
                withdrawn_reason = 'canonical_withdrawn',
                resolved_at = strftime('%s', 'now')
            WHERE canonical_question_id = NEW.id
              AND status = 'open';
        END;",
    )?;
    Ok(())
}

/// Withdraw any open question link for `work_item_id`.
pub(super) fn withdraw_links(conn: &Connection, work_item_id: &str, reason: &str) -> Result<()> {
    conn.execute(
        "UPDATE operator_question_links SET status = 'withdrawn', withdrawn_reason = ?2
         WHERE work_item_id = ?1 AND status = 'open'",
        params![work_item_id, reason],
    )?;
    Ok(())
}

/// Look up the canonical open question id when `work_item_id` is linked to an
/// existing open question rather than owning one directly.
pub(super) fn open_canonical_question_id_for_item(conn: &Connection, work_item_id: &str) -> Result<Option<String>> {
    conn.query_row(
        "SELECT l.canonical_question_id
         FROM operator_question_links l
         JOIN operator_questions q ON q.id = l.canonical_question_id
         WHERE l.work_item_id = ?1 AND l.status = 'open' AND q.status = 'open'
         ORDER BY l.created_at DESC, l.id DESC LIMIT 1",
        [work_item_id],
        |row| row.get(0),
    )
    .optional()
    .map_err(Into::into)
}

fn format_linked_blocked_detail(canonical_name: &str, question_text: &str) -> String {
    let holder = canonical_name.trim();
    if holder.is_empty() {
        format!("Waiting on shared question on \"another item\": {question_text}")
    } else {
        format!("Waiting on shared question on \"{holder}\": {question_text}")
    }
}

/// Format the `blocked_detail` pointer for a linked work item so the owner can
/// see which item holds the shared question it is waiting on.
pub(super) fn linked_blocked_detail_for_item(conn: &Connection, work_item_id: &str) -> Result<Option<String>> {
    let row: Option<(String, String)> = conn
        .query_row(
            "SELECT ct.name, json_extract(q.question_json, '$.text')
             FROM operator_question_links l
             JOIN operator_questions q ON q.id = l.canonical_question_id
             JOIN tasks ct ON ct.id = q.work_item_id
             WHERE l.work_item_id = ?1 AND l.status = 'open' AND q.status = 'open'
             ORDER BY l.created_at DESC, l.id DESC LIMIT 1",
            [work_item_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    Ok(row.map(|(name, text)| format_linked_blocked_detail(&name, &text)))
}

/// Look up the canonical question pointer for `execution_id` when that
/// execution was deduplicated onto an existing open question.
pub(super) fn open_linked_question_text_for_execution(conn: &Connection, execution_id: &str) -> Result<Option<String>> {
    let row: Option<(String, String)> = conn
        .query_row(
            "SELECT ct.name, json_extract(q.question_json, '$.text')
             FROM operator_question_links l
             JOIN operator_questions q ON q.id = l.canonical_question_id
             JOIN tasks ct ON ct.id = q.work_item_id
             WHERE l.execution_id = ?1 AND l.status = 'open' AND q.status = 'open'
             ORDER BY l.created_at DESC, l.id DESC LIMIT 1",
            [execution_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    Ok(row.map(|(name, text)| format_linked_blocked_detail(&name, &text)))
}

/// Effective PR URL for `task`, falling back to its chain root's PR URL when
/// the revision row does not carry one directly.
fn effective_pr_url(conn: &Connection, task: &Task, root_id: &str) -> Result<Option<String>> {
    if let Some(url) = task.pr_url.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(Some(url.to_owned()));
    }
    if root_id == task.id {
        return Ok(None);
    }
    Ok(query_task(conn, root_id)?
        .and_then(|root| root.pr_url)
        .map(|url| url.trim().to_owned())
        .filter(|url| !url.is_empty()))
}

fn normalize_text(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim_end_matches('?')
        .trim()
        .to_lowercase()
}

fn is_stopword(token: &str) -> bool {
    matches!(
        token,
        "a" | "an"
            | "and"
            | "are"
            | "as"
            | "at"
            | "be"
            | "by"
            | "for"
            | "from"
            | "in"
            | "into"
            | "is"
            | "it"
            | "of"
            | "on"
            | "onto"
            | "or"
            | "should"
            | "that"
            | "the"
            | "this"
            | "to"
            | "we"
            | "with"
    )
}

fn is_negation(token: &str) -> bool {
    matches!(token, "not" | "no" | "never" | "without" | "skip" | "dont" | "don't")
}

fn tokenize_cause(text: &str) -> (Vec<String>, HashSet<String>) {
    let mut meaningful = Vec::new();
    let mut negations = HashSet::new();
    // Split on whitespace and strip only outer sentence punctuation so
    // filenames (`sandbox.sh`), paths (`/usr/local/bin/sandbox.sh`), hosts
    // (`build-host-1`), and commands remain intact atomic tokens. Keep the
    // meaningful tokens in order so a swapped source/destination does not
    // collapse into the same cause.
    for raw in text.split_whitespace() {
        let token = raw
            .trim_matches(|c: char| matches!(c, '?' | '!' | ',' | ';' | '"' | '\'' | '(' | ')' | '[' | ']' | '`'))
            .trim_end_matches('.')
            .to_lowercase();
        if token.is_empty() {
            continue;
        }
        if is_negation(&token) {
            negations.insert(token);
        } else if !is_stopword(&token) {
            meaningful.push(token);
        }
    }
    (meaningful, negations)
}

fn same_question_text_cause(existing: &str, incoming: &str) -> bool {
    let norm_a = normalize_text(existing);
    let norm_b = normalize_text(incoming);
    if norm_a.is_empty() || norm_b.is_empty() {
        return false;
    }
    if norm_a == norm_b {
        return true;
    }
    // Require exact equality of the ordered non-stopword token sequence
    // (including every filename, host, path, command, and verb) and of
    // all negation tokens. Direction-reversed pairs such as
    // `copy A to B` vs `copy B to A` must not match.
    let (tokens_a, neg_a) = tokenize_cause(&norm_a);
    let (tokens_b, neg_b) = tokenize_cause(&norm_b);
    tokens_a.len() >= 3 && neg_a == neg_b && tokens_a == tokens_b
}

fn same_blocking_cause(existing: &OperatorQuestion, incoming: &OperatorQuestion) -> bool {
    match (&existing.answer_type, &incoming.answer_type) {
        (
            OperatorAnswerType::LinkPrerequisiteTask {
                work_item_id: id_a,
                pr_url: pr_a,
                name: name_a,
                ..
            },
            OperatorAnswerType::LinkPrerequisiteTask {
                work_item_id: id_b,
                pr_url: pr_b,
                name: name_b,
                ..
            },
        ) => {
            if !id_a.is_empty() && id_a == id_b {
                return true;
            }
            if let (Some(a), Some(b)) = (pr_a.as_deref(), pr_b.as_deref())
                && boss_github::pr_url::same_pr(a, b)
            {
                return true;
            }
            !name_a.is_empty() && normalize_text(name_a) == normalize_text(name_b)
        }
        (
            OperatorAnswerType::CreatePrerequisiteTask {
                name: name_a,
                existing_id: eid_a,
                existing_pr: epr_a,
                file_count_bypass: fcb_a,
                ..
            },
            OperatorAnswerType::CreatePrerequisiteTask {
                name: name_b,
                existing_id: eid_b,
                existing_pr: epr_b,
                file_count_bypass: fcb_b,
                ..
            },
        ) => {
            if fcb_a.is_some() != fcb_b.is_some() {
                return false;
            }
            if let (Some(a), Some(b)) = (eid_a.as_deref(), eid_b.as_deref())
                && !a.trim().is_empty()
                && a.trim() == b.trim()
            {
                return true;
            }
            if let (Some(a), Some(b)) = (epr_a.as_deref(), epr_b.as_deref())
                && boss_github::pr_url::same_pr(a, b)
            {
                return true;
            }
            !name_a.trim().is_empty() && normalize_text(name_a) == normalize_text(name_b)
        }
        (OperatorAnswerType::YesNo, OperatorAnswerType::YesNo) => {
            same_question_text_cause(&existing.text, &incoming.text)
        }
        (
            OperatorAnswerType::MultipleChoice {
                choices: c_a,
                options: o_a,
            },
            OperatorAnswerType::MultipleChoice {
                choices: c_b,
                options: o_b,
            },
        ) => {
            let norm_a: Vec<String> = c_a.iter().map(|c| normalize_text(c)).collect();
            let norm_b: Vec<String> = c_b.iter().map(|c| normalize_text(c)).collect();
            let same_options = o_a.len() == o_b.len()
                && o_a.iter().zip(o_b).all(|(a, b)| {
                    a.disposition == b.disposition
                        && a.addendum.as_deref().map(normalize_text) == b.addendum.as_deref().map(normalize_text)
                });
            norm_a == norm_b && same_options && same_question_text_cause(&existing.text, &incoming.text)
        }
        _ => false,
    }
}

/// Find an existing open owner question on another item of the same PR or
/// parent with the same blocking cause.
///
/// Engine-filed per-item questions (finding confirmation, conflict mismatch,
/// progression ladder, and review scope-gate / `PerItemChoice`) are never
/// deduplicated because each carries item-specific bookkeeping.
pub(super) fn find_matching_open_question(
    conn: &Connection,
    asking_task: &Task,
    question: &OperatorQuestion,
) -> Result<Option<String>> {
    if matches!(question.answer_type, OperatorAnswerType::PerItemChoice { .. })
        || crate::finding_confirmation::is_confirmation_decision(question)
        || crate::review_scope_gate::is_scope_gate_item(asking_task)
    {
        return Ok(None);
    }
    let asking_root_id = crate::chain_helpers::chain_root(conn, &asking_task.id)?;
    let asking_pr_url = effective_pr_url(conn, asking_task, &asking_root_id)?;
    let mut stmt = conn.prepare(
        "SELECT oq.id, oq.work_item_id, oq.question_json
         FROM operator_questions oq
         JOIN tasks t ON t.id = oq.work_item_id
         WHERE oq.status = 'open'
           AND oq.work_item_id <> ?1
           AND oq.conflict_resolution_id IS NULL
           AND NOT EXISTS (
               SELECT 1 FROM pr_review_finding_dispositions d
               WHERE d.confirmation_question_id = oq.id
           )
           AND t.deleted_at IS NULL
           AND t.product_id = ?2
         ORDER BY oq.created_at ASC, oq.id ASC",
    )?;
    let candidates: Vec<(String, String, String)> =
        collect_rows(stmt.query_map(params![asking_task.id, asking_task.product_id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?)?;
    for (oq_id, candidate_item_id, question_json) in candidates {
        let Ok(candidate_q) = serde_json::from_str::<OperatorQuestion>(&question_json) else {
            continue;
        };
        if matches!(candidate_q.answer_type, OperatorAnswerType::PerItemChoice { .. })
            || crate::finding_confirmation::is_confirmation_decision(&candidate_q)
            || crate::progression_ladder::is_ladder_question(conn, &oq_id)?
        {
            continue;
        }
        let Some(candidate_task) = query_task(conn, &candidate_item_id)? else {
            continue;
        };
        if crate::review_scope_gate::is_scope_gate_item(&candidate_task) {
            continue;
        }
        let candidate_root_id = crate::chain_helpers::chain_root(conn, &candidate_task.id)?;
        let same_parent = candidate_root_id == asking_root_id;
        let same_pr = if same_parent {
            true
        } else {
            match (
                asking_pr_url.as_deref(),
                effective_pr_url(conn, &candidate_task, &candidate_root_id)?,
            ) {
                (Some(a), Some(b)) => boss_github::pr_url::same_pr(a, &b),
                _ => false,
            }
        };
        if !same_parent && !same_pr {
            continue;
        }
        if same_blocking_cause(&candidate_q, question) {
            return Ok(Some(oq_id));
        }
    }
    Ok(None)
}

/// Record a dedup link from `work_item_id` (and `execution_id`/`proposal_id`)
/// to `canonical_question_id`.
pub(super) fn link_to_existing_question(
    conn: &Connection,
    canonical_question_id: &str,
    work_item_id: &str,
    execution_id: &str,
    proposal_id: &str,
    question: &OperatorQuestion,
) -> Result<String> {
    withdraw_links(conn, work_item_id, "dedup_link_superseded")?;
    let link_id = next_id("oql");
    conn.execute(
        "INSERT INTO operator_question_links
         (id, canonical_question_id, work_item_id, execution_id, proposal_id, question_json, status, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'open', ?7)",
        params![
            link_id,
            canonical_question_id,
            work_item_id,
            execution_id,
            proposal_id,
            serde_json::to_string(question)?,
            now_string(),
        ],
    )?;
    Ok(link_id)
}

/// Shared per-answer context passed to [`apply_item_answer_in_tx`] for both the
/// canonical item and every deduplicated linked item.
#[derive(bon::Builder)]
pub(super) struct ItemAnswerContext<'a> {
    pub pr_checker: &'a dyn PrStateChecker,
    pub chosen: &'a OperatorAnswer,
    pub disposition: Option<ChoiceDisposition>,
    pub existing_prerequisite_id: Option<&'a str>,
    pub answered_at: chrono::DateTime<chrono::Utc>,
    pub now: &'a str,
    pub actor: &'a str,
    pub provenance: Option<&'a str>,
    pub suppress_start: bool,
    pub is_canonical: bool,
}

/// Per-item asking metadata passed to [`apply_item_answer_in_tx`].
///
/// For a linked item, `question.question.id` carries the canonical question id
/// (for answer attribution), while `question.question.execution_id` and
/// `proposal_id` carry the linked item's own asking execution and proposal.
pub(super) struct ItemAnswerTarget<'a> {
    pub task: &'a Task,
    pub question: &'a OperatorQuestionRecord,
    pub proposal_id: &'a str,
}

/// Aggregated side effects of applying an owner answer to one or more items.
#[derive(Default)]
pub(super) struct ItemAnswerEffect {
    pub minted_execution: bool,
    pub prerequisite_work_item_id: Option<String>,
    pub touched_work_item_ids: Vec<String>,
    pub dispatch_work_item_id: Option<String>,
    pub stopped_execution_ids: Vec<String>,
}

impl ItemAnswerEffect {
    pub(super) fn merge(&mut self, other: Self) {
        self.minted_execution |= other.minted_execution;
        if self.prerequisite_work_item_id.is_none() {
            self.prerequisite_work_item_id = other.prerequisite_work_item_id;
        }
        self.touched_work_item_ids.extend(other.touched_work_item_ids);
        if self.dispatch_work_item_id.is_none() {
            self.dispatch_work_item_id = other.dispatch_work_item_id;
        }
        self.stopped_execution_ids.extend(other.stopped_execution_ids);
    }
}

/// Apply the owner's answer to a single work item inside the answer
/// transaction: decision dispatch, bound `--on-answer` action, archive
/// disposition, and progression-grace waiver.
pub(super) fn apply_item_answer_in_tx(
    db: &WorkDb,
    pending: &mut PendingEvents,
    tx: &rusqlite::Transaction<'_>,
    target: ItemAnswerTarget<'_>,
    ctx: &ItemAnswerContext<'_>,
) -> Result<ItemAnswerEffect> {
    let ItemAnswerTarget {
        task,
        question,
        proposal_id,
    } = target;
    let mut effect = ItemAnswerEffect::default();
    let mut archive_reason = None;
    let ladder_question = ctx.is_canonical && crate::progression_ladder::is_ladder_question(tx, &question.question.id)?;
    let mismatch_attempt = if ctx.is_canonical {
        crate::conflict_mismatch::attempt_for_question(tx, &question.question.id)?
    } else {
        None
    };
    let attribution = crate::task_status_audit::WriteAttribution {
        actor: ctx.actor,
        provenance: ctx.provenance,
    };
    let timestamp = ctx.answered_at.format("%Y-%m-%d %H:%M UTC").to_string();
    match (ctx.chosen, &question.question.answer_type) {
        // The engine's own question when progression ran out of attempts.
        (OperatorAnswer::MultipleChoice { value }, OperatorAnswerType::MultipleChoice { .. }) if ladder_question => {
            let ladder_effect = crate::progression_ladder::answer_in_tx(
                pending,
                tx,
                task,
                &question.question,
                value,
                ctx.now,
                attribution,
            )?;
            archive_reason = ladder_effect.archive.then(|| value.clone());
        }
        (OperatorAnswer::MultipleChoice { value }, OperatorAnswerType::MultipleChoice { .. })
            if mismatch_attempt.is_some() =>
        {
            let mismatch_effect = crate::conflict_mismatch::answer_in_tx(
                pending,
                tx,
                task,
                &question.question,
                &crate::conflict_mismatch::Answer {
                    attempt_id: mismatch_attempt.as_deref().unwrap_or_default(),
                    choice: value,
                    pr_checker: ctx.pr_checker,
                    answered_at: ctx.answered_at,
                    restart: RestartOptions::new(ctx.now, ctx.suppress_start),
                },
                attribution,
            )?;
            effect.minted_execution = mismatch_effect.minted_execution;
            effect.touched_work_item_ids = mismatch_effect.touched;
            effect.dispatch_work_item_id = mismatch_effect.dispatch;
        }
        (OperatorAnswer::YesNo { value: true }, OperatorAnswerType::CreatePrerequisiteTask { .. })
            if question.question.answer_type.no_coherent_split().is_some() =>
        {
            let spec = question.question.answer_type.no_coherent_split().expect("guarded");
            let block = file_count_bypass_authorization_block(&question.question, spec, &timestamp);
            let restart = restart_after_answer_from(
                pending,
                tx,
                task,
                &question.question,
                &block,
                RestartOptions::new(ctx.now, ctx.suppress_start),
                attribution,
            )?;
            effect.minted_execution = restart.minted;
            effect.dispatch_work_item_id = restart.dispatch_work_item_id;
        }
        (OperatorAnswer::YesNo { value: true }, OperatorAnswerType::CreatePrerequisiteTask { name, brief, .. }) => {
            if ctx.is_canonical {
                let linked = crate::prerequisite_question::approve_in_tx(
                    pending,
                    tx,
                    task,
                    crate::prerequisite_question::Approval::builder()
                        .question(&question.question)
                        .proposed((name, brief))
                        .answered_at(ctx.answered_at)
                        .now(ctx.now)
                        .build(),
                    attribution,
                )?;
                effect.prerequisite_work_item_id = Some(linked.id);
            } else if let Some(prereq_id) = ctx.existing_prerequisite_id {
                crate::prerequisite_question::approve_existing_in_tx(
                    pending,
                    tx,
                    task,
                    crate::prerequisite_question::ExistingApproval {
                        question: &question.question,
                        existing_id: prereq_id,
                        answered_at: ctx.answered_at,
                        now: ctx.now,
                    },
                    attribution,
                )?;
            }
        }
        (OperatorAnswer::YesNo { value: true }, OperatorAnswerType::LinkPrerequisiteTask { work_item_id, .. }) => {
            let linked = crate::prerequisite_question::approve_existing_in_tx(
                pending,
                tx,
                task,
                crate::prerequisite_question::ExistingApproval {
                    question: &question.question,
                    existing_id: work_item_id,
                    answered_at: ctx.answered_at,
                    now: ctx.now,
                },
                attribution,
            )?;
            effect.prerequisite_work_item_id = Some(linked.id);
        }
        (OperatorAnswer::YesNo { value: true }, OperatorAnswerType::YesNo) => {
            let block = authorization_block(&question.question, &timestamp);
            let restart = restart_after_answer_from(
                pending,
                tx,
                task,
                &question.question,
                &block,
                RestartOptions::new(ctx.now, ctx.suppress_start),
                attribution,
            )?;
            effect.minted_execution = restart.minted;
            effect.dispatch_work_item_id = restart.dispatch_work_item_id;
        }
        (OperatorAnswer::MultipleChoice { value }, OperatorAnswerType::MultipleChoice { .. })
            if ctx.disposition == Some(ChoiceDisposition::Archive) =>
        {
            archive_reason = Some(value.clone());
        }
        (OperatorAnswer::PerItemChoice { choices }, OperatorAnswerType::PerItemChoice { .. })
            if ctx.is_canonical && crate::review_scope_gate::is_scope_gate_item(task) =>
        {
            db.answer_review_scope_gate_in_tx(
                &mut crate::review_scope_gate::ScopeGateTx {
                    pending,
                    tx,
                    pr_checker: ctx.pr_checker,
                    attribution,
                },
                task,
                &question.question,
                choices,
                ctx.now,
                ctx.answered_at,
            )?;
            archive_reason = Some("review scope-gate decision recorded".to_owned());
        }
        (OperatorAnswer::MultipleChoice { value }, OperatorAnswerType::MultipleChoice { .. })
            if ctx.disposition == Some(ChoiceDisposition::Park) =>
        {
            let block = choice_block(&question.question, value, &timestamp);
            effect.touched_work_item_ids = crate::operator_disposition::park_answer_in_tx(
                tx,
                pending,
                task,
                &question.question,
                &block,
                ctx.now,
                attribution,
            )?;
        }
        (OperatorAnswer::MultipleChoice { value }, OperatorAnswerType::MultipleChoice { .. }) => {
            let block = choice_block(&question.question, value, &timestamp);
            let restart = restart_after_answer_from(
                pending,
                tx,
                task,
                &question.question,
                &block,
                RestartOptions::new(ctx.now, ctx.suppress_start),
                attribution,
            )?;
            effect.minted_execution = restart.minted;
            effect.dispatch_work_item_id = restart.dispatch_work_item_id;
        }
        (
            OperatorAnswer::YesNo { value: false },
            OperatorAnswerType::CreatePrerequisiteTask {
                file_count_bypass: Some(spec),
                ..
            },
        ) if question.question.answer_type.no_authorizes_file_count_bypass() => {
            let block = file_count_bypass_authorization_block(&question.question, spec, &timestamp);
            let restart = restart_after_answer_from(
                pending,
                tx,
                task,
                &question.question,
                &block,
                RestartOptions::new(ctx.now, ctx.suppress_start),
                attribution,
            )?;
            effect.minted_execution = restart.minted;
            effect.dispatch_work_item_id = restart.dispatch_work_item_id;
        }
        (OperatorAnswer::YesNo { value: false }, _) => {
            let block = declined_block(&question.question, &timestamp);
            let restart = restart_after_answer_from(
                pending,
                tx,
                task,
                &question.question,
                &block,
                RestartOptions::new(ctx.now, ctx.suppress_start),
                attribution,
            )?;
            effect.minted_execution = restart.minted;
            effect.dispatch_work_item_id = restart.dispatch_work_item_id;
        }
        // `check_answer` above refuses every other pairing.
        (answer, answer_type) => anyhow::bail!("unhandled operator answer {answer:?} for {answer_type:?}"),
    }
    // A board change bound to the chosen answer is made here, or the answer is refused.
    let bound = crate::answer_actions::apply_bound_in_tx(
        db,
        pending,
        tx,
        crate::answer_actions::BoundAnswerInput {
            task,
            question,
            proposal_id,
            answer: ctx.chosen,
            actor: ctx.actor,
        },
    )?;
    effect.touched_work_item_ids.extend(bound.touched);
    effect.stopped_execution_ids.extend(bound.stopped_executions);

    if let Some(reason) = archive_reason {
        anyhow::ensure!(
            ctx.actor == LAST_STATUS_ACTOR_HUMAN,
            "only the owner can choose to archive an item"
        );
        db.update_task_in_tx(
            tx,
            pending,
            &task.id,
            WorkItemPatch::builder()
                .status("archived")
                .archived_reason(reason)
                .build(),
            crate::task_status_audit::WriteAttribution {
                actor: ctx.actor,
                provenance: Some(ctx.provenance.unwrap_or("operator_question_archive")),
            },
        )?;
    }
    crate::progression_events::waive_grace_after_answer(tx, &task.id, &question.question.execution_id)?;
    Ok(effect)
}

/// Apply the owner's answer to every item linked to `canonical_question`,
/// reusing [`apply_item_answer_in_tx`] with each linked item's own asking
/// execution and proposal context while keeping the canonical question id for
/// answer attribution.
pub(super) fn apply_answer_to_linked_items_in_tx(
    db: &WorkDb,
    pending: &mut PendingEvents,
    tx: &rusqlite::Transaction<'_>,
    canonical_question: &OperatorQuestionRecord,
    ctx: &ItemAnswerContext<'_>,
) -> Result<ItemAnswerEffect> {
    let mut stmt = tx.prepare(
        "SELECT id, work_item_id, execution_id, proposal_id
         FROM operator_question_links
         WHERE canonical_question_id = ?1 AND status = 'open'
         ORDER BY created_at ASC, id ASC",
    )?;
    let links: Vec<(String, String, String, String)> =
        collect_rows(stmt.query_map([&canonical_question.question.id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?)?;
    drop(stmt);

    let mut total = ItemAnswerEffect::default();
    if links.is_empty() {
        return Ok(total);
    }

    for (link_id, linked_item_id, linked_exec_id, linked_proposal_id) in links {
        tx.execute(
            "UPDATE operator_question_links SET status = 'answered', resolved_at = ?2 WHERE id = ?1",
            params![link_id, ctx.now],
        )?;
        let Some(linked_task) =
            query_task(tx, &linked_item_id)?.filter(|task| task.deleted_at.is_none() && !task.status.is_terminal())
        else {
            continue;
        };
        let mut linked_record = canonical_question.clone();
        linked_record.work_item_id = linked_task.id.clone();
        linked_record.question.execution_id = linked_exec_id;
        let item_effect = apply_item_answer_in_tx(
            db,
            pending,
            tx,
            ItemAnswerTarget {
                task: &linked_task,
                question: &linked_record,
                proposal_id: &linked_proposal_id,
            },
            ctx,
        )?;
        total.merge(item_effect);
        let mut updated = query_task(tx, &linked_task.id).require("task", &linked_task.id)?;
        project_for_work_item_updated(tx, &mut updated, "answer_operator_question");
        total.touched_work_item_ids.push(linked_task.id);
    }

    Ok(total)
}

/// Dismiss any open links attached to `canonical_question_id` when the
/// canonical question is dismissed.
pub(super) fn dismiss_linked_items_in_tx(
    pending: &mut PendingEvents,
    tx: &rusqlite::Transaction<'_>,
    canonical_question_id: &str,
    note: Option<&str>,
    actor: &str,
    provenance: Option<&str>,
    now: &str,
) -> Result<Vec<String>> {
    let mut stmt = tx.prepare(
        "SELECT id, work_item_id FROM operator_question_links
         WHERE canonical_question_id = ?1 AND status = 'open'",
    )?;
    let links: Vec<(String, String)> =
        collect_rows(stmt.query_map([canonical_question_id], |row| Ok((row.get(0)?, row.get(1)?)))?)?;
    drop(stmt);
    let mut touched = Vec::new();
    let basis = crate::task_status_audit::compose_basis("operator_question_dismissed", provenance);
    for (link_id, item_id) in links {
        tx.execute(
            "UPDATE operator_question_links
             SET status = 'withdrawn', withdrawn_reason = 'dismissed', resolved_at = ?2
             WHERE id = ?1",
            params![link_id, now],
        )?;
        let Some(task) =
            query_task(tx, &item_id)?.filter(|t| t.deleted_at.is_none() && t.status == TaskStatus::Blocked)
        else {
            continue;
        };
        if task.blocked_reason.as_deref() == Some("awaiting_operator_answer") {
            crate::task_status_audit::execute(
                tx,
                &basis,
                actor,
                "UPDATE tasks SET blocked_reason = 'question_dismissed', blocked_detail = ?2,
                 autostart = 0, last_status_actor = ?3, updated_at = ?4 WHERE id = ?1",
                params![task.id, note, actor, now],
            )?;
            let mut updated = query_task(tx, &task.id).require("task", &task.id)?;
            project_for_work_item_updated(tx, &mut updated, "dismiss_operator_question");
            stage_task_board_change(pending, tx, &task.id)?;
            touched.push(task.id);
        }
    }
    Ok(touched)
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_protocol::{
        CreateChoreInput, CreateExecutionInput, CreateProductInput, ExecutionKind, OperatorAnswer, OperatorAnswerType,
        OperatorChoiceOption, OperatorQuestion, OperatorQuestionStatus,
    };

    fn yes_no_question(text: &str) -> OperatorQuestion {
        OperatorQuestion {
            text: text.to_owned(),
            answer_type: OperatorAnswerType::YesNo,
            explanation: "Context:\nFour Linux build hosts need the sandbox script.\nYes:\nWork resumes.\nNo:\nWork \
                          stops."
                .to_owned(),
        }
    }

    fn open_test_db() -> (tempfile::TempDir, WorkDb) {
        let dir = tempfile::tempdir().unwrap();
        let db = WorkDb::open(dir.path().join("work.db")).unwrap();
        (dir, db)
    }

    fn create_parent_chore(db: &WorkDb, product_id: &str, name: &str, pr_url: &str) -> Task {
        let task = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(product_id)
                    .name(name)
                    .description("Parent chore")
                    .build(),
            )
            .unwrap();
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET pr_url = ?2 WHERE id = ?1", params![task.id, pr_url])
            .unwrap();
        task_row(db, &task.id)
    }

    fn seed_revision_with_exec(db: &WorkDb, product_id: &str, parent_id: &str, name: &str) -> (String, String) {
        let rev = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(product_id)
                    .name(name)
                    .description("Repair CI on the experiment PR")
                    .build(),
            )
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET kind = 'revision', parent_task_id = ?2 WHERE id = ?1",
                params![rev.id, parent_id],
            )
            .unwrap();
        let exec = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(rev.id.clone())
                    .kind(ExecutionKind::RevisionImplementation)
                    .build(),
            )
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET status = 'running' WHERE id = ?1",
                params![exec.id],
            )
            .unwrap();
        (rev.id, exec.id)
    }

    fn task_row(db: &WorkDb, id: &str) -> Task {
        query_task(&db.connect().unwrap(), id).unwrap().unwrap()
    }

    fn open_question_count(db: &WorkDb) -> i64 {
        db.connect()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM operator_questions WHERE status = 'open'",
                [],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn open_link_count(db: &WorkDb) -> i64 {
        db.connect()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM operator_question_links WHERE status = 'open'",
                [],
                |row| row.get(0),
            )
            .unwrap()
    }

    #[test]
    fn dedup_links_second_revision_on_same_parent_and_answering_one_resolves_both() {
        let (_dir, db) = open_test_db();
        let product = db
            .create_product(
                CreateProductInput::builder()
                    .name("mono")
                    .repo_remote_url("https://github.com/spinyfin/mono")
                    .build(),
            )
            .unwrap();
        let parent = create_parent_chore(
            &db,
            &product.id,
            "Experiment PR",
            "https://github.com/spinyfin/mono/pull/4034",
        );
        let (rev1, exec1) = seed_revision_with_exec(&db, &product.id, &parent.id, "CI repair 1");
        let (rev2, exec2) = seed_revision_with_exec(&db, &product.id, &parent.id, "CI repair 2");

        let q1 = yes_no_question("Copy sandbox.sh onto the four Linux build hosts?");
        let q2 = yes_no_question("Copy sandbox.sh to four Linux build hosts?");

        crate::pr_flow::insert_question(&db.connect().unwrap(), &exec1, "prop_1", &q1).unwrap();
        db.record_worker_awaiting_operator_answer(&exec1, "blocked", &q1)
            .unwrap();
        assert_eq!(open_question_count(&db), 1);
        assert_eq!(open_link_count(&db), 0);

        crate::pr_flow::insert_question(&db.connect().unwrap(), &exec2, "prop_2", &q2).unwrap();
        db.record_worker_awaiting_operator_answer(&exec2, "blocked", &q2)
            .unwrap();
        assert_eq!(
            open_question_count(&db),
            1,
            "second revision must not open a second question"
        );
        assert_eq!(
            open_link_count(&db),
            1,
            "second revision must link to the existing question"
        );

        let rev1_row = task_row(&db, &rev1);
        let rev2_row = task_row(&db, &rev2);
        assert!(rev1_row.operator_question.is_some());
        assert!(rev2_row.operator_question.is_none());
        assert_eq!(rev1_row.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
        assert_eq!(rev2_row.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
        assert!(
            rev2_row
                .blocked_detail
                .as_deref()
                .is_some_and(|detail| detail.contains("CI repair 1")),
            "linked item blocked_detail should point to the canonical item holding the question: {:?}",
            rev2_row.blocked_detail
        );

        let outcome = db
            .answer_operator_question(&rev1, OperatorAnswer::YesNo { value: true })
            .unwrap();
        assert!(outcome.touched_work_item_ids.contains(&rev2));
        assert_eq!(open_question_count(&db), 0);
        assert_eq!(open_link_count(&db), 0);

        let rev1_after = task_row(&db, &rev1);
        let rev2_after = task_row(&db, &rev2);
        assert_ne!(rev1_after.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
        assert_ne!(rev2_after.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
        assert!(rev1_after.description.contains("Repo owner approval"));
        assert!(rev2_after.description.contains("Repo owner approval"));
    }

    #[test]
    fn answering_via_linked_item_id_resolves_both() {
        let (_dir, db) = open_test_db();
        let product = db
            .create_product(
                CreateProductInput::builder()
                    .name("mono")
                    .repo_remote_url("https://github.com/spinyfin/mono")
                    .build(),
            )
            .unwrap();
        let parent = create_parent_chore(
            &db,
            &product.id,
            "Experiment PR",
            "https://github.com/spinyfin/mono/pull/4034",
        );
        let (rev1, exec1) = seed_revision_with_exec(&db, &product.id, &parent.id, "Rev 1");
        let (rev2, exec2) = seed_revision_with_exec(&db, &product.id, &parent.id, "Rev 2");

        let q = yes_no_question("Copy sandbox.sh onto the four Linux build hosts?");
        crate::pr_flow::insert_question(&db.connect().unwrap(), &exec1, "prop_1", &q).unwrap();
        db.record_worker_awaiting_operator_answer(&exec1, "blocked", &q)
            .unwrap();
        crate::pr_flow::insert_question(&db.connect().unwrap(), &exec2, "prop_2", &q).unwrap();
        db.record_worker_awaiting_operator_answer(&exec2, "blocked", &q)
            .unwrap();

        let outcome = db
            .answer_operator_question(&rev2, OperatorAnswer::YesNo { value: true })
            .unwrap();
        assert!(outcome.touched_work_item_ids.contains(&rev2));
        assert_eq!(
            db.list_operator_questions(&rev1).unwrap()[0].status,
            OperatorQuestionStatus::Answered
        );
        assert_ne!(
            task_row(&db, &rev2).blocked_reason.as_deref(),
            Some("awaiting_operator_answer")
        );
    }

    #[test]
    fn dedup_does_not_merge_different_causes_or_different_prs() {
        let (_dir, db) = open_test_db();
        let product = db
            .create_product(
                CreateProductInput::builder()
                    .name("mono")
                    .repo_remote_url("https://github.com/spinyfin/mono")
                    .build(),
            )
            .unwrap();
        let parent1 = create_parent_chore(
            &db,
            &product.id,
            "PR 4034",
            "https://github.com/spinyfin/mono/pull/4034",
        );
        let parent2 = create_parent_chore(
            &db,
            &product.id,
            "PR 4035",
            "https://github.com/spinyfin/mono/pull/4035",
        );
        let (_rev1, exec1) = seed_revision_with_exec(&db, &product.id, &parent1.id, "Rev 1");
        let (_rev2, exec2) = seed_revision_with_exec(&db, &product.id, &parent1.id, "Rev 2");
        let (_rev3, exec3) = seed_revision_with_exec(&db, &product.id, &parent2.id, "Rev 3");

        let q1 = yes_no_question("Copy sandbox.sh onto the four Linux build hosts?");
        let q_diff = yes_no_question("Drop the legacy CI configuration file?");

        crate::pr_flow::insert_question(&db.connect().unwrap(), &exec1, "prop_1", &q1).unwrap();
        db.record_worker_awaiting_operator_answer(&exec1, "blocked", &q1)
            .unwrap();

        // Different blocking cause on the same parent -> separate question.
        crate::pr_flow::insert_question(&db.connect().unwrap(), &exec2, "prop_2", &q_diff).unwrap();
        db.record_worker_awaiting_operator_answer(&exec2, "blocked", &q_diff)
            .unwrap();

        // Same blocking cause on a different PR/parent -> separate question.
        crate::pr_flow::insert_question(&db.connect().unwrap(), &exec3, "prop_3", &q1).unwrap();
        db.record_worker_awaiting_operator_answer(&exec3, "blocked", &q1)
            .unwrap();

        assert_eq!(open_question_count(&db), 3);
        assert_eq!(open_link_count(&db), 0);
    }

    #[test]
    fn dismissing_canonical_question_dismisses_linked_item() {
        let (_dir, db) = open_test_db();
        let product = db
            .create_product(
                CreateProductInput::builder()
                    .name("mono")
                    .repo_remote_url("https://github.com/spinyfin/mono")
                    .build(),
            )
            .unwrap();
        let parent = create_parent_chore(
            &db,
            &product.id,
            "Experiment PR",
            "https://github.com/spinyfin/mono/pull/4034",
        );
        let (rev1, exec1) = seed_revision_with_exec(&db, &product.id, &parent.id, "Rev 1");
        let (rev2, exec2) = seed_revision_with_exec(&db, &product.id, &parent.id, "Rev 2");

        let q = OperatorQuestion {
            text: "Copy sandbox.sh onto the four Linux build hosts or park?".into(),
            answer_type: OperatorAnswerType::multiple_choice(vec![
                OperatorChoiceOption::resume("Copy and resume"),
                OperatorChoiceOption::park("Park it"),
            ]),
            explanation: "Context:\nChoose one.".into(),
        };
        crate::pr_flow::insert_question(&db.connect().unwrap(), &exec1, "prop_1", &q).unwrap();
        db.record_worker_awaiting_operator_answer(&exec1, "blocked", &q)
            .unwrap();
        crate::pr_flow::insert_question(&db.connect().unwrap(), &exec2, "prop_2", &q).unwrap();
        db.record_worker_awaiting_operator_answer(&exec2, "blocked", &q)
            .unwrap();

        db.dismiss_operator_question_from(&rev1, None, Some("Handled separately"), "human", None)
            .unwrap();
        assert_eq!(open_question_count(&db), 0);
        assert_eq!(open_link_count(&db), 0);
        assert_eq!(
            task_row(&db, &rev1).blocked_reason.as_deref(),
            Some("question_dismissed")
        );
        assert_eq!(
            task_row(&db, &rev2).blocked_reason.as_deref(),
            Some("question_dismissed")
        );
    }

    #[test]
    fn dedup_rejects_different_filenames_hosts_and_dispositions() {
        let (_dir, db) = open_test_db();
        let product = db
            .create_product(
                CreateProductInput::builder()
                    .name("mono")
                    .repo_remote_url("https://github.com/spinyfin/mono")
                    .build(),
            )
            .unwrap();
        let parent = create_parent_chore(
            &db,
            &product.id,
            "Experiment PR",
            "https://github.com/spinyfin/mono/pull/4034",
        );

        // Different filenames on identical phrasing must not merge.
        let (_r1, e1) = seed_revision_with_exec(&db, &product.id, &parent.id, "Rev 1");
        let (_r2, e2) = seed_revision_with_exec(&db, &product.id, &parent.id, "Rev 2");
        let q_sandbox = yes_no_question("Copy sandbox.sh onto the four Linux build hosts?");
        let q_cleanup = yes_no_question("Copy cleanup.sh onto the four Linux build hosts?");
        crate::pr_flow::insert_question(&db.connect().unwrap(), &e1, "prop_1", &q_sandbox).unwrap();
        db.record_worker_awaiting_operator_answer(&e1, "blocked", &q_sandbox)
            .unwrap();
        crate::pr_flow::insert_question(&db.connect().unwrap(), &e2, "prop_2", &q_cleanup).unwrap();
        db.record_worker_awaiting_operator_answer(&e2, "blocked", &q_cleanup)
            .unwrap();
        assert_eq!(open_question_count(&db), 2);
        assert_eq!(open_link_count(&db), 0);

        // Different host names must not merge.
        let (_r3, e3) = seed_revision_with_exec(&db, &product.id, &parent.id, "Rev 3");
        let (_r4, e4) = seed_revision_with_exec(&db, &product.id, &parent.id, "Rev 4");
        let q_hosts_a = yes_no_question("Copy sandbox.sh onto build-host-1 and build-host-2?");
        let q_hosts_b = yes_no_question("Copy sandbox.sh onto build-host-3 and build-host-4?");
        crate::pr_flow::insert_question(&db.connect().unwrap(), &e3, "prop_3", &q_hosts_a).unwrap();
        db.record_worker_awaiting_operator_answer(&e3, "blocked", &q_hosts_a)
            .unwrap();
        crate::pr_flow::insert_question(&db.connect().unwrap(), &e4, "prop_4", &q_hosts_b).unwrap();
        db.record_worker_awaiting_operator_answer(&e4, "blocked", &q_hosts_b)
            .unwrap();
        assert_eq!(open_question_count(&db), 4);
        assert_eq!(open_link_count(&db), 0);

        // Identical MultipleChoice labels with different dispositions must not merge.
        let (_r5, e5) = seed_revision_with_exec(&db, &product.id, &parent.id, "Rev 5");
        let (_r6, e6) = seed_revision_with_exec(&db, &product.id, &parent.id, "Rev 6");
        let mc_park = OperatorQuestion {
            text: "How should we handle the failing build host check?".into(),
            answer_type: OperatorAnswerType::multiple_choice(vec![
                OperatorChoiceOption::resume("Retry now"),
                OperatorChoiceOption::park("Hold off"),
            ]),
            explanation: "Context:\nChoose.".into(),
        };
        let mc_archive = OperatorQuestion {
            text: "How should we handle the failing build host check?".into(),
            answer_type: OperatorAnswerType::multiple_choice(vec![
                OperatorChoiceOption::resume("Retry now"),
                OperatorChoiceOption::archive("Hold off"),
            ]),
            explanation: "Context:\nChoose.".into(),
        };
        crate::pr_flow::insert_question(&db.connect().unwrap(), &e5, "prop_5", &mc_park).unwrap();
        db.record_worker_awaiting_operator_answer(&e5, "blocked", &mc_park)
            .unwrap();
        crate::pr_flow::insert_question(&db.connect().unwrap(), &e6, "prop_6", &mc_archive).unwrap();
        db.record_worker_awaiting_operator_answer(&e6, "blocked", &mc_archive)
            .unwrap();
        assert_eq!(open_question_count(&db), 6);
        assert_eq!(open_link_count(&db), 0);
    }

    #[test]
    fn swapped_source_and_destination_are_not_the_same_cause() {
        assert!(!same_question_text_cause(
            "Copy sandbox.sh from build-1 to build-2?",
            "Copy sandbox.sh from build-2 to build-1?",
        ));
        assert!(!same_question_text_cause("Merge A into B?", "Merge B into A?"));
        assert!(same_question_text_cause(
            "Copy sandbox.sh onto the four Linux build hosts?",
            "Copy sandbox.sh to four Linux build hosts?",
        ));
    }

    #[test]
    fn dedup_does_not_merge_swapped_source_and_destination() {
        let (_dir, db) = open_test_db();
        let product = db
            .create_product(
                CreateProductInput::builder()
                    .name("mono")
                    .repo_remote_url("https://github.com/spinyfin/mono")
                    .build(),
            )
            .unwrap();
        let parent = create_parent_chore(
            &db,
            &product.id,
            "Experiment PR",
            "https://github.com/spinyfin/mono/pull/4034",
        );
        let (_rev1, exec1) = seed_revision_with_exec(&db, &product.id, &parent.id, "Copy A to B");
        let (_rev2, exec2) = seed_revision_with_exec(&db, &product.id, &parent.id, "Copy B to A");

        let q_forward = yes_no_question("Copy sandbox.sh from build-1 to build-2?");
        let q_reverse = yes_no_question("Copy sandbox.sh from build-2 to build-1?");
        crate::pr_flow::insert_question(&db.connect().unwrap(), &exec1, "prop_1", &q_forward).unwrap();
        db.record_worker_awaiting_operator_answer(&exec1, "blocked", &q_forward)
            .unwrap();
        crate::pr_flow::insert_question(&db.connect().unwrap(), &exec2, "prop_2", &q_reverse).unwrap();
        db.record_worker_awaiting_operator_answer(&exec2, "blocked", &q_reverse)
            .unwrap();

        assert_eq!(
            open_question_count(&db),
            2,
            "reversed copy direction must open a second question"
        );
        assert_eq!(open_link_count(&db), 0);
    }

    fn submit_run_done_proposal(
        db: &WorkDb,
        work_item_id: &str,
        execution_id: &str,
        outcome: boss_protocol::RunDoneOutcome,
        question: Option<OperatorQuestion>,
        key: &str,
    ) {
        let payload = serde_json::to_string(&boss_protocol::RunDoneProposalPayload {
            outcome,
            summary: "Blocked on host setup.".into(),
            question,
            queue_ci_evidence: None,
            superseded_by: None,
        })
        .unwrap();
        let res = db
            .submit_worker_proposal(SubmitWorkerProposalInput {
                execution_id,
                work_item_id,
                kind: boss_protocol::ProposalKind::RunDone,
                payload_json: &payload,
                idempotency_key: key,
            })
            .unwrap()
            .unwrap_or_else(|e| panic!("proposal rejected: {e:?}"));
        assert_eq!(
            res.proposal.state,
            boss_protocol::ProposalState::Applied,
            "{:?}",
            res.proposal.decision_reason
        );
    }

    #[test]
    fn proposal_apply_path_dedups_and_canonical_archive_promotes_and_repoints() {
        let (_dir, db) = open_test_db();
        let product = db
            .create_product(
                CreateProductInput::builder()
                    .name("mono")
                    .repo_remote_url("https://github.com/spinyfin/mono")
                    .build(),
            )
            .unwrap();
        let parent = create_parent_chore(
            &db,
            &product.id,
            "Experiment PR",
            "https://github.com/spinyfin/mono/pull/4034",
        );
        let (rev1, exec1) = seed_revision_with_exec(&db, &product.id, &parent.id, "Rev 1");
        let (rev2, exec2) = seed_revision_with_exec(&db, &product.id, &parent.id, "Rev 2");
        let (rev3, exec3) = seed_revision_with_exec(&db, &product.id, &parent.id, "Rev 3");
        let q = yes_no_question("Copy sandbox.sh onto the four Linux build hosts?");

        submit_run_done_proposal(
            &db,
            &rev1,
            &exec1,
            boss_protocol::RunDoneOutcome::Blocked,
            Some(q.clone()),
            "d1",
        );
        db.record_worker_awaiting_operator_answer(&exec1, "blocked", &q)
            .unwrap();
        submit_run_done_proposal(
            &db,
            &rev2,
            &exec2,
            boss_protocol::RunDoneOutcome::Blocked,
            Some(q.clone()),
            "d2",
        );
        db.record_worker_awaiting_operator_answer(&exec2, "blocked", &q)
            .unwrap();
        submit_run_done_proposal(
            &db,
            &rev3,
            &exec3,
            boss_protocol::RunDoneOutcome::Blocked,
            Some(q.clone()),
            "d3",
        );
        db.record_worker_awaiting_operator_answer(&exec3, "blocked", &q)
            .unwrap();

        assert_eq!(open_question_count(&db), 1);
        assert_eq!(open_link_count(&db), 2);

        // Archive canonical item -> rev2 is promoted, rev3 is re-pointed to rev2.
        db.update_task(
            &rev1,
            WorkItemPatch::builder()
                .status("archived")
                .archived_reason("no longer needed")
                .build(),
            "human",
        )
        .unwrap();

        assert_eq!(open_question_count(&db), 1);
        assert_eq!(open_link_count(&db), 1);
        let rev2_row = task_row(&db, &rev2);
        let rev3_row = task_row(&db, &rev3);
        assert!(
            rev2_row.operator_question.is_some(),
            "rev2 must be promoted to own an open question"
        );
        assert_eq!(rev2_row.blocked_detail.as_deref(), Some(q.text.as_str()));
        assert!(rev3_row.operator_question.is_none());
        assert!(
            rev3_row.blocked_detail.as_deref().is_some_and(|d| d.contains("Rev 2")),
            "rev3 blocked_detail must re-point to promoted rev2: {:?}",
            rev3_row.blocked_detail
        );

        // Answering rev2 resolves both rev2 and rev3.
        let outcome = db
            .answer_operator_question(&rev2, OperatorAnswer::YesNo { value: true })
            .unwrap();
        assert!(outcome.touched_work_item_ids.contains(&rev3));
        assert_eq!(open_question_count(&db), 0);
        assert_eq!(open_link_count(&db), 0);
        assert_ne!(
            task_row(&db, &rev2).blocked_reason.as_deref(),
            Some("awaiting_operator_answer")
        );
        assert_ne!(
            task_row(&db, &rev3).blocked_reason.as_deref(),
            Some("awaiting_operator_answer")
        );
    }

    #[test]
    fn canonical_status_edit_and_run_done_redeclare_and_withdraw_promote_linked_item() {
        let (_dir, db) = open_test_db();
        let product = db
            .create_product(
                CreateProductInput::builder()
                    .name("mono")
                    .repo_remote_url("https://github.com/spinyfin/mono")
                    .build(),
            )
            .unwrap();
        let q = yes_no_question("Copy sandbox.sh onto the four Linux build hosts?");

        // 1. Canonical status-edited back to todo.
        let p1 = create_parent_chore(&db, &product.id, "PR 1", "https://github.com/spinyfin/mono/pull/4101");
        let (r1a, e1a) = seed_revision_with_exec(&db, &product.id, &p1.id, "R1a");
        let (r1b, e1b) = seed_revision_with_exec(&db, &product.id, &p1.id, "R1b");
        submit_run_done_proposal(
            &db,
            &r1a,
            &e1a,
            boss_protocol::RunDoneOutcome::Blocked,
            Some(q.clone()),
            "k1a",
        );
        db.record_worker_awaiting_operator_answer(&e1a, "blocked", &q).unwrap();
        submit_run_done_proposal(
            &db,
            &r1b,
            &e1b,
            boss_protocol::RunDoneOutcome::Blocked,
            Some(q.clone()),
            "k1b",
        );
        db.record_worker_awaiting_operator_answer(&e1b, "blocked", &q).unwrap();
        db.update_task(&r1a, WorkItemPatch::builder().status("todo").build(), "human")
            .unwrap();
        assert!(task_row(&db, &r1b).operator_question.is_some());
        db.answer_operator_question(&r1b, OperatorAnswer::YesNo { value: true })
            .unwrap();
        assert_ne!(
            task_row(&db, &r1b).blocked_reason.as_deref(),
            Some("awaiting_operator_answer")
        );

        // 2. Canonical run_done re-declared (superseding canonical question).
        let p2 = create_parent_chore(&db, &product.id, "PR 2", "https://github.com/spinyfin/mono/pull/4102");
        let (r2a, e2a) = seed_revision_with_exec(&db, &product.id, &p2.id, "R2a");
        let (r2b, e2b) = seed_revision_with_exec(&db, &product.id, &p2.id, "R2b");
        submit_run_done_proposal(
            &db,
            &r2a,
            &e2a,
            boss_protocol::RunDoneOutcome::Blocked,
            Some(q.clone()),
            "k2a",
        );
        submit_run_done_proposal(
            &db,
            &r2b,
            &e2b,
            boss_protocol::RunDoneOutcome::Blocked,
            Some(q.clone()),
            "k2b",
        );
        db.record_worker_awaiting_operator_answer(&e2b, "blocked", &q).unwrap();
        // Re-declare canonical execution as delivered without a question.
        submit_run_done_proposal(&db, &r2a, &e2a, boss_protocol::RunDoneOutcome::Delivered, None, "k2a-2");
        assert!(task_row(&db, &r2b).operator_question.is_some());
        db.answer_operator_question(&r2b, OperatorAnswer::YesNo { value: true })
            .unwrap();
        assert_ne!(
            task_row(&db, &r2b).blocked_reason.as_deref(),
            Some("awaiting_operator_answer")
        );

        // 3. Canonical withdrawn through pr_flow::withdraw_questions.
        let p3 = create_parent_chore(&db, &product.id, "PR 3", "https://github.com/spinyfin/mono/pull/4103");
        let (r3a, e3a) = seed_revision_with_exec(&db, &product.id, &p3.id, "R3a");
        let (r3b, e3b) = seed_revision_with_exec(&db, &product.id, &p3.id, "R3b");
        submit_run_done_proposal(
            &db,
            &r3a,
            &e3a,
            boss_protocol::RunDoneOutcome::Blocked,
            Some(q.clone()),
            "k3a",
        );
        db.record_worker_awaiting_operator_answer(&e3a, "blocked", &q).unwrap();
        submit_run_done_proposal(
            &db,
            &r3b,
            &e3b,
            boss_protocol::RunDoneOutcome::Blocked,
            Some(q.clone()),
            "k3b",
        );
        db.record_worker_awaiting_operator_answer(&e3b, "blocked", &q).unwrap();
        crate::pr_flow::withdraw_questions(&db.connect().unwrap(), &r3a, "restarted_without_answer").unwrap();
        assert!(task_row(&db, &r3b).operator_question.is_some());
        db.answer_operator_question(&r3b, OperatorAnswer::YesNo { value: true })
            .unwrap();
        assert_ne!(
            task_row(&db, &r3b).blocked_reason.as_deref(),
            Some("awaiting_operator_answer")
        );
    }

    #[test]
    fn linked_run_done_redeclare_withdraws_link_without_affecting_canonical() {
        let (_dir, db) = open_test_db();
        let product = db
            .create_product(
                CreateProductInput::builder()
                    .name("mono")
                    .repo_remote_url("https://github.com/spinyfin/mono")
                    .build(),
            )
            .unwrap();
        let parent = create_parent_chore(&db, &product.id, "PR", "https://github.com/spinyfin/mono/pull/4104");
        let (rev1, exec1) = seed_revision_with_exec(&db, &product.id, &parent.id, "Rev 1");
        let (rev2, exec2) = seed_revision_with_exec(&db, &product.id, &parent.id, "Rev 2");
        let q = yes_no_question("Copy sandbox.sh onto the four Linux build hosts?");

        submit_run_done_proposal(
            &db,
            &rev1,
            &exec1,
            boss_protocol::RunDoneOutcome::Blocked,
            Some(q.clone()),
            "l1",
        );
        db.record_worker_awaiting_operator_answer(&exec1, "blocked", &q)
            .unwrap();
        submit_run_done_proposal(
            &db,
            &rev2,
            &exec2,
            boss_protocol::RunDoneOutcome::Blocked,
            Some(q.clone()),
            "l2",
        );
        assert_eq!(open_question_count(&db), 1);
        assert_eq!(open_link_count(&db), 1);

        submit_run_done_proposal(
            &db,
            &rev2,
            &exec2,
            boss_protocol::RunDoneOutcome::Delivered,
            None,
            "l2-redeclare",
        );
        assert_eq!(open_question_count(&db), 1);
        assert_eq!(open_link_count(&db), 0);
    }

    #[test]
    fn answering_multiple_choice_park_parks_canonical_and_linked_items() {
        let (_dir, db) = open_test_db();
        let product = db
            .create_product(
                CreateProductInput::builder()
                    .name("mono")
                    .repo_remote_url("https://github.com/spinyfin/mono")
                    .build(),
            )
            .unwrap();
        let parent = create_parent_chore(&db, &product.id, "PR", "https://github.com/spinyfin/mono/pull/4105");
        let (rev1, exec1) = seed_revision_with_exec(&db, &product.id, &parent.id, "Rev 1");
        let (rev2, exec2) = seed_revision_with_exec(&db, &product.id, &parent.id, "Rev 2");
        let q = OperatorQuestion {
            text: "Copy sandbox.sh onto the four Linux build hosts or park?".into(),
            answer_type: OperatorAnswerType::multiple_choice(vec![
                OperatorChoiceOption::resume("Copy and resume"),
                OperatorChoiceOption::park("Park it"),
            ]),
            explanation: "Context:\nChoose one.".into(),
        };
        submit_run_done_proposal(
            &db,
            &rev1,
            &exec1,
            boss_protocol::RunDoneOutcome::Blocked,
            Some(q.clone()),
            "p1",
        );
        db.record_worker_awaiting_operator_answer(&exec1, "blocked", &q)
            .unwrap();
        submit_run_done_proposal(
            &db,
            &rev2,
            &exec2,
            boss_protocol::RunDoneOutcome::Blocked,
            Some(q.clone()),
            "p2",
        );
        db.record_worker_awaiting_operator_answer(&exec2, "blocked", &q)
            .unwrap();

        let outcome = db
            .answer_operator_question(
                &rev1,
                OperatorAnswer::MultipleChoice {
                    value: "Park it".into(),
                },
            )
            .unwrap();
        assert!(outcome.touched_work_item_ids.contains(&rev2));
        assert_eq!(open_question_count(&db), 0);
        assert_eq!(open_link_count(&db), 0);
        assert!(task_row(&db, &parent.id).parked_at.is_some());
        assert_ne!(
            task_row(&db, &rev1).blocked_reason.as_deref(),
            Some("awaiting_operator_answer")
        );
        assert_ne!(
            task_row(&db, &rev2).blocked_reason.as_deref(),
            Some("awaiting_operator_answer")
        );
    }

    #[test]
    fn finding_confirmation_questions_on_two_revisions_of_same_pr_stay_separate() {
        let (_dir, db) = open_test_db();
        let product = db
            .create_product(
                CreateProductInput::builder()
                    .name("mono")
                    .repo_remote_url("https://github.com/spinyfin/mono")
                    .build(),
            )
            .unwrap();
        let parent = create_parent_chore(&db, &product.id, "PR", "https://github.com/spinyfin/mono/pull/4106");
        let (rev1, exec1) = seed_revision_with_exec(&db, &product.id, &parent.id, "Rev 1");
        let (rev2, exec2) = seed_revision_with_exec(&db, &product.id, &parent.id, "Rev 2");

        // Seed an owed high-severity rejection on each revision.
        for (rev, fid) in [(&rev1, "F1"), (&rev2, "F2")] {
            db.connect()
                .unwrap()
                .execute(
                    "INSERT INTO pr_review_finding_dispositions
                     (id, proposal_id, work_item_id, finding_id, severity, disposition, evidence,
                      triggered_confirmation, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, 'high', 'rejected_premise', 'checked `foo.rs:1`', 1, '1', '1')",
                    params![format!("disp_{fid}"), format!("prop_{fid}"), rev, fid],
                )
                .unwrap();
        }

        // Raise engine finding-confirmation decision for both revisions.
        {
            let conn = db.connect().unwrap();
            let q1 = crate::finding_confirmation::raise_engine_decision_in_tx(
                &conn,
                &exec1,
                "engine:finding_confirmation:1",
                None,
            )
            .unwrap();
            assert!(q1.is_some());
            let q2 = crate::finding_confirmation::raise_engine_decision_in_tx(
                &conn,
                &exec2,
                "engine:finding_confirmation:2",
                None,
            )
            .unwrap();
            assert!(q2.is_some());
        }

        assert_eq!(open_question_count(&db), 2, "finding confirmations must not dedup");
        assert_eq!(open_link_count(&db), 0);
        assert!(task_row(&db, &rev1).operator_question.is_some());
        assert!(task_row(&db, &rev2).operator_question.is_some());

        let linked_count: i64 = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM pr_review_finding_dispositions WHERE confirmation_question_id IS NOT NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(linked_count, 2);
    }

    #[test]
    fn linked_progression_questions_apply_distinct_item_local_bound_actions() {
        let (_dir, db) = open_test_db();
        let product = db
            .create_product(
                CreateProductInput::builder()
                    .name("mono")
                    .repo_remote_url("https://github.com/spinyfin/mono")
                    .build(),
            )
            .unwrap();
        let parent = create_parent_chore(&db, &product.id, "PR", "https://github.com/spinyfin/mono/pull/4107");
        let (rev1, w1) = seed_revision_with_exec(&db, &product.id, &parent.id, "Rev 1");
        let (rev2, w2) = seed_revision_with_exec(&db, &product.id, &parent.id, "Rev 2");
        for w in [&w1, &w2] {
            db.connect()
                .unwrap()
                .execute("UPDATE work_executions SET status = 'failed' WHERE id = ?1", params![w])
                .unwrap();
        }

        // Create two progression runs (one on rev1, one on rev2) with distinct item-local bound actions.
        let prog1 = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(rev1.clone())
                    .kind(ExecutionKind::Progression)
                    .build(),
            )
            .unwrap();
        let prog2 = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(rev2.clone())
                    .kind(ExecutionKind::Progression)
                    .build(),
            )
            .unwrap();
        for prog_id in [&prog1.id, &prog2.id] {
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE work_executions SET status = 'running' WHERE id = ?1",
                    params![prog_id],
                )
                .unwrap();
            db.capture_progression_neighbourhood(prog_id).unwrap();
        }

        let q = yes_no_question("Copy sandbox.sh onto the four Linux build hosts?");
        for (prog_id, rev, key) in [(&prog1.id, &rev1, "ba1"), (&prog2.id, &rev2, "ba2")] {
            let action = boss_protocol::OwnerAction::parse(&format!("set-priority {rev} high")).unwrap();
            let payload = serde_json::json!({
                "outcome": "blocked",
                "summary": "Needs host script and priority bump.",
                "criterion": "1",
                "question": q,
                "answer_actions": [{"answer": "yes", "action": action}]
            })
            .to_string();
            let res = db
                .submit_worker_proposal(SubmitWorkerProposalInput {
                    execution_id: prog_id,
                    work_item_id: rev,
                    kind: boss_protocol::ProposalKind::RunDone,
                    payload_json: &payload,
                    idempotency_key: key,
                })
                .unwrap()
                .unwrap_or_else(|e| panic!("progression proposal rejected: {e:?}"));
            assert_eq!(
                res.proposal.state,
                boss_protocol::ProposalState::Applied,
                "{:?}",
                res.proposal.decision_reason
            );
            db.finish_progression_declared(prog_id).unwrap();
        }

        assert_eq!(open_question_count(&db), 1);
        assert_eq!(open_link_count(&db), 1);
        assert_eq!(task_row(&db, &rev1).priority, "medium");
        assert_eq!(task_row(&db, &rev2).priority, "medium");

        let outcome = db
            .answer_operator_question(&rev1, OperatorAnswer::YesNo { value: true })
            .unwrap();
        assert!(outcome.touched_work_item_ids.contains(&rev2));
        assert_eq!(
            task_row(&db, &rev1).priority,
            "high",
            "canonical bound action must apply"
        );
        assert_eq!(task_row(&db, &rev2).priority, "high", "linked bound action must apply");
    }

    #[test]
    fn mixed_progression_and_worker_participants_keep_own_restart_paths_in_both_orders() {
        let (_dir, db) = open_test_db();
        let product = db
            .create_product(
                CreateProductInput::builder()
                    .name("mono")
                    .repo_remote_url("https://github.com/spinyfin/mono")
                    .build(),
            )
            .unwrap();
        let q = yes_no_question("Copy sandbox.sh onto the four Linux build hosts?");

        for progression_first in [true, false] {
            let (parent_name, pr) = if progression_first {
                ("PR prog-first", "https://github.com/spinyfin/mono/pull/4108")
            } else {
                ("PR worker-first", "https://github.com/spinyfin/mono/pull/4109")
            };
            let parent = create_parent_chore(&db, &product.id, parent_name, pr);
            let suffix = if progression_first {
                "prog-first"
            } else {
                "worker-first"
            };
            let (prog_rev, prog_prior_exec) =
                seed_revision_with_exec(&db, &product.id, &parent.id, &format!("Prog Rev {suffix}"));
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE work_executions SET status = 'failed' WHERE id = ?1",
                    params![prog_prior_exec],
                )
                .unwrap();
            let (worker_rev, worker_exec) =
                seed_revision_with_exec(&db, &product.id, &parent.id, &format!("Worker Rev {suffix}"));

            // Give the worker execution a distinct preferred workspace.
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE work_executions SET preferred_workspace_id = 'ws-worker-own' WHERE id = ?1",
                    params![worker_exec],
                )
                .unwrap();

            // Put prog_rev in a blocked state before progression parks it on a question.
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE tasks SET status = 'blocked', blocked_reason = 'worker_failed', autostart = 0 WHERE id = ?1",
                    params![prog_rev],
                )
                .unwrap();
            let prog_exec = db
                .create_execution(
                    CreateExecutionInput::builder()
                        .work_item_id(prog_rev.clone())
                        .kind(ExecutionKind::Progression)
                        .build(),
                )
                .unwrap();
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE work_executions SET status = 'running' WHERE id = ?1",
                    params![prog_exec.id],
                )
                .unwrap();
            db.capture_progression_neighbourhood(&prog_exec.id).unwrap();

            let ask_prog = || {
                let payload = serde_json::json!({
                    "outcome": "blocked",
                    "summary": "Needs host script.",
                    "criterion": "3",
                    "question": q,
                })
                .to_string();
                let res = db
                    .submit_worker_proposal(SubmitWorkerProposalInput {
                        execution_id: &prog_exec.id,
                        work_item_id: &prog_rev,
                        kind: boss_protocol::ProposalKind::RunDone,
                        payload_json: &payload,
                        idempotency_key: "mix-prog",
                    })
                    .unwrap()
                    .unwrap();
                assert_eq!(res.proposal.state, boss_protocol::ProposalState::Applied);
                db.finish_progression_declared(&prog_exec.id).unwrap();
            };
            let ask_worker = || {
                submit_run_done_proposal(
                    &db,
                    &worker_rev,
                    &worker_exec,
                    boss_protocol::RunDoneOutcome::Blocked,
                    Some(q.clone()),
                    "mix-worker",
                );
                db.record_worker_awaiting_operator_answer(&worker_exec, "blocked", &q)
                    .unwrap();
            };

            let canonical_item = if progression_first {
                ask_prog();
                ask_worker();
                &prog_rev
            } else {
                ask_worker();
                ask_prog();
                &worker_rev
            };

            db.answer_operator_question(canonical_item, OperatorAnswer::YesNo { value: true })
                .unwrap();

            // Worker item must take the worker restart path: status = todo, autostart = true,
            // with a newly minted/queued execution inheriting its own preferred_workspace_id.
            let worker_after = task_row(&db, &worker_rev);
            assert_eq!(
                worker_after.status,
                TaskStatus::Todo,
                "worker item must restart to todo (progression_first={progression_first})"
            );
            assert!(worker_after.autostart, "worker item must re-enable autostart");
            let new_exec_ws: Option<String> = db
                .connect()
                .unwrap()
                .query_row(
                    "SELECT preferred_workspace_id FROM work_executions
                     WHERE work_item_id = ?1 AND id <> ?2
                     ORDER BY created_at DESC, id DESC LIMIT 1",
                    params![worker_rev, worker_exec],
                    |row| row.get(0),
                )
                .optional()
                .unwrap()
                .flatten();
            assert_eq!(
                new_exec_ws.as_deref(),
                Some("ws-worker-own"),
                "worker continuation must inherit its own workspace preference (progression_first={progression_first})"
            );

            // Progression item must take the progression restore path (restored to its prior
            // blocked/worker_failed state with autostart = false, NOT worker todo/autostart = true).
            let prog_after = task_row(&db, &prog_rev);
            assert_eq!(
                prog_after.status,
                TaskStatus::Blocked,
                "progression item must restore its prior stuck status (progression_first={progression_first})"
            );
            assert_eq!(prog_after.blocked_reason.as_deref(), Some("worker_failed"));
            assert!(!prog_after.autostart, "progression item must keep autostart=false");
        }
    }
}
