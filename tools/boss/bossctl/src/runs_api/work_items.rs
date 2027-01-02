//! Work-item selector resolution and attention reads for the inspection
//! commands.

use anyhow::{Context, Result};
use boss_client::RpcCallError;
use boss_protocol::{FrontendEvent, WorkAttentionItem, WorkItem, rpc};
use boss_protocol_client_convert::{work_item_attention_item_from_proto, work_item_from_proto};
use boss_protocol_client_operator::v1::{GetWorkItemDetailRequest, ListWorkItemAttentionItemsRequest};

use super::{CallDecision, InspectionClient, InspectionError};
use crate::agents::{resolve_work_item_ref, work_item_lookup_refused, work_item_wire_id};
use crate::api_client::request;

const GET_WORK_ITEM_DETAIL_PATH: &str = "/boss.client.v1.RunsService/GetWorkItemDetail";
const LIST_WORK_ITEM_ATTENTION_ITEMS_PATH: &str = "/boss.client.v1.RunsService/ListWorkItemAttentionItems";

/// [`resolve_work_item_ref`] for the inspection commands: the same selector
/// rules and outcomes, read through the API unless the switch is off.
pub(crate) async fn resolve_work_item_for_inspection(
    client: &mut InspectionClient,
    reference: &str,
) -> Result<Option<WorkItem>> {
    let Some(wire_id) = work_item_wire_id(reference) else {
        return Ok(None);
    };
    let decision = if let Some(stub) = client.runs_stub() {
        client
            .call_api(GET_WORK_ITEM_DETAIL_PATH, || {
                let mut stub = stub.clone();
                let body = GetWorkItemDetailRequest {
                    work_item: wire_id.clone(),
                };
                async move { stub.get_work_item_detail(request(body)).await }
            })
            .await
    } else {
        Ok(CallDecision::FallbackLegacy)
    };
    match decision {
        Ok(CallDecision::Ready(response)) => response
            .into_inner()
            .work_item
            .context("GetWorkItemDetail response has no work item")
            .and_then(|record| work_item_from_proto(record).context("decoding GetWorkItemDetail response"))
            .map(Some),
        Ok(CallDecision::FallbackLegacy) => resolve_work_item_ref(client.legacy_client().await?, reference).await,
        Err(InspectionError::Reply(message)) => work_item_lookup_refused(message),
        Err(InspectionError::Transport(error)) => Err(error).context("resolving work item"),
    }
}

impl InspectionClient {
    /// Attention items for a work item. A refusal from the engine is
    /// [`InspectionError::Reply`] on both paths.
    pub(crate) async fn list_work_item_attention_items(
        &mut self,
        work_item_id: &str,
    ) -> Result<Vec<WorkAttentionItem>, InspectionError> {
        let decision = if let Some(stub) = self.runs_stub() {
            self.call_api(LIST_WORK_ITEM_ATTENTION_ITEMS_PATH, || {
                let mut stub = stub.clone();
                let body = ListWorkItemAttentionItemsRequest {
                    work_item_id: work_item_id.to_owned(),
                };
                async move { stub.list_work_item_attention_items(request(body)).await }
            })
            .await?
        } else {
            CallDecision::FallbackLegacy
        };
        match decision {
            CallDecision::Ready(response) => Ok(response
                .into_inner()
                .items
                .into_iter()
                .map(work_item_attention_item_from_proto)
                .collect()),
            CallDecision::FallbackLegacy => {
                let legacy = self.legacy_client().await.map_err(InspectionError::Transport)?;
                match legacy
                    .call(rpc::ListAttentionItemsForWorkItem {
                        work_item_id: work_item_id.to_owned(),
                    })
                    .await
                {
                    Ok(reply) => Ok(reply.items),
                    Err(RpcCallError::Transport(error)) => Err(InspectionError::Transport(error)),
                    Err(RpcCallError::Reply(event)) => Err(InspectionError::Reply(match *event {
                        FrontendEvent::Error { message, .. } | FrontendEvent::WorkError { message } => message,
                        other => format!("{other:?}"),
                    })),
                }
            }
        }
    }
}
