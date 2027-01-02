//! Control reply conversions preserve command rendering and settled probe outcomes.
use crate::{
    ConvertError, control_u8, probe_delivery_expectation_from_proto, probe_delivery_expectation_to_proto,
    probe_delivery_state_from_proto, probe_delivery_state_to_proto, probe_interrupt_outcome_from_proto,
    probe_interrupt_outcome_to_proto, work_execution_from_proto, work_execution_to_proto,
};
use boss_protocol::FrontendEvent;
use boss_protocol_client_operator::v1 as proto;

pub fn request_execution_reply_to_proto(
    event: FrontendEvent,
) -> Result<proto::WorkExecutionResponse, Box<FrontendEvent>> {
    match event {
        FrontendEvent::ExecutionRequested { execution }
        | FrontendEvent::ExecutionCreated { execution }
        | FrontendEvent::ExecutionResult { execution } => Ok(proto::WorkExecutionResponse {
            execution: Some(work_execution_to_proto(&execution)),
        }),
        other => Err(Box::new(other)),
    }
}
pub fn request_execution_reply_from_proto(value: proto::WorkExecutionResponse) -> Result<FrontendEvent, ConvertError> {
    Ok(FrontendEvent::ExecutionRequested {
        execution: work_execution_from_proto(value.execution.ok_or(ConvertError::MissingField("execution"))?)?,
    })
}

pub fn cancel_execution_reply_to_proto(
    event: FrontendEvent,
) -> Result<proto::WorkExecutionResponse, Box<FrontendEvent>> {
    match event {
        FrontendEvent::ExecutionCancelled { execution } => Ok(proto::WorkExecutionResponse {
            execution: Some(work_execution_to_proto(&execution)),
        }),
        other => Err(Box::new(other)),
    }
}
pub fn cancel_execution_reply_from_proto(value: proto::WorkExecutionResponse) -> Result<FrontendEvent, ConvertError> {
    Ok(FrontendEvent::ExecutionCancelled {
        execution: work_execution_from_proto(value.execution.ok_or(ConvertError::MissingField("execution"))?)?,
    })
}

pub fn clear_predecessor_reply_to_proto(
    event: FrontendEvent,
) -> Result<proto::ClearPredecessorResponse, Box<FrontendEvent>> {
    match event {
        FrontendEvent::PredecessorCleared { message } => Ok(proto::ClearPredecessorResponse { message }),
        other => Err(Box::new(other)),
    }
}
pub fn clear_predecessor_reply_from_proto(
    value: proto::ClearPredecessorResponse,
) -> Result<FrontendEvent, ConvertError> {
    Ok(FrontendEvent::PredecessorCleared { message: value.message })
}

pub fn stop_run_reply_to_proto(event: FrontendEvent) -> Result<proto::RunControlResponse, Box<FrontendEvent>> {
    match event {
        FrontendEvent::RunStopped { run_id } => Ok(proto::RunControlResponse { run_id }),
        other => Err(Box::new(other)),
    }
}
pub fn stop_run_reply_from_proto(value: proto::RunControlResponse) -> Result<FrontendEvent, ConvertError> {
    Ok(FrontendEvent::RunStopped { run_id: value.run_id })
}

pub fn hold_run_reply_to_proto(event: FrontendEvent) -> Result<proto::HoldRunResponse, Box<FrontendEvent>> {
    match event {
        FrontendEvent::RunHeld { run_id, reason } => Ok(proto::HoldRunResponse { run_id, reason }),
        other => Err(Box::new(other)),
    }
}
pub fn hold_run_reply_from_proto(value: proto::HoldRunResponse) -> Result<FrontendEvent, ConvertError> {
    Ok(FrontendEvent::RunHeld {
        run_id: value.run_id,
        reason: value.reason,
    })
}

pub fn release_hold_run_reply_to_proto(event: FrontendEvent) -> Result<proto::RunControlResponse, Box<FrontendEvent>> {
    match event {
        FrontendEvent::RunHoldReleased { run_id } => Ok(proto::RunControlResponse { run_id }),
        other => Err(Box::new(other)),
    }
}
pub fn release_hold_run_reply_from_proto(value: proto::RunControlResponse) -> Result<FrontendEvent, ConvertError> {
    Ok(FrontendEvent::RunHoldReleased { run_id: value.run_id })
}

pub fn reap_run_reply_to_proto(event: FrontendEvent) -> Result<proto::ReapRunResponse, Box<FrontendEvent>> {
    match event {
        FrontendEvent::RunReaped { run_id, execution } => Ok(proto::ReapRunResponse {
            run_id,
            execution: Some(work_execution_to_proto(&execution)),
        }),
        other => Err(Box::new(other)),
    }
}
pub fn reap_run_reply_from_proto(value: proto::ReapRunResponse) -> Result<FrontendEvent, ConvertError> {
    Ok(FrontendEvent::RunReaped {
        run_id: value.run_id,
        execution: work_execution_from_proto(value.execution.ok_or(ConvertError::MissingField("execution"))?)?,
    })
}

pub fn focus_worker_pane_reply_to_proto(
    event: FrontendEvent,
) -> Result<proto::WorkerPaneControlResponse, Box<FrontendEvent>> {
    match event {
        FrontendEvent::WorkerPaneFocused { run_id, slot_id } => Ok(proto::WorkerPaneControlResponse {
            run_id,
            slot_id: slot_id.into(),
        }),
        other => Err(Box::new(other)),
    }
}
pub fn focus_worker_pane_reply_from_proto(
    value: proto::WorkerPaneControlResponse,
) -> Result<FrontendEvent, ConvertError> {
    Ok(FrontendEvent::WorkerPaneFocused {
        run_id: value.run_id,
        slot_id: control_u8(value.slot_id, "slot_id")?,
    })
}

pub fn send_worker_input_reply_to_proto(
    event: FrontendEvent,
) -> Result<proto::SendWorkerInputResponse, Box<FrontendEvent>> {
    match event {
        FrontendEvent::WorkerInputSent {
            run_id,
            slot_id,
            probe_id,
        } => Ok(proto::SendWorkerInputResponse {
            run_id,
            slot_id: slot_id.into(),
            probe_id,
        }),
        other => Err(Box::new(other)),
    }
}
pub fn send_worker_input_reply_from_proto(
    value: proto::SendWorkerInputResponse,
) -> Result<FrontendEvent, ConvertError> {
    Ok(FrontendEvent::WorkerInputSent {
        run_id: value.run_id,
        slot_id: control_u8(value.slot_id, "slot_id")?,
        probe_id: value.probe_id,
    })
}

pub fn interrupt_worker_reply_to_proto(
    event: FrontendEvent,
) -> Result<proto::WorkerPaneControlResponse, Box<FrontendEvent>> {
    match event {
        FrontendEvent::WorkerPaneInterrupted { run_id, slot_id } => Ok(proto::WorkerPaneControlResponse {
            run_id,
            slot_id: slot_id.into(),
        }),
        other => Err(Box::new(other)),
    }
}
pub fn interrupt_worker_reply_from_proto(
    value: proto::WorkerPaneControlResponse,
) -> Result<FrontendEvent, ConvertError> {
    Ok(FrontendEvent::WorkerPaneInterrupted {
        run_id: value.run_id,
        slot_id: control_u8(value.slot_id, "slot_id")?,
    })
}

pub fn retire_pane_reply_to_proto(event: FrontendEvent) -> Result<proto::RetirePaneResponse, Box<FrontendEvent>> {
    match event {
        FrontendEvent::PaneRetired { slot_id } => Ok(proto::RetirePaneResponse {
            slot_id: slot_id.into(),
        }),
        other => Err(Box::new(other)),
    }
}
pub fn retire_pane_reply_from_proto(value: proto::RetirePaneResponse) -> Result<FrontendEvent, ConvertError> {
    Ok(FrontendEvent::PaneRetired {
        slot_id: control_u8(value.slot_id, "slot_id")?,
    })
}

pub fn open_document_reply_to_proto(event: FrontendEvent) -> Result<proto::OpenDocumentResponse, Box<FrontendEvent>> {
    match event {
        FrontendEvent::DocumentOpened { path } => Ok(proto::OpenDocumentResponse { path }),
        other => Err(Box::new(other)),
    }
}
pub fn open_document_reply_from_proto(value: proto::OpenDocumentResponse) -> Result<FrontendEvent, ConvertError> {
    Ok(FrontendEvent::DocumentOpened { path: value.path })
}

pub fn probe_run_reply_to_proto(event: FrontendEvent) -> Result<proto::ProbeRunResponse, Box<FrontendEvent>> {
    use proto::probe_run_response::Result;
    let result = match event {
        FrontendEvent::ProbeQueued {
            run_id,
            probe_id,
            urgent,
            expected_delivery,
        } => Result::Queued(proto::ProbeQueuedResult {
            run_id,
            probe_id,
            urgent,
            expected_delivery: expected_delivery.map(|v| probe_delivery_expectation_to_proto(v) as i32),
        }),
        FrontendEvent::ProbeDelivered {
            run_id,
            probe_id,
            urgent,
            state,
            interrupt,
            interrupt_attempts,
            detail,
        } => Result::Delivered(proto::ProbeDeliveredResult {
            run_id,
            probe_id,
            urgent,
            state: probe_delivery_state_to_proto(state) as i32,
            interrupt: probe_interrupt_outcome_to_proto(interrupt) as i32,
            interrupt_attempts: interrupt_attempts.into(),
            detail,
        }),
        FrontendEvent::ProbeRefused { run_id, reason } => Result::Refused(proto::ProbeRefusedResult { run_id, reason }),
        other => return Err(Box::new(other)),
    };
    Ok(proto::ProbeRunResponse { result: Some(result) })
}
pub fn probe_run_reply_from_proto(value: proto::ProbeRunResponse) -> Result<FrontendEvent, ConvertError> {
    use proto::probe_run_response::Result;
    Ok(match value.result.ok_or(ConvertError::MissingField("result"))? {
        Result::Queued(v) => FrontendEvent::ProbeQueued {
            run_id: v.run_id,
            probe_id: v.probe_id,
            urgent: v.urgent,
            expected_delivery: v
                .expected_delivery
                .map(probe_delivery_expectation_from_proto)
                .transpose()?,
        },
        Result::Delivered(v) => FrontendEvent::ProbeDelivered {
            run_id: v.run_id,
            probe_id: v.probe_id,
            urgent: v.urgent,
            state: probe_delivery_state_from_proto(v.state)?,
            interrupt: probe_interrupt_outcome_from_proto(v.interrupt)?,
            interrupt_attempts: control_u8(v.interrupt_attempts, "interrupt_attempts")?,
            detail: v.detail,
        },
        Result::Refused(v) => FrontendEvent::ProbeRefused {
            run_id: v.run_id,
            reason: v.reason,
        },
    })
}
pub fn reveal_work_item_reply_to_proto(
    event: FrontendEvent,
) -> Result<proto::RevealWorkItemResponse, Box<FrontendEvent>> {
    use proto::reveal_work_item_response::Result;
    let result = match event {
        FrontendEvent::WorkItemRevealed { id } => Result::Id(id),
        FrontendEvent::WorkItemRevealAmbiguous {
            selector,
            message,
            candidates,
        } => Result::Ambiguous(proto::WorkItemRevealAmbiguity {
            selector,
            message,
            candidates: candidates
                .into_iter()
                .map(|v| proto::WorkItemRevealChoice {
                    id: v.id,
                    name: v.name,
                    product_name: v.product_name,
                    product_slug: v.product_slug,
                    status: v.status,
                })
                .collect(),
        }),
        other => return Err(Box::new(other)),
    };
    Ok(proto::RevealWorkItemResponse { result: Some(result) })
}
pub fn reveal_work_item_reply_from_proto(value: proto::RevealWorkItemResponse) -> Result<FrontendEvent, ConvertError> {
    use proto::reveal_work_item_response::Result;
    Ok(match value.result.ok_or(ConvertError::MissingField("result"))? {
        Result::Id(id) => FrontendEvent::WorkItemRevealed { id },
        Result::Ambiguous(v) => FrontendEvent::WorkItemRevealAmbiguous {
            selector: v.selector,
            message: v.message,
            candidates: v
                .candidates
                .into_iter()
                .map(|v| boss_protocol::WorkItemRevealChoice {
                    id: v.id,
                    name: v.name,
                    product_name: v.product_name,
                    product_slug: v.product_slug,
                    status: v.status,
                })
                .collect(),
        },
    })
}

pub fn list_work_executions_to_proto(value: boss_protocol::rpc::ListExecutions) -> proto::ListWorkExecutionsRequest {
    proto::ListWorkExecutionsRequest {
        work_item_id: value.work_item_id,
        include_revision_chain: value.include_revision_chain,
    }
}
pub fn list_work_executions_from_proto(
    value: proto::ListWorkExecutionsRequest,
) -> Result<boss_protocol::rpc::ListExecutions, ConvertError> {
    Ok(boss_protocol::rpc::ListExecutions {
        work_item_id: value.work_item_id,
        include_revision_chain: value.include_revision_chain,
    })
}
pub fn list_work_executions_reply_to_proto(
    event: FrontendEvent,
) -> Result<proto::ListWorkExecutionsResponse, Box<FrontendEvent>> {
    match event {
        FrontendEvent::ExecutionsList {
            work_item_id,
            executions,
        } => Ok(proto::ListWorkExecutionsResponse {
            work_item_id,
            executions: executions.iter().map(work_execution_to_proto).collect(),
        }),
        other => Err(Box::new(other)),
    }
}
pub fn list_work_executions_reply_from_proto(
    value: proto::ListWorkExecutionsResponse,
) -> Result<FrontendEvent, ConvertError> {
    Ok(FrontendEvent::ExecutionsList {
        work_item_id: value.work_item_id,
        executions: value
            .executions
            .into_iter()
            .map(work_execution_from_proto)
            .collect::<Result<_, _>>()?,
    })
}
