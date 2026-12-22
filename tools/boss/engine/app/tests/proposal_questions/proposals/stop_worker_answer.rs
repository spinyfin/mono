// An owner's answer bound to `stop-worker`: the database layer cancels the
// execution in the answer transaction, and the handler then tears down the
// worker's pane and workspace lease. These tests cover that teardown.
use super::*;

const EXPLANATION: &str = "Context:\nA worker is on the prerequisite.\nYes:\nThe worker is stopped.\nNo:\nThe worker \
     keeps running.\nRecommendation:\nI recommend Yes because the worker is stuck.";

/// A stuck chore that waits on a prerequisite with a live worker, and a
/// question from a progression run on the chore binding `stop-worker` on the
/// prerequisite to Yes. Returns the state, the question id and the worker's
/// execution id.
async fn stop_worker_question() -> (Arc<ServerState>, tempfile::TempDir, String, String) {
    let (state, dir, worker_execution, prerequisite) = live_chore_execution();
    prepare_workspace_teardown(&state, &worker_execution);
    let product = match state.work_db.get_work_item(&prerequisite).unwrap() {
        boss_work_db::WorkItem::Task(task) | boss_work_db::WorkItem::Chore(task) => task.product_id,
        other => panic!("expected a task or chore, got {other:?}"),
    };
    let item = boss_engine_runtime::test_support::create_test_chore_manual(&state.work_db, &product, "Waits").id;
    state
        .work_db
        .connect()
        .unwrap()
        .execute_batch(&format!(
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'dependency', autostart = 0 WHERE id = '{item}';
             INSERT INTO work_item_dependencies (dependent_id, prerequisite_id, created_at)
             VALUES ('{item}', '{prerequisite}', 'now')"
        ))
        .unwrap();
    let run = state
        .work_db
        .create_execution(
            boss_protocol::CreateExecutionInput::builder()
                .work_item_id(&item)
                .kind(boss_protocol::ExecutionKind::Progression)
                .status(boss_protocol::ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    state.work_db.capture_progression_neighbourhood(&run.id).unwrap();
    state
        .work_db
        .record_progression_episode(&run.id, "fingerprint", "S4_dependency")
        .unwrap();
    state
        .worker_registry
        .register(std::process::id() as libc::pid_t, run.id.clone());
    let payload = json!({
        "outcome": "blocked", "summary": "The prerequisite's worker is stuck", "criterion": "1",
        "question": {"text": "Stop the worker on the prerequisite?",
                     "answer_type": {"kind": "yes_no"}, "explanation": EXPLANATION},
        "answer_actions": [{"answer": "yes", "action": {"kind": "stop_worker", "item": prerequisite}}],
    });
    submitted(
        call_with_peer(
            &state,
            Some(std::process::id() as libc::pid_t),
            submit_request(&run.id, ProposalKind::RunDone, payload),
        )
        .await,
    );
    state.work_db.finish_progression_declared(&run.id).unwrap();
    let question = state.work_db.list_operator_questions(&item).unwrap().remove(0).question;
    (state, dir, question.id, worker_execution)
}

fn worker_released(state: &ServerState, execution: &str) -> bool {
    state.worker_registry.slot_for_run(execution).is_none()
        && state.work_db.get_execution(execution).unwrap().cube_lease_id.is_none()
}

async fn wait_for_release(state: &ServerState, execution: &str) {
    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        while !worker_released(state, execution) {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the stopped worker's pane slot and workspace lease are released after the answer commits");
}

#[tokio::test]
async fn the_owners_stop_worker_answer_releases_the_pane_and_lease_after_commit() {
    let (state, _dir, question, worker) = stop_worker_question().await;
    assert!(!worker_released(&state, &worker));

    let reply = answer_question(&state, &question, true).await;
    assert!(matches!(reply, FrontendEvent::WorkItemUpdated { .. }), "{reply:?}");
    assert_eq!(
        state.work_db.get_execution(&worker).unwrap().status,
        boss_protocol::ExecutionStatus::Cancelled
    );
    wait_for_release(&state, &worker).await;

    // A repeated answer is idempotent and leaves the released worker released.
    let again = answer_question(&state, &question, true).await;
    assert!(matches!(again, FrontendEvent::WorkItemUpdated { .. }), "{again:?}");
    wait_for_release(&state, &worker).await;
}

#[tokio::test]
async fn a_refused_stop_worker_answer_leaves_the_worker_running() {
    let (state, _dir, question, worker) = stop_worker_question().await;
    let pid = std::process::id() as libc::pid_t;
    state.set_boss_pid(pid);

    let reply = call_with_peer(
        &state,
        Some(pid),
        FrontendRequest::AnswerOperatorQuestion {
            suppress_start: false,
            id: question.clone(),
            answer: boss_protocol::OperatorAnswer::YesNo { value: true },
        },
    )
    .await;
    assert!(!matches!(reply, FrontendEvent::WorkItemUpdated { .. }), "{reply:?}");
    // Give a wrongly spawned teardown the chance to run before looking.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_ne!(
        state.work_db.get_execution(&worker).unwrap().status,
        boss_protocol::ExecutionStatus::Cancelled
    );
    assert!(!worker_released(&state, &worker));
}
