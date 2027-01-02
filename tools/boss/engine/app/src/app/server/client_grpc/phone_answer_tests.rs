use super::*;
use crate::app::ServerStateOverrides;
use crate::app::review::{PHONE_ANSWER_INNER_SPAWN, PHONE_ANSWER_TEST_HOOKS, PhoneAnswerTestHooks};
use crate::app::tests::{make_session_sink, test_server_state_with_overrides};
use crate::app::work_items;
use crate::app::{Dispatch, FrontendEvent};
use boss_client_auth::RedeemInviteInput;
use boss_client_grpc::{
    ClientOwnerQuestionAnswer, ClientOwnerQuestionAnswerOutcome, ClientOwnerQuestionPerItemAnswer,
    client_owner_question_answer,
};
use boss_engine_runtime::test_support::{
    create_ready_chore_execution, create_test_chore, create_test_chore_manual, create_test_product_named,
};
use boss_protocol::{
    OperatorAnswer, OperatorAnswerType, OperatorChoiceItem, OperatorChoiceOption, OperatorQuestion,
    OperatorQuestionStatus,
};
use boss_work_db::{
    CHOICE_FOLLOW_UP, CHOICE_IN_SCOPE, CHOICE_OUT_OF_SCOPE, FakePrStateChecker, PrOpenState, SCOPE_ACCEPT, SCOPE_FIX,
};
use std::sync::Arc;
use std::time::Duration;

fn setup_runtime() -> (Arc<ServerState>, Arc<AppBoardRuntime>, tempfile::TempDir) {
    // AlwaysSucceedsCube/Runner so follow-on launch after Yes does not shell
    // out to cube/tmux. Tests use a multi-thread runtime so that launch work
    // cannot stall the caller the way a current-thread runtime would.
    let (state, dir) = test_server_state_with_overrides(ServerStateOverrides {
        cube_client: Some(Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsCube)),
        execution_runner: Some(Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsRunner)),
        pr_state_checker: Some(Arc::new(FakePrStateChecker::always(PrOpenState::Open))),
        ..Default::default()
    });
    let (changes_tx, _) = tokio::sync::broadcast::channel(BOARD_CHANGE_CHANNEL_CAPACITY);
    let (watch_tx, _watch_rx) = tokio::sync::mpsc::unbounded_channel();
    let runtime = Arc::new(AppBoardRuntime {
        state: state.clone(),
        auth: boss_client_auth::ClientAuthStore::open((*state.work_db).clone()).unwrap(),
        merge_idempotency: Arc::new(crate::app::review::PhoneMergeIdempotencyStore::default()),
        changes_tx,
        watch_tx,
    });
    (state, runtime, dir)
}

fn pair_ios_caller(runtime: &AppBoardRuntime) -> BoardWriteCaller {
    let invite = runtime.auth.create_invite("Test iPhone", 1_700_000_000).unwrap();
    let redeemed = runtime
        .auth
        .redeem_invite(
            &RedeemInviteInput::builder()
                .invite_secret(invite.secret)
                .device_name("Test iPhone")
                .platform("ios")
                .client_version("1.0.0")
                .build(),
            1_700_000_001,
        )
        .unwrap();
    let boss_client_auth::RedeemInviteResult::Redeemed { device, .. } = redeemed else {
        panic!("expected redeemed device");
    };
    BoardWriteCaller::PairedDevice {
        device_id: device.device_id,
    }
}

fn yes_no_proto(value: bool) -> ClientOwnerQuestionAnswer {
    ClientOwnerQuestionAnswer {
        kind: Some(client_owner_question_answer::Kind::YesNo(value)),
    }
}

fn choice_proto(value: &str) -> ClientOwnerQuestionAnswer {
    ClientOwnerQuestionAnswer {
        kind: Some(client_owner_question_answer::Kind::Choice(value.to_owned())),
    }
}

fn prompt_proto(value: &str) -> ClientOwnerQuestionAnswer {
    ClientOwnerQuestionAnswer {
        kind: Some(client_owner_question_answer::Kind::PromptText(value.to_owned())),
    }
}

fn per_item_proto(choices: &[(&str, &str)]) -> ClientOwnerQuestionAnswer {
    ClientOwnerQuestionAnswer {
        kind: Some(client_owner_question_answer::Kind::PerItem(
            ClientOwnerQuestionPerItemAnswer {
                choices: choices
                    .iter()
                    .map(|(id, value)| ((*id).to_owned(), (*value).to_owned()))
                    .collect(),
            },
        )),
    }
}

fn yes_no_question(text: &str) -> OperatorQuestion {
    OperatorQuestion {
        text: text.into(),
        explanation: "Need a decision.".into(),
        answer_type: OperatorAnswerType::YesNo,
    }
}

struct SeededQuestion {
    work_item_id: String,
    question_id: String,
    execution_id: String,
}

fn park_with_question(state: &ServerState, name: &str, question: OperatorQuestion) -> SeededQuestion {
    let product = create_test_product_named(&state.work_db, &format!("Phone answer {name}"));
    // Manual start: an autostarting chore lets the background dispatcher race
    // this fixture and terminalize the execution before it can be parked.
    let chore = create_test_chore_manual(&state.work_db, product.id, name);
    let execution = create_ready_chore_execution(&state.work_db, chore.id.clone());
    let (execution, _run) = state
        .work_db
        .start_execution_run(
            &execution.id,
            "worker-1",
            "mono",
            "lease-1",
            "mono-agent-001",
            "/tmp/ws",
        )
        .unwrap();
    // Park while the execution is still live. Completing the spawn run first
    // lets AlwaysSucceedsRunner finalize it on a loaded CI shard, so
    // record_worker_awaiting_operator_answer is a no-op and the chore stays Active.
    boss_work_db::insert_question(&state.work_db.connect().unwrap(), &execution.id, "proposal", &question).unwrap();
    let completion = state
        .work_db
        .record_worker_awaiting_operator_answer(&execution.id, "needs a decision", &question)
        .unwrap();
    assert!(
        completion.is_some(),
        "record_worker_awaiting_operator_answer must park a live execution"
    );
    let question_id: String = state
        .work_db
        .connect()
        .unwrap()
        .query_row(
            "SELECT id FROM operator_questions WHERE work_item_id = ?1 ORDER BY created_at DESC LIMIT 1",
            [&chore.id],
            |row| row.get(0),
        )
        .unwrap();
    let seeded = SeededQuestion {
        work_item_id: chore.id,
        question_id,
        execution_id: execution.id,
    };
    let parked = task_of(state, &seeded.work_item_id);
    assert_eq!(
        parked.status,
        boss_protocol::TaskStatus::Blocked,
        "seed must park the chore"
    );
    assert_eq!(
        parked.blocked_reason.as_deref(),
        Some("awaiting_operator_answer"),
        "seed must wait on the question"
    );
    assert_eq!(
        record(state, &seeded.work_item_id).status,
        OperatorQuestionStatus::Open,
        "seed must leave the question open"
    );
    seeded
}

async fn answer(
    runtime: &AppBoardRuntime,
    caller: BoardWriteCaller,
    question_id: &str,
    proto: ClientOwnerQuestionAnswer,
) -> ClientAnswerOwnerQuestionResponse {
    tokio::time::timeout(
        Duration::from_secs(20),
        runtime.answer_owner_question(
            caller,
            ClientAnswerOwnerQuestionRequest {
                question_id: question_id.to_owned(),
                answer: Some(proto),
            },
        ),
    )
    .await
    .expect("phone answer timed out")
    .unwrap()
}

fn record(state: &ServerState, work_item_id: &str) -> boss_protocol::OperatorQuestionRecord {
    state
        .work_db
        .list_operator_questions(work_item_id)
        .unwrap()
        .into_iter()
        .next()
        .expect("question row")
}

fn task_of(state: &ServerState, work_item_id: &str) -> boss_protocol::Task {
    match state.work_db.get_work_item(work_item_id).unwrap() {
        boss_protocol::WorkItem::Task(task) | boss_protocol::WorkItem::Chore(task) => task,
        other => panic!("expected chore, got {other:?}"),
    }
}

/// Rust's default test harness runs tests in a shard in parallel. The
/// hold/entered hooks are process-wide, so one test waiting on them would
/// stall another test's spawned answer in the same process.
static PHONE_ANSWER_TEST_SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn begin_phone_answer_test() -> tokio::sync::MutexGuard<'static, ()> {
    let guard = PHONE_ANSWER_TEST_SERIAL.lock().await;
    *PHONE_ANSWER_TEST_HOOKS.lock().expect("phone answer test hooks") = None;
    if let Some(handle) = PHONE_ANSWER_INNER_SPAWN
        .lock()
        .expect("phone answer inner spawn")
        .take()
    {
        handle.abort();
    }
    guard
}

struct HookGuard;

impl Drop for HookGuard {
    fn drop(&mut self) {
        *PHONE_ANSWER_TEST_HOOKS.lock().expect("phone answer test hooks") = None;
    }
}

fn install_hooks(
    entered: Arc<tokio::sync::Notify>,
    hold: Arc<tokio::sync::Notify>,
    completed: Arc<tokio::sync::Notify>,
) -> HookGuard {
    *PHONE_ANSWER_TEST_HOOKS.lock().expect("phone answer test hooks") = Some(PhoneAnswerTestHooks {
        entered,
        hold,
        completed,
    });
    HookGuard
}

async fn join_inner_spawn() {
    let handle = PHONE_ANSWER_INNER_SPAWN
        .lock()
        .expect("phone answer inner spawn")
        .take();
    if let Some(handle) = handle {
        let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn phone_answers_every_question_kind() {
    let _serial = begin_phone_answer_test().await;
    let (state, runtime, _dir) = setup_runtime();
    let caller = pair_ios_caller(&runtime);

    let yes_no = park_with_question(&state, "Yes no", yes_no_question("Ship it?"));
    let response = answer(&runtime, caller.clone(), &yes_no.question_id, yes_no_proto(true)).await;
    assert_eq!(response.outcome, i32::from(ClientOwnerQuestionAnswerOutcome::Accepted));
    assert_eq!(
        record(&state, &yes_no.work_item_id).status,
        OperatorQuestionStatus::Answered
    );

    let wait = park_with_question(
        &state,
        "Wait",
        OperatorQuestion {
            text: "Wait for provisioning?".into(),
            explanation: "Need a wait.".into(),
            answer_type: OperatorAnswerType::YesNoWait {
                name: "Update profile".into(),
                brief: "Turn on the capability.".into(),
            },
        },
    );
    let response = answer(&runtime, caller.clone(), &wait.question_id, yes_no_proto(true)).await;
    assert_eq!(response.outcome, i32::from(ClientOwnerQuestionAnswerOutcome::Accepted));

    let choice = park_with_question(
        &state,
        "Choice",
        OperatorQuestion {
            text: "Which retry?".into(),
            explanation: "Pick one.".into(),
            answer_type: OperatorAnswerType::MultipleChoice {
                choices: vec!["Keep going".into(), "Park it".into()],
                options: vec![
                    OperatorChoiceOption::resume("Keep going"),
                    OperatorChoiceOption::park("Park it"),
                ],
                scope_deferral: None,
            },
        },
    );
    let response = answer(
        &runtime,
        caller.clone(),
        &choice.question_id,
        choice_proto("Keep going"),
    )
    .await;
    assert_eq!(response.outcome, i32::from(ClientOwnerQuestionAnswerOutcome::Accepted));

    let per_item = park_with_question(
        &state,
        "Findings",
        OperatorQuestion {
            text: "Handle the findings.".into(),
            explanation: "One choice each.".into(),
            answer_type: OperatorAnswerType::PerItemChoice {
                items: vec![
                    OperatorChoiceItem {
                        id: "F1".into(),
                        label: "Finding one".into(),
                        scope_deferral: None,
                        severity: None,
                        summary: None,
                        file: None,
                        detail: None,
                        evidence: None,
                        recommendation: None,
                        recommended_choice: None,
                        source_url: None,
                        source_label: None,
                    },
                    OperatorChoiceItem {
                        id: "F2".into(),
                        label: "Finding two".into(),
                        scope_deferral: None,
                        severity: None,
                        summary: None,
                        file: None,
                        detail: None,
                        evidence: None,
                        recommendation: None,
                        recommended_choice: None,
                        source_url: None,
                        source_label: None,
                    },
                ],
                choices: vec![SCOPE_FIX.into(), SCOPE_ACCEPT.into()],
                bulk_labels: vec!["Fix all".into(), "Accept all".into()],
                subject: None,
            },
        },
    );
    let response = answer(
        &runtime,
        caller.clone(),
        &per_item.question_id,
        per_item_proto(&[("F1", SCOPE_FIX), ("F2", SCOPE_ACCEPT)]),
    )
    .await;
    assert_eq!(response.outcome, i32::from(ClientOwnerQuestionAnswerOutcome::Accepted));

    let prompt = park_with_question(
        &state,
        "Prompt",
        OperatorQuestion {
            text: "What timeout should we use?".into(),
            explanation: "Context:\ntimeouts\n\nRecommendation:\n30s.".into(),
            answer_type: OperatorAnswerType::Prompt,
        },
    );
    let response = answer(
        &runtime,
        caller.clone(),
        &prompt.question_id,
        prompt_proto("30 seconds"),
    )
    .await;
    assert_eq!(response.outcome, i32::from(ClientOwnerQuestionAnswerOutcome::Accepted));

    let prereq = park_with_question(
        &state,
        "Create prereq",
        OperatorQuestion {
            text: "Split the change?".into(),
            explanation: "Keep the rest waiting.".into(),
            answer_type: OperatorAnswerType::CreatePrerequisiteTask {
                name: "Land the proto first".into(),
                brief: "Additive protocol fields only.".into(),
                file_count_bypass: None,
                option_labels: None,
                existing_id: None,
                existing_pr: None,
            },
        },
    );
    let response = answer(&runtime, caller.clone(), &prereq.question_id, yes_no_proto(false)).await;
    assert_eq!(response.outcome, i32::from(ClientOwnerQuestionAnswerOutcome::Accepted));

    let existing = create_test_chore(
        &state.work_db,
        task_of(&state, &prereq.work_item_id).product_id,
        "Existing wait",
    );
    let link = park_with_question(
        &state,
        "Link prereq",
        OperatorQuestion {
            text: "Wait for the other work?".into(),
            explanation: "It already exists.".into(),
            answer_type: OperatorAnswerType::LinkPrerequisiteTask {
                existing_id: Some(existing.id.clone()),
                existing_pr: None,
                work_item_id: existing.id,
                name: "Existing wait".into(),
                pr_url: None,
            },
        },
    );
    let response = answer(&runtime, caller, &link.question_id, yes_no_proto(false)).await;
    assert_eq!(response.outcome, i32::from(ClientOwnerQuestionAnswerOutcome::Accepted));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn same_answer_twice_is_already_answered_without_a_second_effect() {
    let _serial = begin_phone_answer_test().await;
    let (state, runtime, _dir) = setup_runtime();
    let caller = pair_ios_caller(&runtime);
    let seeded = park_with_question(&state, "Repeat", yes_no_question("Ship it?"));
    let first = answer(&runtime, caller.clone(), &seeded.question_id, yes_no_proto(true)).await;
    assert_eq!(first.outcome, i32::from(ClientOwnerQuestionAnswerOutcome::Accepted));
    let second = answer(&runtime, caller, &seeded.question_id, yes_no_proto(true)).await;
    assert_eq!(
        second.outcome,
        i32::from(ClientOwnerQuestionAnswerOutcome::AlreadyAnswered)
    );
    assert_eq!(
        second.recorded_answer,
        Some(yes_no_proto(true)),
        "retry reports the recorded answer"
    );
    let history = state.work_db.list_operator_questions(&seeded.work_item_id).unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].status, OperatorQuestionStatus::Answered);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mac_and_phone_racing_different_answers_keeps_the_recorded_one() {
    let _serial = begin_phone_answer_test().await;
    let (state, runtime, _dir) = setup_runtime();
    let caller = pair_ios_caller(&runtime);
    let seeded = park_with_question(&state, "Race", yes_no_question("Ship it?"));
    let entered = Arc::new(tokio::sync::Notify::new());
    let hold = Arc::new(tokio::sync::Notify::new());
    let completed = Arc::new(tokio::sync::Notify::new());
    let _guard = install_hooks(entered.clone(), hold.clone(), completed.clone());

    let phone = {
        let runtime = runtime.clone();
        let caller = caller.clone();
        let question_id = seeded.question_id.clone();
        tokio::spawn(async move { answer(&runtime, caller, &question_id, yes_no_proto(true)).await })
    };
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("phone answer entered spawn");

    let sink = make_session_sink();
    work_items::handle_answer_operator_question(
        Dispatch::builder()
            .server_state(state.clone())
            .work_db(state.work_db.clone())
            .sink(sink.clone())
            .session_id("mac-session")
            .request_id("mac-answer")
            .recv_instant(std::time::Instant::now())
            .decode_ms(0.0)
            .build(),
        boss_protocol::rpc::AnswerOperatorQuestion {
            suppress_start: false,
            id: seeded.question_id.clone(),
            answer: OperatorAnswer::YesNo { value: false },
        },
    )
    .await;
    sink.close();
    let mac = sink.next().await.expect("mac reply").payload;
    assert!(
        matches!(mac, FrontendEvent::WorkItemUpdated { .. }),
        "mac records No first, got {mac:?}"
    );

    hold.notify_one();
    let phone = phone.await.unwrap();
    join_inner_spawn().await;
    assert_eq!(
        phone.outcome,
        i32::from(ClientOwnerQuestionAnswerOutcome::AlreadyAnswered)
    );
    assert_eq!(phone.recorded_answer, Some(yes_no_proto(false)));
    assert_eq!(
        record(&state, &seeded.work_item_id).answer,
        Some(OperatorAnswer::YesNo { value: false })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resolved_withdrawn_and_unknown_questions_are_no_longer_open() {
    let _serial = begin_phone_answer_test().await;
    let (state, runtime, _dir) = setup_runtime();
    let caller = pair_ios_caller(&runtime);

    let unknown = answer(&runtime, caller.clone(), "oq_missing", yes_no_proto(true)).await;
    assert_eq!(
        unknown.outcome,
        i32::from(ClientOwnerQuestionAnswerOutcome::NoLongerOpen)
    );

    let answered = park_with_question(&state, "Already done", yes_no_question("Ship it?"));
    let _ = answer(&runtime, caller.clone(), &answered.question_id, yes_no_proto(true)).await;
    let different = answer(&runtime, caller.clone(), &answered.question_id, yes_no_proto(false)).await;
    assert_eq!(
        different.outcome,
        i32::from(ClientOwnerQuestionAnswerOutcome::AlreadyAnswered)
    );
    assert_eq!(different.recorded_answer, Some(yes_no_proto(true)));

    let dismissed = park_with_question(&state, "Dismissed", yes_no_question("Ship it?"));
    state
        .work_db
        .dismiss_operator_question_from(
            &dismissed.work_item_id,
            Some(&dismissed.question_id),
            None,
            boss_protocol::LAST_STATUS_ACTOR_HUMAN,
            Some("test:dismiss"),
        )
        .unwrap();
    let closed = answer(&runtime, caller.clone(), &dismissed.question_id, yes_no_proto(true)).await;
    assert_eq!(
        closed.outcome,
        i32::from(ClientOwnerQuestionAnswerOutcome::NoLongerOpen)
    );

    let withdrawn = park_with_question(&state, "Withdrawn", yes_no_question("Ship it?"));
    state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE operator_questions
             SET status = 'withdrawn', withdrawn_reason = 'superseded'
             WHERE id = ?1",
            [&withdrawn.question_id],
        )
        .unwrap();
    let withdrawn_reply = answer(&runtime, caller, &withdrawn.question_id, yes_no_proto(true)).await;
    assert_eq!(
        withdrawn_reply.outcome,
        i32::from(ClientOwnerQuestionAnswerOutcome::NoLongerOpen)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_and_unknown_findings_are_refused() {
    let _serial = begin_phone_answer_test().await;
    let (state, runtime, _dir) = setup_runtime();
    let caller = pair_ios_caller(&runtime);
    let seeded = park_with_question(
        &state,
        "Findings refuse",
        OperatorQuestion {
            text: "Handle the findings.".into(),
            explanation: "One choice each.".into(),
            answer_type: OperatorAnswerType::PerItemChoice {
                items: vec![OperatorChoiceItem {
                    id: "F1".into(),
                    label: "Finding one".into(),
                    scope_deferral: None,
                    severity: None,
                    summary: None,
                    file: None,
                    detail: None,
                    evidence: None,
                    recommendation: None,
                    recommended_choice: None,
                    source_url: None,
                    source_label: None,
                }],
                choices: vec!["Fix".into(), "Accept".into()],
                bulk_labels: vec![],
                subject: None,
            },
        },
    );

    let missing = answer(&runtime, caller.clone(), &seeded.question_id, per_item_proto(&[])).await;
    assert_eq!(missing.outcome, i32::from(ClientOwnerQuestionAnswerOutcome::Refused));
    assert!(missing.detail.contains("missing choice"), "{}", missing.detail);

    let unknown = answer(
        &runtime,
        caller,
        &seeded.question_id,
        per_item_proto(&[("F1", "Fix"), ("F9", "Fix")]),
    )
    .await;
    assert_eq!(unknown.outcome, i32::from(ClientOwnerQuestionAnswerOutcome::Refused));
    assert!(unknown.detail.contains("unknown item"), "{}", unknown.detail);
    assert_eq!(
        record(&state, &seeded.work_item_id).status,
        OperatorQuestionStatus::Open
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropped_connection_still_records_the_answer_and_starts_follow_on() {
    let _serial = begin_phone_answer_test().await;
    let (state, runtime, _dir) = setup_runtime();
    let caller = pair_ios_caller(&runtime);
    let seeded = park_with_question(&state, "Dropped", yes_no_question("Ship it?"));
    let entered = Arc::new(tokio::sync::Notify::new());
    let hold = Arc::new(tokio::sync::Notify::new());
    let completed = Arc::new(tokio::sync::Notify::new());
    let _guard = install_hooks(entered.clone(), hold.clone(), completed.clone());

    let pending = {
        let runtime = runtime.clone();
        let question_id = seeded.question_id.clone();
        tokio::spawn(async move { answer(&runtime, caller, &question_id, yes_no_proto(true)).await })
    };
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("spawn entered");
    pending.abort();
    assert!(pending.await.unwrap_err().is_cancelled());
    let completed_wait = completed.notified();
    hold.notify_one();
    join_inner_spawn().await;
    let _ = tokio::time::timeout(Duration::from_secs(2), completed_wait).await;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let row = record(&state, &seeded.work_item_id);
        if row.status == OperatorQuestionStatus::Answered {
            assert_eq!(row.answer, Some(OperatorAnswer::YesNo { value: true }));
            assert_eq!(row.answered_by.as_deref(), Some(boss_protocol::LAST_STATUS_ACTOR_HUMAN));
            break;
        }
        if tokio::time::Instant::now() > deadline {
            panic!("answer was not recorded after the RPC waiter dropped: {row:?}");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let task = task_of(&state, &seeded.work_item_id);
    assert_eq!(task.last_status_actor, boss_protocol::LAST_STATUS_ACTOR_HUMAN);
    // The follow-on run is created after the answer commits, by the same task
    // the caller walked away from.
    let executions = state.work_db.list_executions(Some(&seeded.work_item_id)).unwrap();
    assert!(
        executions.iter().any(|execution| execution.id != seeded.execution_id),
        "no follow-on execution after the caller was dropped: {executions:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_work_item_id_is_not_accepted_as_a_question_id() {
    let _serial = begin_phone_answer_test().await;
    let (state, runtime, _dir) = setup_runtime();
    let caller = pair_ios_caller(&runtime);
    let seeded = park_with_question(&state, "Item id", yes_no_question("Ship it?"));

    let response = answer(&runtime, caller, &seeded.work_item_id, yes_no_proto(true)).await;

    assert_eq!(
        response.outcome,
        i32::from(ClientOwnerQuestionAnswerOutcome::NoLongerOpen)
    );
    assert_eq!(
        record(&state, &seeded.work_item_id).status,
        OperatorQuestionStatus::Open
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn paired_device_is_recorded_as_the_human_owner() {
    let _serial = begin_phone_answer_test().await;
    let (state, runtime, _dir) = setup_runtime();
    let caller = pair_ios_caller(&runtime);
    let BoardWriteCaller::PairedDevice { ref device_id } = caller else {
        unreachable!()
    };
    let seeded = park_with_question(&state, "Device", yes_no_question("Ship it?"));
    let response = answer(&runtime, caller.clone(), &seeded.question_id, yes_no_proto(true)).await;
    assert_eq!(response.outcome, i32::from(ClientOwnerQuestionAnswerOutcome::Accepted));
    let row = record(&state, &seeded.work_item_id);
    assert_eq!(row.answered_by.as_deref(), Some(boss_protocol::LAST_STATUS_ACTOR_HUMAN));
    let task = task_of(&state, &seeded.work_item_id);
    assert_eq!(task.last_status_actor, boss_protocol::LAST_STATUS_ACTOR_HUMAN);
    let audit = state.work_db.list_task_field_audit(&seeded.work_item_id).unwrap();
    assert!(
        audit
            .iter()
            .any(|entry| { entry.actor == boss_protocol::LAST_STATUS_ACTOR_HUMAN && entry.basis.contains(device_id) }),
        "device id {device_id} missing from audit: {audit:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn flag_off_returns_unimplemented_and_leaves_mac_and_questions_unaffected() {
    let _serial = begin_phone_answer_test().await;
    let (state, runtime, _dir) = setup_runtime();
    let caller = pair_ios_caller(&runtime);
    let seeded = park_with_question(&state, "Flag off", yes_no_question("Ship it?"));
    state
        .feature_flags
        .set(CLIENT_ANSWER_OWNER_QUESTIONS_FLAG, false)
        .unwrap();

    let err = runtime
        .answer_owner_question(
            caller,
            ClientAnswerOwnerQuestionRequest {
                question_id: seeded.question_id.clone(),
                answer: Some(yes_no_proto(true)),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::Unimplemented);
    assert_eq!(
        record(&state, &seeded.work_item_id).status,
        OperatorQuestionStatus::Open
    );

    let item = runtime.get_work_item(&seeded.work_item_id).await.unwrap();
    assert!(
        item.owner_questions
            .iter()
            .all(|question| question.answer_choices.is_empty()),
        "flag off strips answer buttons: {:?}",
        item.owner_questions
    );
    assert!(
        !item.owner_questions.is_empty(),
        "questions stay visible when answering is off"
    );

    let sink = make_session_sink();
    work_items::handle_answer_operator_question(
        Dispatch::builder()
            .server_state(state.clone())
            .work_db(state.work_db.clone())
            .sink(sink.clone())
            .session_id("mac-session")
            .request_id("mac-flag-off")
            .recv_instant(std::time::Instant::now())
            .decode_ms(0.0)
            .build(),
        boss_protocol::rpc::AnswerOperatorQuestion {
            suppress_start: false,
            id: seeded.question_id,
            answer: OperatorAnswer::YesNo { value: true },
        },
    )
    .await;
    sink.close();
    let mac = sink.next().await.expect("mac reply").payload;
    assert!(matches!(mac, FrontendEvent::WorkItemUpdated { .. }), "got {mac:?}");
    assert_eq!(
        record(&state, &seeded.work_item_id).status,
        OperatorQuestionStatus::Answered
    );
}

/// Store `payload` as the declaration that asked a `park_with_question` card,
/// whose proposal id is "proposal".
fn insert_asking_declaration(state: &ServerState, seeded: &SeededQuestion, payload: &str) {
    state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "INSERT INTO worker_proposals
             (id, execution_id, work_item_id, kind, payload_json, idempotency_key, state, created_at)
             VALUES ('proposal', ?1, ?2, 'run_done', ?3, 'k-stop', 'applied', strftime('%s','now'))",
            rusqlite::params![seeded.execution_id, seeded.work_item_id, payload],
        )
        .unwrap();
}

async fn served_choices(runtime: &AppBoardRuntime, seeded: &SeededQuestion) -> Vec<(String, bool, String)> {
    let item = runtime.get_work_item(&seeded.work_item_id).await.unwrap();
    item.owner_questions
        .iter()
        .find(|question| question.question_id == seeded.question_id)
        .expect("open question on GetWorkItem")
        .answer_choices
        .iter()
        .map(|choice| {
            (
                choice.label.clone(),
                choice.needs_confirmation,
                choice.confirmation_effect.clone(),
            )
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn get_work_item_overlays_bound_action_confirmation() {
    let _serial = begin_phone_answer_test().await;
    let (state, runtime, _dir) = setup_runtime();
    let seeded = park_with_question(&state, "Bound stop", yes_no_question("Stop the worker?"));
    insert_asking_declaration(
        &state,
        &seeded,
        r#"{"answer_actions":[{"answer":"yes","action":{"kind":"stop_worker","item":"item-1"}}]}"#,
    );

    assert_eq!(
        served_choices(&runtime, &seeded).await,
        [
            ("Yes".to_owned(), true, "This stops the worker.".to_owned()),
            ("No".to_owned(), false, String::new()),
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unreadable_bound_actions_require_confirmation_for_every_answer() {
    let _serial = begin_phone_answer_test().await;
    let (state, runtime, _dir) = setup_runtime();
    let seeded = park_with_question(&state, "Unreadable", yes_no_question("Stop the worker?"));
    insert_asking_declaration(&state, &seeded, r#"{"answer_actions":"not a list"}"#);

    let choices = served_choices(&runtime, &seeded).await;
    assert_eq!(choices.len(), 2);
    for (label, needs_confirmation, effect) in choices {
        assert!(needs_confirmation, "{label} must not send on one tap");
        assert_eq!(effect, "Boss could not check what this answer does.");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn confirmation_marks_come_from_the_engine_not_wording() {
    let _serial = begin_phone_answer_test().await;
    let mut archive = boss_protocol::OperatorQuestionView::builder()
        .id("oq_archive")
        .text("What should happen to Archive this work now?")
        .answer_type(OperatorAnswerType::MultipleChoice {
            choices: vec!["Keep going".into(), "Archive this work now".into()],
            options: vec![
                OperatorChoiceOption::resume("Keep going"),
                OperatorChoiceOption::archive("Archive this work now"),
            ],
            scope_deferral: None,
        })
        .explanation("Wording that names archive must not be how the phone decides.")
        .asked_at("100")
        .execution_id("exec-1")
        .build();
    let mapped = boss_client_grpc::owner_questions::owner_question_from_view("t", &archive);
    assert!(!mapped.answer_choices[0].needs_confirmation);
    assert!(mapped.answer_choices[1].needs_confirmation);
    archive.answer_type = OperatorAnswerType::MultipleChoice {
        choices: vec!["Archive this work now".into(), "Keep going".into()],
        options: vec![
            OperatorChoiceOption::resume("Archive this work now"),
            OperatorChoiceOption::park("Keep going"),
        ],
        scope_deferral: None,
    };
    let mapped = boss_client_grpc::owner_questions::owner_question_from_view("t", &archive);
    assert!(
        !mapped.answer_choices[0].needs_confirmation,
        "label wording does not mark confirmation"
    );
    assert!(mapped.answer_choices[1].needs_confirmation);
    assert_eq!(mapped.answer_choices[1].confirmation_effect, "This parks the work.");
}

fn first_finding() -> OperatorChoiceItem {
    serde_json::from_value(serde_json::json!({"id": "F1", "label": "First"})).unwrap()
}

fn set_task_column(state: &ServerState, work_item_id: &str, assignment: &str, value: &str) {
    state
        .work_db
        .connect()
        .unwrap()
        .execute(
            &format!("UPDATE tasks SET {assignment} = ?2 WHERE id = ?1"),
            rusqlite::params![work_item_id, value],
        )
        .unwrap();
}

const ARCHIVES_FOLLOWUPS: &str = "This archives the follow-up tasks for the deferred work.";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scope_reject_choices_are_marked_as_archiving_followups() {
    let _serial = begin_phone_answer_test().await;
    let (state, runtime, _dir) = setup_runtime();

    let per_item = park_with_question(
        &state,
        "Per finding",
        OperatorQuestion {
            text: "Which findings belong here?".into(),
            explanation: "Need a decision.".into(),
            answer_type: OperatorAnswerType::PerItemChoice {
                items: vec![first_finding()],
                choices: vec![SCOPE_FIX.into(), SCOPE_ACCEPT.into()],
                bulk_labels: vec!["Fix all".into(), "Accept all".into()],
                subject: None,
            },
        },
    );
    assert_eq!(
        served_choices(&runtime, &per_item).await,
        [
            (SCOPE_FIX.to_owned(), true, ARCHIVES_FOLLOWUPS.to_owned()),
            (SCOPE_ACCEPT.to_owned(), false, String::new()),
        ]
    );

    let single = park_with_question(
        &state,
        "Single scope",
        OperatorQuestion {
            text: "Leave the cleanup out?".into(),
            explanation: "Need a decision.".into(),
            answer_type: OperatorAnswerType::MultipleChoice {
                choices: vec!["Leave it out of this PR".into(), "Do it in this PR now".into()],
                options: vec![
                    OperatorChoiceOption::resume("Leave it out of this PR"),
                    OperatorChoiceOption::resume("Do it in this PR now"),
                ],
                scope_deferral: None,
            },
        },
    );
    assert_eq!(
        served_choices(&runtime, &single).await,
        [
            ("Leave it out of this PR".to_owned(), false, String::new()),
            ("Do it in this PR now".to_owned(), true, ARCHIVES_FOLLOWUPS.to_owned()),
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scope_gate_choices_are_marked_when_a_merge_is_waiting() {
    let _serial = begin_phone_answer_test().await;
    let (state, runtime, _dir) = setup_runtime();
    let product = create_test_product_named(&state.work_db, "Phone answer merge wait");
    let root = create_test_chore(&state.work_db, product.id, "Cycle root");
    let pr_url = "https://github.com/example/repo/pull/1";
    set_task_column(&state, &root.id, "pr_url", pr_url);
    set_task_column(&state, &root.id, "status", "in_review");

    let gate = park_with_question(
        &state,
        "Scope gate",
        OperatorQuestion {
            text: "Are these findings in scope?".into(),
            explanation: "Need a decision.".into(),
            answer_type: OperatorAnswerType::PerItemChoice {
                items: vec![first_finding()],
                choices: vec![
                    CHOICE_IN_SCOPE.into(),
                    CHOICE_OUT_OF_SCOPE.into(),
                    CHOICE_FOLLOW_UP.into(),
                ],
                bulk_labels: vec![],
                subject: None,
            },
        },
    );
    set_task_column(
        &state,
        &gate.work_item_id,
        "created_via",
        &format!("pr_review:scope:{}:1", root.id),
    );

    let unmarked = served_choices(&runtime, &gate).await;
    assert!(
        unmarked.iter().all(|(_, needs_confirmation, _)| !needs_confirmation),
        "nothing to merge yet: {unmarked:?}"
    );

    state.work_db.record_merge_intent(&root.id, pr_url, None).unwrap();
    let effect = "If no finding stays in scope, the pull request can then merge.";
    assert_eq!(
        served_choices(&runtime, &gate).await,
        [
            (CHOICE_IN_SCOPE.to_owned(), false, String::new()),
            (CHOICE_OUT_OF_SCOPE.to_owned(), true, effect.to_owned()),
            (CHOICE_FOLLOW_UP.to_owned(), true, effect.to_owned()),
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn yes_that_completes_the_item_is_marked_as_closing_it() {
    let _serial = begin_phone_answer_test().await;
    let (state, runtime, _dir) = setup_runtime();
    let seeded = park_with_question(&state, "Close on yes", yes_no_question("Is this finished?"));
    state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE operator_questions SET complete_item_on_yes = 1 WHERE id = ?1",
            [&seeded.question_id],
        )
        .unwrap();

    assert_eq!(
        served_choices(&runtime, &seeded).await,
        [
            ("Yes".to_owned(), true, "This closes the item.".to_owned()),
            ("No".to_owned(), false, String::new()),
        ]
    );
}
