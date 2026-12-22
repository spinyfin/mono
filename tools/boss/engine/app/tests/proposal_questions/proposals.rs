// Behaviour tests for the worker proposal RPC surface: `SubmitProposal`
// and `ListProposals` dispatched into `app::proposals`.
//
// Every assertion goes request-in / response-out: a `FrontendRequest` is
// handed to its handler and the `FrontendEvent` it sends back is what gets
// checked. Nothing asserts which `WorkDb` method a handler called — the
// storage layer has its own direct coverage in `work/proposals.rs`, and the
// payload schemas in the `proposal-validation` crate. What is unique to this
// layer, and therefore what is tested here, is the join of the three:
// attribution from the socket peer, validation refusals reaching the caller
// as typed errors, and idempotency/rate-cap outcomes rendered as events.
//
// Attribution is exercised with the test process's own pid registered as a
// worker: `is_descendant_of_any` / `lookup_with_ancestor_walk` both treat a
// pid as its own ancestor, so registering `std::process::id()` makes this
// process look exactly like a worker session to the handler — the same trick
// `t03` and `trust_authorization` use.

use super::*;

use boss_protocol::{ProposalErrorCode, ProposalKind, ProposalState};
use serde_json::{Value, json};

mod answer_latency;
mod chore_questions;
mod decision_notifications;
mod dismissal;
mod force_launched_resume;
mod gated_answer;
mod gatekeeper_supersession;
mod multiple_choice;
mod prerequisites;
mod project_plans;
mod question_fixture;
mod stop_worker_answer;

fn operator_question_payload() -> Value {
    json!({"outcome":"blocked", "summary":"The scope needs authorization", "question":{
        "text":"Approve raising the file limit from 30 to 48?",
        "answer_type":{"kind":"yes_no"},
        "explanation":"All 48 files are needed for the requested migration."
    }})
}

async fn parked_question_task() -> (Arc<ServerState>, tempfile::TempDir, String, String) {
    parked_task_with_question(operator_question_payload()).await
}

fn prerequisite_question_payload() -> Value {
    json!({"outcome":"blocked", "summary":"CI is red on a fixture that races retention cleanup", "question":{
        "answer_type":{"kind":"create_prerequisite_task",
            "name":"Fix the retention-cleanup fixture race",
            "brief":"The shared fixture races retention cleanup. Fix it on main."},
        "explanation":"CI cannot go green until the fixture is fixed on main."
    }})
}

async fn parked_task_with_question(payload: Value) -> (Arc<ServerState>, tempfile::TempDir, String, String) {
    parked_task_with_question_kind(payload, false).await
}

use question_fixture::*;

async fn answer_question(state: &Arc<ServerState>, id: &str, value: bool) -> FrontendEvent {
    call_with_peer(
        state,
        None,
        FrontendRequest::AnswerOperatorQuestion {
            suppress_start: false,
            id: id.into(),
            answer: boss_protocol::OperatorAnswer::YesNo { value },
        },
    )
    .await
}

#[tokio::test]
async fn question_finalize_preserves_workspace_and_never_auto_dispatches() {
    let (state, _dir, execution_id, task_id) = parked_question_task().await;
    let db = &state.work_db;
    let task = question_task(&state, &task_id);
    assert_eq!(task.status, boss_protocol::TaskStatus::Blocked);
    assert_eq!(task.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    assert_eq!(
        task.blocked_detail.as_deref(),
        Some("Approve raising the file limit from 30 to 48?")
    );
    assert!(!task.autostart);
    let question = task.operator_question.as_ref().unwrap();
    assert_eq!(question.execution_id, execution_id);
    assert_eq!(question.run_summary.as_deref(), Some("The scope needs authorization"));
    assert_ne!(question.run_summary.as_deref(), Some(question.explanation.as_str()));
    let history = db.list_operator_questions(&task_id).unwrap();
    assert_eq!(history[0].question.run_summary, question.run_summary);
    assert_eq!(question.text, task.blocked_detail.as_deref().unwrap());
    let execution = db.get_execution(&execution_id).unwrap();
    assert_eq!(execution.status, boss_protocol::ExecutionStatus::Failed);
    assert!(execution.cube_lease_id.is_none());
    assert!(execution.cube_workspace_id.is_none());
    assert!(execution.workspace_path.is_none());
    assert_eq!(execution.preferred_workspace_id.as_deref(), Some("workspace-run-done"));
    assert!(db.list_attention_items_for_work_item(&task_id).unwrap().is_empty());
    assert!(db.list_attention_items(&execution_id).unwrap().is_empty());
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET autostart = 1 WHERE id = ?1", [&task_id])
        .unwrap();
    db.reconcile_product_executions(&task.product_id).unwrap();
    db.reconcile_active_dispatch(|_| false).unwrap();
    assert_eq!(db.list_executions(Some(&task_id)).unwrap().len(), 1);
    let listed = db.list_tasks(&task.product_id, None, None, false).unwrap();
    assert_eq!(
        listed.iter().find(|item| item.id == task_id).unwrap().operator_question,
        task.operator_question
    );
    let tree = db.get_work_tree(&task.product_id).unwrap();
    assert_eq!(
        tree.tasks
            .iter()
            .find(|item| item.id == task_id)
            .unwrap()
            .operator_question,
        task.operator_question
    );
}

#[tokio::test]
async fn question_summary_survives_upgrade_of_existing_projection() {
    let (state, dir, _, task_id) = parked_question_task().await;
    let expected = question_task(&state, &task_id).operator_question.unwrap();
    state
        .work_db
        .connect()
        .unwrap()
        .execute_batch(
            "DROP INDEX work_runs_live_persona;
         DROP INDEX work_runs_execution_persona_lease;
         ALTER TABLE work_runs DROP COLUMN persona;
         ALTER TABLE work_runs DROP COLUMN persona_lease_active;
         ALTER TABLE work_executions DROP COLUMN dispatch_wait_blocker_id;
         DROP INDEX work_executions_in_flight_idx; ALTER TABLE ci_remediations DROP COLUMN requeue_enqueued_at;
         ALTER TABLE ci_remediations DROP COLUMN queue_base_sha;
         ALTER TABLE execution_bookmarks DROP COLUMN base_commit;
         ALTER TABLE execution_bookmarks DROP COLUMN reconciliation_note;
         ALTER TABLE execution_bookmarks DROP COLUMN retired_at;
         ALTER TABLE execution_bookmarks DROP COLUMN retired_reason;
         ALTER TABLE tasks DROP COLUMN pr_updated_at;
         DROP VIEW open_operator_questions;
         CREATE VIEW open_operator_questions AS
         SELECT work_item_id, json_patch(question_json,
             json_object('id', id, 'asked_at', created_at, 'execution_id', execution_id)) AS view_json
         FROM operator_questions WHERE status = 'open';
         DROP TABLE dispatch_start_failures;
         DROP TRIGGER review_driver_execution_wait_epoch;
         ALTER TABLE work_executions DROP COLUMN dispatch_not_before_source;
         DROP TABLE schema_migrations;
         INSERT OR REPLACE INTO metadata VALUES ('schema_version', '35');",
        )
        .unwrap();
    assert!(
        question_task(&state, &task_id)
            .operator_question
            .unwrap()
            .run_summary
            .is_none()
    );
    let reopened = boss_work_db::test_support::open_with_cached_schema(dir.path().join("state.db")).unwrap();
    let boss_work_db::WorkItem::Task(task) = reopened.get_work_item(&task_id).unwrap() else {
        panic!("expected task");
    };
    assert_eq!(task.operator_question, Some(expected));
}

#[tokio::test]
async fn question_yes_appends_exact_authorization_and_mints_one_preserved_execution() {
    let (state, _dir, old_execution, task_id) = parked_question_task().await;
    let original = question_task(&state, &task_id);
    let question = original.operator_question.unwrap();
    let answer = answer_question(&state, &original.short_id.unwrap().to_string(), true).await;
    let FrontendEvent::WorkItemUpdated {
        item: boss_work_db::WorkItem::Task(task),
    } = answer
    else {
        panic!("expected updated task: {answer:?}");
    };
    assert_eq!(task.status, boss_protocol::TaskStatus::Todo);
    assert!(task.autostart);
    assert_eq!(task.last_status_actor, "human");
    assert!(task.blocked_reason.is_none());
    assert!(task.blocked_detail.is_none());
    assert!(task.operator_question.is_none());
    let history = state.work_db.list_operator_questions(&task_id).unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].status, boss_protocol::OperatorQuestionStatus::Answered);
    assert_eq!(history[0].answered_by.as_deref(), Some("human"));
    let timestamp = chrono::DateTime::from_timestamp(history[0].answered_at.as_ref().unwrap().parse().unwrap(), 0)
        .unwrap()
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    assert_eq!(
        task.description,
        format!(
            "Original brief\n\n---\n\n## Repo owner approval ({timestamp})\n\n\
- **Question the previous worker asked:** Approve raising the file limit from 30 to 48?\n\
- **Answer:** Yes\n\
- **The worker's explanation:** All 48 files are needed for the requested migration.\n\
- **Asked by run:** `{old_execution}`\n\n\
The repo owner recorded this answer. It is explicit, human-granted approval for exactly what the question asks and nothing broader. Treat it as the authorization the worker rules require before relaxing a check or exceeding a limit for this task; state in the PR body that this was approved by the repo owner on the date above. It does not authorize bypassing any other check, and it does not change what the repository's checks enforce.\n"
        )
    );
    let executions = state.work_db.list_executions(Some(&task_id)).unwrap();
    assert_eq!(executions.len(), 2);
    let next = executions
        .iter()
        .find(|execution| execution.id != old_execution)
        .unwrap();
    assert_eq!(next.status, boss_protocol::ExecutionStatus::Ready);
    assert_eq!(next.preferred_workspace_id.as_deref(), Some("workspace-run-done"));
    assert!(next.allow_dirty && next.prefer_is_soft);
    for selector in [&question.id, &task_id] {
        assert!(matches!(
            answer_question(&state, selector, true).await,
            FrontendEvent::WorkItemUpdated { .. }
        ));
    }
    assert_eq!(state.work_db.list_executions(Some(&task_id)).unwrap().len(), 2);
    assert_eq!(question_task(&state, &task_id).description, task.description);
    assert!(matches!(answer_question(&state, &question.id, false).await,
        FrontendEvent::OperatorQuestionError { error: boss_protocol::OperatorQuestionError::Conflict {
            state, answer: Some(boss_protocol::OperatorAnswer::YesNo { value: true })
        }} if state == "answered"));
}

#[tokio::test]
async fn question_answer_reports_a_minted_execution_only_for_the_first_answer() {
    let yes = boss_protocol::OperatorAnswer::YesNo { value: true };
    let no = boss_protocol::OperatorAnswer::YesNo { value: false };

    let (state, _dir, _, task_id) = parked_question_task().await;
    let minted = state
        .work_db
        .answer_operator_question(&task_id, yes.clone())
        .unwrap()
        .minted_execution;
    assert!(
        minted,
        "a first Yes mints a ready execution the scheduler must be kicked for"
    );
    let minted = state
        .work_db
        .answer_operator_question(&task_id, yes)
        .unwrap()
        .minted_execution;
    assert!(!minted, "an idempotent repeat mints nothing");

    let (state, _dir, _, task_id) = parked_question_task().await;
    let minted = state
        .work_db
        .answer_operator_question(&task_id, no.clone())
        .unwrap()
        .minted_execution;
    assert!(
        minted,
        "a No mints a ready execution so the next worker takes the declined path"
    );
    let minted = state
        .work_db
        .answer_operator_question(&task_id, no)
        .unwrap()
        .minted_execution;
    assert!(!minted, "an idempotent repeat mints nothing");
}

async fn parked_question_task_with_dispatch_bus() -> (Arc<ServerState>, tempfile::TempDir, String) {
    // `kick()` only publishes `DispatchReady` when the bus flag is on, which
    // is what makes the wakeup observable without racing a real scheduler.
    let temp = tempfile::tempdir().unwrap();
    let cfg = Arc::new(RuntimeConfig::from_parts(
        boss_engine_runtime::config::WorkConfig::builder()
            .cwd(temp.path().to_path_buf())
            .db_path(temp.path().join("state.db"))
            .enable_dispatch_ready_bus(true)
            .build(),
        None,
    ));
    let state = ServerState::new_arc_with_app_pid_and_merge_probe(
        cfg,
        None,
        None,
        ServerStateOverrides::builder()
            .cube_client(Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsCube))
            .execution_runner(Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsRunner))
            .build(),
    )
    .unwrap();
    state.feature_flags.set("worker_proposals", true).unwrap();
    state.feature_flags.set("run_done_proposals_seam", true).unwrap();
    let (execution, task) = new_execution(&state, "Run-done target");
    state
        .work_db
        .start_execution_run(
            &execution,
            "worker",
            "repo",
            "lease-run-done",
            "workspace-run-done",
            temp.path().to_str().unwrap(),
        )
        .unwrap();
    state
        .worker_registry
        .register(std::process::id() as libc::pid_t, execution.clone());
    {
        let conn = state.work_db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET kind = 'project_task', description = 'Original brief' WHERE id = ?1",
            [&task],
        )
        .unwrap();
        conn.execute(
            "UPDATE work_executions SET kind = 'task_implementation' WHERE id = ?1",
            [&execution],
        )
        .unwrap();
    }
    submitted(
        call_with_peer(
            &state,
            Some(std::process::id() as libc::pid_t),
            submit_request(&execution, ProposalKind::RunDone, operator_question_payload()),
        )
        .await,
    );
    (state, temp, task)
}

async fn dispatch_ready_count(subscription: &mut boss_event_bus::Subscription) -> usize {
    let mut count = 0;
    while let Ok(Some(_)) = tokio::time::timeout(std::time::Duration::from_millis(200), subscription.recv()).await {
        count += 1;
    }
    count
}

/// A first Yes mints a ready execution, and answering through the RPC handler
/// must wake the scheduler so the restart does not wait for the heartbeat.
/// Only the Yes path is asserted: every handled answer also publishes a work
/// invalidation, which kicks the scheduler on its own, so a No or an
/// idempotent repeat is not a "no wakeup" case at this layer (the storage
/// layer's `minted` flag, tested above, is what distinguishes them).
#[tokio::test]
async fn question_yes_answer_through_the_handler_wakes_the_scheduler() {
    let (state, _dir, task_id) = parked_question_task_with_dispatch_bus().await;
    let mut wakeups = state
        .execution_coordinator
        .event_bus()
        .subscribe(boss_event_bus::TopicFilter::kind(
            boss_event_bus::EventKind::DispatchReady,
        ));
    assert_eq!(
        dispatch_ready_count(&mut wakeups).await,
        0,
        "nothing wakes before the answer"
    );
    assert!(matches!(
        answer_question(&state, &task_id, true).await,
        FrontendEvent::WorkItemUpdated { .. }
    ));
    assert!(
        dispatch_ready_count(&mut wakeups).await >= 1,
        "a Yes answer wakes the scheduler"
    );
    let task = question_task(&state, &task_id);
    assert!(task.autostart);
    assert_eq!(state.work_db.list_executions(Some(&task_id)).unwrap().len(), 2);
}

#[tokio::test]
async fn question_survives_external_ref_and_automation_reads() {
    let (state, _dir, _, task_id) = parked_question_task().await;
    let db = &state.work_db;
    let expected = question_task(&state, &task_id).operator_question;
    assert!(expected.is_some());
    db.set_external_ref(&task_id, "github", "spinyfin/mono#560", &json!({"issue_number": 560}))
        .unwrap();
    let automation = db
        .create_automation(
            boss_protocol::CreateAutomationInput::builder()
                .product_id(question_task(&state, &task_id).product_id)
                .name("auto-q")
                .trigger(boss_protocol::AutomationTrigger::Schedule {
                    cron: "0 14 * * *".to_owned(),
                    timezone: "UTC".to_owned(),
                })
                .standing_instruction("x")
                .build(),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET source_automation_id = ?2 WHERE id = ?1",
            [&task_id, &automation.id],
        )
        .unwrap();

    let boss_work_db::WorkItem::Task(linked) = db.get_task_with_external_ref(&task_id).unwrap() else {
        panic!("expected task");
    };
    assert_eq!(linked.operator_question, expected);
    let found = db.find_by_external_ref("github", "spinyfin/mono#560").unwrap().unwrap();
    assert_eq!(found.operator_question, expected);
    let produced = db.list_tasks_for_automation(&automation.id).unwrap();
    assert_eq!(produced.len(), 1);
    assert_eq!(produced[0].operator_question, expected);
}

#[tokio::test]
async fn question_no_records_the_declined_path_and_redispatches() {
    let (state, _dir, old_execution, task_id) = parked_question_task().await;
    assert!(matches!(
        answer_question(&state, &task_id, false).await,
        FrontendEvent::WorkItemUpdated { .. }
    ));
    let task = question_task(&state, &task_id);
    assert_eq!(task.status, boss_protocol::TaskStatus::Todo);
    assert!(task.autostart);
    assert!(task.blocked_reason.is_none());
    assert!(task.blocked_detail.is_none());
    assert!(task.operator_question.is_none());
    assert!(
        task.description
            .starts_with("Original brief\n\n---\n\n## Recorded answer (")
    );
    assert!(task.description.contains("- **Answer:** No\n"));
    assert!(
        task.description
            .contains("Approve raising the file limit from 30 to 48?")
    );
    assert!(
        task.description
            .contains("All 48 files are needed for the requested migration.")
    );
    assert!(task.description.contains("grants no authorization"));
    assert!(task.description.contains(&format!("`{old_execution}`")));
    assert!(
        state
            .work_db
            .list_executions(Some(&task_id))
            .unwrap()
            .iter()
            .any(|e| e.status == boss_protocol::ExecutionStatus::Ready && e.id != old_execution),
        "No mints a ready execution so the next worker takes the declined path"
    );
    assert!(matches!(
        answer_question(&state, &task_id, false).await,
        FrontendEvent::WorkItemUpdated { .. }
    ));
    assert_eq!(state.work_db.list_executions(Some(&task_id)).unwrap().len(), 2);
}

#[tokio::test]
async fn question_restart_delete_and_edits_withdraw_atomically() {
    for action in ["restart", "delete", "status", "reason"] {
        let (state, _dir, _, task_id) = parked_question_task().await;
        let question_id = question_task(&state, &task_id).operator_question.unwrap().id;
        let reason = match action {
            "restart" => {
                state
                    .work_db
                    .request_execution(
                        boss_protocol::RequestExecutionInput::builder()
                            .work_item_id(&task_id)
                            .build(),
                    )
                    .unwrap();
                "restarted_without_answer"
            }
            "delete" => {
                state.work_db.delete_work_item(&task_id).unwrap();
                "task_deleted"
            }
            "status" => {
                state
                    .work_db
                    .update_work_item(
                        &task_id,
                        boss_protocol::WorkItemPatch {
                            status: Some("todo".into()),
                            ..Default::default()
                        },
                    )
                    .unwrap();
                "status_edited"
            }
            _ => {
                state
                    .work_db
                    .update_work_item(
                        &task_id,
                        boss_protocol::WorkItemPatch {
                            blocked_reason: Some("operator_override".into()),
                            ..Default::default()
                        },
                    )
                    .unwrap();
                "reason_edited"
            }
        };
        let record = state.work_db.list_operator_questions(&task_id).unwrap().remove(0);
        assert_eq!(
            record.status,
            boss_protocol::OperatorQuestionStatus::Withdrawn,
            "{action}"
        );
        assert_eq!(record.withdrawn_reason.as_deref(), Some(reason));
        let response = answer_question(&state, &question_id, true).await;
        if action == "delete" {
            assert!(matches!(
                response,
                FrontendEvent::OperatorQuestionError {
                    error: boss_protocol::OperatorQuestionError::NotFound
                }
            ));
        } else {
            assert!(matches!(response, FrontendEvent::OperatorQuestionError {
                error: boss_protocol::OperatorQuestionError::Conflict { state, .. }
            } if state == "withdrawn"));
        }
    }
}

#[tokio::test]
async fn question_answer_is_recorded_when_dispatch_cannot_create_an_execution() {
    for suppress_start in [false, true] {
        let (state, _dir, _, task_id) =
            parked_task_with_question_route(operator_question_payload(), false, Some(false)).await;
        let before = question_task(&state, &task_id);
        let repo: Option<String> = state
            .work_db
            .connect()
            .unwrap()
            .query_row(
                "SELECT repo_remote_url FROM products WHERE id = ?1",
                [&before.product_id],
                |row| row.get(0),
            )
            .unwrap();
        // Repository resolution is part of starting the work. Its failure must not
        // undo the answer: the answer and its brief are recorded regardless.
        state
            .work_db
            .connect()
            .unwrap()
            .execute(
                "UPDATE products SET repo_remote_url = NULL WHERE id = ?1",
                [&before.product_id],
            )
            .unwrap();
        let response = call_with_peer(
            &state,
            None,
            FrontendRequest::AnswerOperatorQuestion {
                suppress_start,
                id: task_id.clone(),
                answer: boss_protocol::OperatorAnswer::YesNo { value: true },
            },
        )
        .await;
        assert!(
            matches!(response, FrontendEvent::WorkItemUpdated { .. }),
            "suppress_start={suppress_start}: {response:?}"
        );
        let after = question_task(&state, &task_id);
        assert_ne!(after.description, before.description);
        let records = state.work_db.list_operator_questions(&task_id).unwrap();
        assert_eq!(records[0].status, boss_protocol::OperatorQuestionStatus::Answered);
        assert!(records[0].answer.is_some());

        // The row is not stranded silently: the sticky attention names the problem.
        let open_attention = |state: &ServerState| -> i64 {
            state
                .work_db
                .connect()
                .unwrap()
                .query_row(
                    "SELECT COUNT(*) FROM work_attention_items
                     WHERE work_item_id = ?1 AND kind = 'repo_unresolved' AND status = 'open'",
                    [&task_id],
                    |row| row.get(0),
                )
                .unwrap()
        };
        assert_eq!(open_attention(&state), 1, "suppress_start={suppress_start}");

        // Restoring the repository recovers the row without a second answer.
        state
            .work_db
            .connect()
            .unwrap()
            .execute(
                "UPDATE products SET repo_remote_url = ?2 WHERE id = ?1",
                rusqlite::params![before.product_id, repo],
            )
            .unwrap();
        state.work_db.reconcile_product_executions(&before.product_id).unwrap();
        state.work_db.reconcile_product_executions(&before.product_id).unwrap();
        let live = state
            .work_db
            .list_executions(Some(&task_id))
            .unwrap()
            .into_iter()
            .filter(|execution| !execution.status.is_terminal())
            .count();
        assert_eq!(live, 1, "exactly one continuation (suppress_start={suppress_start})");
        assert_eq!(open_attention(&state), 0, "the attention lowers once the repo resolves");
    }
}

#[tokio::test]
async fn question_edit_between_acceptance_and_finalize_is_not_overwritten() {
    let (state, _dir, execution_id, task_id) = live_chore_execution();
    state.feature_flags.set("worker_terminal_protocol", false).unwrap();
    state.feature_flags.set("run_done_proposals_seam", false).unwrap();
    state
        .work_db
        .connect()
        .unwrap()
        .execute("UPDATE tasks SET kind = 'project_task' WHERE id = ?1", [&task_id])
        .unwrap();
    submitted(
        call_with_peer(
            &state,
            Some(std::process::id() as libc::pid_t),
            submit_request(&execution_id, ProposalKind::RunDone, operator_question_payload()),
        )
        .await,
    );
    state
        .work_db
        .update_work_item(
            &task_id,
            boss_protocol::WorkItemPatch {
                status: Some("todo".into()),
                ..Default::default()
            },
        )
        .unwrap();
    let question = state
        .work_db
        .execution_operator_question(&execution_id)
        .unwrap()
        .unwrap();
    state
        .work_db
        .record_worker_awaiting_operator_answer(&execution_id, "late finalization", &question)
        .unwrap();
    let task = question_task(&state, &task_id);
    assert_eq!(task.status, boss_protocol::TaskStatus::Todo);
    assert!(task.operator_question.is_none());
    let record = state.work_db.list_operator_questions(&task_id).unwrap().remove(0);
    assert_eq!(record.status, boss_protocol::OperatorQuestionStatus::Withdrawn);
    assert_eq!(record.withdrawn_reason.as_deref(), Some("status_edited"));
    assert!(matches!(
        answer_question(&state, &record.question.id, true).await,
        FrontendEvent::OperatorQuestionError {
            error: boss_protocol::OperatorQuestionError::Conflict { .. }
        }
    ));
}
