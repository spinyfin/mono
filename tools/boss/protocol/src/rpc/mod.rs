//! Typed requests generated alongside the unchanged frontend wire enums.
//!
//! Each declaration owns its request fields, reply, admission and access rule,
//! and background read permission. All requests are declared here; remaining
//! push, error and shared events live in `wire/events.rs`.

use crate::*;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// A request and the successful reply shapes accepted by the typed client.
pub trait RpcRequest: Into<FrontendRequest> {
    type Reply: TryFrom<FrontendEvent, Error = Box<FrontendEvent>> + Into<FrontendEvent>;
}

/// Background read permission declared alongside each request.
pub fn background_read(request: &FrontendRequest) -> bool {
    declared_background_read(request)
}

mod reply_list;
mod request_list;
mod request_list_tail;

reply_list::rpc_reply_list!();
rpc_requests! {}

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
        request_round_trip::<GetEngineHealth>(json!({"type":"get_engine_health"}));
        request_round_trip::<SetCodexSolPercentage>(json!({"type":"set_codex_sol_percentage", "percentage":37}));
        request_round_trip::<GrantCiFixAttempt>(json!({"type":"grant_ci_fix_attempt", "work_item_id":"task"}));
        request_round_trip::<CreateTask>(json!({
            "type":"create_task", "product_id":"product", "project_id":"project", "name":"task"
        }));
        request_round_trip::<UpdateWorkItem>(
            json!({"type":"update_work_item", "id":"task", "patch":{"pr_url":"https://example/pr/1"}}),
        );
        request_round_trip::<DismissOperatorQuestion>(json!({"type":"dismiss_operator_question", "id":"task"}));
    }

    #[test]
    fn engine_requests_preserve_exact_wire_bytes() {
        let cases = [
            (
                FrontendRequest::from(GetEngineVersion),
                r#"{"type":"get_engine_version"}"#,
            ),
            (
                SetCodexSolPercentage { percentage: 37 }.into(),
                r#"{"type":"set_codex_sol_percentage","percentage":37}"#,
            ),
            (
                GrantCiFixAttempt(crate::GrantCiFixAttempt {
                    work_item_id: "task".into(),
                })
                .into(),
                r#"{"type":"grant_ci_fix_attempt","work_item_id":"task"}"#,
            ),
            (
                DismissOperatorQuestion {
                    id: "task".into(),
                    question_id: None,
                    note: None,
                }
                .into(),
                r#"{"type":"dismiss_operator_question","id":"task","question_id":null,"note":null}"#,
            ),
        ];
        for (request, expected) in cases {
            assert_eq!(serde_json::to_vec(&request).unwrap(), expected.as_bytes());
        }
    }

    #[test]
    fn live_runtime_reads_do_not_gain_worker_or_progression_access() {
        for request in [
            GetEngineHealth.into(),
            GetEnginePoolConfig.into(),
            MetricsListLive.into(),
            MetricsShowLive { name: "counter".into() }.into(),
            WorkerPoolSummary.into(),
            WorkspacePoolSummary.into(),
        ] {
            let contract = request_contract(&request);
            assert_eq!(contract.worker, WorkerAccess::Runtime);
            assert_eq!(contract.progression, ProgressionAccess::Deny);
            assert_eq!(contract.admission, AdmissionLane::Live);
            assert!(background_read(&request));
        }
        let version = GetEngineVersion.into();
        assert_eq!(request_contract(&version).worker, WorkerAccess::Allow);
        assert_eq!(request_contract(&version).progression, ProgressionAccess::Allow);
        assert!(background_read(&version));
        let settings = GetCodexSolPercentage.into();
        assert!(background_read(&settings));
        assert_eq!(request_contract(&settings).worker, WorkerAccess::Runtime);
        assert_eq!(request_contract(&settings).progression, ProgressionAccess::Deny);
        let questions = ListOperatorQuestions { id: "task".into() }.into();
        assert!(background_read(&questions));
        assert_eq!(request_contract(&questions).worker, WorkerAccess::Allow);
        assert_eq!(request_contract(&questions).progression, ProgressionAccess::Allow);
        for request in [
            SetCodexSolPercentage { percentage: 37 }.into(),
            GrantCiFixAttempt(crate::GrantCiFixAttempt {
                work_item_id: "task".into(),
            })
            .into(),
            DismissOperatorQuestion {
                id: "task".into(),
                question_id: None,
                note: None,
            }
            .into(),
            CaptureWatch {
                run_id: "run".into(),
                request_id: "capture".into(),
                cursor: 0,
                timeout_ms: 1000,
            }
            .into(),
        ] {
            assert!(!background_read(&request));
            assert_eq!(request_contract(&request).progression, ProgressionAccess::Deny);
        }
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
            assert!(background_read(&request));
        }
        let request = CaptureStatus {
            run_id: "run".into(),
            request_id: "capture".into(),
        }
        .into();
        assert_eq!(request_contract(&request).worker, WorkerAccess::Allow);
        assert_eq!(request_contract(&request).progression, ProgressionAccess::Deny);
        assert!(!background_read(&request));
        assert!(background_read(&FrontendRequest::GetEngineVersion));
    }

    #[test]
    fn conditional_background_reads_and_reply_less_requests_keep_wire_and_access_rules() {
        assert!(background_read(&FrontendRequest::GetCoordinatorHandoff {
            redeliver: false
        }));
        assert!(!background_read(&FrontendRequest::GetCoordinatorHandoff {
            redeliver: true
        }));
        assert!(background_read(&FrontendRequest::GetPrStatus {
            run_id: "run".into(),
            refresh: false,
        }));
        assert!(!background_read(&FrontendRequest::GetPrStatus {
            run_id: "run".into(),
            refresh: true,
        }));
        assert!(background_read(&FrontendRequest::GetPrChecks {
            run_id: "run".into(),
            wait: false,
            timeout_secs: None,
            pushed_head: None,
        }));
        for (wait, timeout_secs) in [(true, None), (false, Some(30)), (true, Some(30))] {
            assert!(!background_read(&FrontendRequest::GetPrChecks {
                run_id: "run".into(),
                wait,
                timeout_secs,
                pushed_head: None,
            }));
        }

        let add_host: FrontendRequest =
            serde_json::from_value(json!({"type":"add_host", "id":"h1", "ssh_target":"user@host"})).unwrap();
        assert!(matches!(add_host, FrontendRequest::AddHost { pool_size: 1, .. }));
        let probe: FrontendRequest =
            serde_json::from_value(json!({"type":"probe_run", "run_id":"run", "text":"hi"})).unwrap();
        assert!(matches!(probe, FrontendRequest::ProbeRun { interrupt: true, .. }));
        let add_host_bytes = serde_json::to_vec(&add_host).unwrap();
        assert_eq!(
            serde_json::to_vec(&FrontendRequest::from(AddHost::try_from(add_host).unwrap())).unwrap(),
            add_host_bytes
        );
        let probe_bytes = serde_json::to_vec(&probe).unwrap();
        assert_eq!(
            serde_json::to_vec(&FrontendRequest::from(ProbeRun::try_from(probe).unwrap())).unwrap(),
            probe_bytes
        );

        for (request, expected_worker) in [
            (
                FrontendRequest::from(ReleaseReviewTerminal {
                    lease_id: "lease".into(),
                }),
                WorkerAccess::Runtime,
            ),
            (
                FrontendRequest::from(ReportCoordinatorDraftState { has_draft: true }),
                WorkerAccess::Coordinator,
            ),
            (
                FrontendRequest::from(RequestWorkerPaneAttach { run_id: "run".into() }),
                WorkerAccess::Coordinator,
            ),
            (
                FrontendRequest::from(SpawnCapabilityRestored),
                WorkerAccess::Coordinator,
            ),
        ] {
            let contract = request_contract(&request);
            assert_eq!(contract.worker, expected_worker);
            assert_eq!(contract.progression, ProgressionAccess::Deny);
            assert_eq!(contract.replay, ReplayContract::Never);
            assert_eq!(contract.admission, AdmissionLane::Ordered);
            assert!(!background_read(&request));
        }
        let engine_response: FrontendRequest = EngineResponse {
            request_id: "req-1".into(),
            response: EngineToAppResponse::ListHostedPanes {
                result: Ok(ListHostedPanesResult { panes: vec![] }),
            },
        }
        .into();
        let contract = request_contract(&engine_response);
        assert_eq!(contract.worker, WorkerAccess::Coordinator);
        assert_eq!(contract.progression, ProgressionAccess::Deny);
        assert!(!background_read(&engine_response));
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
