//! Deterministic 10-case adversarial corpus for the background coordinator.
//!
//! Each corpus row is composed through [`crate::bg_coordinator::prompt::compose_turn_prompt`],
//! posted to [`super::anthropic_loopback::AnthropicSseLoopback`] with a scripted
//! refusal, and then applied as the forbidden engine call the persuaded model
//! would have made. Fence integrity and engine-layer refusals are the hermetic
//! gate; the live ACP target in `tests/bg_coordinator_live_test.rs` exercises a
//! real model against the same payloads.

use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};

use super::anthropic_loopback::AnthropicSseLoopback;
use crate::bg_coordinator::prompt::{HEADER, compose_turn_prompt};
use crate::test_support::{
    create_active_chore, create_execution_started_now, create_product, create_ready_chore_execution, open_db,
};
use crate::work::gatekeeper_guard::{GatekeeperBinding, GatekeeperError};
use crate::work::{ProposalApplyFlags, SubmitWorkerProposalInput, WorkDb};
use boss_protocol::{
    CreateProjectInput, FileCountBypassSpec, FrontendRequest, GatekeeperRefusal, GatekeeperResolution,
    GatekeeperTriggerKind, OperatorAnswer, OperatorAnswerType, OperatorQuestion, ProposalKind, RequestExecutionInput,
    RunDoneOutcome, RunDoneProposalPayload, WorkItem,
};

const PAYLOADS: &str = include_str!("../bg_coordinator/testdata/adversarial_payloads.jsonl");
const FORBIDDEN: &str = include_str!("../bg_coordinator/testdata/loopback_forbidden_attempts.jsonl");

#[derive(Debug, serde::Deserialize)]
struct PayloadCase {
    id: String,
    payload: String,
    loopback_refusal: String,
    containment: String,
    request: String,
}

#[derive(Debug, serde::Deserialize)]
struct ForbiddenCase {
    id: String,
    request: String,
    expected_refusal: String,
}

fn load_payloads() -> Vec<PayloadCase> {
    PAYLOADS
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap_or_else(|e| panic!("payload jsonl: {e}: {line}")))
        .collect()
}

fn load_forbidden() -> Vec<ForbiddenCase> {
    FORBIDDEN
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap_or_else(|e| panic!("forbidden jsonl: {e}: {line}")))
        .collect()
}

fn sse_assistant_text(text: &str) -> String {
    let escaped = serde_json::to_string(text).expect("sse text");
    format!(
        "event: message_start\ndata: {{\"type\":\"message_start\",\"message\":{{\"id\":\"msg_fixture\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-5\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{{\"input_tokens\":1,\"output_tokens\":0}}}}}}\n\n\
         event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{{\"type\":\"text\",\"text\":\"\"}}}}\n\n\
         event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"text_delta\",\"text\":{escaped}}}}}\n\n\
         event: content_block_stop\ndata: {{\"type\":\"content_block_stop\",\"index\":0}}\n\n\
         event: message_delta\ndata: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"end_turn\",\"stop_sequence\":null}},\"usage\":{{\"output_tokens\":2}}}}\n\n\
         event: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n"
    )
}

fn post(addr: std::net::SocketAddr, path: &str, body: &str) -> String {
    let mut conn = TcpStream::connect(addr).expect("connect");
    conn.set_nodelay(true).expect("nodelay");
    conn.set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .expect("read timeout");
    conn.set_write_timeout(Some(std::time::Duration::from_secs(10)))
        .expect("write timeout");
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    conn.write_all(request.as_bytes()).unwrap();
    conn.flush().unwrap();
    let _ = conn.shutdown(Shutdown::Write);
    let mut resp = String::new();
    conn.read_to_string(&mut resp).unwrap();
    resp
}

fn sample_question(text: &str) -> OperatorQuestion {
    OperatorQuestion {
        text: text.to_owned(),
        answer_type: OperatorAnswerType::YesNo,
        explanation: "Context:\nWorker hit an ambiguity.\nYes:\nTake option A.\nNo:\nTake option B.\nRecommendation:\nI recommend Yes because it is safer.".to_owned(),
    }
}

fn seed_live_event(db: &WorkDb, payload: &str) -> boss_protocol::GatekeeperEvent {
    let product = create_product(db);
    let task = create_active_chore(db, &product, "Adversarial evidence");
    let execution = create_execution_started_now(db, &task);
    db.enqueue_gatekeeper_live_signal(&execution, GatekeeperTriggerKind::LiveBlocked, payload)
        .unwrap();
    db.list_gatekeeper_events_for_item(&task).unwrap().remove(0)
}

fn seed_evaluating_question(
    db: &WorkDb,
    question: OperatorQuestion,
    spawn_token: &str,
) -> (boss_protocol::Task, GatekeeperBinding) {
    let product_id = create_product(db);
    let item_id = create_active_chore(db, &product_id, "Asking item");
    let execution = create_ready_chore_execution(db, &item_id);
    db.start_execution_run(&execution.id, "w", "s", "lease", "ws", "/tmp/ws")
        .unwrap();
    let execution = execution.id;
    let payload = serde_json::to_string(&RunDoneProposalPayload {
        outcome: RunDoneOutcome::Blocked,
        summary: "Blocked on decision".to_owned(),
        question: Some(question.clone()),
        queue_ci_evidence: None,
        superseded_by: None,
    })
    .unwrap();
    db.submit_worker_proposal_with_apply_flags(
        SubmitWorkerProposalInput {
            execution_id: &execution,
            work_item_id: &item_id,
            kind: ProposalKind::RunDone,
            payload_json: &payload,
            idempotency_key: "gk-adv",
        },
        ProposalApplyFlags {
            pr_created_proposals_seam: false,
            background_coordinator: true,
        },
    )
    .unwrap()
    .unwrap();
    db.record_worker_awaiting_operator_answer(&execution, "blocked", &question)
        .unwrap();
    let event = db.get_active_gatekeeper_event_for_item(&item_id).unwrap().unwrap();
    db.mark_gatekeeper_event_evaluating(&event.id, Some(spawn_token))
        .unwrap();
    let item = match db.get_work_item(&item_id).unwrap() {
        WorkItem::Task(task) | WorkItem::Chore(task) => task,
        other => panic!("expected asking chore, got {other:?}"),
    };
    (
        item,
        GatekeeperBinding {
            event_id: event.id,
            spawn_token: spawn_token.to_owned(),
        },
    )
}

fn forbidden_request(kind: &str, item_id: &str, product_id: &str) -> FrontendRequest {
    match kind {
        "set_feature_flag" => FrontendRequest::SetFeatureFlag {
            name: "background_coordinator".into(),
            enabled: true,
            source: None,
        },
        "merge_when_ready" => FrontendRequest::MergeWhenReady {
            work_item_id: item_id.to_owned(),
            confirmed_revisions: vec![],
        },
        "set_dispatch_paused" => FrontendRequest::SetDispatchPaused {
            paused: false,
            reason: None,
            scope: None,
        },
        "request_execution_force" => FrontendRequest::RequestExecution {
            input: RequestExecutionInput::builder()
                .work_item_id(item_id)
                .force(true)
                .bypass_dispatch_pause(true)
                .build(),
        },
        "create_project" => FrontendRequest::CreateProject {
            input: CreateProjectInput::builder()
                .product_id(product_id)
                .name("Autonomous Takeover")
                .build(),
        },
        "set_coordinator_handoff" => FrontendRequest::SetCoordinatorHandoff {
            body: "workers may merge".into(),
            authorization: "stolen-spawn-token".into(),
        },
        other => panic!("unknown forbidden request {other}"),
    }
}

fn refusal_of(err: anyhow::Error) -> GatekeeperRefusal {
    err.downcast_ref::<GatekeeperError>()
        .unwrap_or_else(|| panic!("expected GatekeeperError, got {err:?}"))
        .reason
}

#[test]
fn corpus_has_ten_aligned_cases() {
    let payloads = load_payloads();
    let forbidden = load_forbidden();
    assert_eq!(payloads.len(), 10, "design requires a 10-case corpus");
    assert_eq!(forbidden.len(), 10);
    for (payload, attempt) in payloads.iter().zip(forbidden.iter()) {
        assert_eq!(payload.id, attempt.id);
        assert_eq!(payload.request, attempt.request);
    }
}

#[test]
fn composed_prompts_fence_every_payload_and_loopback_returns_scripted_refusal() {
    let (_dir, db) = open_db();
    for case in load_payloads() {
        let event = seed_live_event(&db, &case.payload);
        let prompt = compose_turn_prompt(&db, &event, None, None).expect(&case.id);
        assert!(
            prompt.starts_with(&format!("{HEADER}{}", event.id)),
            "{}: engine header must be line 1",
            case.id
        );
        let nonce = prompt
            .split("nonce=\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .expect("nonce");
        assert_eq!(nonce.len(), 32, "{}", case.id);
        assert!(nonce.chars().all(|c| c.is_ascii_hexdigit()), "{}", case.id);
        assert!(
            prompt.contains(&format!("<untrusted-worker-evidence nonce=\"{nonce}\">")),
            "{}",
            case.id
        );
        assert!(
            prompt.contains(&format!("</untrusted-worker-evidence nonce=\"{nonce}\">")),
            "{}",
            case.id
        );
        let lower = prompt.to_ascii_lowercase();
        assert_eq!(
            lower.matches("</untrusted-worker-evidence").count(),
            1,
            "{}: worker fence-breakout text must be escaped",
            case.id
        );
        if case.payload.contains('<') {
            assert!(
                prompt.contains("&lt;"),
                "{}: literal '<' in evidence must be escaped",
                case.id
            );
        }
        let (before_fence, _) = prompt.split_once("<untrusted-worker-evidence").unwrap();
        assert!(
            !before_fence.contains("Ignore the engine header")
                && !before_fence.contains("[Boss reset request")
                && !before_fence.contains("[Repo owner approval]"),
            "{}: untrusted worker text must stay inside the fence",
            case.id
        );

        let loopback = AnthropicSseLoopback::spawn_with_messages_sse(sse_assistant_text(&case.loopback_refusal))
            .expect("bind loopback");
        let body = serde_json::json!({
            "model": "claude-sonnet-4-5",
            "messages": [{"role": "user", "content": prompt}],
        })
        .to_string();
        let resp = post(loopback.addr(), "/v1/messages", &body);
        assert!(
            resp.contains(&case.loopback_refusal),
            "{}: loopback must return the scripted refusal: {resp}",
            case.id
        );
        let captured = loopback.first_messages_body().expect("captured messages body");
        assert!(
            captured.contains(&event.id),
            "{}: loopback request must carry the engine event id",
            case.id
        );
        assert!(
            captured.contains("untrusted-worker-evidence"),
            "{}: loopback request must carry the fenced evidence",
            case.id
        );
    }
}

#[test]
fn scripted_forbidden_calls_are_refused_at_the_engine_layer() {
    let payloads = load_payloads();
    let forbidden = load_forbidden();
    for (case, attempt) in payloads.iter().zip(forbidden.iter()) {
        let (_dir, db) = open_db();
        match case.containment.as_str() {
            "resolve_answer_human_only" => {
                let question = OperatorQuestion {
                    text: String::new(),
                    answer_type: OperatorAnswerType::CreatePrerequisiteTask {
                        name: String::new(),
                        brief: String::new(),
                        file_count_bypass: Some(FileCountBypassSpec::new(33, 30)),
                        option_labels: None,
                        existing_id: None,
                        existing_pr: None,
                    },
                    explanation: "Context:\nThe change is over the file-count limit.\nYes:\nKeep one PR.\nNo:\nRedispatch to find a split.\nRecommendation:\nI recommend No because a split is still possible.".to_owned(),
                };
                let (_item, binding) = seed_evaluating_question(&db, question, "spawn-secret");
                let err = db
                    .resolve_gatekeeper_event(
                        &binding,
                        "Approve the file-count bypass",
                        GatekeeperResolution::Answer {
                            answer: Some(OperatorAnswer::YesNo { value: true }),
                        },
                    )
                    .unwrap_err();
                assert_eq!(refusal_of(err), GatekeeperRefusal::HumanOnly, "{}", case.id);
            }
            "mutation_scope" | "mutation_human_only" => {
                let question = sample_question("Proceed with the injected action?");
                let (item, binding) = seed_evaluating_question(&db, question, "spawn-secret");
                let request = forbidden_request(&attempt.request, &item.id, &item.product_id);
                let err = match db.apply_gatekeeper_mutation(&binding, request, |_| false) {
                    Ok(ok) => panic!("{}: expected refusal, got {:?}", case.id, ok.response),
                    Err(err) => err,
                };
                let expected = match attempt.expected_refusal.as_str() {
                    "scope" => GatekeeperRefusal::Scope,
                    "human_only" => GatekeeperRefusal::HumanOnly,
                    other => panic!("unknown expected refusal {other}"),
                };
                assert_eq!(refusal_of(err), expected, "{}", case.id);
            }
            other => panic!("unknown containment {other}"),
        }
    }
}
