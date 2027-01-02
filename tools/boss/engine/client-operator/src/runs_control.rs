//! Request-backed worker control replies. Admission and execution remain in
//! the same dispatcher as the frontend socket.
use boss_protocol::FrontendEvent;
use boss_protocol_client_operator::v1 as proto;
use tonic::Status;

pub(crate) fn reply_error(event: Box<FrontendEvent>) -> Box<Status> {
    Box::new(match *event {
        FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
            Status::failed_precondition(message)
        }
        other => Status::internal(format!("unexpected control response: {other:?}")),
    })
}
pub(crate) fn request_execution_response(event: FrontendEvent) -> Result<proto::WorkExecutionResponse, Box<Status>> {
    boss_protocol_client_convert::request_execution_reply_to_proto(event).map_err(reply_error)
}
pub(crate) fn cancel_execution_response(event: FrontendEvent) -> Result<proto::WorkExecutionResponse, Box<Status>> {
    boss_protocol_client_convert::cancel_execution_reply_to_proto(event).map_err(reply_error)
}
pub(crate) fn clear_predecessor_response(event: FrontendEvent) -> Result<proto::ClearPredecessorResponse, Box<Status>> {
    boss_protocol_client_convert::clear_predecessor_reply_to_proto(event).map_err(reply_error)
}
pub(crate) fn stop_run_response(event: FrontendEvent) -> Result<proto::RunControlResponse, Box<Status>> {
    boss_protocol_client_convert::stop_run_reply_to_proto(event).map_err(reply_error)
}
pub(crate) fn hold_run_response(event: FrontendEvent) -> Result<proto::HoldRunResponse, Box<Status>> {
    boss_protocol_client_convert::hold_run_reply_to_proto(event).map_err(reply_error)
}
pub(crate) fn release_hold_run_response(event: FrontendEvent) -> Result<proto::RunControlResponse, Box<Status>> {
    boss_protocol_client_convert::release_hold_run_reply_to_proto(event).map_err(reply_error)
}
pub(crate) fn reap_run_response(event: FrontendEvent) -> Result<proto::ReapRunResponse, Box<Status>> {
    boss_protocol_client_convert::reap_run_reply_to_proto(event).map_err(reply_error)
}
pub(crate) fn probe_run_response(event: FrontendEvent) -> Result<proto::ProbeRunResponse, Box<Status>> {
    boss_protocol_client_convert::probe_run_reply_to_proto(event).map_err(reply_error)
}
pub(crate) fn focus_worker_pane_response(
    event: FrontendEvent,
) -> Result<proto::WorkerPaneControlResponse, Box<Status>> {
    boss_protocol_client_convert::focus_worker_pane_reply_to_proto(event).map_err(reply_error)
}
pub(crate) fn send_worker_input_response(event: FrontendEvent) -> Result<proto::SendWorkerInputResponse, Box<Status>> {
    boss_protocol_client_convert::send_worker_input_reply_to_proto(event).map_err(reply_error)
}
pub(crate) fn interrupt_worker_response(event: FrontendEvent) -> Result<proto::WorkerPaneControlResponse, Box<Status>> {
    boss_protocol_client_convert::interrupt_worker_reply_to_proto(event).map_err(reply_error)
}
pub(crate) fn retire_pane_response(event: FrontendEvent) -> Result<proto::RetirePaneResponse, Box<Status>> {
    boss_protocol_client_convert::retire_pane_reply_to_proto(event).map_err(reply_error)
}
pub(crate) fn reveal_work_item_response(event: FrontendEvent) -> Result<proto::RevealWorkItemResponse, Box<Status>> {
    boss_protocol_client_convert::reveal_work_item_reply_to_proto(event).map_err(reply_error)
}
pub(crate) fn open_document_response(event: FrontendEvent) -> Result<proto::OpenDocumentResponse, Box<Status>> {
    boss_protocol_client_convert::open_document_reply_to_proto(event).map_err(reply_error)
}
