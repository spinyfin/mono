//! Durable prose preparation for scope and disposition questions. No model I/O in transactions.
use super::*;
use boss_protocol::{OperatorAnswerType, OperatorQuestion};

pub const PREPARING: &str = "Preparing a plain-language explanation and recommendation…";

pub(crate) fn enqueue(conn: &Connection, question_id: &str, question: &OperatorQuestion) -> Result<()> {
    let inserted = conn.execute(
        "INSERT OR IGNORE INTO finding_decision_explanations(question_id, original_json) VALUES (?1, ?2)",
        params![question_id, serde_json::to_string(question)?],
    )?;
    if inserted == 0 {
        return Ok(());
    }
    let mut placeholder = question.clone();
    placeholder.explanation = PREPARING.into();
    conn.execute(
        "UPDATE operator_questions SET question_json = ?2 WHERE id = ?1 AND status = 'open'",
        params![question_id, serde_json::to_string(&placeholder)?],
    )?;
    Ok(())
}

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS finding_decision_explanations (
            question_id TEXT PRIMARY KEY REFERENCES operator_questions(id) ON DELETE CASCADE,
            original_json TEXT NOT NULL,
            finished INTEGER NOT NULL DEFAULT 0
        );",
    )?;
    Ok(())
}

pub struct PendingDecision {
    pub question_id: String,
    pub work_item_id: String,
    pub product_id: String,
    pub original: OperatorQuestion,
    pub context: serde_json::Value,
}

/// Discover both new questions and open questions from an older engine. The
/// original is durable before the placeholder is published; restart resumes it.
impl WorkDb {
    pub fn prepare_finding_decisions(&self) -> Result<Vec<PendingDecision>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let candidates = {
            let mut stmt = tx.prepare(
                "SELECT q.id, q.work_item_id, q.question_json, t.product_id
                 FROM operator_questions q JOIN tasks t ON t.id = q.work_item_id
                 LEFT JOIN finding_decision_explanations d ON d.question_id = q.id
                 WHERE q.status = 'open' AND t.deleted_at IS NULL
                   AND COALESCE(d.finished, 0) = 0
                 ORDER BY q.created_at, q.id",
            )?;
            stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut pending = Vec::new();
        for (question_id, work_item_id, question_json, product_id) in candidates {
            let question: OperatorQuestion = serde_json::from_str(&question_json)?;
            let task = query_task(&tx, &work_item_id)?.context("question task missing")?;
            let is_scope = task
                .created_via
                .starts_with(super::review_scope_gate::CREATED_VIA_PREFIX);
            if !is_scope && !super::finding_confirmation::is_confirmation_decision(&question) {
                continue;
            }
            tx.execute(
                "INSERT OR IGNORE INTO finding_decision_explanations(question_id, original_json) VALUES (?1, ?2)",
                params![question_id, question_json],
            )?;
            let original_json: String = tx.query_row(
                "SELECT original_json FROM finding_decision_explanations WHERE question_id = ?1",
                [&question_id],
                |r| r.get(0),
            )?;
            let original: OperatorQuestion = serde_json::from_str(&original_json)?;
            let mut placeholder = original.clone();
            placeholder.explanation = PREPARING.into();
            if question != original && question != placeholder {
                // A newer writer owns this wording; do not restore an older snapshot after restart.
                tx.execute(
                    "UPDATE finding_decision_explanations SET finished = 1 WHERE question_id = ?1",
                    [&question_id],
                )?;
                continue;
            }
            let owner_id = match &original.answer_type {
                OperatorAnswerType::PerItemChoice {
                    subject: Some(subject), ..
                } => subject.work_item_id.as_deref(),
                _ => task.parent_task_id.as_deref(),
            }
            .unwrap_or(&work_item_id);
            let owner = query_task(&tx, owner_id)?.unwrap_or_else(|| task.clone());
            // Read the latest snapshot across the PR family, not just the synthetic decision chore.
            let pr: Option<(Option<String>, Option<String>)> = tx
                .query_row(
                    "SELECT e.pr_title_before, e.pr_body_before FROM work_executions e
                 JOIN tasks t ON t.id = e.work_item_id
                 WHERE (t.id IN (?1, ?2) OR t.parent_task_id = ?2)
                   AND (e.pr_title_before IS NOT NULL OR e.pr_body_before IS NOT NULL)
                 ORDER BY e.created_at DESC, e.id DESC LIMIT 1",
                    params![work_item_id, owner_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let (title, body) = pr.unwrap_or_default();
            let dispositions = {
                let mut stmt = tx.prepare(
                    "SELECT finding_id, disposition, evidence FROM pr_review_finding_dispositions
                     WHERE confirmation_question_id = ?1 ORDER BY created_at, id",
                )?;
                stmt.query_map([&question_id], |r| Ok(serde_json::json!({
                    "finding_id":r.get::<_, String>(0)?, "disposition":r.get::<_, String>(1)?, "evidence":r.get::<_, String>(2)?
                })))?.collect::<rusqlite::Result<Vec<_>>>()?
            };
            let pr_url = match &original.answer_type {
                OperatorAnswerType::PerItemChoice {
                    subject: Some(subject), ..
                } => subject.pr_url.as_deref(),
                _ => task.pr_url.as_deref(),
            }
            .or(owner.pr_url.as_deref());
            let context = serde_json::json!({
                "pr_url":pr_url,
                "pr_title":title, "pr_description":body,
                "work_name":owner.name, "work_description":owner.description,
                "findings_and_rationale":task.description, "dispositions":dispositions,
                "missing_pr_snapshot":"If PR title or description is null, explicitly acknowledge that limit; do not invent PR intent."
            });
            tx.execute(
                "UPDATE operator_questions SET question_json = ?2 WHERE id = ?1 AND status = 'open'",
                params![question_id, serde_json::to_string(&placeholder)?],
            )?;
            pending.push(PendingDecision {
                question_id,
                work_item_id,
                product_id,
                original,
                context,
            });
        }
        tx.commit()?;
        Ok(pending)
    }

    /// Preserve answer bindings and never resurrect a question answered during inference.
    pub fn finish_finding_decision(&self, pending: &PendingDecision, question: &OperatorQuestion) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut expected = pending.original.clone();
        expected.explanation = PREPARING.into();
        let changed = tx.execute(
            "UPDATE operator_questions SET question_json = ?2
             WHERE id = ?1 AND status = 'open' AND question_json = ?3",
            params![
                pending.question_id,
                serde_json::to_string(question)?,
                serde_json::to_string(&expected)?
            ],
        )?;
        tx.execute(
            "UPDATE finding_decision_explanations SET finished = 1 WHERE question_id = ?1",
            [&pending.question_id],
        )?;
        tx.commit()?;
        Ok(changed > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_protocol::{CreateProductInput, OperatorChoiceOption};

    fn fixture(db: &WorkDb) -> OperatorQuestion {
        let product = db
            .create_product(
                CreateProductInput::builder()
                    .name("Decisions")
                    .repo_remote_url("https://github.com/example/repo")
                    .build(),
            )
            .unwrap();
        let task = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(product.id)
                    .name("Change queue ordering")
                    .description("Finding: repair old links. Rationale: production data would change.")
                    .build(),
            )
            .unwrap();
        let execution = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&task.id)
                    .kind(ExecutionKind::ChoreImplementation)
                    .build(),
            )
            .unwrap();
        let question = OperatorQuestion {
            text: "Accept leaving old queue links alone?".into(),
            explanation: "Original evidence: old links expire when the conflict fix finishes.".into(),
            answer_type: OperatorAnswerType::multiple_choice(vec![
                OperatorChoiceOption::resume(super::super::finding_confirmation::CONFIRM_REJECTIONS),
                OperatorChoiceOption::resume(super::super::finding_confirmation::OVERTURN_REJECTIONS),
            ]),
        };
        let conn = db.connect().unwrap();
        conn.execute("UPDATE work_executions SET pr_title_before = 'First come, first served', pr_body_before = 'Stop new conflict fixes jumping the queue' WHERE id = ?1", [&execution.id]).unwrap();
        conn.execute("INSERT INTO operator_questions(id, work_item_id, execution_id, proposal_id, question_json, status, created_at) VALUES ('oq_example', ?1, ?2, 'example', ?3, 'open', '1')",
            params![task.id, execution.id, serde_json::to_string(&question).unwrap()]).unwrap();
        question
    }

    #[test]
    fn original_and_inputs_survive_restart_and_fallback_is_not_retried_forever() {
        let (_dir, db) = crate::test_support::open_db();
        let original = fixture(&db);
        enqueue(&db.connect().unwrap(), "oq_example", &original).unwrap();
        let pending = db.prepare_finding_decisions().unwrap().remove(0);
        assert_eq!(pending.original, original);
        assert_eq!(pending.context["pr_title"], "First come, first served");
        assert_eq!(
            pending.context["pr_description"],
            "Stop new conflict fixes jumping the queue"
        );
        assert!(
            pending.context["findings_and_rationale"]
                .as_str()
                .unwrap()
                .contains("production data")
        );
        let reopened = WorkDb::open(db.path().to_path_buf()).unwrap();
        let resumed = reopened.prepare_finding_decisions().unwrap().remove(0);
        assert_eq!(resumed.original, original);
        assert!(reopened.finish_finding_decision(&resumed, &original).unwrap());
        assert!(reopened.prepare_finding_decisions().unwrap().is_empty());
        let stored: String = reopened
            .connect()
            .unwrap()
            .query_row(
                "SELECT question_json FROM operator_questions WHERE id = 'oq_example'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(serde_json::from_str::<OperatorQuestion>(&stored).unwrap(), original);
    }

    #[test]
    fn answered_or_rewritten_question_is_not_overwritten() {
        for answered in [true, false] {
            let (_dir, db) = crate::test_support::open_db();
            let original = fixture(&db);
            let pending = db.prepare_finding_decisions().unwrap().remove(0);
            if answered {
                db.connect()
                    .unwrap()
                    .execute(
                        "UPDATE operator_questions SET status = 'answered' WHERE id = 'oq_example'",
                        [],
                    )
                    .unwrap();
            } else {
                db.connect()
                    .unwrap()
                    .execute(
                        "UPDATE operator_questions SET question_json = ?1 WHERE id = 'oq_example'",
                        [serde_json::to_string(&original).unwrap()],
                    )
                    .unwrap();
            }
            assert!(!db.finish_finding_decision(&pending, &original).unwrap());
        }
    }

    #[test]
    fn upgrade_adds_explanation_queue_without_rewriting_old_questions() {
        let (_dir, db) = crate::test_support::open_db();
        fixture(&db);
        db.connect().unwrap().execute_batch("DROP TABLE finding_decision_explanations; DELETE FROM schema_migrations WHERE id = '20261204_2100_finding_decision_explanations';").unwrap();
        let upgraded = WorkDb::open(db.path().to_path_buf()).unwrap();
        assert_eq!(upgraded.prepare_finding_decisions().unwrap().len(), 1);
    }
    #[test]
    fn preparation_does_not_replace_a_newer_writer_after_restart() {
        let (_dir, db) = crate::test_support::open_db();
        let original = fixture(&db);
        enqueue(&db.connect().unwrap(), "oq_example", &original).unwrap();
        let mut rewritten = original;
        rewritten.text = "A newer question".into();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE operator_questions SET question_json = ?1 WHERE id = 'oq_example'",
                [serde_json::to_string(&rewritten).unwrap()],
            )
            .unwrap();
        assert!(db.prepare_finding_decisions().unwrap().is_empty());
    }
}
