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

/// Trigger that promotes the oldest linked item when a canonical open question
/// is withdrawn (excluding explicit dismissals). Shared with
/// `schema_gatekeeper::migrate_preserve_questions` so the widened
/// `q2.status IN ('open', 'pending_gatekeeper')` guard cannot drift across
/// table rebuilds or migrations.
pub(crate) const CANONICAL_WITHDRAWN_TRIGGER_SQL: &str = "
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
          WHERE q2.work_item_id = l.work_item_id
            AND q2.status = 'open'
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

    -- If no linked item could take an immediate `open` slot (for example,
    -- every remaining linked item already holds its own open card), queue
    -- those links as `pending_gatekeeper` behind the occupying card so they
    -- promote onto the Kanban surface once that card is resolved.
    INSERT INTO operator_questions
        (id, work_item_id, execution_id, proposal_id, question_json, status, withdrawn_reason, created_at, stuck_classification)
    SELECT
        'oq_prom_' || l.id,
        l.work_item_id,
        l.execution_id,
        l.proposal_id,
        COALESCE(l.question_json, NEW.question_json),
        'pending_gatekeeper',
        NULL,
        l.created_at,
        NEW.stuck_classification
    FROM operator_question_links l
    WHERE l.canonical_question_id = NEW.id
      AND l.status = 'open'
      AND EXISTS (
          SELECT 1 FROM operator_questions q2
          WHERE q2.work_item_id = l.work_item_id
            AND q2.status = 'open'
      );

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
    SET status = 'withdrawn',
        withdrawn_reason = 'canonical_withdrawn',
        resolved_at = strftime('%s', 'now')
    WHERE canonical_question_id = NEW.id
      AND status = 'open';
END;
";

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
        END;",
    )?;
    install_canonical_withdrawn_trigger(conn, "q2.status = 'open'")?;
    Ok(())
}

/// Recreate the promotion trigger. `occupying_open` is the `q2` predicate that
/// means the worker card slot is taken (`q2.status = 'open'` until
/// `question_kind` exists, then the worker-only form).
pub(crate) fn install_canonical_withdrawn_trigger(conn: &Connection, occupying_open: &str) -> Result<()> {
    conn.execute_batch("DROP TRIGGER IF EXISTS operator_question_links_canonical_withdrawn;")?;
    conn.execute_batch(&CANONICAL_WITHDRAWN_TRIGGER_SQL.replace("q2.status = 'open'", occupying_open))?;
    Ok(())
}

/// Promotions happen in SQLite, including withdrawals caused by task triggers.
/// Queue their invalidations transactionally and drain them at the publication
/// boundary, even when the caller has no other board events to publish.
pub(super) fn migrate_promotion_notifications(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS question_promotion_notifications (work_item_id TEXT PRIMARY KEY);
         CREATE TRIGGER IF NOT EXISTS question_promotion_insert AFTER INSERT ON operator_questions
         WHEN NEW.id LIKE 'oq_prom_%'
         BEGIN
             INSERT OR IGNORE INTO question_promotion_notifications VALUES (NEW.work_item_id);
         END;
         CREATE TRIGGER IF NOT EXISTS question_link_repoint AFTER UPDATE OF canonical_question_id ON operator_question_links
         WHEN NEW.canonical_question_id IS NOT OLD.canonical_question_id AND NEW.status = 'open'
         BEGIN
             INSERT OR IGNORE INTO question_promotion_notifications VALUES (NEW.work_item_id);
         END;",
    )?;
    Ok(())
}

pub(crate) fn drain_promotion_board_events(conn: &Connection) -> rusqlite::Result<Vec<boss_event_bus::Event>> {
    // Read the small queue first: a join can choose to scan the whole tasks
    // table with stale statistics, even when there are no notifications.
    let ids = {
        let mut stmt = conn.prepare("SELECT work_item_id FROM question_promotion_notifications")?;
        stmt.query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut events = Vec::new();
    let mut stmt = conn.prepare("SELECT product_id FROM tasks WHERE id = ?1")?;
    for task_id in ids {
        if let Some(product_id) = stmt.query_row([&task_id], |row| row.get(0)).optional()? {
            events.push(boss_event_bus::Event::WorkItemChanged { task_id, product_id });
        }
    }
    conn.execute("DELETE FROM question_promotion_notifications", [])?;
    Ok(events)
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
            if !id_a.trim().is_empty() && !id_b.trim().is_empty() {
                return id_a.trim() == id_b.trim();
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
            // Split authorizations belong to the individual change and are never shared.
            if fcb_a.is_some() || fcb_b.is_some() {
                return false;
            }
            if let (Some(a), Some(b)) = (eid_a.as_deref(), eid_b.as_deref())
                && !a.trim().is_empty()
                && !b.trim().is_empty()
            {
                return a.trim() == b.trim();
            }
            if let (Some(a), Some(b)) = (epr_a.as_deref(), epr_b.as_deref())
                && boss_github::pr_url::same_pr(a, b)
            {
                return true;
            }
            !name_a.trim().is_empty() && normalize_text(name_a) == normalize_text(name_b)
        }
        (
            OperatorAnswerType::YesNoWait { name: a, brief: ab },
            OperatorAnswerType::YesNoWait { name: b, brief: bb },
        ) => a == b && ab == bb && same_question_text_cause(&existing.text, &incoming.text),
        (OperatorAnswerType::YesNo, OperatorAnswerType::YesNo) => {
            same_question_text_cause(&existing.text, &incoming.text)
        }
        (
            OperatorAnswerType::MultipleChoice {
                choices: c_a,
                options: o_a,
                ..
            },
            OperatorAnswerType::MultipleChoice {
                choices: c_b,
                options: o_b,
                ..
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
    payload: &serde_json::Value,
) -> Result<Option<String>> {
    let same_as = payload.get("same_as").and_then(serde_json::Value::as_str);
    let incoming_has_actions = has_bound_actions(payload)?;
    if matches!(question.answer_type, OperatorAnswerType::PerItemChoice { .. })
        || crate::finding_confirmation::is_confirmation_decision(question)
        || crate::review_scope_gate::is_scope_gate_item(asking_task)
        || crate::merge_intent_decision::is_merge_intent_decision_item(asking_task)
    {
        return Ok(None);
    }
    for (oq_id, candidate_q) in shareable_open_candidates(conn, asking_task)? {
        if same_as.is_some_and(|id| id != oq_id) {
            continue;
        }
        // A board action is authorized on its own card. Even equal actions can
        // have different execution scopes, so only action-free questions share.
        if incoming_has_actions {
            continue;
        }
        let mut incoming = question.clone();
        if same_as.is_some() {
            // Explicit reuse establishes the cause; answer semantics must still match.
            incoming.text.clone_from(&candidate_q.text);
        }
        if same_blocking_cause(&candidate_q, &incoming) {
            return Ok(Some(oq_id));
        }
    }
    anyhow::ensure!(
        same_as.is_none(),
        "the named question is not an open, compatible, action-free question on the same PR or parent chain"
    );
    Ok(None)
}

/// Open owner questions on other items of the same PR or parent chain that
/// the matcher is willing to share: action-free, not engine-filed per-item
/// questions (finding confirmation, conflict mismatch, progression ladder,
/// scope gate), and never the asker's own. Both the matcher and the
/// `--same-as` discovery listing use this, so a hinted id is never refused
/// for a structural reason.
fn shareable_open_candidates(conn: &Connection, asking_task: &Task) -> Result<Vec<(String, OperatorQuestion)>> {
    if crate::review_scope_gate::is_scope_gate_item(asking_task)
        || crate::merge_intent_decision::is_merge_intent_decision_item(asking_task)
    {
        return Ok(Vec::new());
    }
    let asking_root_id = crate::chain_helpers::chain_root(conn, &asking_task.id)?;
    let asking_pr_url = effective_pr_url(conn, asking_task, &asking_root_id)?;
    let mut stmt = conn.prepare(
        "SELECT oq.id, oq.work_item_id, oq.question_json, oq.proposal_id
         FROM operator_questions oq
         JOIN tasks t ON t.id = oq.work_item_id
         WHERE oq.status = 'open'
           AND COALESCE(oq.question_kind, 'worker') = 'worker'
           AND oq.complete_item_on_yes = 0
           AND oq.ci_rerun_json IS NULL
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
    let candidates: Vec<(String, String, String, Option<String>)> =
        collect_rows(stmt.query_map(params![asking_task.id, asking_task.product_id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?)?;
    let mut shareable = Vec::new();
    for (oq_id, candidate_item_id, question_json, candidate_proposal) in candidates {
        if let Some(proposal_id) = candidate_proposal.as_deref()
            && has_bound_actions(&proposal_payload(conn, proposal_id)?)?
        {
            continue;
        }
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
        if matches!(candidate_q.answer_type, OperatorAnswerType::YesNoWait { .. })
            && candidate_task.project_id != asking_task.project_id
        {
            continue;
        }
        if crate::review_scope_gate::is_scope_gate_item(&candidate_task)
            || crate::merge_intent_decision::is_merge_intent_decision_item(&candidate_task)
        {
            continue;
        }
        let candidate_root_id = crate::chain_helpers::chain_root(conn, &candidate_task.id)?;
        let in_scope = candidate_root_id == asking_root_id
            || match (
                asking_pr_url.as_deref(),
                effective_pr_url(conn, &candidate_task, &candidate_root_id)?,
            ) {
                (Some(a), Some(b)) => boss_github::pr_url::same_pr(a, &b),
                _ => false,
            };
        if in_scope {
            shareable.push((oq_id, candidate_q));
        }
    }
    Ok(shareable)
}

pub(super) fn proposal_payload(conn: &Connection, id: &str) -> Result<serde_json::Value> {
    let json: Option<String> = conn
        .query_row(
            "SELECT payload_json FROM worker_proposals WHERE id = ?1 AND kind = 'run_done'",
            [id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(match json {
        Some(json) => serde_json::from_str(&json)?,
        None => serde_json::Value::Null,
    })
}

fn has_bound_actions(payload: &serde_json::Value) -> Result<bool> {
    Ok(!boss_protocol::run_done_answer_actions(&payload.to_string())
        .map_err(anyhow::Error::msg)?
        .is_empty())
}

impl WorkDb {
    /// Open owner questions in the same product and PR or parent chain that
    /// askers can deliberately reuse with `--same-as` instead of rewording
    /// them. Only questions the matcher would accept are listed.
    pub fn list_related_open_questions(&self, item: &str) -> Result<Vec<OperatorQuestionRecord>> {
        let conn = self.connect()?;
        let task = query_task(&conn, item)?.context("asking item missing")?;
        let mut stmt = conn.prepare(&format!(
            "{} WHERE id = ?1 AND status = 'open'",
            crate::mappers::OPERATOR_QUESTION_RECORD_SELECT,
        ))?;
        let mut questions = Vec::new();
        for (id, _) in shareable_open_candidates(&conn, &task)? {
            questions.extend(collect_rows(stmt.query_map([&id], crate::mappers::map_question)?)?);
        }
        questions
            .into_iter()
            .map(|record| crate::finding_confirmation::refresh_scope_question_record(&conn, record))
            .collect()
    }
}

pub(super) struct LinkedCanonicalQuestion {
    pub canonical_id: String,
    pub preserved_attentions: Vec<(boss_protocol::Attention, boss_protocol::AttentionGroup)>,
}

/// Link `question` onto an existing open canonical question when the item can
/// park and a matching one exists. Returns the canonical id and any preserved
/// fallback attentions when linked.
pub(super) fn try_link_to_canonical_question(
    conn: &Connection,
    pending: Option<&mut PendingEvents>,
    task: &Task,
    parkable: bool,
    ids: (&str, &str),
    question: &OperatorQuestion,
    dedup_payload: &serde_json::Value,
) -> Result<Option<LinkedCanonicalQuestion>> {
    if !parkable {
        return Ok(None);
    }
    let Some(canonical_id) = find_matching_open_question(conn, task, question, dedup_payload)? else {
        return Ok(None);
    };
    let (_link_id, preserved_attentions) =
        link_to_existing_question_with_pending(conn, pending, &canonical_id, &task.id, ids.0, ids.1, question)?;
    Ok(Some(LinkedCanonicalQuestion {
        canonical_id,
        preserved_attentions,
    }))
}

/// Record a dedup link without an active `PendingEvents` sink.
#[cfg(test)]
pub(super) fn link_to_existing_question(
    conn: &Connection,
    canonical_question_id: &str,
    work_item_id: &str,
    execution_id: &str,
    proposal_id: &str,
    question: &OperatorQuestion,
) -> Result<(String, Vec<(boss_protocol::Attention, boss_protocol::AttentionGroup)>)> {
    link_to_existing_question_with_pending(
        conn,
        None,
        canonical_question_id,
        work_item_id,
        execution_id,
        proposal_id,
        question,
    )
}

/// Record a dedup link from `work_item_id` (and `execution_id`/`proposal_id`)
/// to `canonical_question_id`. Preserves any prior parkable `pending_gatekeeper`
/// question from another execution on the Kanban card surface (promoting it to
/// `open` if the slot is free, or leaving it queued behind an existing `open`
/// card) rather than demoting it to Notifications.
pub(super) fn link_to_existing_question_with_pending(
    conn: &Connection,
    pending: Option<&mut PendingEvents>,
    canonical_question_id: &str,
    work_item_id: &str,
    execution_id: &str,
    proposal_id: &str,
    question: &OperatorQuestion,
) -> Result<(String, Vec<(boss_protocol::Attention, boss_protocol::AttentionGroup)>)> {
    let now = now_string();
    let preserved = crate::gatekeeper::preserve_pending_gatekeeper_for_dedup_link_in_tx(
        conn,
        pending,
        work_item_id,
        execution_id,
        &now,
    )?;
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
            now,
        ],
    )?;
    Ok((link_id, preserved))
}

/// Shared per-answer context passed to [`apply_item_answer_in_tx`] for both the
/// canonical item and every deduplicated linked item.
#[derive(Clone, bon::Builder)]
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
    /// When true (background coordinator answer), continuations queue under
    /// normal dispatch admission (no `explicit_start`, no
    /// `operator_forced_admission`) and existing prerequisites are link-only
    /// (never enabled or restarted).
    #[builder(default)]
    pub background_admission: bool,
    /// Optional decision summary recorded by the background coordinator when
    /// resolving a gatekeeper event.
    pub decision_note: Option<&'a str>,
    #[builder(default = true)]
    pub candidate_decisions: bool,
    #[builder(default = true)]
    pub classified_routing: bool,
    #[builder(default = true)]
    pub owner_approved_ci_rerun: bool,
    #[builder(default = true)]
    pub post_merge_pr_metadata_followup_completion: bool,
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
    // An origin-gap decision is durable storage only: it never restarts,
    // dispatches, archives, or runs bound actions on the origin.
    if ctx.is_canonical
        && crate::origin_gaps::answer_question_in_tx(
            pending,
            tx,
            &question.question.id,
            ctx.chosen,
            ctx.actor,
            ctx.now,
        )?
    {
        return Ok(ItemAnswerEffect::default());
    }
    let forwarded_followup_card: bool = ctx.is_canonical
        && tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM followup_materializations m
         JOIN attentions a ON a.id = m.attention_id
         LEFT JOIN worker_proposals p ON p.id = a.source_proposal_id
         WHERE m.task_id = ?1 AND m.question_id = ?2
           AND (a.source_proposal_id IS NULL OR p.kind = 'followup_task'))",
            params![task.id, question.question.id],
            |row| row.get(0),
        )?;
    let mut effect = ItemAnswerEffect::default();
    let mut archive_reason = None;
    let ladder_question = ctx.is_canonical && crate::progression_ladder::is_ladder_question(tx, &question.question.id)?;
    let mismatch_attempt = if ctx.is_canonical {
        crate::conflict_mismatch::attempt_for_question(tx, &question.question.id)?
    } else {
        None
    };
    let major_deferred_scope_decision = if ctx.is_canonical {
        crate::deferred_scope_owner_gate::decision_for_question(tx, &question.question.id)?
    } else {
        None
    };
    let attribution = crate::task_status_audit::WriteAttribution {
        actor: ctx.actor,
        provenance: ctx.provenance,
    };
    let timestamp = boss_engine_utils::iso8601::format_epoch_iso8601(ctx.answered_at.timestamp());
    let suppress_start = ctx.suppress_start || ctx.background_admission;
    let answered = crate::operator_disposition::ExecutableChoice {
        task,
        question: &question.question,
        choice: "",
        now: ctx.now,
        answered_at: &ctx.answered_at,
        suppress_start,
        background_admission: ctx.background_admission,
        attribution,
    };
    let raise_answer = match ctx.chosen {
        OperatorAnswer::YesNo { value } if ctx.is_canonical => {
            if crate::deferred_scope_triage::answer_raise_in_tx(
                pending,
                tx,
                &question.question.id,
                *value,
                ctx.actor,
                ctx.now,
            )? {
                true
            } else {
                match crate::candidate_review::answer_raise_in_tx(
                    pending,
                    tx,
                    &question.question.id,
                    *value,
                    ctx.actor,
                    ctx.now,
                    ctx.candidate_decisions,
                    ctx.classified_routing,
                )? {
                    crate::candidate_review::RaiseAnswerOutcome::Handled { created_task_id } => {
                        if let Some(task_id) = created_task_id {
                            effect.touched_work_item_ids.push(task_id);
                        }
                        true
                    }
                    crate::candidate_review::RaiseAnswerOutcome::NotCandidateRaise => {
                        let plan = crate::project_plans::PlanCardAnswer::builder()
                            .question(&question.question)
                            .yes(*value)
                            .timestamp(&timestamp)
                            .options(
                                RestartOptions::new(ctx.now, suppress_start)
                                    .with_background_admission(ctx.background_admission),
                            )
                            .attribution(attribution)
                            .build();
                        match crate::project_plans::answer_escalation_in_tx(pending, tx, plan)? {
                            Some(restart) => {
                                effect.minted_execution = restart.minted;
                                effect.dispatch_work_item_id = restart.dispatch_work_item_id;
                                true
                            }
                            None => false,
                        }
                    }
                }
            }
        }
        OperatorAnswer::MultipleChoice { value } if ctx.is_canonical => {
            let plan = crate::project_plans::PlanCardAnswer::builder()
                .question(&question.question)
                .yes(value == boss_plan_review::APPROVE)
                .choice(value)
                .timestamp(&timestamp)
                .options(
                    RestartOptions::new(ctx.now, suppress_start).with_background_admission(ctx.background_admission),
                )
                .attribution(attribution)
                .build();
            match crate::project_plans::answer_escalation_in_tx(pending, tx, plan)? {
                Some(restart) => {
                    effect.minted_execution = restart.minted;
                    effect.dispatch_work_item_id = restart.dispatch_work_item_id;
                    true
                }
                None => false,
            }
        }
        _ => false,
    };
    match (ctx.chosen, &question.question.answer_type) {
        (OperatorAnswer::MultipleChoice { value }, OperatorAnswerType::MultipleChoice { .. })
            if crate::declared_incomplete::is_decision(&question.question) =>
        {
            anyhow::ensure!(
                ctx.actor == LAST_STATUS_ACTOR_HUMAN,
                "Use the declared-incomplete coordinator resolution actions."
            );
            match question.question.answer_type.choice_disposition(value) {
                Some(ChoiceDisposition::Restart) => {
                    let restarted = crate::declared_incomplete::restart_in_tx(
                        pending,
                        tx,
                        task,
                        &question.question,
                        ctx.actor,
                        false,
                    )?;
                    effect.minted_execution = restarted.minted;
                    effect.dispatch_work_item_id = restarted.dispatch_work_item_id;
                }
                Some(ChoiceDisposition::Resume) => {
                    crate::declared_incomplete::begin_edit(tx, task, &question.question, ctx.actor)?
                }
                Some(ChoiceDisposition::Park) => {
                    effect.touched_work_item_ids = answered.with_choice(value).park_in_tx(tx, pending)?;
                }
                _ => anyhow::bail!("Invalid declared-incomplete decision"),
            }
        }
        // The owner's answer to a held deferred-scope item decides it directly;
        // it never takes the generic restart path.
        _ if raise_answer => {}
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
                    restart: RestartOptions::new(ctx.now, suppress_start)
                        .with_background_admission(ctx.background_admission),
                },
                attribution,
            )?;
            effect.minted_execution = mismatch_effect.minted_execution;
            effect.touched_work_item_ids = mismatch_effect.touched;
            effect.dispatch_work_item_id = mismatch_effect.dispatch;
        }
        (OperatorAnswer::MultipleChoice { value }, OperatorAnswerType::MultipleChoice { .. })
            if major_deferred_scope_decision.is_some() =>
        {
            let decision = major_deferred_scope_decision.as_ref().expect("guarded");
            let gate_effect = crate::deferred_scope_owner_gate::answer_in_tx(
                pending,
                tx,
                crate::deferred_scope_owner_gate::AnswerMajorDeferral {
                    task,
                    question: &question.question,
                    decision,
                    choice: value,
                    pr_checker: ctx.pr_checker,
                    answered_at: ctx.answered_at,
                    restart_options: RestartOptions::new(ctx.now, suppress_start)
                        .with_background_admission(ctx.background_admission),
                    attribution,
                },
            )?;
            effect.minted_execution = gate_effect.minted_execution;
            effect.dispatch_work_item_id = gate_effect.dispatch_work_item_id;
            effect.touched_work_item_ids = gate_effect.touched_work_item_ids;
        }
        (OperatorAnswer::YesNo { value: true }, OperatorAnswerType::CreatePrerequisiteTask { .. })
            if question.question.answer_type.no_coherent_split().is_some() =>
        {
            anyhow::ensure!(
                !crate::answer_blocks::human_answer_guards_enabled(tx)? || ctx.actor == LAST_STATUS_ACTOR_HUMAN,
                "File-count exceptions require the repo owner."
            );
            let spec = question.question.answer_type.no_coherent_split().expect("guarded");
            let block = if ctx.actor == LAST_STATUS_ACTOR_HUMAN {
                file_count_bypass_authorization_block(&question.question, spec, &timestamp)
            } else {
                authorization_block(&question.question, &timestamp, ctx.actor)
            };
            let restart = restart_after_answer_from(
                pending,
                tx,
                task,
                &question.question,
                &block,
                RestartOptions::new(ctx.now, suppress_start).with_background_admission(ctx.background_admission),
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
                        .link_only_existing(ctx.background_admission)
                        .build(),
                    attribution,
                )?;
                effect.prerequisite_work_item_id = Some(linked.id);
            } else if let Some(prereq_id) = ctx.existing_prerequisite_id {
                crate::prerequisite_question::approve_existing_in_tx_with_mode(
                    pending,
                    tx,
                    task,
                    crate::prerequisite_question::ExistingApproval {
                        question: &question.question,
                        existing_id: prereq_id,
                        answered_at: ctx.answered_at,
                        now: ctx.now,
                    },
                    ctx.background_admission,
                    attribution,
                )?;
            }
        }
        (OperatorAnswer::YesNo { value: true }, OperatorAnswerType::LinkPrerequisiteTask { work_item_id, .. }) => {
            let linked = crate::prerequisite_question::approve_existing_in_tx_with_mode(
                pending,
                tx,
                task,
                crate::prerequisite_question::ExistingApproval {
                    question: &question.question,
                    existing_id: work_item_id,
                    answered_at: ctx.answered_at,
                    now: ctx.now,
                },
                ctx.background_admission,
                attribution,
            )?;
            effect.prerequisite_work_item_id = Some(linked.id);
        }
        (OperatorAnswer::YesNo { value: true }, OperatorAnswerType::YesNo) if forwarded_followup_card => {
            anyhow::ensure!(
                !crate::answer_blocks::human_answer_guards_enabled(tx)? || ctx.actor == LAST_STATUS_ACTOR_HUMAN,
                "Accepting a forwarded follow-up proposal requires the repo owner."
            );
            // Forwarded follow-up proposal accepted by human: keep it parked in
            // the backlog (`autostart = 0`, `status = 'todo'`) so the human
            // controls when it starts, and mark the originating proposal applied.
            let block = authorization_block(&question.question, &timestamp, ctx.actor);
            let description = format!("{}{block}", task.description);
            crate::description_guard::validate_description_update(&task.description, &description, false)?;
            let basis = attribution.basis("operator_question_followup_card_accept");
            crate::task_status_audit::execute(
                tx,
                &basis,
                attribution.actor,
                "UPDATE tasks
                 SET description = ?2, status = 'todo', blocked_reason = NULL,
                     blocked_detail = NULL, autostart = 0, last_status_actor = ?4,
                     updated_at = ?3
                 WHERE id = ?1 AND deleted_at IS NULL",
                params![task.id, description, ctx.now, attribution.actor],
            )?;
            if !proposal_id.is_empty() {
                crate::proposals::mark_followup_proposal_decided_in_tx(
                    tx,
                    Some(proposal_id),
                    Some(&task.id),
                    &format!("{} accepted forwarded follow-up proposal", ctx.actor),
                    if ctx.actor == LAST_STATUS_ACTOR_HUMAN {
                        boss_protocol::ProposalDecider::Human
                    } else {
                        boss_protocol::ProposalDecider::Coordinator
                    },
                )?;
            }
            stage_task_board_change(pending, tx, &task.id)?;
            effect.touched_work_item_ids.push(task.id.clone());
        }
        (OperatorAnswer::YesNo { value: false }, OperatorAnswerType::YesNo) if forwarded_followup_card => {
            anyhow::ensure!(
                !crate::answer_blocks::human_answer_guards_enabled(tx)? || ctx.actor == LAST_STATUS_ACTOR_HUMAN,
                "Declining a forwarded follow-up proposal requires the repo owner."
            );
            if !proposal_id.is_empty() {
                crate::proposals::mark_followup_proposal_decided_in_tx(
                    tx,
                    Some(proposal_id),
                    None,
                    &format!("{} declined forwarded follow-up proposal", ctx.actor),
                    if ctx.actor == LAST_STATUS_ACTOR_HUMAN {
                        boss_protocol::ProposalDecider::Human
                    } else {
                        boss_protocol::ProposalDecider::Coordinator
                    },
                )?;
            }
            if task.kind == TaskKind::Design
                && let Some(project_id) = &task.project_id
            {
                let project = query_project(tx, project_id)?.context("Missing forwarded follow-up project")?;
                let basis = format!("{} declined forwarded follow-up proposal", ctx.actor);
                tx.execute(
                    "UPDATE projects SET status = 'archived', updated_at = ?2, last_status_actor = ?3,
                     status_basis = ?4 WHERE id = ?1",
                    params![project_id, ctx.now, attribution.actor, basis],
                )?;
                record_project_status_audit(
                    tx,
                    project_id,
                    project.status,
                    ProjectStatus::Archived,
                    attribution.actor,
                    &basis,
                    ctx.now,
                )?;
                cascade_dependents_after_prereq_status_change(pending, tx, project_id, "archived", ctx.now)?;
            }
            archive_reason = Some(format!("{} declined forwarded follow-up proposal", ctx.actor));
        }
        (OperatorAnswer::YesNo { value: true }, OperatorAnswerType::YesNo)
            if question.complete_item_on_yes && ctx.is_canonical =>
        {
            // Only the owner can authorize closure. Recheck eligibility inside
            // the answer transaction in case a run or PR appeared after creation.
            anyhow::ensure!(
                ctx.actor == boss_protocol::LAST_STATUS_ACTOR_HUMAN,
                "Closing an item requires the owner."
            );
            crate::question_completion::validate_target(tx, task)?;
            let block = authorization_block(&question.question, &timestamp, ctx.actor);
            let description = format!("{}{block}", task.description);
            crate::description_guard::validate_description_update(&task.description, &description, false)?;
            let basis = attribution.basis("operator_question_complete_on_yes");
            crate::task_status_audit::execute(
                tx,
                &basis,
                attribution.actor,
                "UPDATE tasks
                 SET description = ?2, status = 'done', blocked_reason = NULL,
                     blocked_detail = NULL, autostart = 0, last_status_actor = ?4,
                     updated_at = ?3, completed_at = COALESCE(completed_at, ?3)
                 WHERE id = ?1 AND deleted_at IS NULL",
                params![task.id, description, ctx.now, attribution.actor],
            )?;
            cascade_dependents_after_prereq_status_change(pending, tx, &task.id, "done", ctx.now)?;
        }
        (OperatorAnswer::YesNo { value: true }, OperatorAnswerType::YesNo | OperatorAnswerType::YesNoWait { .. })
            if ctx.owner_approved_ci_rerun && question.ci_rerun_on_yes.is_some() && ctx.is_canonical =>
        {
            anyhow::ensure!(
                ctx.actor == boss_protocol::LAST_STATUS_ACTOR_HUMAN,
                "Approving a CI check re-run requires the repo owner."
            );
            let spec = question.ci_rerun_on_yes.as_ref().expect("guarded");
            let block = authorization_block(&question.question, &timestamp, ctx.actor);
            let description = format!("{}{block}", task.description);
            crate::description_guard::validate_description_update(&task.description, &description, false)?;
            let mut exec_id = question.question.execution_id.clone();
            if exec_id.is_empty()
                && let Some(event_id) = question.gatekeeper_event_id.as_deref()
            {
                exec_id = tx
                    .query_row(
                        "SELECT execution_id FROM gatekeeper_events WHERE id = ?1",
                        [event_id],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()?
                    .unwrap_or_default();
            }
            let autostart = crate::gatekeeper_resolution::restored_autostart_after_ci_retry(tx, task, &exec_id)?;
            let basis = attribution.basis("operator_question_ci_rerun");
            crate::task_status_audit::execute(
                tx,
                &basis,
                attribution.actor,
                "UPDATE tasks
                 SET description = ?2, status = 'in_review', blocked_reason = NULL,
                     blocked_detail = NULL, autostart = ?5, last_status_actor = ?4,
                     updated_at = ?3
                 WHERE id = ?1 AND deleted_at IS NULL",
                params![task.id, description, ctx.now, attribution.actor, autostart],
            )?;
            if let Some(root_id) = crate::gatekeeper_mutations::complete_ci_retry_return_to_review(
                tx,
                pending,
                &task.id,
                spec.pr_url.clone(),
                &basis,
                attribution.actor,
                ctx.now,
            )? {
                effect.touched_work_item_ids.push(root_id);
            }
        }
        (OperatorAnswer::YesNo { value: true }, OperatorAnswerType::YesNo | OperatorAnswerType::YesNoWait { .. }) => {
            let block = authorization_block(&question.question, &timestamp, ctx.actor);
            let restart = restart_after_answer_from(
                pending,
                tx,
                task,
                &question.question,
                &block,
                RestartOptions::new(ctx.now, suppress_start).with_background_admission(ctx.background_admission),
                attribution,
            )?;
            effect.minted_execution = restart.minted;
            effect.dispatch_work_item_id = restart.dispatch_work_item_id;
        }
        (OperatorAnswer::MultipleChoice { .. }, OperatorAnswerType::MultipleChoice { .. })
            if ctx.is_canonical && crate::merge_intent_decision::is_merge_intent_decision_item(task) =>
        {
            anyhow::ensure!(
                ctx.actor == LAST_STATUS_ACTOR_HUMAN,
                "only the owner can answer a merge-intent confirmation decision"
            );
            effect
                .touched_work_item_ids
                .extend(db.answer_merge_intent_decision_in_tx(pending, tx, task, ctx.disposition)?);
            archive_reason = Some("merge-intent confirmation recorded".to_owned());
        }
        (OperatorAnswer::MultipleChoice { value }, OperatorAnswerType::MultipleChoice { .. })
            if ctx.disposition == Some(ChoiceDisposition::Archive) =>
        {
            if forwarded_followup_card && !proposal_id.is_empty() {
                crate::proposals::mark_followup_proposal_decided_in_tx(
                    tx,
                    Some(proposal_id),
                    None,
                    &format!("{} declined forwarded follow-up proposal ({value})", ctx.actor),
                    if ctx.actor == LAST_STATUS_ACTOR_HUMAN {
                        boss_protocol::ProposalDecider::Human
                    } else {
                        boss_protocol::ProposalDecider::Coordinator
                    },
                )?;
            }
            archive_reason = Some(value.clone());
        }
        (OperatorAnswer::MultipleChoice { value }, OperatorAnswerType::MultipleChoice { .. })
            if crate::operator_disposition::is_executable_choice_disposition(ctx.disposition) =>
        {
            crate::operator_disposition::apply_executable_choice_in_tx(tx, pending, answered.with_choice(value))?
                .apply_to(
                    &mut effect.minted_execution,
                    &mut effect.dispatch_work_item_id,
                    &mut effect.touched_work_item_ids,
                );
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
                    post_merge_pr_metadata_followup_completion: ctx.post_merge_pr_metadata_followup_completion,
                },
                task,
                &question.question,
                choices,
                ctx.now,
                ctx.answered_at,
            )?;
            archive_reason = Some("review scope-gate decision recorded".to_owned());
        }
        (OperatorAnswer::PerItemChoice { choices }, OperatorAnswerType::PerItemChoice { .. })
            if crate::finding_confirmation::is_per_item_scope_decision(&question.question.answer_type) =>
        {
            if ctx.is_canonical {
                crate::finding_confirmation::record_per_item_answer(tx, &question.question.id, choices, ctx.now)?;
            }
            let outcome = crate::finding_confirmation::apply_per_item_answer_in_tx(
                pending,
                tx,
                crate::finding_confirmation::PerItemScopeAnswerInput::builder()
                    .db(db)
                    .task(task)
                    .question(&question.question)
                    .proposal_id(proposal_id)
                    .selected(choices)
                    .timestamp(&timestamp)
                    .options(
                        RestartOptions::new(ctx.now, suppress_start)
                            .with_background_admission(ctx.background_admission),
                    )
                    .attribution(attribution)
                    .build(),
            )?;
            effect.minted_execution = outcome.minted_execution;
            effect.dispatch_work_item_id = outcome.dispatch_work_item_id;
            effect.touched_work_item_ids.extend(outcome.touched_work_item_ids);
        }
        (OperatorAnswer::MultipleChoice { value }, OperatorAnswerType::MultipleChoice { .. })
            if ctx.disposition == Some(ChoiceDisposition::Park) =>
        {
            effect.touched_work_item_ids = answered.with_choice(value).park_in_tx(tx, pending)?;
        }
        (OperatorAnswer::MultipleChoice { value }, OperatorAnswerType::MultipleChoice { .. })
            if proposal_id == crate::finding_confirmation::RECOVERED_REVIEW_PROPOSAL
                && crate::finding_confirmation::is_confirm_answer(value) =>
        {
            if ctx.is_canonical {
                crate::finding_confirmation::record_answer(tx, &question.question.id, value, ctx.now)?;
            }
            let block = choice_block(&question.question, value, &timestamp, ctx.actor);
            crate::task_status_audit::execute(
                tx,
                "finding_confirmation",
                ctx.actor,
                "UPDATE tasks SET status = 'in_review', blocked_reason = NULL, blocked_detail = NULL,
                 description = description || ?2, updated_at = ?3, last_status_actor = ?4 WHERE id = ?1",
                params![task.id, format!("\n\n{block}"), ctx.now, ctx.actor],
            )?;
            cascade_dependents_after_prereq_status_change(pending, tx, &task.id, "in_review", ctx.now)?;
            stage_task_board_change(pending, tx, &task.id)?;
            let root = chain_helpers::chain_root(tx, &task.id)?;
            stage_task_board_change(pending, tx, &root)?;
            effect.touched_work_item_ids.push(task.id.clone());
        }
        (OperatorAnswer::MultipleChoice { value }, OperatorAnswerType::MultipleChoice { .. }) => {
            if ctx.is_canonical {
                crate::finding_confirmation::record_answer(tx, &question.question.id, value, ctx.now)?;
            }
            let mut block = choice_block(&question.question, value, &timestamp, ctx.actor);
            if ctx.is_canonical && crate::finding_confirmation::is_scope_confirmation_view(&question.question) {
                let archived = crate::finding_confirmation::apply_scope_decision_answer_in_tx(
                    db,
                    pending,
                    tx,
                    crate::finding_confirmation::ScopeDecisionAnswerInput {
                        question_id: &question.question.id,
                        work_item_id: &task.id,
                        choice: value,
                        attribution: crate::task_status_audit::WriteAttribution {
                            actor: ctx.actor,
                            provenance: ctx.provenance,
                        },
                        decision_note: ctx.decision_note,
                    },
                )?;
                if !archived.is_empty() {
                    let root = chain_helpers::chain_root(tx, &task.id)?;
                    stage_task_board_change(pending, tx, &root)?;
                    if !effect.touched_work_item_ids.contains(&root) {
                        effect.touched_work_item_ids.push(root);
                    }
                    append_archived_deferral_tasks(&mut block, pending, tx, &mut effect, &archived)?;
                }
            }
            // `ctx.disposition` gates owner-only actions (`archive` / `park`);
            // resolve `resume` directly from the chosen option's structured
            // metadata so coordinator CLI answers (`actor = "boss"`) also start
            // the item instead of restoring `worker_failed`.
            let choice_disposition = question.question.answer_type.choice_disposition(value);
            let resume_by_disposition = crate::answer_actions::resume_disposition_starts_item(
                tx,
                proposal_id,
                &question.question,
                choice_disposition,
            )?;
            // Human `--no-autostart` must still restore a parked conflict
            // revision. Background-coordinator answers set suppress_start
            // via `background_admission` and still need the resume path so
            // mixed owner cards re-dispatch instead of restoring stuck state.
            let restart = restart_after_answer_from(
                pending,
                tx,
                task,
                &question.question,
                &block,
                RestartOptions::new(ctx.now, suppress_start)
                    .with_background_admission(ctx.background_admission)
                    .with_resume_by_disposition(
                        resume_by_disposition && (!ctx.suppress_start || ctx.background_admission),
                    ),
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
            anyhow::ensure!(
                !crate::answer_blocks::human_answer_guards_enabled(tx)? || ctx.actor == LAST_STATUS_ACTOR_HUMAN,
                "File-count exceptions require the repo owner."
            );
            let block = if ctx.actor == LAST_STATUS_ACTOR_HUMAN {
                file_count_bypass_authorization_block(&question.question, spec, &timestamp)
            } else {
                authorization_block(&question.question, &timestamp, ctx.actor)
            };
            let restart = restart_after_answer_from(
                pending,
                tx,
                task,
                &question.question,
                &block,
                RestartOptions::new(ctx.now, suppress_start).with_background_admission(ctx.background_admission),
                attribution,
            )?;
            effect.minted_execution = restart.minted;
            effect.dispatch_work_item_id = restart.dispatch_work_item_id;
        }
        (OperatorAnswer::YesNo { value: false }, OperatorAnswerType::YesNoWait { name, brief })
            if crate::human_prerequisite::enabled(tx)? =>
        {
            let linked = if ctx.is_canonical {
                crate::prerequisite_question::approve_in_tx(
                    pending,
                    tx,
                    task,
                    crate::prerequisite_question::Approval::builder()
                        .question(&question.question)
                        .proposed((name, brief))
                        .human_driven(true)
                        .answered_at(ctx.answered_at)
                        .now(ctx.now)
                        .build(),
                    attribution,
                )?
            } else {
                let id = ctx
                    .existing_prerequisite_id
                    .context("linked human wait is missing its canonical gate")?;
                crate::prerequisite_question::approve_existing_in_tx(
                    pending,
                    tx,
                    task,
                    crate::prerequisite_question::ExistingApproval {
                        question: &question.question,
                        existing_id: id,
                        answered_at: ctx.answered_at,
                        now: ctx.now,
                    },
                    attribution,
                )?
            };
            effect.touched_work_item_ids.push(linked.id.clone());
            effect.prerequisite_work_item_id = Some(linked.id);
        }
        (OperatorAnswer::YesNo { value: false }, _) => {
            let block = declined_block(&question.question, &timestamp, ctx.actor);
            let restart = restart_after_answer_from(
                pending,
                tx,
                task,
                &question.question,
                &block,
                RestartOptions::new(ctx.now, suppress_start).with_background_admission(ctx.background_admission),
                attribution,
            )?;
            effect.minted_execution = restart.minted;
            effect.dispatch_work_item_id = restart.dispatch_work_item_id;
        }
        (OperatorAnswer::PerItemChoice { choices }, OperatorAnswerType::PerItemChoice { .. }) => {
            if ctx.is_canonical {
                crate::finding_confirmation::record_per_item_answer(tx, &question.question.id, choices, ctx.now)?;
            }
            let chosen = choices
                .iter()
                .map(|(id, value)| format!("{id} → {value}"))
                .collect::<Vec<_>>()
                .join("; ");
            let block = choice_block(&question.question, &chosen, &timestamp, ctx.actor);
            let restart = restart_after_answer_from(
                pending,
                tx,
                task,
                &question.question,
                &block,
                RestartOptions::new(ctx.now, suppress_start).with_background_admission(ctx.background_admission),
                attribution,
            )?;
            effect.minted_execution = restart.minted;
            effect.dispatch_work_item_id = restart.dispatch_work_item_id;
        }
        // `check_answer` above refuses every other pairing.
        (answer, answer_type) => anyhow::bail!("unhandled operator answer {answer:?} for {answer_type:?}"),
    }
    // A board change bound to the chosen answer is made here, or the answer is refused.
    // Only the canonical card carries the authorization the owner saw; a linked
    // item (including a link opened before linking refused action-bearing
    // proposals) never runs its own actions off someone else's answer.
    if ctx.is_canonical {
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
    }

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

fn append_archived_deferral_tasks(
    block: &mut String,
    pending: &mut PendingEvents,
    tx: &rusqlite::Transaction<'_>,
    effect: &mut ItemAnswerEffect,
    archived: &[Task],
) -> Result<()> {
    if archived.is_empty() {
        return Ok(());
    }
    let mut refs = Vec::with_capacity(archived.len());
    for task in archived {
        stage_task_board_change(pending, tx, &task.id)?;
        if !effect.touched_work_item_ids.contains(&task.id) {
            effect.touched_work_item_ids.push(task.id.clone());
        }
        let label = task
            .short_id
            .map(|n| format!("T{n}"))
            .unwrap_or_else(|| task.id.clone());
        refs.push(format!("{label} (\"{}\")", task.name));
    }
    block.push_str(&format!(
        "\n\nArchived deferred-scope follow-up(s): {}",
        refs.join(", ")
    ));
    Ok(())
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
            let _ = crate::parent_revision_reconcile::reconcile_parent_in_review_for_active_revision_in_tx(
                pending,
                tx,
                &task.id,
                actor,
                &basis,
                crate::parent_revision_reconcile::ParentRevisionReconcileMode::QuestionDismissal,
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
#[path = "question_dedup_tests.rs"]
mod tests;
