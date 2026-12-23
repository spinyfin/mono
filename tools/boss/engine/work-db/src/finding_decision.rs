//! Durable prose preparation for scope and disposition questions. No model I/O in transactions.
//!
//! The original wording lives on `operator_questions.original_question_json`.
//! This table is only attempt/finished bookkeeping. The card stays answerable
//! while `OperatorQuestionView.preparing` is set; fail-open stops retrying
//! after [`EXPLAIN_DEADLINE_SECS`] without hiding the original controls.
use super::*;
use boss_protocol::{OperatorAnswerType, OperatorQuestion};

/// Wall-clock budget after enqueue before the engine stops retrying and leaves
/// the current (answerable) wording in place. The app loop uses the same bound
/// around each model call.
pub const EXPLAIN_DEADLINE_SECS: i64 = 120;

pub(crate) fn enqueue(conn: &Connection, question_id: &str, _question: &OperatorQuestion) -> Result<()> {
    conn.execute(
        "UPDATE operator_questions
         SET original_question_json = COALESCE(original_question_json, question_json)
         WHERE id = ?1",
        [question_id],
    )?;
    conn.execute(
        "INSERT OR IGNORE INTO finding_decision_explanations(question_id, enqueued_at) VALUES (?1, ?2)",
        params![question_id, now_epoch()],
    )?;
    Ok(())
}

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS finding_decision_explanations (
            question_id TEXT PRIMARY KEY REFERENCES operator_questions(id) ON DELETE CASCADE,
            finished INTEGER NOT NULL DEFAULT 0,
            enqueued_at INTEGER NOT NULL
        );",
    )?;
    conn.execute_batch(
        "DROP VIEW IF EXISTS open_operator_questions;
         CREATE VIEW open_operator_questions AS
            SELECT
                oq.work_item_id,
                json_patch(
                    oq.question_json,
                    json_object(
                        'id', oq.id,
                        'asked_at', oq.created_at,
                        'execution_id', COALESCE(oq.execution_id, ''),
                        'run_summary', (
                            SELECT json_extract(wp.payload_json, '$.summary')
                            FROM worker_proposals wp
                            WHERE wp.id = oq.proposal_id
                        ),
                        'provenance', CASE
                            WHEN oq.gatekeeper_event_id IS NULL THEN NULL
                            ELSE (
                                SELECT json_object(
                                    'gatekeeper_event_id', ge.id,
                                    'origin', CASE ge.disposition
                                        WHEN 'forwarded' THEN 'rewritten'
                                        WHEN 'raised_card' THEN 'raised_by_coordinator'
                                        WHEN 'passthrough_unavailable' THEN 'passthrough_unavailable'
                                        WHEN 'passthrough_timeout' THEN 'passthrough_timeout'
                                        WHEN 'passthrough_loop_cap' THEN 'passthrough_loop_cap'
                                        WHEN 'passthrough_rate_limit' THEN 'passthrough_rate_limit'
                                        ELSE 'passthrough_unavailable'
                                    END,
                                    'decision_summary', ge.decision_summary,
                                    'original_question', CASE
                                        WHEN oq.original_question_json IS NULL THEN NULL
                                        ELSE json_object(
                                            'text', COALESCE(json_extract(oq.original_question_json, '$.text'), ''),
                                            'explanation', COALESCE(json_extract(oq.original_question_json, '$.explanation'), ''),
                                            'run_summary', (
                                                SELECT json_extract(wp2.payload_json, '$.summary')
                                                FROM worker_proposals wp2
                                                WHERE wp2.id = oq.proposal_id
                                            )
                                        )
                                    END
                                )
                                FROM gatekeeper_events ge
                                WHERE ge.id = oq.gatekeeper_event_id
                            )
                        END,
                        'preparing', json(CASE WHEN EXISTS (
                            SELECT 1 FROM finding_decision_explanations d
                            WHERE d.question_id = oq.id AND COALESCE(d.finished, 0) = 0
                        ) THEN 'true' ELSE 'false' END)
                    )
                ) AS view_json
            FROM operator_questions oq
            WHERE oq.status = 'open';",
    )?;
    Ok(())
}

fn now_epoch() -> i64 {
    boss_engine_utils::epoch_time::now_epoch_secs()
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
pub struct PendingDecision {
    pub question_id: String,
    pub work_item_id: String,
    pub owner_task_id: String,
    pub product_id: String,
    pub original: OperatorQuestion,
    /// `question_json` captured at prepare time; finish CAS-updates only this snapshot.
    pub published_json: String,
    pub context: serde_json::Value,
}

/// `prepare_finding_decisions` also discovers open questions from an older
/// engine (run once at startup); the card keeps its current wording and restart
/// resumes unfinished rows.
impl WorkDb {
    pub fn prepare_finding_decisions(&self) -> Result<Vec<PendingDecision>> {
        self.collect_finding_decisions(true)
    }

    /// Steady-state pass: only rows already queued and unfinished. Takes no
    /// write lock when nothing is queued, so an idle loop stays read-only.
    pub fn prepare_queued_finding_decisions(&self) -> Result<Vec<PendingDecision>> {
        self.collect_finding_decisions(false)
    }

    fn collect_finding_decisions(&self, discover: bool) -> Result<Vec<PendingDecision>> {
        let mut conn = self.connect()?;
        if !discover {
            let queued: bool = conn.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM finding_decision_explanations d
                    JOIN operator_questions q ON q.id = d.question_id
                    WHERE d.finished = 0 AND q.status = 'open')",
                [],
                |r| r.get(0),
            )?;
            if !queued {
                return Ok(Vec::new());
            }
        }
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let created_via_prefix = super::review_scope_gate::CREATED_VIA_PREFIX;
        let candidates = {
            let mut stmt = tx.prepare(
                "SELECT q.id, q.work_item_id, q.question_json, t.product_id, d.enqueued_at
                 FROM operator_questions q JOIN tasks t ON t.id = q.work_item_id
                 LEFT JOIN finding_decision_explanations d ON d.question_id = q.id
                 WHERE q.status = 'open' AND t.deleted_at IS NULL
                   AND COALESCE(d.finished, 0) = 0
                   AND (
                     d.question_id IS NOT NULL
                     OR (?2 AND (
                       t.created_via LIKE ?1
                       OR json_extract(q.question_json, '$.answer_type.kind') IN ('multiple_choice', 'per_item_choice')
                     ))
                   )
                 ORDER BY q.created_at, q.id",
            )?;
            stmt.query_map(params![format!("{created_via_prefix}%"), discover], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, Option<i64>>(4)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut pending = Vec::new();
        let now = now_epoch();
        for (question_id, work_item_id, question_json, product_id, enqueued_at) in candidates {
            let question: OperatorQuestion = match serde_json::from_str(&question_json) {
                Ok(question) => question,
                Err(err) => {
                    tracing::warn!(
                        question_id = question_id.as_str(),
                        %err,
                        "finding decision: skipping unparseable operator question"
                    );
                    continue;
                }
            };
            let task = match query_task(&tx, &work_item_id) {
                Ok(Some(task)) => task,
                Ok(None) => {
                    tracing::warn!(
                        question_id = question_id.as_str(),
                        work_item_id = work_item_id.as_str(),
                        "finding decision: skipping question with missing task"
                    );
                    continue;
                }
                Err(err) => {
                    tracing::warn!(
                        question_id = question_id.as_str(),
                        %err,
                        "finding decision: skipping question whose task could not be loaded"
                    );
                    continue;
                }
            };
            let is_scope = task
                .created_via
                .starts_with(super::review_scope_gate::CREATED_VIA_PREFIX);
            if !is_scope && !super::finding_confirmation::is_confirmation_decision(&question) {
                continue;
            }
            tx.execute(
                "UPDATE operator_questions
                 SET original_question_json = COALESCE(original_question_json, question_json)
                 WHERE id = ?1",
                [&question_id],
            )?;
            tx.execute(
                "INSERT OR IGNORE INTO finding_decision_explanations(question_id, enqueued_at) VALUES (?1, ?2)",
                params![question_id, now],
            )?;
            let enqueued_at: i64 = match enqueued_at {
                Some(value) => value,
                None => tx.query_row(
                    "SELECT enqueued_at FROM finding_decision_explanations WHERE question_id = ?1",
                    [&question_id],
                    |r| r.get(0),
                )?,
            };
            if now.saturating_sub(enqueued_at) >= EXPLAIN_DEADLINE_SECS {
                tx.execute(
                    "UPDATE finding_decision_explanations SET finished = 1 WHERE question_id = ?1",
                    [&question_id],
                )?;
                continue;
            }
            let owner_id = match &question.answer_type {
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
                stmt.query_map([&question_id], |r| {
                    Ok(serde_json::json!({
                        "finding_id":r.get::<_, String>(0)?, "disposition":r.get::<_, String>(1)?, "evidence":r.get::<_, String>(2)?
                    }))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?
            };
            let pr_url = match &question.answer_type {
                OperatorAnswerType::PerItemChoice {
                    subject: Some(subject), ..
                } => subject.pr_url.as_deref(),
                _ => task.pr_url.as_deref(),
            }
            .or(owner.pr_url.as_deref());
            let owner_task_id = owner.id.clone();
            let context = serde_json::json!({
                "pr_url":pr_url,
                "pr_title":title, "pr_description":body,
                "work_name":owner.name, "work_description":owner.description,
                "findings_and_rationale":task.description, "dispositions":dispositions,
                "missing_pr_snapshot":"If PR title or description is null, explicitly acknowledge that limit; do not invent PR intent."
            });
            pending.push(PendingDecision {
                question_id,
                work_item_id,
                owner_task_id,
                product_id,
                original: question,
                published_json: question_json,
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
        let changed = tx.execute(
            "UPDATE operator_questions SET question_json = ?2
             WHERE id = ?1 AND status = 'open' AND question_json = ?3",
            params![
                pending.question_id,
                serde_json::to_string(question)?,
                pending.published_json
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
        conn.execute(
            "INSERT INTO operator_questions(id, work_item_id, execution_id, proposal_id, question_json, original_question_json, status, created_at) VALUES ('oq_example', ?1, ?2, 'example', ?3, ?3, 'open', '1')",
            params![task.id, execution.id, serde_json::to_string(&question).unwrap()],
        )
        .unwrap();
        question
    }

    fn stored_question(db: &WorkDb) -> OperatorQuestion {
        let stored: String = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT question_json FROM operator_questions WHERE id = 'oq_example'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        serde_json::from_str(&stored).unwrap()
    }

    fn finished(db: &WorkDb) -> i64 {
        db.connect()
            .unwrap()
            .query_row(
                "SELECT finished FROM finding_decision_explanations WHERE question_id = 'oq_example'",
                [],
                |r| r.get(0),
            )
            .unwrap()
    }

    #[test]
    fn original_stays_answerable_and_inputs_survive_restart_and_fallback_is_not_retried_forever() {
        let (_dir, db) = crate::test_support::open_db();
        let original = fixture(&db);
        enqueue(&db.connect().unwrap(), "oq_example", &original).unwrap();
        let listed = db.list_operator_questions("oq_example").unwrap();
        assert!(listed[0].question.preparing);
        assert_eq!(listed[0].question.explanation, original.explanation);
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
        assert_eq!(stored_question(&db), original);
        let original_json: String = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT original_question_json FROM operator_questions WHERE id = 'oq_example'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            serde_json::from_str::<OperatorQuestion>(&original_json).unwrap(),
            original
        );
        let reopened = crate::test_support::open_with_cached_schema(db.path().to_path_buf()).unwrap();
        let resumed = reopened.prepare_finding_decisions().unwrap().remove(0);
        assert_eq!(resumed.original, original);
        assert!(reopened.finish_finding_decision(&resumed, &original).unwrap());
        assert!(reopened.prepare_finding_decisions().unwrap().is_empty());
        assert_eq!(stored_question(&reopened), original);
        assert!(
            !reopened.list_operator_questions("oq_example").unwrap()[0]
                .question
                .preparing
        );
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
                let mut rewritten = original.clone();
                rewritten.text = "A newer question".into();
                db.connect()
                    .unwrap()
                    .execute(
                        "UPDATE operator_questions SET question_json = ?1 WHERE id = 'oq_example'",
                        [serde_json::to_string(&rewritten).unwrap()],
                    )
                    .unwrap();
            }
            assert!(!db.finish_finding_decision(&pending, &original).unwrap());
        }
    }

    #[test]
    fn upgrade_adds_explanation_queue_without_rewriting_old_questions() {
        let (_dir, db) = crate::test_support::open_db();
        let original = fixture(&db);
        db.connect().unwrap().execute_batch("DROP TABLE finding_decision_explanations; DELETE FROM schema_migrations WHERE id = '20261204_2100_finding_decision_explanations';").unwrap();
        let upgraded = crate::test_support::open_with_cached_schema(db.path().to_path_buf()).unwrap();
        assert_eq!(upgraded.prepare_finding_decisions().unwrap().len(), 1);
        assert_eq!(stored_question(&upgraded), original);
    }

    #[test]
    fn gatekeeper_rewritten_confirmation_is_still_explained() {
        let (_dir, db) = crate::test_support::open_db();
        let original = fixture(&db);
        enqueue(&db.connect().unwrap(), "oq_example", &original).unwrap();
        let mut rewritten = original;
        rewritten.text = "A gatekeeper rewrite".into();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE operator_questions SET question_json = ?1 WHERE id = 'oq_example'",
                [serde_json::to_string(&rewritten).unwrap()],
            )
            .unwrap();
        let pending = db.prepare_finding_decisions().unwrap().remove(0);
        assert_eq!(pending.original, rewritten);
        assert_eq!(finished(&db), 0);
    }

    #[test]
    fn unparseable_row_is_skipped_without_aborting_the_pass() {
        let (_dir, db) = crate::test_support::open_db();
        let original = fixture(&db);
        let product_id: String = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT product_id FROM tasks WHERE id = (SELECT work_item_id FROM operator_questions WHERE id = 'oq_example')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let other = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(product_id)
                    .name("Unrelated")
                    .build(),
            )
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "INSERT INTO operator_questions(id, work_item_id, question_json, status, created_at)
                 VALUES ('oq_bad', ?1, '{not-json', 'open', '2')",
                [&other.id],
            )
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "INSERT INTO finding_decision_explanations(question_id, enqueued_at) VALUES ('oq_bad', 1)",
                [],
            )
            .unwrap();
        let pending = db.prepare_finding_decisions().unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].original, original);
    }

    #[test]
    fn overdue_row_fails_open_without_rewriting() {
        let (_dir, db) = crate::test_support::open_db();
        let original = fixture(&db);
        enqueue(&db.connect().unwrap(), "oq_example", &original).unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE finding_decision_explanations SET enqueued_at = 1 WHERE question_id = 'oq_example'",
                [],
            )
            .unwrap();
        assert!(db.prepare_finding_decisions().unwrap().is_empty());
        assert_eq!(stored_question(&db), original);
        assert_eq!(finished(&db), 1);
    }
}
