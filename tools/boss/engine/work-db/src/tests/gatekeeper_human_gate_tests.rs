//! The background coordinator's human-gate verb: a "not yet, a person must act
//! first" decision becomes a visible human-driven prerequisite instead of a
//! forwarded yes/no card or a worker restart.

use super::*;
use crate::gatekeeper_guard::{GatekeeperBinding, GatekeeperError};
use crate::work_dependencies::{self as deps, RELATION_BLOCKS};
use boss_protocol::{
    CreateExecutionInput, CreateProjectInput, CreateTaskInput, ExecutionKind, ExecutionStatus, FrontendEvent,
    FrontendRequest, GatekeeperRefusal, GatekeeperResolution, OperatorAnswerType, OperatorChoiceOption,
    OperatorQuestion, WorkItemPatch,
};

const NAME: &str = "Sign the vendor contract";
const BRIEF: &str = "A person signs the vendor contract so the integration can go live.";

fn gate_request(event_id: &str, work_item_id: &str, name: &str) -> FrontendRequest {
    FrontendRequest::AddGatekeeperHumanGate {
        event_id: event_id.to_owned(),
        work_item_id: work_item_id.to_owned(),
        name: name.to_owned(),
        brief: BRIEF.to_owned(),
    }
}

fn human_gates(db: &WorkDb) -> Vec<Task> {
    let ids: Vec<String> = {
        let conn = db.connect().unwrap();
        let mut stmt = conn.prepare("SELECT id FROM tasks WHERE human_driven = 1").unwrap();
        stmt.query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    };
    ids.iter().map(|id| load_task(db, id)).collect()
}

fn refusal<T>(result: anyhow::Result<T>) -> GatekeeperRefusal {
    let Err(err) = result else {
        panic!("expected a gatekeeper refusal, got success")
    };
    err.downcast_ref::<GatekeeperError>()
        .unwrap_or_else(|| panic!("expected a gatekeeper refusal, got {err:#}"))
        .reason
}

/// A project task whose worker asked a plain yes/no question that the
/// coordinator is now evaluating.
fn evaluating_project_task(db: &WorkDb) -> (Task, String, GatekeeperBinding) {
    evaluating_project_task_with(db, sample_question("Turn the integration on now?"))
}

fn question_of(answer_type: OperatorAnswerType) -> OperatorQuestion {
    OperatorQuestion {
        answer_type,
        ..sample_question("Turn the integration on now?")
    }
}

fn evaluating_project_task_with(db: &WorkDb, question: OperatorQuestion) -> (Task, String, GatekeeperBinding) {
    let product = create_test_product(db);
    let project = db
        .create_project(
            CreateProjectInput::builder()
                .product_id(&product.id)
                .name("Integration")
                .goal("Go live with the vendor")
                .build(),
        )
        .unwrap();
    let task = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(&product.id)
                .project_id(&project.id)
                .name("Turn on the vendor integration")
                .build(),
        )
        .unwrap();
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&task.id)
                .kind(ExecutionKind::TaskImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    db.start_execution_run(&execution.id, "w", "s", "lease", "ws", "/tmp/ws")
        .unwrap();
    submit_run_done_question(db, &execution.id, &task.id, &question, true, "human-gate");
    let event = db.get_active_gatekeeper_event_for_item(&task.id).unwrap().unwrap();
    db.mark_gatekeeper_event_evaluating(&event.id, Some("session"))
        .unwrap()
        .unwrap();
    let binding = GatekeeperBinding {
        event_id: event.id,
        spawn_token: "session".into(),
    };
    (task, execution.id, binding)
}

#[test]
fn coordinator_gate_parks_the_item_without_restart_until_a_person_finishes_it() {
    let (_dir, db) = open_db();
    let (task, execution, binding) = evaluating_project_task(&db);

    let response = db
        .apply_gatekeeper_mutation(&binding, gate_request(&binding.event_id, &task.id, NAME), |_| false)
        .unwrap()
        .response;
    let FrontendEvent::WorkItemCreated { item } = response else {
        panic!("expected the created gate, got {response:?}");
    };
    let gates = human_gates(&db);
    assert_eq!(gates.len(), 1);
    let gate = &gates[0];
    assert_eq!(item.primary_id(), gate.id);
    assert_eq!(gate.name, NAME);
    assert_eq!(gate.description, BRIEF);
    assert_eq!(gate.project_id, task.project_id);
    assert_eq!(gate.product_id, task.product_id);
    assert!(!gate.autostart);
    let edges = deps::prerequisites_of(&db.connect().unwrap(), &task.id, Some(RELATION_BLOCKS)).unwrap();
    assert_eq!(edges.len(), 1);
    assert_eq!(edges[0].prerequisite_id, gate.id);

    // The gate is the event's one created item.
    let again = db.apply_gatekeeper_mutation(
        &binding,
        gate_request(&binding.event_id, &task.id, "Another gate"),
        |_| false,
    );
    assert_eq!(refusal(again), GatekeeperRefusal::CreationLimit);
    assert_eq!(human_gates(&db).len(), 1);

    db.resolve_gatekeeper_event(
        &binding,
        "Waiting for a person to sign the contract",
        GatekeeperResolution::Answer { answer: None },
    )
    .unwrap();
    let event = db.get_gatekeeper_event(&binding.event_id).unwrap().unwrap();
    assert_eq!(event.state, GatekeeperEventState::Resolved);
    let parked = load_task(&db, &task.id);
    assert!(parked.operator_question.is_none());
    assert_eq!(parked.blocked_reason.as_deref(), Some("dependency"));
    let waiting = db.latest_execution_for_work_item(&task.id).unwrap().unwrap();
    assert_ne!(waiting.id, execution);
    assert_eq!(waiting.status, ExecutionStatus::WaitingDependency);
    assert!(db.latest_execution_for_work_item(&gate.id).unwrap().is_none());
    let actions = db.list_gatekeeper_actions_for_event(&binding.event_id).unwrap();
    assert!(actions.iter().any(|action| action.action_kind == GatekeeperActionKind::CreatePrerequisite
        && action.target_id == gate.id));
    assert!(
        actions
            .iter()
            .any(|action| action.action_kind == GatekeeperActionKind::AddDependency && action.target_id == task.id)
    );

    db.update_work_item_as_actor(
        &gate.id,
        WorkItemPatch::builder()
            .status("done")
            .completion_summary("The contract is signed.")
            .build(),
        "human",
    )
    .unwrap();
    let released = load_task(&db, &task.id);
    assert!(released.description.contains(NAME));
    assert!(released.description.contains(BRIEF));
    assert!(released.description.contains("Turn the integration on now?"));
    assert!(released.description.contains("condition has been confirmed"));
    assert_eq!(released.status, TaskStatus::Todo);
    assert!(released.blocked_reason.is_none());
    assert_eq!(
        db.latest_execution_for_work_item(&task.id).unwrap().unwrap().status,
        ExecutionStatus::Ready
    );
}

#[test]
fn gate_without_a_project_is_a_chore_and_bad_requests_create_nothing() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Rotate the signing key");
    let unrelated = create_test_chore(&db, product.id, "Unrelated work");
    let execution = start_chore_execution(&db, &chore.id);
    submit_run_done_question(
        &db,
        &execution,
        &chore.id,
        &sample_question("Rotate it now?"),
        true,
        "chore-gate",
    );
    let event = db.get_active_gatekeeper_event_for_item(&chore.id).unwrap().unwrap();
    db.mark_gatekeeper_event_evaluating(&event.id, Some("session"))
        .unwrap()
        .unwrap();
    let binding = GatekeeperBinding {
        event_id: event.id.clone(),
        spawn_token: "session".into(),
    };

    let multi_line =
        db.apply_gatekeeper_mutation(&binding, gate_request(&event.id, &chore.id, "Two\nlines"), |_| false);
    assert_eq!(refusal(multi_line), GatekeeperRefusal::InvalidResolution);
    let outside = db.apply_gatekeeper_mutation(&binding, gate_request(&event.id, &unrelated.id, NAME), |_| false);
    assert_eq!(refusal(outside), GatekeeperRefusal::Scope);
    assert!(human_gates(&db).is_empty());

    db.apply_gatekeeper_mutation(&binding, gate_request(&event.id, &chore.id, NAME), |_| false)
        .unwrap();
    let gates = human_gates(&db);
    assert_eq!(gates.len(), 1);
    assert!(gates[0].project_id.is_none());
    assert!(!gates[0].autostart);
}

#[test]
fn gate_closes_a_yes_no_wait_question_and_releases_on_completion() {
    let (_dir, db) = open_db();
    let (task, execution, binding) = evaluating_project_task_with(
        &db,
        question_of(OperatorAnswerType::YesNoWait {
            name: NAME.into(),
            brief: BRIEF.into(),
        }),
    );

    db.apply_gatekeeper_mutation(&binding, gate_request(&binding.event_id, &task.id, NAME), |_| false)
        .unwrap();
    db.resolve_gatekeeper_event(
        &binding,
        "Waiting for a person to sign the contract",
        GatekeeperResolution::Answer { answer: None },
    )
    .unwrap();

    let gates = human_gates(&db);
    assert_eq!(gates.len(), 1);
    let parked = load_task(&db, &task.id);
    assert_eq!(parked.blocked_reason.as_deref(), Some("dependency"));
    assert!(parked.operator_question.is_none());
    let status: String = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT status FROM operator_questions WHERE work_item_id = ?1",
            [&task.id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(status, "withdrawn");
    let waiting = db.latest_execution_for_work_item(&task.id).unwrap().unwrap();
    assert_ne!(waiting.id, execution);
    assert_eq!(waiting.status, ExecutionStatus::WaitingDependency);

    db.update_work_item_as_actor(
        &gates[0].id,
        WorkItemPatch::builder()
            .status("done")
            .completion_summary("The contract is signed.")
            .build(),
        "human",
    )
    .unwrap();
    assert!(load_task(&db, &task.id).blocked_reason.is_none());
    assert_eq!(
        db.latest_execution_for_work_item(&task.id).unwrap().unwrap().status,
        ExecutionStatus::Ready
    );
}

#[test]
fn gate_is_refused_before_creation_when_the_question_must_be_kept() {
    let (_dir, db) = open_db();
    let (task, _, binding) = evaluating_project_task_with(
        &db,
        question_of(OperatorAnswerType::multiple_choice(vec![
            OperatorChoiceOption::resume("Gradual"),
            OperatorChoiceOption::resume("All at once"),
        ])),
    );

    let result = db.apply_gatekeeper_mutation(&binding, gate_request(&binding.event_id, &task.id, NAME), |_| false);

    assert_eq!(refusal(result), GatekeeperRefusal::HumanOnly);
    assert!(human_gates(&db).is_empty());
    let edges = deps::prerequisites_of(&db.connect().unwrap(), &task.id, Some(RELATION_BLOCKS)).unwrap();
    assert!(edges.is_empty());
}

#[test]
fn existing_gate_refuses_forward_and_raise_card() {
    let (_dir, db) = open_db();
    let (task, _, binding) = evaluating_project_task(&db);
    db.apply_gatekeeper_mutation(&binding, gate_request(&binding.event_id, &task.id, NAME), |_| false)
        .unwrap();
    for resolution in [
        GatekeeperResolution::Forward {
            text: "Proceed now?".into(),
            explanation: "Ask the owner".into(),
            retry_ci_on_yes: None,
        },
        GatekeeperResolution::RaiseCard {
            on_item: task.id.clone(),
            question: Box::new(sample_question("Continue?")),
            complete_item_on_yes: false,
            retry_ci_on_yes: None,
        },
    ] {
        assert_eq!(
            refusal(db.resolve_gatekeeper_event(&binding, "Ask the owner", resolution)),
            GatekeeperRefusal::InvalidResolution
        );
    }
    assert_eq!(human_gates(&db).len(), 1);
    db.resolve_gatekeeper_event(
        &binding,
        "Wait for confirmation",
        GatekeeperResolution::Answer { answer: None },
    )
    .unwrap();
}

#[test]
fn autonomy_limit_refuses_gate_before_any_mutation() {
    let (_dir, db) = open_db();
    let (task, _, binding) = evaluating_project_task(&db);
    let conn = db.connect().unwrap();
    for n in 0..crate::gatekeeper::MAX_CONSECUTIVE_AUTONOMOUS_RESOLUTIONS {
        conn.execute(
            "INSERT INTO gatekeeper_events (id, work_item_id, product_id, execution_id, trigger_kind, state, disposition, original_payload_json, created_at, task_snapshot_updated_at, task_description_sha256)
             SELECT ?2, work_item_id, product_id, execution_id, trigger_kind, 'resolved', 'answered', original_payload_json, created_at, task_snapshot_updated_at, task_description_sha256 FROM gatekeeper_events WHERE id = ?1",
            params![binding.event_id, format!("historical-{n}")],
        ).unwrap();
    }
    drop(conn);
    assert_eq!(
        refusal(db.apply_gatekeeper_mutation(&binding, gate_request(&binding.event_id, &task.id, NAME), |_| false)),
        GatekeeperRefusal::InvalidResolution
    );
    assert!(human_gates(&db).is_empty());
    assert_eq!(load_task(&db, &task.id).description, task.description);
    db.set_metadata(boss_feature_flags::HUMAN_GATE_QUESTION_GUARD_FLAG, "false")
        .unwrap();
    db.apply_gatekeeper_mutation(&binding, gate_request(&binding.event_id, &task.id, NAME), |_| false)
        .unwrap();
    assert_eq!(human_gates(&db).len(), 1);
}
