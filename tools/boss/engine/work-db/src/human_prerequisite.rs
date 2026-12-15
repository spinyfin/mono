//! Runtime policy for structurally declared human-confirmation prerequisites.
use super::*;

const FLAG: &str = "human_prerequisite_answers";

pub(crate) fn enabled(conn: &Connection) -> Result<bool> {
    let value: Option<String> = conn
        .query_row("SELECT value FROM metadata WHERE key = ?1", [FLAG], |row| row.get(0))
        .optional()?;
    Ok(value.as_deref() != Some("false"))
}

impl WorkDb {
    /// Answer-time policy: toggling affects open questions, but never removes
    /// dependencies created by an earlier answer. OFF restores No -> restart.
    pub fn set_human_prerequisite_answers(&self, enabled: bool) -> Result<()> {
        self.set_metadata(FLAG, &enabled.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_protocol::{CreateProjectInput, OperatorAnswer, OperatorAnswerType, OperatorQuestion};

    fn question() -> OperatorQuestion {
        OperatorQuestion {
            text: "Proceed with the rollout now?".into(),
            answer_type: OperatorAnswerType::YesNoWait {
                name: "Confirm the maintenance window".into(),
                brief: "A person confirms that the maintenance window is open.".into(),
            },
            explanation: "Context:\nThe rollout needs an open maintenance window.\nYes:\nProceed now.\nNo:\nWait for a person to confirm the window.\nRecommendation:\nWait until the window is confirmed.".into(),
        }
    }

    fn fixture(question: &OperatorQuestion) -> (tempfile::TempDir, WorkDb, Task, String) {
        let (dir, db) = crate::test_support::open_db();
        let product = crate::test_support::create_test_product(&db);
        let project = db
            .create_project(
                CreateProjectInput::builder()
                    .product_id(&product.id)
                    .name("Release")
                    .goal("Roll out safely")
                    .build(),
            )
            .unwrap();
        let task = db
            .create_task(
                CreateTaskInput::builder()
                    .product_id(&product.id)
                    .project_id(&project.id)
                    .name("Roll out the change")
                    .build(),
            )
            .unwrap();
        let exec = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&task.id)
                    .kind(ExecutionKind::TaskImplementation)
                    .build(),
            )
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET status = 'running' WHERE id = ?1",
                [&exec.id],
            )
            .unwrap();
        crate::pr_flow::insert_question(&db.connect().unwrap(), &exec.id, "prop_wait", question).unwrap();
        db.record_worker_awaiting_operator_answer(&exec.id, "Awaiting a decision", question)
            .unwrap();
        let id = query_task(&db.connect().unwrap(), &task.id)
            .unwrap()
            .unwrap()
            .operator_question
            .unwrap()
            .id;
        (dir, db, task, id)
    }

    fn gates(db: &WorkDb) -> Vec<Task> {
        let conn = db.connect().unwrap();
        let mut stmt = conn.prepare("SELECT id FROM tasks WHERE human_driven = 1").unwrap();
        stmt.query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .map(|id| query_task(&conn, &id.unwrap()).unwrap().unwrap())
            .collect()
    }

    #[test]
    fn no_creates_human_gate_and_completion_releases_normal_dependency() {
        let (_dir, db, task, id) = fixture(&question());
        let outcome = db
            .answer_operator_question(&id, OperatorAnswer::YesNo { value: false })
            .unwrap();
        assert!(!outcome.minted_execution);
        assert!(outcome.dispatch_work_item_id.is_none());
        let gate = gates(&db).pop().unwrap();
        assert_eq!(outcome.prerequisite_work_item_id.as_deref(), Some(gate.id.as_str()));
        assert_eq!(gate.project_id, task.project_id);
        assert_eq!(gate.product_id, task.product_id);
        assert!(!gate.autostart);
        assert_eq!(gate.name, "Confirm the maintenance window");
        assert!(db.latest_execution_for_work_item(&gate.id).unwrap().is_none());
        assert!(
            db.request_execution(RequestExecutionInput::builder().work_item_id(&gate.id).build())
                .is_err()
        );
        let conn = db.connect().unwrap();
        let parked = query_task(&conn, &task.id).unwrap().unwrap();
        assert_eq!(parked.blocked_reason.as_deref(), Some("dependency"));
        assert!(parked.operator_question.is_none());
        let edges = deps::prerequisites_of(&conn, &task.id, Some(RELATION_BLOCKS)).unwrap();
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].prerequisite_id, gate.id);
        let answer: (String, String) = conn
            .query_row(
                "SELECT status, answer_json FROM operator_questions WHERE id = ?1",
                [&id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(answer.0, "answered");
        assert_eq!(
            serde_json::from_str::<OperatorAnswer>(&answer.1).unwrap(),
            OperatorAnswer::YesNo { value: false }
        );
        drop(conn);
        assert_eq!(
            db.latest_execution_for_work_item(&task.id).unwrap().unwrap().status,
            ExecutionStatus::WaitingDependency
        );
        // Replays cannot create a second item, including after a flag toggle.
        db.set_human_prerequisite_answers(false).unwrap();
        assert!(
            !db.answer_operator_question(&id, OperatorAnswer::YesNo { value: false })
                .unwrap()
                .minted_execution
        );
        assert_eq!(gates(&db).len(), 1);
        db.update_work_item_as_actor(
            &gate.id,
            WorkItemPatch::builder()
                .status("done")
                .completion_summary("The maintenance window is open.")
                .build(),
            "human",
        )
        .unwrap();
        let released = query_task(&db.connect().unwrap(), &task.id).unwrap().unwrap();
        assert_eq!(released.status, TaskStatus::Todo);
        assert!(released.autostart);
        assert!(released.blocked_reason.is_none());
        assert_eq!(
            db.latest_execution_for_work_item(&task.id).unwrap().unwrap().status,
            ExecutionStatus::Ready
        );
        assert!(db.latest_execution_for_work_item(&gate.id).unwrap().is_none());
    }

    #[test]
    fn yes_and_plain_alternative_no_continue_without_gates() {
        for (answer_type, value) in [(question().answer_type, true), (OperatorAnswerType::YesNo, false)] {
            let q = OperatorQuestion {
                answer_type,
                ..question()
            };
            let (_dir, db, task, id) = fixture(&q);
            db.answer_operator_question(&id, OperatorAnswer::YesNo { value })
                .unwrap();
            assert!(gates(&db).is_empty());
            let after = query_task(&db.connect().unwrap(), &task.id).unwrap().unwrap();
            assert!(after.blocked_reason.is_none());
            assert!(after.autostart);
            assert_ne!(
                db.latest_execution_for_work_item(&task.id).unwrap().unwrap().status,
                ExecutionStatus::WaitingDependency
            );
        }
    }

    #[test]
    fn flag_is_evaluated_when_open_question_is_answered() {
        for enabled_at_answer in [false, true] {
            let (_dir, db, task, id) = fixture(&question());
            db.set_human_prerequisite_answers(!enabled_at_answer).unwrap();
            db.set_human_prerequisite_answers(enabled_at_answer).unwrap();
            db.answer_operator_question(&id, OperatorAnswer::YesNo { value: false })
                .unwrap();
            let after = query_task(&db.connect().unwrap(), &task.id).unwrap().unwrap();
            if enabled_at_answer {
                assert_eq!(after.blocked_reason.as_deref(), Some("dependency"));
                assert_eq!(gates(&db).len(), 1);
            } else {
                assert!(after.blocked_reason.is_none());
                assert!(gates(&db).is_empty());
                assert!(after.description.contains("declined"));
            }
        }
    }

    #[test]
    fn invalid_gate_rolls_back_answer_and_leaves_question_open() {
        let (_dir, db, task, id) = fixture(&question());
        let mut invalid = question();
        invalid.answer_type = OperatorAnswerType::YesNoWait {
            name: "".into(),
            brief: "Condition".into(),
        };
        db.connect()
            .unwrap()
            .execute(
                "UPDATE operator_questions SET question_json = ?2 WHERE id = ?1",
                params![id, serde_json::to_string(&invalid).unwrap()],
            )
            .unwrap();
        let before = db.latest_execution_for_work_item(&task.id).unwrap();
        let error = db
            .answer_operator_question(&id, OperatorAnswer::YesNo { value: false })
            .unwrap_err();
        assert!(error.to_string().contains("human prerequisite"), "{error:#}");
        assert!(gates(&db).is_empty());
        let conn = db.connect().unwrap();
        let state: (String, Option<String>) = conn
            .query_row(
                "SELECT status, answer_json FROM operator_questions WHERE id = ?1",
                [&id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(state, ("open".into(), None));
        assert_eq!(
            query_task(&conn, &task.id).unwrap().unwrap().blocked_reason.as_deref(),
            Some("awaiting_operator_answer")
        );
        assert!(
            deps::prerequisites_of(&conn, &task.id, Some(RELATION_BLOCKS))
                .unwrap()
                .is_empty()
        );
        drop(conn);
        assert_eq!(
            db.latest_execution_for_work_item(&task.id).unwrap().map(|e| e.id),
            before.map(|e| e.id)
        );
    }
}
