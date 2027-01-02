//! Typed control transport with a fallback only for the operator kill switch.
use crate::api_client::{ApiCallOutcome, ApiClient, disabled_by_flag_error, request};
use crate::runs_api::InspectionClient;
use anyhow::Context;
use boss_client::RpcCallError;
use boss_feature_flags::CLIENT_OPERATOR_API_FLAG;
use boss_protocol::{FrontendEvent, rpc, rpc::RpcRequest};
use tonic::{Code, Status};

pub(crate) trait ControlRequest: RpcRequest + Clone {
    async fn send(&self, api: &ApiClient) -> Result<ApiCallOutcome<Self::Reply>, RpcCallError>;
}

fn call_error(api: &ApiClient, path: &str, status: Status) -> RpcCallError {
    match status.code() {
        Code::FailedPrecondition | Code::NotFound | Code::InvalidArgument => {
            RpcCallError::Reply(Box::new(FrontendEvent::WorkError {
                message: status.message().to_owned(),
            }))
        }
        _ => RpcCallError::Transport(api.explain_call_status(path, status)),
    }
}

impl InspectionClient {
    pub(crate) async fn call<R: ControlRequest>(&mut self, body: R) -> Result<R::Reply, RpcCallError> {
        if let Some(api) = self.operator_api() {
            match body.send(api).await? {
                ApiCallOutcome::Ok(reply) => return Ok(reply),
                ApiCallOutcome::DisabledByFlag { flag, .. } if flag == CLIENT_OPERATOR_API_FLAG => {}
                ApiCallOutcome::DisabledByFlag { flag, message } => {
                    return Err(RpcCallError::Transport(disabled_by_flag_error(
                        "worker control",
                        &flag,
                        &message,
                    )));
                }
            }
        }
        self.legacy_client()
            .await
            .map_err(RpcCallError::Transport)?
            .call(body)
            .await
    }
}

macro_rules! control_request {
    ($legacy:ident, $stub:ident, $method:ident, $to:ident, $from:ident, $path:literal) => {
        impl ControlRequest for rpc::$legacy {
            async fn send(&self, api: &ApiClient) -> Result<ApiCallOutcome<Self::Reply>, RpcCallError> {
                let stub = api.$stub();
                let body = boss_protocol_client_convert::$to(self.clone());
                // Launch and probe delivery can take longer than the short no-retry
                // connection budget. Disabling resends must not cancel their work.
                let result = api
                    .call_outcome_with_status_and_attempt_timeout($path, boss_client::DEFAULT_MAX_WAIT, || {
                        let mut stub = stub.clone();
                        let body = body.clone();
                        async move { stub.$method(request(body)).await }
                    })
                    .await
                    .map_err(|status| call_error(api, $path, *status))?;
                match result {
                    ApiCallOutcome::Ok(response) => {
                        let event = boss_protocol_client_convert::$from(response.into_inner())
                            .map_err(|e| RpcCallError::Transport(e.into()))?;
                        Ok(ApiCallOutcome::Ok(
                            Self::Reply::try_from(event).map_err(RpcCallError::Reply)?,
                        ))
                    }
                    ApiCallOutcome::DisabledByFlag { flag, message } => {
                        Ok(ApiCallOutcome::DisabledByFlag { flag, message })
                    }
                }
            }
        }
    };
}
control_request!(
    RequestExecution,
    runs_client,
    request_execution,
    request_execution_to_proto,
    request_execution_reply_from_proto,
    "/boss.client.v1.RunsService/RequestExecution"
);
control_request!(
    CancelExecution,
    runs_client,
    cancel_execution,
    cancel_execution_to_proto,
    cancel_execution_reply_from_proto,
    "/boss.client.v1.RunsService/CancelExecution"
);
control_request!(
    ClearPredecessor,
    runs_client,
    clear_predecessor,
    clear_predecessor_to_proto,
    clear_predecessor_reply_from_proto,
    "/boss.client.v1.RunsService/ClearPredecessor"
);
control_request!(
    StopRun,
    runs_client,
    stop_run,
    stop_run_to_proto,
    stop_run_reply_from_proto,
    "/boss.client.v1.RunsService/StopRun"
);
control_request!(
    HoldRun,
    runs_client,
    hold_run,
    hold_run_to_proto,
    hold_run_reply_from_proto,
    "/boss.client.v1.RunsService/HoldRun"
);
control_request!(
    ReleaseHoldRun,
    runs_client,
    release_hold_run,
    release_hold_run_to_proto,
    release_hold_run_reply_from_proto,
    "/boss.client.v1.RunsService/ReleaseHoldRun"
);
control_request!(
    ReapRun,
    runs_client,
    reap_run,
    reap_run_to_proto,
    reap_run_reply_from_proto,
    "/boss.client.v1.RunsService/ReapRun"
);
control_request!(
    ProbeRun,
    runs_client,
    probe_run,
    probe_run_to_proto,
    probe_run_reply_from_proto,
    "/boss.client.v1.RunsService/ProbeRun"
);
control_request!(
    FocusWorkerPane,
    runs_client,
    focus_worker_pane,
    focus_worker_pane_to_proto,
    focus_worker_pane_reply_from_proto,
    "/boss.client.v1.RunsService/FocusWorkerPane"
);
control_request!(
    SendInputToWorker,
    runs_client,
    send_worker_input,
    send_worker_input_to_proto,
    send_worker_input_reply_from_proto,
    "/boss.client.v1.RunsService/SendWorkerInput"
);
control_request!(
    InterruptWorkerPane,
    runs_client,
    interrupt_worker,
    interrupt_worker_to_proto,
    interrupt_worker_reply_from_proto,
    "/boss.client.v1.RunsService/InterruptWorker"
);
control_request!(
    RetirePane,
    runs_client,
    retire_pane,
    retire_pane_to_proto,
    retire_pane_reply_from_proto,
    "/boss.client.v1.RunsService/RetirePane"
);
control_request!(
    RevealWorkItem,
    work_catalog_client,
    reveal_work_item,
    reveal_work_item_to_proto,
    reveal_work_item_reply_from_proto,
    "/boss.client.v1.WorkCatalogService/RevealWorkItem"
);
control_request!(
    OpenDocument,
    work_catalog_client,
    open_document,
    open_document_to_proto,
    open_document_reply_from_proto,
    "/boss.client.v1.WorkCatalogService/OpenDocument"
);

control_request!(
    ListExecutions,
    runs_client,
    list_work_executions,
    list_work_executions_to_proto,
    list_work_executions_reply_from_proto,
    "/boss.client.v1.RunsService/ListWorkExecutions"
);

/// Wire-form work-item id when `reference` is a work-item selector.
///
/// Bare and hash short ids become the `T{n}` wire form so both
/// `GetWorkItem` and `ListExecutions` hit the engine choke point
/// uniformly. Other selector forms pass through unchanged.
pub(crate) fn wire_id_for_work_item_ref(reference: &str) -> Option<String> {
    if !boss_protocol::is_friendly_work_item_selector(reference) && !boss_protocol::is_typed_work_item_id(reference) {
        return None;
    }
    Some(match boss_protocol::parse_work_item_selector(reference) {
        boss_protocol::WorkItemSelector::ShortId(n) => boss_protocol::short_id_wire_form(n),
        _ => reference.to_owned(),
    })
}

/// Classify a work-item resolution RPC error.
///
/// Discriminate via protocol markers (not free-form English) so a
/// reworded engine message cannot silently flip fall-through back to
/// "pick the first product". Ambiguity must surface; not-found and
/// unexpected reply shapes fall through as `Ok(None)`.
pub(crate) fn classify_work_item_resolution_error<T>(error: RpcCallError) -> anyhow::Result<Option<T>> {
    match error {
        RpcCallError::Transport(error) => Err(error).context("resolving work item"),
        RpcCallError::Reply(event) => match *event {
            FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
                if message.contains(boss_protocol::WORK_ITEM_ID_AMBIGUOUS_MARKER) {
                    anyhow::bail!("{message}");
                }
                if message.contains(boss_protocol::WORK_ITEM_ID_NOT_FOUND_MARKER) {
                    return Ok(None);
                }
                anyhow::bail!("{message}");
            }
            _ => Ok(None),
        },
    }
}

impl InspectionClient {
    pub(crate) async fn resolve_control_work_item(&mut self, reference: &str) -> anyhow::Result<Option<String>> {
        let Some(wire_id) = wire_id_for_work_item_ref(reference) else {
            return Ok(None);
        };
        match self
            .call(rpc::ListExecutions {
                work_item_id: Some(wire_id),
                include_revision_chain: false,
            })
            .await
        {
            Ok(reply) => Ok(reply.work_item_id),
            Err(error) => classify_work_item_resolution_error(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::anyhow;
    use boss_protocol::{WORK_ITEM_ID_AMBIGUOUS_MARKER, WORK_ITEM_ID_NOT_FOUND_MARKER};

    #[test]
    fn wire_id_none_for_run_ids_and_names() {
        assert_eq!(wire_id_for_work_item_ref("exec_abc"), None);
        assert_eq!(wire_id_for_work_item_ref("crew-name"), None);
    }

    #[test]
    fn wire_id_normalizes_short_ids() {
        assert_eq!(wire_id_for_work_item_ref("42").as_deref(), Some("T42"));
        assert_eq!(wire_id_for_work_item_ref("#7").as_deref(), Some("T7"));
        assert_eq!(wire_id_for_work_item_ref("t3").as_deref(), Some("T3"));
    }

    #[test]
    fn wire_id_passes_through_typed_and_product_selectors() {
        assert_eq!(wire_id_for_work_item_ref("task_abc").as_deref(), Some("task_abc"));
        assert_eq!(wire_id_for_work_item_ref("boss/42").as_deref(), Some("boss/42"));
    }

    fn reply_error(message: &str) -> RpcCallError {
        RpcCallError::Reply(Box::new(FrontendEvent::WorkError {
            message: message.to_owned(),
        }))
    }

    #[test]
    fn classify_not_found_falls_through() {
        let result: anyhow::Result<Option<()>> =
            classify_work_item_resolution_error(reply_error(WORK_ITEM_ID_NOT_FOUND_MARKER));
        assert!(matches!(result, Ok(None)));
    }

    #[test]
    fn classify_ambiguous_is_error() {
        let result: anyhow::Result<Option<()>> =
            classify_work_item_resolution_error(reply_error(WORK_ITEM_ID_AMBIGUOUS_MARKER));
        let err = result.expect_err("ambiguous must not fall through");
        assert!(err.to_string().contains(WORK_ITEM_ID_AMBIGUOUS_MARKER));
    }

    #[test]
    fn classify_unknown_work_error_is_error() {
        let result: anyhow::Result<Option<()>> = classify_work_item_resolution_error(reply_error("engine exploded"));
        let err = result.expect_err("unknown work error must surface");
        assert!(err.to_string().contains("engine exploded"));
    }

    #[test]
    fn classify_transport_keeps_context() {
        let result: anyhow::Result<Option<()>> =
            classify_work_item_resolution_error(RpcCallError::Transport(anyhow!("socket closed")));
        let err = result.expect_err("transport must fail");
        let text = format!("{err:#}");
        assert!(text.contains("resolving work item"), "{text}");
        assert!(text.contains("socket closed"), "{text}");
    }
}
