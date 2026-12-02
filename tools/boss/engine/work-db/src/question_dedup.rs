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
use crate::pr_flow::restart_after_answer_from;
use crate::prerequisite_question::RestartOptions;
use boss_protocol::{ChoiceDisposition, OperatorAnswer, OperatorAnswerType, OperatorQuestion, OperatorQuestionView};

pub(super) const MIGRATION_ID: &str = "20261202_0725_operator_question_links";

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS operator_question_links (
            id TEXT PRIMARY KEY,
            canonical_question_id TEXT NOT NULL REFERENCES operator_questions(id),
            work_item_id TEXT NOT NULL REFERENCES tasks(id),
            execution_id TEXT NOT NULL,
            proposal_id TEXT NOT NULL,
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

/// Look up the canonical question text for `execution_id` when that execution
/// was deduplicated onto an existing open question.
pub(super) fn open_linked_question_text_for_execution(conn: &Connection, execution_id: &str) -> Result<Option<String>> {
    conn.query_row(
        "SELECT json_extract(q.question_json, '$.text')
         FROM operator_question_links l
         JOIN operator_questions q ON q.id = l.canonical_question_id
         WHERE l.execution_id = ?1 AND l.status = 'open' AND q.status = 'open'
         ORDER BY l.created_at DESC, l.id DESC LIMIT 1",
        [execution_id],
        |row| row.get(0),
    )
    .optional()
    .map_err(Into::into)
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

fn tokenize_cause(text: &str) -> (HashSet<String>, HashSet<String>) {
    let mut meaningful = HashSet::new();
    let mut negations = HashSet::new();
    for raw in text.split(|c: char| !c.is_alphanumeric() && c != '\'' && c != '_' && c != '-') {
        let token = raw.trim().to_lowercase();
        if token.is_empty() {
            continue;
        }
        if is_negation(&token) {
            negations.insert(token);
        } else if !is_stopword(&token) {
            meaningful.insert(token);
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
    let (tokens_a, neg_a) = tokenize_cause(&norm_a);
    let (tokens_b, neg_b) = tokenize_cause(&norm_b);
    if neg_a != neg_b || tokens_a.len() < 3 || tokens_b.len() < 3 {
        return false;
    }
    let intersection = tokens_a.intersection(&tokens_b).count();
    let union = tokens_a.union(&tokens_b).count();
    union > 0 && (intersection * 100) >= (union * 70)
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
            OperatorAnswerType::MultipleChoice { choices: c_a, .. },
            OperatorAnswerType::MultipleChoice { choices: c_b, .. },
        ) => {
            let norm_a: Vec<String> = c_a.iter().map(|c| normalize_text(c)).collect();
            let norm_b: Vec<String> = c_b.iter().map(|c| normalize_text(c)).collect();
            norm_a == norm_b && same_question_text_cause(&existing.text, &incoming.text)
        }
        (
            OperatorAnswerType::PerItemChoice {
                items: i_a,
                choices: c_a,
                subject: _,
            },
            OperatorAnswerType::PerItemChoice {
                items: i_b,
                choices: c_b,
                subject: _,
            },
        ) => i_a == i_b && c_a == c_b && same_question_text_cause(&existing.text, &incoming.text),
        _ => false,
    }
}

/// Find an existing open owner question on another item of the same PR or
/// parent with the same blocking cause.
pub(super) fn find_matching_open_question(
    conn: &Connection,
    asking_task: &Task,
    question: &OperatorQuestion,
) -> Result<Option<String>> {
    let asking_root_id = crate::chain_helpers::chain_root(conn, &asking_task.id)?;
    let asking_pr_url = effective_pr_url(conn, asking_task, &asking_root_id)?;
    let mut stmt = conn.prepare(
        "SELECT oq.id, oq.work_item_id, oq.question_json
         FROM operator_questions oq
         JOIN tasks t ON t.id = oq.work_item_id
         WHERE oq.status = 'open'
           AND oq.work_item_id <> ?1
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
        let Some(candidate_task) = query_task(conn, &candidate_item_id)? else {
            continue;
        };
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
) -> Result<String> {
    withdraw_links(conn, work_item_id, "dedup_link_superseded")?;
    let link_id = next_id("oql");
    conn.execute(
        "INSERT INTO operator_question_links
         (id, canonical_question_id, work_item_id, execution_id, proposal_id, status, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, 'open', ?6)",
        params![
            link_id,
            canonical_question_id,
            work_item_id,
            execution_id,
            proposal_id,
            now_string(),
        ],
    )?;
    Ok(link_id)
}

pub(super) struct LinkedAnswerEffect {
    pub touched: Vec<String>,
    pub minted_execution: bool,
    pub dispatch_work_item_id: Option<String>,
}

/// Apply the owner's answer to every item linked to `canonical_question_id`.
#[allow(clippy::too_many_arguments)]
pub(super) fn apply_answer_to_linked_items_in_tx(
    db: &WorkDb,
    pending: &mut PendingEvents,
    tx: &rusqlite::Transaction<'_>,
    canonical_question: &OperatorQuestionView,
    chosen: &OperatorAnswer,
    disposition: Option<ChoiceDisposition>,
    prerequisite_work_item_id: Option<&str>,
    answered_at: chrono::DateTime<chrono::Utc>,
    now: &str,
    actor: &str,
    provenance: Option<&str>,
    suppress_start: bool,
) -> Result<LinkedAnswerEffect> {
    let mut stmt = tx.prepare(
        "SELECT id, work_item_id, execution_id
         FROM operator_question_links
         WHERE canonical_question_id = ?1 AND status = 'open'
         ORDER BY created_at ASC, id ASC",
    )?;
    let links: Vec<(String, String, String)> = collect_rows(stmt.query_map([&canonical_question.id], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
    })?)?;
    drop(stmt);

    let mut effect = LinkedAnswerEffect {
        touched: Vec::new(),
        minted_execution: false,
        dispatch_work_item_id: None,
    };
    if links.is_empty() {
        return Ok(effect);
    }

    let timestamp = answered_at.format("%Y-%m-%d %H:%M UTC").to_string();
    for (link_id, linked_item_id, linked_exec_id) in links {
        tx.execute(
            "UPDATE operator_question_links SET status = 'answered', resolved_at = ?2 WHERE id = ?1",
            params![link_id, now],
        )?;
        let Some(linked_task) =
            query_task(tx, &linked_item_id)?.filter(|task| task.deleted_at.is_none() && !task.status.is_terminal())
        else {
            continue;
        };
        let attribution = crate::task_status_audit::WriteAttribution { actor, provenance };
        match (chosen, &canonical_question.answer_type) {
            (OperatorAnswer::YesNo { value: true }, OperatorAnswerType::CreatePrerequisiteTask { .. }) => {
                if let Some(prereq_id) = prerequisite_work_item_id {
                    crate::prerequisite_question::approve_existing_in_tx(
                        pending,
                        tx,
                        &linked_task,
                        crate::prerequisite_question::ExistingApproval {
                            question: canonical_question,
                            existing_id: prereq_id,
                            answered_at,
                            now,
                        },
                        attribution,
                    )?;
                }
            }
            (OperatorAnswer::YesNo { value: true }, OperatorAnswerType::LinkPrerequisiteTask { work_item_id, .. }) => {
                crate::prerequisite_question::approve_existing_in_tx(
                    pending,
                    tx,
                    &linked_task,
                    crate::prerequisite_question::ExistingApproval {
                        question: canonical_question,
                        existing_id: work_item_id,
                        answered_at,
                        now,
                    },
                    attribution,
                )?;
            }
            (OperatorAnswer::YesNo { value: true }, OperatorAnswerType::YesNo) => {
                let block = crate::proposals::authorization_block(canonical_question, &timestamp);
                let restart = restart_after_answer_from(
                    pending,
                    tx,
                    &linked_task,
                    canonical_question,
                    &block,
                    RestartOptions::new(now, suppress_start),
                    attribution,
                )?;
                effect.minted_execution |= restart.minted;
                if effect.dispatch_work_item_id.is_none() {
                    effect.dispatch_work_item_id = restart.dispatch_work_item_id;
                }
            }
            (OperatorAnswer::MultipleChoice { value }, OperatorAnswerType::MultipleChoice { .. })
                if disposition == Some(ChoiceDisposition::Archive) =>
            {
                anyhow::ensure!(
                    actor == boss_protocol::LAST_STATUS_ACTOR_HUMAN,
                    "only the owner can choose to archive an item"
                );
                db.update_task_in_tx(
                    tx,
                    pending,
                    &linked_task.id,
                    WorkItemPatch::builder()
                        .status("archived")
                        .archived_reason(value.clone())
                        .build(),
                    crate::task_status_audit::WriteAttribution {
                        actor,
                        provenance: Some(provenance.unwrap_or("operator_question_archive")),
                    },
                )?;
            }
            (OperatorAnswer::MultipleChoice { value }, OperatorAnswerType::MultipleChoice { .. })
                if disposition == Some(ChoiceDisposition::Park) =>
            {
                let block = crate::proposals::choice_block(canonical_question, value, &timestamp);
                let parked = crate::operator_disposition::park_answer_in_tx(
                    tx,
                    pending,
                    &linked_task,
                    canonical_question,
                    &block,
                    now,
                    attribution,
                )?;
                effect.touched.extend(parked);
            }
            (OperatorAnswer::MultipleChoice { value }, OperatorAnswerType::MultipleChoice { .. }) => {
                let block = crate::proposals::choice_block(canonical_question, value, &timestamp);
                let restart = restart_after_answer_from(
                    pending,
                    tx,
                    &linked_task,
                    canonical_question,
                    &block,
                    RestartOptions::new(now, suppress_start),
                    attribution,
                )?;
                effect.minted_execution |= restart.minted;
                if effect.dispatch_work_item_id.is_none() {
                    effect.dispatch_work_item_id = restart.dispatch_work_item_id;
                }
            }
            (
                OperatorAnswer::YesNo { value: false },
                OperatorAnswerType::CreatePrerequisiteTask {
                    file_count_bypass: Some(spec),
                    ..
                },
            ) => {
                let block =
                    crate::proposals::file_count_bypass_authorization_block(canonical_question, *spec, &timestamp);
                let restart = restart_after_answer_from(
                    pending,
                    tx,
                    &linked_task,
                    canonical_question,
                    &block,
                    RestartOptions::new(now, suppress_start),
                    attribution,
                )?;
                effect.minted_execution |= restart.minted;
                if effect.dispatch_work_item_id.is_none() {
                    effect.dispatch_work_item_id = restart.dispatch_work_item_id;
                }
            }
            (OperatorAnswer::YesNo { value: false }, _) => {
                let block = crate::proposals::declined_block(canonical_question, &timestamp);
                let restart = restart_after_answer_from(
                    pending,
                    tx,
                    &linked_task,
                    canonical_question,
                    &block,
                    RestartOptions::new(now, suppress_start),
                    attribution,
                )?;
                effect.minted_execution |= restart.minted;
                if effect.dispatch_work_item_id.is_none() {
                    effect.dispatch_work_item_id = restart.dispatch_work_item_id;
                }
            }
            _ => {}
        }
        crate::progression_events::waive_grace_after_answer(tx, &linked_task.id, &linked_exec_id)?;
        let mut updated = query_task(tx, &linked_task.id).require("task", &linked_task.id)?;
        project_for_work_item_updated(tx, &mut updated, "answer_operator_question");
        effect.touched.push(linked_task.id);
    }

    Ok(effect)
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
}
