//! Runtime policy for structurally declared human-confirmation prerequisites.
use super::*;

const FLAG: &str = "human_prerequisite_answers";

pub(crate) fn enabled(conn: &Connection) -> Result<bool> {
    let value: Option<String> = conn
        .query_row("SELECT value FROM metadata WHERE key = ?1", [FLAG], |row| row.get(0))
        .optional()?;
    Ok(value.as_deref() != Some("false"))
}

/// Project the effective answer policy without changing the durable question.
pub(crate) fn present_task_question(conn: &Connection, task: &mut Task) -> Result<()> {
    if let Some(view) = &mut task.operator_question
        && matches!(view.answer_type, boss_protocol::OperatorAnswerType::YesNoWait { .. })
        && !enabled(conn)?
    {
        view.answer_type = boss_protocol::OperatorAnswerType::YesNo;
        let mut in_no = false;
        let mut replaced = false;
        let mut lines = Vec::new();
        for line in view.explanation.lines() {
            if line.trim() == "No:" && !replaced {
                replaced = true;
                lines.push(line);
                lines.push("Human confirmation tasks are disabled. No restarts the worker with your answer; it does not create a task or wait for a person.");
                in_no = true;
            } else if in_no && line.trim() != "Recommendation:" {
                continue;
            } else {
                in_no = false;
                lines.push(line);
            }
        }
        view.explanation = lines.join("\n");
    }
    Ok(())
}

impl WorkDb {
    /// Answer-time policy: toggling affects open questions, but never removes
    /// dependencies created by an earlier answer. OFF restores No -> restart.
    pub fn set_human_prerequisite_answers(&self, enabled: bool) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "INSERT INTO metadata(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value WHERE value != excluded.value",
            params![FLAG, enabled.to_string()],
        )?;
        if changed != 0 {
            tx.execute("INSERT INTO board_changes(source) VALUES ('metadata')", [])?;
        }
        tx.commit()?;
        Ok(())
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
    fn open_card_tracks_policy_toggles_without_changing_the_stored_question() {
        let (_dir, db, task, _) = fixture(&question());
        for enabled in [false, true] {
            db.set_human_prerequisite_answers(enabled).unwrap();
            let item = db.get_work_item(&task.id).unwrap();
            let boss_protocol::WorkItem::Task(projected) = item else {
                panic!("expected task")
            };
            let question = projected.operator_question.unwrap();
            if !enabled {
                assert!(question.explanation.contains("No restarts the worker"));
                assert!(!question.explanation.contains("No:\nWait for a person"));
            }
            let answer_type = question.answer_type;
            assert_eq!(matches!(answer_type, OperatorAnswerType::YesNoWait { .. }), enabled);
            let stored = query_task(&db.connect().unwrap(), &task.id).unwrap().unwrap();
            assert!(matches!(
                stored.operator_question.unwrap().answer_type,
                OperatorAnswerType::YesNoWait { .. }
            ));
        }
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

    fn fallback_fixture(timeout: bool) -> (tempfile::TempDir, WorkDb, Task, Attention, AttentionGroup) {
        let (_dir, db) = crate::test_support::open_db();
        let product = crate::test_support::create_test_product(&db);
        let task = crate::test_support::create_test_chore(&db, product.id, "Roll out after confirmation");
        let exec = crate::test_support::create_ready_chore_execution(&db, task.id.clone());
        db.start_execution_run(&exec.id, "worker", "session", "lease", "workspace", "/tmp/workspace")
            .unwrap();
        let q = question();
        let payload = serde_json::to_string(&boss_protocol::RunDoneProposalPayload {
            outcome: boss_protocol::RunDoneOutcome::Blocked,
            summary: "Awaiting maintenance window".into(),
            question: Some(q.clone()),
            queue_ci_evidence: None,
            superseded_by: None,
        })
        .unwrap();
        db.submit_worker_proposal_with_apply_flags(
            SubmitWorkerProposalInput {
                execution_id: &exec.id,
                work_item_id: &task.id,
                kind: boss_protocol::ProposalKind::RunDone,
                payload_json: &payload,
                idempotency_key: "wait-for-window",
            },
            ProposalApplyFlags {
                background_coordinator: timeout,
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
        db.record_worker_awaiting_operator_answer(&exec.id, "Awaiting maintenance window", &q)
            .unwrap();
        let (attention, group) = if timeout {
            let event = db.get_active_gatekeeper_event_for_item(&task.id).unwrap().unwrap();
            // A lifecycle change prevents parking the source when the coordinator times out.
            crate::task_status_audit::execute(
                &db.connect().unwrap(),
                "fallback_test",
                "engine",
                "UPDATE tasks SET blocked_reason = 'worker_failed' WHERE id = ?1",
                [&task.id],
            )
            .unwrap();
            let now = event.created_at.parse::<i64>().unwrap() + crate::gatekeeper::GATEKEEPER_QUEUED_DEADLINE_SECS;
            let promoted = db
                .promote_overdue_gatekeeper_events(
                    now,
                    crate::gatekeeper::GATEKEEPER_QUEUED_DEADLINE_SECS,
                    crate::gatekeeper::GATEKEEPER_EVALUATION_DEADLINE_SECS,
                )
                .unwrap();
            assert_eq!(promoted.len(), 1);
            assert!(promoted[0].question_attention.is_some());
            let groups = db
                .list_attention_groups(&task.product_id, None, None, Some("question"), None)
                .unwrap();
            let group = groups
                .into_iter()
                .find(|g| g.grouping_key.starts_with("worker_question|"))
                .unwrap();
            let attention = db.list_attentions_for_group(&group.id).unwrap().remove(0);
            (attention, group)
        } else {
            crate::attentions::worker_questions::create_in_tx(&db.connect().unwrap(), &task, &exec.id, &q).unwrap()
        };
        assert_eq!(attention.question_type.as_deref(), Some("yes_no"));
        assert!(
            attention
                .prompt_text
                .as_deref()
                .unwrap()
                .contains("No creates a human-driven prerequisite")
        );
        (_dir, db, task, attention, group)
    }

    #[test]
    fn fallback_no_waits_for_one_human_gate_and_replays_are_inert() {
        for timeout in [false, true] {
            let (_dir, db, _source, attention, group) = fallback_fixture(timeout);
            db.answer_attention(&attention.id, Some("no".into()), false, false)
                .unwrap();
            db.answer_attention(&attention.id, Some("no".into()), false, false)
                .unwrap();
            let checker = crate::pr_state::FakePrStateChecker::always(crate::pr_state::PrOpenState::Open);
            let result = db
                .action_attention_group(&group.id, false, &Default::default(), &checker)
                .unwrap();
            let dependent_id = &result.produced_work_item_ids[0];
            let gate = gates(&db).pop().unwrap();
            assert!(!gate.autostart);
            assert!(db.latest_execution_for_work_item(&gate.id).unwrap().is_none());
            let conn = db.connect().unwrap();
            let dependent = query_task(&conn, dependent_id).unwrap().unwrap();
            assert_eq!(dependent.blocked_reason.as_deref(), Some("dependency"));
            let edges = deps::prerequisites_of(&conn, dependent_id, Some(RELATION_BLOCKS)).unwrap();
            assert_eq!(edges.len(), 1);
            assert_eq!(edges[0].prerequisite_id, gate.id);
            drop(conn);
            assert_eq!(
                db.latest_execution_for_work_item(dependent_id).unwrap().unwrap().status,
                ExecutionStatus::WaitingDependency
            );
            db.set_human_prerequisite_answers(false).unwrap();
            let error = db
                .answer_attention(&attention.id, Some("no".into()), false, false)
                .unwrap_err();
            assert!(error.to_string().contains("its members can no longer be changed"));
            let replay = db
                .action_attention_group(&group.id, false, &Default::default(), &checker)
                .unwrap();
            assert!(replay.produced_work_item_ids.is_empty());
            assert_eq!(gates(&db).len(), 1);
            db.update_work_item_as_actor(
                &gate.id,
                WorkItemPatch::builder()
                    .status("done")
                    .completion_summary("Window confirmed")
                    .build(),
                "human",
            )
            .unwrap();
            let released = query_task(&db.connect().unwrap(), dependent_id).unwrap().unwrap();
            assert!(released.blocked_reason.is_none());
            assert_eq!(
                db.latest_execution_for_work_item(dependent_id).unwrap().unwrap().status,
                ExecutionStatus::Ready
            );
        }
    }

    #[test]
    fn fallback_yes_and_flag_off_no_resolve_without_human_gate() {
        for (enabled, answer) in [(true, "yes"), (false, "no")] {
            let (_dir, db, _source, attention, group) = fallback_fixture(true);
            db.set_human_prerequisite_answers(enabled).unwrap();
            db.answer_attention(&attention.id, Some(answer.into()), false, false)
                .unwrap();
            let result = db
                .action_attention_group(
                    &group.id,
                    false,
                    &Default::default(),
                    &crate::pr_state::FakePrStateChecker::always(crate::pr_state::PrOpenState::Open),
                )
                .unwrap();
            assert_eq!(result.group.state, "actioned");
            assert_eq!(result.produced_work_item_ids.len(), 1);
            assert!(gates(&db).is_empty());
            let successor = query_task(&db.connect().unwrap(), &result.produced_work_item_ids[0])
                .unwrap()
                .unwrap();
            assert!(successor.blocked_reason.is_none());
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
