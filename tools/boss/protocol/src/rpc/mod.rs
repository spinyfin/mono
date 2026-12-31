//! Typed requests generated alongside the unchanged frontend wire enums.
//!
//! Each declaration owns its request fields, reply, admission and access rule,
//! and background read permission. Unconverted variants still live in `wire`.

use crate::*;

/// A request and the successful reply shapes accepted by the typed client.
pub trait RpcRequest: Into<FrontendRequest> {
    type Reply: TryFrom<FrontendEvent, Error = Box<FrontendEvent>> + Into<FrontendEvent>;
}

/// Background access for converted requests; legacy requests remain separately classified.
pub fn background_read(request: &FrontendRequest) -> Option<bool> {
    declared_background_read(request)
}

mod reply_list;
mod request_list;

reply_list::rpc_reply_list!();

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn typed_reply_builders_keep_wire_defaults() {
        let typed = replies::DispatchStateResult::builder().paused(false).build();
        let legacy: FrontendEvent =
            serde_json::from_value(json!({"type":"dispatch_state_result", "paused":false})).unwrap();
        assert_eq!(
            serde_json::to_value(FrontendEvent::from(typed)).unwrap(),
            serde_json::to_value(legacy).unwrap()
        );
    }

    fn request_round_trip<R>(json: serde_json::Value)
    where
        R: RpcRequest + TryFrom<FrontendRequest, Error = Box<FrontendRequest>>,
    {
        let legacy: FrontendRequest = serde_json::from_value(json).unwrap();
        let expected = serde_json::to_vec(&legacy).unwrap();
        let typed = R::try_from(legacy).unwrap();
        assert_eq!(serde_json::to_vec(&typed.into()).unwrap(), expected);
    }

    #[test]
    fn typed_requests_keep_unit_named_flattened_and_tuple_wire_shapes() {
        request_round_trip::<ListProducts>(json!({"type":"list_products"}));
        request_round_trip::<ListIdeas>(json!({"type":"list_ideas", "product_id":"product"}));
        request_round_trip::<ListDependencies>(json!({"type":"list_dependencies", "work_item":"task"}));
        request_round_trip::<GetReviewYieldReport>(json!({
            "type":"get_review_yield_report", "since_epoch_s":1, "until_epoch_s":2,
        }));
    }

    #[test]
    fn typed_draft_reads_keep_worker_and_progression_denials() {
        for request in [
            GetIdea { id: "idea".into() }.into(),
            ListIdeas {
                product_id: "product".into(),
                status: None,
            }
            .into(),
        ] {
            let contract = request_contract(&request);
            assert_eq!(contract.worker, WorkerAccess::Coordinator);
            assert_eq!(contract.progression, ProgressionAccess::Deny);
            assert_eq!(background_read(&request), Some(true));
        }
        let request = CaptureStatus {
            run_id: "run".into(),
            request_id: "capture".into(),
        }
        .into();
        assert_eq!(request_contract(&request).worker, WorkerAccess::Allow);
        assert_eq!(request_contract(&request).progression, ProgressionAccess::Deny);
        assert_eq!(background_read(&request), Some(false));
        assert_eq!(background_read(&FrontendRequest::GetEngineVersion), None);
    }

    #[test]
    fn alternate_transcript_replies_and_wrong_reply_errors_keep_the_wire_payload() {
        let event: FrontendEvent = serde_json::from_value(json!({
            "type":"execution_transcript_unavailable", "execution_id":"execution", "reason":"not available",
        }))
        .unwrap();
        let expected = serde_json::to_vec(&event).unwrap();
        let reply = replies::ExecutionTranscriptReply::try_from(event).unwrap();
        assert_eq!(serde_json::to_vec(&FrontendEvent::from(reply)).unwrap(), expected);
        let event = FrontendEvent::WorkError {
            message: "unknown idea".into(),
        };
        let returned = replies::IdeasList::try_from(event.clone()).unwrap_err();
        assert_eq!(
            serde_json::to_vec(&returned).unwrap(),
            serde_json::to_vec(&event).unwrap()
        );
    }
}
