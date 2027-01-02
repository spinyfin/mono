//! Typed control requests shared by the engine and command-line adapter.
use crate::ConvertError;
use boss_protocol::{DispatchAdmissionEntryPoint, ProbeDeliveryExpectation, ProbeInterruptOutcome, rpc};
use boss_protocol_client_operator::v1 as proto;

proto_enum!(
    dispatch_admission_entry_point_to_proto,
    dispatch_admission_entry_point_from_proto,
    DispatchAdmissionEntryPoint,
    DispatchAdmissionEntryPoint,
    [Cli, AppDrag, OperatorAnswer]
);
proto_enum!(
    probe_interrupt_outcome_to_proto,
    probe_interrupt_outcome_from_proto,
    ProbeInterruptOutcome,
    ProbeInterruptOutcome,
    [
        Interrupted,
        NotNeeded,
        EndedNaturally,
        DriverCannotInterrupt,
        Failed,
        WorkerGone,
        NotAttempted,
        DeadlineExceeded
    ]
);
proto_enum!(
    probe_delivery_expectation_to_proto,
    probe_delivery_expectation_from_proto,
    ProbeDeliveryExpectation,
    ProbeDeliveryExpectation,
    [Immediate, NextToolBoundary, NextTurnBoundary]
);

pub fn control_u8(value: u32, field: &'static str) -> Result<u8, ConvertError> {
    u8::try_from(value).map_err(|_| ConvertError::OutOfRange {
        field,
        value: value.into(),
    })
}

pub fn request_execution_to_proto(value: rpc::RequestExecution) -> proto::RequestExecutionRequest {
    let value = value.input;
    proto::RequestExecutionRequest {
        work_item_id: value.work_item_id,
        allow_dirty: value.allow_dirty,
        force: value.force,
        allow_overflow: value.allow_overflow,
        bypass_dispatch_pause: value.bypass_dispatch_pause,
        entry_point: value
            .entry_point
            .map(|v| dispatch_admission_entry_point_to_proto(v) as i32),
        observed_pause_since_epoch_s: value.observed_pause_since_epoch_s,
        explicit_start: value.explicit_start,
        preferred_workspace_id: value.preferred_workspace_id,
        priority: value.priority,
        requested_host_id: value.requested_host_id,
    }
}
pub fn request_execution_from_proto(
    value: proto::RequestExecutionRequest,
) -> Result<rpc::RequestExecution, ConvertError> {
    Ok(rpc::RequestExecution {
        input: boss_protocol::RequestExecutionInput::builder()
            .work_item_id(value.work_item_id)
            .allow_dirty(value.allow_dirty)
            .force(value.force)
            .allow_overflow(value.allow_overflow)
            .bypass_dispatch_pause(value.bypass_dispatch_pause)
            .maybe_entry_point(
                value
                    .entry_point
                    .map(dispatch_admission_entry_point_from_proto)
                    .transpose()?,
            )
            .maybe_observed_pause_since_epoch_s(value.observed_pause_since_epoch_s)
            .explicit_start(value.explicit_start)
            .maybe_preferred_workspace_id(value.preferred_workspace_id)
            .maybe_priority(value.priority)
            .maybe_requested_host_id(value.requested_host_id)
            .build(),
    })
}

pub fn cancel_execution_to_proto(value: rpc::CancelExecution) -> proto::CancelExecutionRequest {
    proto::CancelExecutionRequest {
        execution_id: value.execution_id,
        reason: value.reason,
        queued_only: value.queued_only,
    }
}
pub fn cancel_execution_from_proto(value: proto::CancelExecutionRequest) -> Result<rpc::CancelExecution, ConvertError> {
    Ok(rpc::CancelExecution {
        execution_id: value.execution_id,
        reason: value.reason,
        queued_only: value.queued_only,
    })
}

pub fn clear_predecessor_to_proto(value: rpc::ClearPredecessor) -> proto::ClearPredecessorRequest {
    proto::ClearPredecessorRequest {
        work_item_id: value.work_item_id,
        discard_predecessor_work: value.discard_predecessor_work,
    }
}
pub fn clear_predecessor_from_proto(
    value: proto::ClearPredecessorRequest,
) -> Result<rpc::ClearPredecessor, ConvertError> {
    Ok(rpc::ClearPredecessor {
        work_item_id: value.work_item_id,
        discard_predecessor_work: value.discard_predecessor_work,
    })
}

pub fn stop_run_to_proto(value: rpc::StopRun) -> proto::StopRunRequest {
    proto::StopRunRequest { run_id: value.run_id }
}
pub fn stop_run_from_proto(value: proto::StopRunRequest) -> Result<rpc::StopRun, ConvertError> {
    Ok(rpc::StopRun { run_id: value.run_id })
}

pub fn hold_run_to_proto(value: rpc::HoldRun) -> proto::HoldRunRequest {
    proto::HoldRunRequest {
        run_id: value.run_id,
        reason: value.reason,
    }
}
pub fn hold_run_from_proto(value: proto::HoldRunRequest) -> Result<rpc::HoldRun, ConvertError> {
    Ok(rpc::HoldRun {
        run_id: value.run_id,
        reason: value.reason,
    })
}

pub fn release_hold_run_to_proto(value: rpc::ReleaseHoldRun) -> proto::ReleaseHoldRunRequest {
    proto::ReleaseHoldRunRequest { run_id: value.run_id }
}
pub fn release_hold_run_from_proto(value: proto::ReleaseHoldRunRequest) -> Result<rpc::ReleaseHoldRun, ConvertError> {
    Ok(rpc::ReleaseHoldRun { run_id: value.run_id })
}

pub fn reap_run_to_proto(value: rpc::ReapRun) -> proto::ReapRunRequest {
    proto::ReapRunRequest { run_id: value.run_id }
}
pub fn reap_run_from_proto(value: proto::ReapRunRequest) -> Result<rpc::ReapRun, ConvertError> {
    Ok(rpc::ReapRun { run_id: value.run_id })
}

pub fn probe_run_to_proto(value: rpc::ProbeRun) -> proto::ProbeRunRequest {
    proto::ProbeRunRequest {
        run_id: value.run_id,
        text: value.text,
        urgent: value.urgent,
        interrupt: Some(value.interrupt),
    }
}
pub fn probe_run_from_proto(value: proto::ProbeRunRequest) -> Result<rpc::ProbeRun, ConvertError> {
    Ok(rpc::ProbeRun {
        run_id: value.run_id,
        text: value.text,
        urgent: value.urgent,
        interrupt: value.interrupt.unwrap_or(true),
    })
}

pub fn focus_worker_pane_to_proto(value: rpc::FocusWorkerPane) -> proto::FocusWorkerPaneRequest {
    proto::FocusWorkerPaneRequest { run_id: value.run_id }
}
pub fn focus_worker_pane_from_proto(
    value: proto::FocusWorkerPaneRequest,
) -> Result<rpc::FocusWorkerPane, ConvertError> {
    Ok(rpc::FocusWorkerPane { run_id: value.run_id })
}

pub fn send_worker_input_to_proto(value: rpc::SendInputToWorker) -> proto::SendWorkerInputRequest {
    proto::SendWorkerInputRequest {
        run_id: value.run_id,
        text: value.text,
    }
}
pub fn send_worker_input_from_proto(
    value: proto::SendWorkerInputRequest,
) -> Result<rpc::SendInputToWorker, ConvertError> {
    Ok(rpc::SendInputToWorker {
        run_id: value.run_id,
        text: value.text,
    })
}

pub fn interrupt_worker_to_proto(value: rpc::InterruptWorkerPane) -> proto::InterruptWorkerRequest {
    proto::InterruptWorkerRequest { run_id: value.run_id }
}
pub fn interrupt_worker_from_proto(
    value: proto::InterruptWorkerRequest,
) -> Result<rpc::InterruptWorkerPane, ConvertError> {
    Ok(rpc::InterruptWorkerPane { run_id: value.run_id })
}

pub fn retire_pane_to_proto(value: rpc::RetirePane) -> proto::RetirePaneRequest {
    proto::RetirePaneRequest {
        slot_id: value.slot_id.into(),
    }
}
pub fn retire_pane_from_proto(value: proto::RetirePaneRequest) -> Result<rpc::RetirePane, ConvertError> {
    Ok(rpc::RetirePane {
        slot_id: control_u8(value.slot_id, "slot_id")?,
    })
}

pub fn reveal_work_item_to_proto(value: rpc::RevealWorkItem) -> proto::RevealWorkItemRequest {
    proto::RevealWorkItemRequest { id: value.id }
}
pub fn reveal_work_item_from_proto(value: proto::RevealWorkItemRequest) -> Result<rpc::RevealWorkItem, ConvertError> {
    Ok(rpc::RevealWorkItem { id: value.id })
}

pub fn open_document_to_proto(value: rpc::OpenDocument) -> proto::OpenDocumentRequest {
    proto::OpenDocumentRequest { path: value.path }
}
pub fn open_document_from_proto(value: proto::OpenDocumentRequest) -> Result<rpc::OpenDocument, ConvertError> {
    Ok(rpc::OpenDocument { path: value.path })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn execution_request_preserves_dispatch_options() {
        let request = rpc::RequestExecution {
            input: boss_protocol::RequestExecutionInput::builder()
                .work_item_id("task_control")
                .allow_dirty(true)
                .force(true)
                .allow_overflow(true)
                .bypass_dispatch_pause(true)
                .entry_point(DispatchAdmissionEntryPoint::Cli)
                .observed_pause_since_epoch_s(42)
                .explicit_start(true)
                .preferred_workspace_id("workspace")
                .priority(-7)
                .requested_host_id("host")
                .build(),
        };
        let before: boss_protocol::FrontendRequest = request.clone().into();
        let after: boss_protocol::FrontendRequest = request_execution_from_proto(request_execution_to_proto(request))
            .unwrap()
            .into();
        assert_eq!(
            serde_json::to_value(before).unwrap(),
            serde_json::to_value(after).unwrap()
        );
    }

    #[test]
    fn enums_round_trip_and_invalid_wire_values_are_refused() {
        assert!(
            probe_run_from_proto(proto::ProbeRunRequest::default())
                .unwrap()
                .interrupt
        );
        crate::assert_enum_round_trips(
            dispatch_admission_entry_point_from_proto,
            dispatch_admission_entry_point_to_proto,
        );
        crate::assert_enum_round_trips(probe_interrupt_outcome_from_proto, probe_interrupt_outcome_to_proto);
        crate::assert_enum_round_trips(
            probe_delivery_expectation_from_proto,
            probe_delivery_expectation_to_proto,
        );
        assert!(retire_pane_from_proto(proto::RetirePaneRequest { slot_id: 256 }).is_err());
        assert!(
            request_execution_from_proto(proto::RequestExecutionRequest {
                entry_point: Some(999),
                ..Default::default()
            })
            .is_err()
        );
    }
}
