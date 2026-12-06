//! Isolated-engine acceptance for background-coordinator gatekeeper routing.
//!
//! Spawns an in-process engine on a temp socket (`BOSS_EVENTS_SOCKET` is
//! unset in the hermetic wrapper). Human-facing RPCs go through the socket
//! (GetWorkItem, AnswerOperatorQuestion, UpdateWorkItem, SetFeatureFlag,
//! digest and cost). Worker-attributed apply, evaluating-turn bind, and
//! gatekeeper resolve/mutate still use a second WorkDb handle: TestEngine
//! has no ACP adapter, so a socket peer is never the background coordinator.
//! The engine feature flag stays off except in the fail-open case; parking
//! uses the apply-flags bit after marking the host available so ingress
//! does not treat it as down.

use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use boss_client::BossClient;
use boss_engine::work::gatekeeper_guard::GatekeeperBinding;
use boss_engine::work::{
    CoordinatorSessionSnapshot, CoordinatorUsageSlice, GATEKEEPER_EVALUATION_DEADLINE_SECS,
    GATEKEEPER_QUEUED_DEADLINE_SECS, ProposalApplyFlags, SubmitWorkerProposalInput, WorkDb,
};
use boss_protocol::{
    AddDependencyInput, BG_COORDINATOR_USAGE_KIND, BLOCKED_REASON_AWAITING_GATEKEEPER, CreateChoreInput,
    CreateExecutionInput, CreateProductInput, ExecutionKind, ExecutionStatus, FrontendEvent, FrontendRequest,
    GatekeeperDisposition, GatekeeperEventState, GatekeeperResolution, OperatorAnswer, OperatorAnswerType,
    OperatorQuestion, OperatorQuestionProvenanceOrigin, OperatorQuestionStatus, ProposalKind, RunDoneOutcome,
    RunDoneProposalPayload, Task, TaskStatus, TokenUsageRowsRequest, WorkItem, WorkItemPatch,
};

mod common;
use common::{TestEngine, TestEngineOptions};

const REPAIR_JSONL: &str = include_str!("../src/bg_coordinator/testdata/run_history_brief_repair.jsonl");

fn repair_case() -> (String, String, String, String) {
    let value: serde_json::Value =
        serde_json::from_str(REPAIR_JSONL.lines().next().expect("repair fixture")).expect("repair fixture json");
    (
        value["defective_brief"].as_str().expect("defective_brief").to_owned(),
        value["worker_question_text"]
            .as_str()
            .expect("worker_question_text")
            .to_owned(),
        value["worker_question_explanation"]
            .as_str()
            .expect("worker_question_explanation")
            .to_owned(),
        value["repaired_brief"].as_str().expect("repaired_brief").to_owned(),
    )
}

fn sample_question(text: &str) -> OperatorQuestion {
    OperatorQuestion {
        text: text.to_owned(),
        answer_type: OperatorAnswerType::YesNo,
        explanation: "Context:\nWorker hit an ambiguity.\nYes:\nTake option A.\nNo:\nTake option B.\nRecommendation:\nI recommend Yes because it is safer.".to_owned(),
    }
}

fn raise_card_question() -> OperatorQuestion {
    OperatorQuestion {
        text: "Repair the shared Bazel rule that both workers hit?".to_owned(),
        answer_type: OperatorAnswerType::YesNo,
        explanation: "Context:\nTwo workers are blocked on the same broken Bazel rule.\nYes:\nKeep the repair chore and complete this card when that chore finishes.\nNo:\nLeave both workers blocked on the existing rule.\nRecommendation:\nChoose Yes so one repair unblocks both workers.".to_owned(),
    }
}

async fn spawn_engine() -> Result<TestEngine> {
    TestEngine::spawn_with(TestEngineOptions {
        on_disk_db: true,
        ..Default::default()
    })
    .await
}

async fn connect(engine: &TestEngine) -> Result<BossClient> {
    let mut client = BossClient::connect_socket(engine.socket_str()).await?;
    match client
        .send_request(&FrontendRequest::SetDispatchPaused {
            paused: true,
            reason: Some("isolated gatekeeper e2e".into()),
            scope: None,
        })
        .await?
    {
        FrontendEvent::DispatchStateResult { .. } => Ok(client),
        other => Err(anyhow!("unexpected SetDispatchPaused: {other:?}")),
    }
}

fn reopen_db(engine: &TestEngine) -> Result<WorkDb> {
    WorkDb::open(engine.db_path.clone())
}

async fn create_product(client: &mut BossClient) -> Result<String> {
    match client
        .send_request(&FrontendRequest::CreateProduct {
            input: CreateProductInput::builder()
                .name("Boss")
                .repo_remote_url("git@example.com:boss.git")
                .build(),
        })
        .await?
    {
        FrontendEvent::WorkItemCreated {
            item: WorkItem::Product(p),
        } => Ok(p.id),
        other => Err(anyhow!("unexpected CreateProduct: {other:?}")),
    }
}

async fn create_chore(client: &mut BossClient, product_id: &str, name: &str) -> Result<Task> {
    match client
        .send_request(&FrontendRequest::CreateChore {
            input: CreateChoreInput::builder()
                .product_id(product_id)
                .name(name)
                .autostart(false)
                .build(),
        })
        .await?
    {
        FrontendEvent::WorkItemCreated {
            item: WorkItem::Chore(t) | WorkItem::Task(t),
        } => Ok(t),
        other => Err(anyhow!("unexpected CreateChore: {other:?}")),
    }
}

async fn fetch_task(client: &mut BossClient, id: &str) -> Result<Task> {
    match client
        .send_request(&FrontendRequest::GetWorkItem { id: id.to_owned() })
        .await?
    {
        FrontendEvent::WorkItemResult {
            item: WorkItem::Chore(t) | WorkItem::Task(t),
        } => Ok(t),
        other => Err(anyhow!("unexpected GetWorkItem: {other:?}")),
    }
}

async fn list_questions(client: &mut BossClient, id: &str) -> Result<Vec<boss_protocol::OperatorQuestionRecord>> {
    match client
        .send_request(&FrontendRequest::ListOperatorQuestions { id: id.to_owned() })
        .await?
    {
        FrontendEvent::OperatorQuestionsList { questions } => Ok(questions),
        other => Err(anyhow!("unexpected ListOperatorQuestions: {other:?}")),
    }
}

async fn list_executions_for(client: &mut BossClient, work_item_id: &str) -> Result<Vec<boss_protocol::WorkExecution>> {
    match client
        .send_request(&FrontendRequest::ListExecutions {
            work_item_id: Some(work_item_id.to_owned()),
            include_revision_chain: false,
        })
        .await?
    {
        FrontendEvent::ExecutionsList { executions, .. } => Ok(executions),
        other => Err(anyhow!("unexpected ListExecutions: {other:?}")),
    }
}

async fn wait_task(client: &mut BossClient, id: &str, pred: impl Fn(&Task) -> bool) -> Result<Task> {
    let deadline = Instant::now() + Duration::from_secs(45);
    loop {
        let task = fetch_task(client, id).await?;
        if pred(&task) {
            return Ok(task);
        }
        if Instant::now() >= deadline {
            return Err(anyhow!("timed out waiting for {id}: {task:?}"));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

fn start_running(db: &WorkDb, work_item_id: &str) -> Result<String> {
    db.update_task(work_item_id, WorkItemPatch::builder().status("active").build(), "human")?;
    let execution = db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(work_item_id)
            .kind(ExecutionKind::ChoreImplementation)
            .status(ExecutionStatus::Ready)
            .build(),
    )?;
    db.start_execution_run(&execution.id, "w", "s", "lease", "ws", "/tmp/ws")?;
    Ok(execution.id)
}

fn submit_question(db: &WorkDb, exec_id: &str, item_id: &str, question: &OperatorQuestion, enabled: bool, key: &str) {
    if enabled {
        db.set_bg_coordinator_available(true).unwrap();
    }
    let payload = serde_json::to_string(&RunDoneProposalPayload {
        outcome: RunDoneOutcome::Blocked,
        summary: "Blocked on decision".to_owned(),
        question: Some(question.clone()),
        queue_ci_evidence: None,
        superseded_by: None,
    })
    .unwrap();
    let outcome = db
        .submit_worker_proposal_with_guide_liveness_and_flags(
            SubmitWorkerProposalInput {
                execution_id: exec_id,
                work_item_id: item_id,
                kind: ProposalKind::RunDone,
                payload_json: &payload,
                idempotency_key: key,
            },
            None,
            &|_| false,
            ProposalApplyFlags {
                pr_created_proposals_seam: false,
                background_coordinator: enabled,
            },
        )
        .unwrap()
        .unwrap();
    assert_eq!(outcome.proposal.state, boss_protocol::ProposalState::Applied);
    db.record_worker_awaiting_operator_answer(exec_id, "blocked", question)
        .unwrap();
}

fn bind_evaluating(db: &WorkDb, item_id: &str, token: &str) -> GatekeeperBinding {
    let events = db.list_gatekeeper_events_for_item(item_id).unwrap();
    let event = db
        .get_active_gatekeeper_event_for_item(item_id)
        .unwrap()
        .unwrap_or_else(|| panic!("expected queued/evaluating gatekeeper event for {item_id}, events={events:?}"));
    db.mark_gatekeeper_event_evaluating(&event.id, Some(token)).unwrap();
    GatekeeperBinding {
        event_id: event.id,
        spawn_token: token.to_owned(),
    }
}

fn assert_unblocked(task: &Task) {
    assert_ne!(task.status, TaskStatus::Blocked, "{task:?}");
    assert_ne!(task.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    assert_ne!(task.blocked_reason.as_deref(), Some(BLOCKED_REASON_AWAITING_GATEKEEPER));
    assert_ne!(task.blocked_reason.as_deref(), Some("dependency"));
}

#[tokio::test]
async fn default_flag_is_off_and_flag_off_opens_the_card_immediately() -> Result<()> {
    let engine = spawn_engine().await?;
    let mut client = connect(&engine).await?;
    match client.send_request(&FrontendRequest::ListFeatureFlags).await? {
        FrontendEvent::FeatureFlagsList { flags, .. } => {
            let flag = flags
                .iter()
                .find(|f| f.name == "background_coordinator")
                .expect("flag is registered");
            assert!(!flag.default_enabled, "acceptance must not flip the default");
            assert!(!flag.enabled, "a fresh isolated engine must start with the flag off");
        }
        other => return Err(anyhow!("unexpected ListFeatureFlags: {other:?}")),
    }

    let product_id = create_product(&mut client).await?;
    let chore = create_chore(&mut client, &product_id, "Flag-off question").await?;
    let db = reopen_db(&engine)?;
    let exec_id = start_running(&db, &chore.id)?;
    let question = sample_question("Approve switching the config default?");
    submit_question(&db, &exec_id, &chore.id, &question, false, "off-1");

    let task = fetch_task(&mut client, &chore.id).await?;
    assert_eq!(task.status, TaskStatus::Blocked);
    assert_eq!(task.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    let view = task.operator_question.expect("flag-off card is visible");
    assert_eq!(view.text, question.text);
    assert!(view.provenance.is_none());
    assert!(db.list_gatekeeper_events_for_item(&chore.id)?.is_empty());
    Ok(())
}

/// Parks via the apply-flags bit and `bg_coordinator.available` rather than
/// `SetFeatureFlag`. Flipping the engine flag starts ACP dispatch, which
/// fail-opens in TestEngine because no adapter is provisioned.
#[tokio::test]
async fn flag_on_parks_pending_gatekeeper_then_timeout_fails_open() -> Result<()> {
    let engine = spawn_engine().await?;
    let mut client = connect(&engine).await?;
    let product_id = create_product(&mut client).await?;
    let chore = create_chore(&mut client, &product_id, "Parked question").await?;
    let db = reopen_db(&engine)?;
    let exec_id = start_running(&db, &chore.id)?;
    let question = sample_question("Should we split this into two PRs?");
    let started = Instant::now();
    submit_question(&db, &exec_id, &chore.id, &question, true, "on-1");

    let task = fetch_task(&mut client, &chore.id).await?;
    assert_eq!(task.status, TaskStatus::Blocked);
    assert_eq!(task.blocked_reason.as_deref(), Some(BLOCKED_REASON_AWAITING_GATEKEEPER));
    assert!(
        task.operator_question.is_none(),
        "pending_gatekeeper is hidden from Kanban"
    );
    let stored = list_questions(&mut client, &chore.id).await?;
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].status, OperatorQuestionStatus::PendingGatekeeper);

    let event = db.get_active_gatekeeper_event_for_item(&chore.id)?.unwrap();
    assert_eq!(event.state, GatekeeperEventState::Queued);
    let created: i64 = event.created_at.parse().unwrap();
    let promoted = db.promote_overdue_gatekeeper_events(
        created + GATEKEEPER_QUEUED_DEADLINE_SECS,
        GATEKEEPER_QUEUED_DEADLINE_SECS,
        GATEKEEPER_EVALUATION_DEADLINE_SECS,
    )?;
    assert_eq!(promoted.len(), 1);
    assert_eq!(promoted[0].disposition, GatekeeperDisposition::PassthroughTimeout);

    let after = fetch_task(&mut client, &chore.id).await?;
    assert_eq!(after.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    let view = after.operator_question.expect("fail-open card is visible");
    assert_eq!(view.text, question.text);
    let origin = view.provenance.expect("timeout provenance").origin;
    assert_eq!(origin, OperatorQuestionProvenanceOrigin::PassthroughTimeout);
    eprintln!(
        "bg_coordinator_e2e timeout fail-open RPC latency: {:?}",
        started.elapsed()
    );
    Ok(())
}

#[tokio::test]
async fn enabling_the_flag_without_acp_fails_open_unavailable() -> Result<()> {
    let engine = spawn_engine().await?;
    let mut client = connect(&engine).await?;
    let product_id = create_product(&mut client).await?;
    let chore = create_chore(&mut client, &product_id, "Crash fail-open").await?;
    let db = reopen_db(&engine)?;
    let exec_id = start_running(&db, &chore.id)?;
    let question = sample_question("Is the coordinator still running?");
    submit_question(&db, &exec_id, &chore.id, &question, true, "crash-1");
    let parked = fetch_task(&mut client, &chore.id).await?;
    assert_eq!(
        parked.blocked_reason.as_deref(),
        Some(BLOCKED_REASON_AWAITING_GATEKEEPER)
    );

    match client
        .send_request(&FrontendRequest::SetFeatureFlag {
            name: "background_coordinator".to_owned(),
            enabled: true,
            source: Some("isolated-e2e-fail-open".into()),
        })
        .await?
    {
        FrontendEvent::FeatureFlagSet { enabled, .. } => assert!(enabled),
        other => return Err(anyhow!("unexpected SetFeatureFlag: {other:?}")),
    }

    let after = wait_task(&mut client, &chore.id, |task| {
        task.blocked_reason.as_deref() == Some("awaiting_operator_answer") && task.operator_question.is_some()
    })
    .await?;
    let view = after.operator_question.expect("unavailable card is visible");
    assert_eq!(view.text, question.text);
    let prov = view.provenance.expect("unavailable provenance");
    assert_eq!(prov.origin, OperatorQuestionProvenanceOrigin::PassthroughUnavailable);
    let event = db.list_gatekeeper_events_for_item(&chore.id)?.remove(0);
    assert_eq!(event.disposition, Some(GatekeeperDisposition::PassthroughUnavailable));
    Ok(())
}

#[tokio::test]
async fn rebrief_repairs_omitted_run_history_without_a_human_card() -> Result<()> {
    let (defective_brief, question_text, question_explanation, repaired_brief) = repair_case();
    let engine = spawn_engine().await?;
    let mut client = connect(&engine).await?;
    let product_id = create_product(&mut client).await?;
    let chore = create_chore(&mut client, &product_id, "Run-history coverage").await?;
    match client
        .send_request(&FrontendRequest::UpdateWorkItem {
            id: chore.id.clone(),
            patch: Box::new(WorkItemPatch::builder().description(defective_brief.clone()).build()),
        })
        .await?
    {
        FrontendEvent::WorkItemUpdated { .. } => {}
        other => return Err(anyhow!("unexpected UpdateWorkItem: {other:?}")),
    }

    let db = reopen_db(&engine)?;
    let exec_id = start_running(&db, &chore.id)?;
    let question = OperatorQuestion {
        text: question_text,
        answer_type: OperatorAnswerType::YesNo,
        explanation: question_explanation,
    };
    submit_question(&db, &exec_id, &chore.id, &question, true, "rebrief-1");
    let binding = bind_evaluating(&db, &chore.id, "spawn-rebrief");
    db.resolve_gatekeeper_event(
        &binding,
        "Repaired the brief with the omitted 2026-12-03 run history",
        GatekeeperResolution::ReBrief {
            description: repaired_brief,
        },
    )?;

    let after = fetch_task(&mut client, &chore.id).await?;
    assert!(after.description.contains("Prior run (2026-12-03)"));
    assert!(after.description.contains("boss cost"));
    assert!(
        after.operator_question.is_none(),
        "re-brief must not leave a human card"
    );
    assert_eq!(after.status, TaskStatus::Todo);
    assert!(after.blocked_reason.is_none(), "{after:?}");
    assert!(after.autostart, "re-brief must set autostart so the item can restart");
    let event = db.get_gatekeeper_event(&binding.event_id)?.unwrap();
    assert_eq!(event.disposition, Some(GatekeeperDisposition::ReBriefed));
    let executions = list_executions_for(&mut client, &chore.id).await?;
    assert!(
        executions
            .iter()
            .any(|e| e.id != exec_id && e.status == ExecutionStatus::Ready),
        "re-brief must queue a ready continuation, got {executions:?}"
    );
    Ok(())
}

#[tokio::test]
async fn forward_rewrites_the_card_and_a_human_answer_clears_it() -> Result<()> {
    let engine = spawn_engine().await?;
    let mut client = connect(&engine).await?;
    let product_id = create_product(&mut client).await?;
    let chore = create_chore(&mut client, &product_id, "Human-only question").await?;
    let db = reopen_db(&engine)?;
    let exec_id = start_running(&db, &chore.id)?;
    let original = sample_question("Approve changing the configuration default?");
    let started = Instant::now();
    submit_question(&db, &exec_id, &chore.id, &original, true, "fwd-1");
    let binding = bind_evaluating(&db, &chore.id, "spawn-fwd");
    let rewritten_text = "Use the replacement staging credential?";
    let rewritten_explanation = "Context:\nThe build machine needs a credential the worker cannot mint.\nYes:\nUse the replacement credential and resume the build.\nNo:\nCancel this build and keep the existing configuration.\nRecommendation:\nChoose Yes to restore the build.";
    db.resolve_gatekeeper_event(
        &binding,
        "Forwarded a rewritten human-only card",
        GatekeeperResolution::Forward {
            text: rewritten_text.to_owned(),
            explanation: rewritten_explanation.to_owned(),
        },
    )?;

    let task = fetch_task(&mut client, &chore.id).await?;
    let view = task.operator_question.expect("forwarded card is on Kanban");
    assert_eq!(view.text, rewritten_text);
    assert_eq!(view.explanation, rewritten_explanation);
    assert_eq!(task.blocked_reason.as_deref(), Some("awaiting_operator_answer"));

    match client
        .send_request(&FrontendRequest::AnswerOperatorQuestion {
            id: view.id.clone(),
            answer: OperatorAnswer::YesNo { value: true },
            suppress_start: true,
        })
        .await?
    {
        FrontendEvent::WorkItemUpdated { .. } => {}
        other => return Err(anyhow!("answer failed: {other:?}")),
    }
    let questions = list_questions(&mut client, &chore.id).await?;
    let answered = questions
        .iter()
        .find(|q| q.question.id == view.id)
        .expect("answered record must keep the forwarded view id");
    assert_eq!(answered.status, OperatorQuestionStatus::Answered);
    assert!(answered.answer.is_some(), "{answered:?}");
    let after = fetch_task(&mut client, &chore.id).await?;
    assert!(
        after.operator_question.is_none(),
        "answered card must leave Kanban, got {:?}",
        after.operator_question
    );
    assert_ne!(after.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    eprintln!("bg_coordinator_e2e forward+answer RPC latency: {:?}", started.elapsed());
    Ok(())
}

#[tokio::test]
async fn two_siblings_link_onto_one_prerequisite_card() -> Result<()> {
    let engine = spawn_engine().await?;
    let mut client = connect(&engine).await?;
    let product_id = create_product(&mut client).await?;
    let first = create_chore(&mut client, &product_id, "Sibling A").await?;
    let second = create_chore(&mut client, &product_id, "Sibling B").await?;
    let db = reopen_db(&engine)?;
    let exec_a = start_running(&db, &first.id)?;
    let exec_b = start_running(&db, &second.id)?;
    let shared = sample_question("Is the shared Bazel rule still broken?");
    submit_question(&db, &exec_a, &first.id, &shared, true, "sib-a");
    submit_question(&db, &exec_b, &second.id, &shared, true, "sib-b");

    let bind_a = bind_evaluating(&db, &first.id, "spawn-a");
    let created = db.apply_gatekeeper_mutation(
        &bind_a,
        FrontendRequest::CreateChore {
            input: CreateChoreInput::builder()
                .product_id(&product_id)
                .name("Repair shared Bazel rule")
                .autostart(true)
                .build(),
        },
        |_| false,
    )?;
    let FrontendEvent::WorkItemCreated {
        item: WorkItem::Chore(prereq) | WorkItem::Task(prereq),
    } = created.response
    else {
        panic!("expected created chore, got {:?}", created.response);
    };
    assert!(!prereq.autostart, "creation clamps autostart until the edge exists");
    db.apply_gatekeeper_mutation(
        &bind_a,
        FrontendRequest::AddDependency {
            input: AddDependencyInput {
                dependent: first.id.clone(),
                prerequisite: prereq.id.clone(),
                relation: None,
            },
        },
        |_| false,
    )?;
    db.apply_gatekeeper_mutation(
        &bind_a,
        FrontendRequest::UpdateWorkItem {
            id: prereq.id.clone(),
            patch: Box::new(WorkItemPatch::builder().autostart(true).build()),
        },
        |_| false,
    )?;
    db.resolve_gatekeeper_event(
        &bind_a,
        "Raised one repair card for the shared rule",
        GatekeeperResolution::RaiseCard {
            on_item: prereq.id.clone(),
            question: Box::new(raise_card_question()),
            complete_item_on_yes: true,
        },
    )?;

    let bind_b = bind_evaluating(&db, &second.id, "spawn-b");
    db.apply_gatekeeper_mutation(
        &bind_b,
        FrontendRequest::AddDependency {
            input: AddDependencyInput {
                dependent: second.id.clone(),
                prerequisite: prereq.id.clone(),
                relation: None,
            },
        },
        |_| false,
    )?;
    db.resolve_gatekeeper_event(
        &bind_b,
        "Linked the second sibling onto the shared repair",
        GatekeeperResolution::Answer { answer: None },
    )?;

    let sibling_b = fetch_task(&mut client, &second.id).await?;
    assert_eq!(sibling_b.status, TaskStatus::Blocked);
    assert_eq!(sibling_b.blocked_reason.as_deref(), Some("dependency"));
    let sibling_a = fetch_task(&mut client, &first.id).await?;
    assert_eq!(sibling_a.blocked_reason.as_deref(), Some("dependency"));

    let card = fetch_task(&mut client, &prereq.id).await?;
    let view = card.operator_question.expect("shared repair card is visible");
    match client
        .send_request(&FrontendRequest::AnswerOperatorQuestion {
            id: view.id.clone(),
            answer: OperatorAnswer::YesNo { value: true },
            suppress_start: true,
        })
        .await?
    {
        FrontendEvent::WorkItemUpdated { .. } => {}
        other => return Err(anyhow!("repair answer failed: {other:?}")),
    }

    let repaired = fetch_task(&mut client, &prereq.id).await?;
    assert_eq!(repaired.status, TaskStatus::Done);
    assert!(repaired.operator_question.is_none());

    let unblocked_a = wait_task(&mut client, &first.id, |t| {
        t.blocked_reason.as_deref() != Some("dependency")
    })
    .await?;
    let unblocked_b = wait_task(&mut client, &second.id, |t| {
        t.blocked_reason.as_deref() != Some("dependency")
    })
    .await?;
    assert_unblocked(&unblocked_a);
    assert_unblocked(&unblocked_b);
    for (item, asking) in [(&first.id, exec_a), (&second.id, exec_b)] {
        let executions = list_executions_for(&mut client, item).await?;
        assert!(
            executions
                .iter()
                .any(|e| e.id != asking && matches!(e.status, ExecutionStatus::Ready | ExecutionStatus::Queued)),
            "unblocked {item} must have a continuation, got {executions:?}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn user_description_edit_supersedes_an_in_flight_turn() -> Result<()> {
    let engine = spawn_engine().await?;
    let mut client = connect(&engine).await?;
    let mut editor = connect(&engine).await?;
    let product_id = create_product(&mut client).await?;
    let chore = create_chore(&mut client, &product_id, "Superseded item").await?;
    let db = reopen_db(&engine)?;
    let exec_id = start_running(&db, &chore.id)?;
    submit_question(
        &db,
        &exec_id,
        &chore.id,
        &sample_question("Overwrite the task description?"),
        true,
        "sup-1",
    );
    let binding = bind_evaluating(&db, &chore.id, "spawn-sup");
    match editor
        .send_request(&FrontendRequest::UpdateWorkItem {
            id: chore.id.clone(),
            patch: Box::new(WorkItemPatch::builder().description("Human replacement brief").build()),
        })
        .await?
    {
        FrontendEvent::WorkItemUpdated { .. } => {}
        other => return Err(anyhow!("unexpected UpdateWorkItem: {other:?}")),
    }
    let err = match db.apply_gatekeeper_mutation(
        &binding,
        FrontendRequest::UpdateWorkItem {
            id: chore.id.clone(),
            patch: Box::new(WorkItemPatch::builder().description("Overwrite user edit").build()),
        },
        |_| false,
    ) {
        Ok(ok) => panic!("expected supersession, got {:?}", ok.response),
        Err(err) => err,
    };
    let gk = err
        .downcast_ref::<boss_engine::work::gatekeeper_guard::GatekeeperError>()
        .expect("gatekeeper error");
    assert_eq!(gk.reason, boss_protocol::GatekeeperRefusal::SupersededByOperator);
    let event = db.get_gatekeeper_event(&binding.event_id)?.unwrap();
    assert_eq!(event.disposition, Some(GatekeeperDisposition::SupersededByOperator));
    let after = fetch_task(&mut client, &chore.id).await?;
    assert_eq!(after.description, "Human replacement brief");
    Ok(())
}

#[tokio::test]
async fn digest_and_cost_window_show_a_distinct_background_coordinator_kind() -> Result<()> {
    let engine = spawn_engine().await?;
    let mut client = connect(&engine).await?;
    let product_id = create_product(&mut client).await?;
    let chore = create_chore(&mut client, &product_id, "Digest item").await?;
    let db = reopen_db(&engine)?;
    let exec_id = start_running(&db, &chore.id)?;
    submit_question(
        &db,
        &exec_id,
        &chore.id,
        &sample_question("Forward this after recording usage?"),
        true,
        "cost-1",
    );
    let binding = bind_evaluating(&db, &chore.id, "spawn-cost");
    db.resolve_gatekeeper_event(
        &binding,
        "Forwarded after recording usage",
        GatekeeperResolution::Forward {
            text: "Use the replacement staging credential?".into(),
            explanation: "Context:\nThe build machine needs a credential.\nYes:\nUse the replacement credential and resume the build.\nNo:\nCancel this build and keep the existing configuration.\nRecommendation:\nChoose Yes to restore the build.".into(),
        },
    )?;
    db.upsert_coordinator_session_usage(
        &CoordinatorSessionSnapshot::builder()
            .session_id("bg-e2e-1")
            .kind(BG_COORDINATOR_USAGE_KIND)
            .slices(vec![
                CoordinatorUsageSlice::builder()
                    .kind(BG_COORDINATOR_USAGE_KIND)
                    .session_id("bg-e2e-1")
                    .source("claude_transcript")
                    .driver("claude")
                    .bucket_start_epoch_s(3_600)
                    .first_event_at(3_650)
                    .last_event_at(3_900)
                    .model("claude-opus-4-6")
                    .input_tokens(40)
                    .output_tokens(8)
                    .cache_creation_tokens(0)
                    .cache_read_tokens(0)
                    .rounds(1)
                    .inbound_turns(2)
                    .build(),
            ])
            .build(),
    )?;

    match client
        .send_request(&FrontendRequest::GetGatekeeperDigest {
            product_id: Some(product_id.clone()),
            work_item_id: None,
            limit: Some(20),
        })
        .await?
    {
        FrontendEvent::GatekeeperDigest { digest } => {
            assert!(
                digest.events.iter().any(|e| e.event.id == binding.event_id),
                "digest must include the forwarded event"
            );
        }
        other => return Err(anyhow!("unexpected GetGatekeeperDigest: {other:?}")),
    }

    match client
        .send_request(&FrontendRequest::GetCostWindowReport {
            since_epoch_s: 0,
            until_epoch_s: 10_000,
            estimate_usd: true,
        })
        .await?
    {
        FrontendEvent::CostWindowReport { report } => {
            let bucket = report
                .by_kind
                .iter()
                .find(|b| b.label == BG_COORDINATOR_USAGE_KIND)
                .expect("boss cost window must isolate bg_coordinator");
            assert_eq!(bucket.measurement.input_tokens, Some(40));
            assert_eq!(bucket.measurement.output_tokens, Some(8));
            eprintln!(
                "bg_coordinator_e2e per-question tokens=40/8 estimated_usd={:?} partial={}",
                bucket.measurement.estimated_usd, bucket.measurement.estimated_usd_partial
            );
        }
        other => return Err(anyhow!("unexpected GetCostWindowReport: {other:?}")),
    }

    match client
        .send_request(&FrontendRequest::GetTokenUsageRows(
            TokenUsageRowsRequest::builder()
                .since_epoch_s(0)
                .until_epoch_s(10_000)
                .build(),
        ))
        .await?
    {
        FrontendEvent::TokenUsageRows { report } => {
            let measured = report
                .bg_coordinator_measurement
                .as_ref()
                .expect("Token Usage must isolate Background Coordinator");
            assert_eq!(measured.input_tokens, Some(40));
            assert_eq!(measured.output_tokens, Some(8));
        }
        other => return Err(anyhow!("unexpected GetTokenUsageRows: {other:?}")),
    }
    Ok(())
}
