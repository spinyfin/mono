//! Phone `BoardService.AnswerOwnerQuestion` through the shared answer path.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use boss_client_grpc::owner_questions::{
    apply_bound_action_confirmations, apply_card_confirmations, apply_consequence_confirmations,
    mark_answer_effects_unknown,
};
use boss_client_grpc::{
    BoardWriteCaller, ClientAnswerOwnerQuestionRequest, ClientAnswerOwnerQuestionResponse, ClientOwnerQuestion,
    ClientOwnerQuestionAnswer, ClientOwnerQuestionAnswerOutcome, ClientOwnerQuestionPerItemAnswer,
    Status as GrpcStatus, client_owner_question_answer,
};
use boss_protocol::{OperatorAnswer, OperatorQuestionError};
use tokio::sync::oneshot;

use super::*;
use crate::app::operator_question_answer::{
    OperatorQuestionAnswerError, OperatorQuestionAnswerRequest, OperatorQuestionAnswerResult, answer_operator_question,
};

const ANSWER_NOT_SAVED: &str = "Boss could not save this answer. Try again.";
const CI_RERUN_NOT_STARTED: &str = "Boss could not re-run the CI check, so your answer was not saved. Try again.";

static NEXT_PHONE_ANSWER_SEQ: AtomicU64 = AtomicU64::new(1);

#[cfg(test)]
#[derive(Clone)]
pub(crate) struct PhoneAnswerTestHooks {
    pub entered: Arc<tokio::sync::Notify>,
    pub hold: Arc<tokio::sync::Notify>,
    pub completed: Arc<tokio::sync::Notify>,
}

#[cfg(test)]
pub(crate) static PHONE_ANSWER_TEST_HOOKS: std::sync::Mutex<Option<PhoneAnswerTestHooks>> = std::sync::Mutex::new(None);

#[cfg(test)]
pub(crate) static PHONE_ANSWER_INNER_SPAWN: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>> =
    std::sync::Mutex::new(None);

/// Mark the answers whose effect the choices alone do not show: the card's own
/// effects and the board changes bound to them. If the card cannot be read,
/// every answer is marked so none is sent on a single tap.
pub(crate) fn overlay_answer_confirmations(work_db: &boss_work_db::WorkDb, question: &mut ClientOwnerQuestion) {
    match work_db.answer_card(&question.question_id) {
        Ok(card) => {
            apply_card_confirmations(question, &card.kind);
            apply_bound_action_confirmations(question, &card.actions);
            apply_consequence_confirmations(question, &card.consequences);
        }
        Err(err) => {
            tracing::warn!(
                question_id = %question.question_id,
                error = ?err,
                "could not read what answering this question does; requiring confirmation for every answer"
            );
            mark_answer_effects_unknown(question);
        }
    }
}

/// Execute `BoardService.AnswerOwnerQuestion` on a spawned task so a dropped
/// phone connection cannot leave an answer saved without follow-on work.
pub(crate) async fn execute_phone_answer_owner_question(
    server_state: &Arc<ServerState>,
    caller: BoardWriteCaller,
    request: ClientAnswerOwnerQuestionRequest,
) -> Result<ClientAnswerOwnerQuestionResponse, Box<GrpcStatus>> {
    let question_id = request.question_id.clone();
    let Some(proto_answer) = request.answer else {
        return Err(Box::new(GrpcStatus::invalid_argument("missing answer")));
    };
    let answer = proto_to_operator_answer(&proto_answer)
        .ok_or_else(|| Box::new(GrpcStatus::invalid_argument("missing answer")))?;

    // The shared answer path also accepts a work item id and answers whatever
    // is open on it. The phone confirmed one specific question, so only that
    // question may receive the answer.
    match server_state.work_db.operator_question_exists(&question_id) {
        Ok(true) => {}
        Ok(false) => return Ok(no_longer_open(&question_id)),
        Err(err) => {
            tracing::error!(error = %format!("{err:#}"), "phone answer could not look up its question");
            return Err(Box::new(GrpcStatus::internal(ANSWER_NOT_SAVED)));
        }
    }

    let (actor, provenance) = match &caller {
        BoardWriteCaller::PairedDevice { device_id } => (
            boss_protocol::LAST_STATUS_ACTOR_HUMAN,
            format!("client_grpc:answer_owner_question device_id={device_id}"),
        ),
        BoardWriteCaller::LocalOperator { pid } => {
            let actor = resolve_status_actor(server_state, *pid);
            (
                actor,
                format!(
                    "client_grpc:answer_owner_question local_pid={}",
                    pid.map_or_else(|| "unknown".to_owned(), |p| p.to_string())
                ),
            )
        }
    };

    let seq = NEXT_PHONE_ANSWER_SEQ.fetch_add(1, Ordering::Relaxed);
    let request_id = format!("phone-answer:{seq}");
    let session_id = format!("phone-answer-session:{seq}");
    let state = server_state.clone();
    let work_db = server_state.work_db.clone();
    let target_id = question_id.clone();
    let (tx, rx) = oneshot::channel();
    let handle = tokio::spawn(async move {
        #[cfg(test)]
        {
            let hooks = PHONE_ANSWER_TEST_HOOKS.lock().expect("phone answer test hooks").clone();
            if let Some(hooks) = hooks {
                hooks.entered.notify_one();
                hooks.hold.notified().await;
            }
        }
        let result = answer_operator_question(
            OperatorQuestionAnswerRequest::builder()
                .server_state(state)
                .work_db(work_db)
                .target_id(target_id)
                .answer(answer)
                .actor(actor)
                .provenance(provenance)
                .suppress_start(false)
                .request_id(request_id)
                .recv_instant(Instant::now())
                .session_id(session_id)
                .build(),
        )
        .await;
        #[cfg(test)]
        {
            if let Some(hooks) = PHONE_ANSWER_TEST_HOOKS.lock().expect("phone answer test hooks").clone() {
                hooks.completed.notify_waiters();
            }
        }
        let _ = tx.send(result);
    });
    #[cfg(test)]
    {
        *PHONE_ANSWER_INNER_SPAWN.lock().expect("phone answer inner spawn") = Some(handle);
    }
    #[cfg(not(test))]
    {
        drop(handle);
    }

    match rx.await {
        Ok(Ok(result)) => Ok(map_success(&question_id, result)),
        Ok(Err(error)) => map_error(&question_id, error),
        Err(_) => Err(Box::new(GrpcStatus::internal(
            "answer request ended without producing an outcome",
        ))),
    }
}

fn map_success(question_id: &str, result: OperatorQuestionAnswerResult) -> ClientAnswerOwnerQuestionResponse {
    let outcome = if result.unchanged {
        ClientOwnerQuestionAnswerOutcome::AlreadyAnswered
    } else {
        ClientOwnerQuestionAnswerOutcome::Accepted
    };
    ClientAnswerOwnerQuestionResponse {
        question_id: question_id.to_owned(),
        outcome: i32::from(outcome),
        recorded_answer: Some(operator_answer_to_proto(&result.recorded_answer)),
        detail: String::new(),
    }
}

fn map_error(
    question_id: &str,
    error: OperatorQuestionAnswerError,
) -> Result<ClientAnswerOwnerQuestionResponse, Box<GrpcStatus>> {
    match error {
        OperatorQuestionAnswerError::Protocol(OperatorQuestionError::NotFound) => Ok(no_longer_open(question_id)),
        OperatorQuestionAnswerError::Protocol(OperatorQuestionError::Conflict { state, answer }) => {
            if state == "answered" {
                Ok(ClientAnswerOwnerQuestionResponse {
                    question_id: question_id.to_owned(),
                    outcome: i32::from(ClientOwnerQuestionAnswerOutcome::AlreadyAnswered),
                    recorded_answer: answer.as_ref().map(operator_answer_to_proto),
                    detail: String::new(),
                })
            } else {
                Ok(no_longer_open(question_id))
            }
        }
        OperatorQuestionAnswerError::Protocol(OperatorQuestionError::ValidationFailed { message }) => {
            Ok(ClientAnswerOwnerQuestionResponse {
                question_id: question_id.to_owned(),
                outcome: i32::from(ClientOwnerQuestionAnswerOutcome::Refused),
                recorded_answer: None,
                detail: message,
            })
        }
        OperatorQuestionAnswerError::Protocol(
            error @ (OperatorQuestionError::Ambiguous { .. } | OperatorQuestionError::LiveExecution { .. }),
        ) => Ok(ClientAnswerOwnerQuestionResponse {
            question_id: question_id.to_owned(),
            outcome: i32::from(ClientOwnerQuestionAnswerOutcome::Refused),
            recorded_answer: None,
            detail: error.to_string(),
        }),
        OperatorQuestionAnswerError::CiRerunProvider(err) => {
            tracing::error!(error = %format!("{err:#}"), "phone answer could not re-run CI");
            Err(Box::new(GrpcStatus::internal(CI_RERUN_NOT_STARTED)))
        }
        OperatorQuestionAnswerError::Work(err) => {
            tracing::error!(error = %format!("{err:#}"), "phone answer owner question failed");
            Err(Box::new(GrpcStatus::internal(ANSWER_NOT_SAVED)))
        }
    }
}

fn no_longer_open(question_id: &str) -> ClientAnswerOwnerQuestionResponse {
    ClientAnswerOwnerQuestionResponse {
        question_id: question_id.to_owned(),
        outcome: i32::from(ClientOwnerQuestionAnswerOutcome::NoLongerOpen),
        recorded_answer: None,
        detail: "This question is no longer open.".to_owned(),
    }
}

fn proto_to_operator_answer(answer: &ClientOwnerQuestionAnswer) -> Option<OperatorAnswer> {
    match answer.kind.as_ref()? {
        client_owner_question_answer::Kind::YesNo(value) => Some(OperatorAnswer::YesNo { value: *value }),
        client_owner_question_answer::Kind::Choice(value) => {
            Some(OperatorAnswer::MultipleChoice { value: value.clone() })
        }
        client_owner_question_answer::Kind::PerItem(per_item) => Some(OperatorAnswer::PerItemChoice {
            choices: per_item
                .choices
                .iter()
                .map(|(id, value)| (id.clone(), value.clone()))
                .collect::<BTreeMap<_, _>>(),
        }),
    }
}

fn operator_answer_to_proto(answer: &OperatorAnswer) -> ClientOwnerQuestionAnswer {
    ClientOwnerQuestionAnswer {
        kind: Some(match answer {
            OperatorAnswer::YesNo { value } => client_owner_question_answer::Kind::YesNo(*value),
            OperatorAnswer::MultipleChoice { value } => client_owner_question_answer::Kind::Choice(value.clone()),
            OperatorAnswer::PerItemChoice { choices } => {
                client_owner_question_answer::Kind::PerItem(ClientOwnerQuestionPerItemAnswer {
                    choices: choices.iter().map(|(id, value)| (id.clone(), value.clone())).collect(),
                })
            }
        }),
    }
}
