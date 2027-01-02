use super::*;
use crate::request_contract::{AdmissionLane, ProgressionAccess, ReplayContract, WorkerAccess, request_contract};
use crate::{FrontendEvent, FrontendRequest};
use serde_json::json;

#[test]
fn requests_round_trip_filters_and_are_replayable_worker_reads() {
    for wire in [
        json!({"type": "list_route_decisions", "driver": "codex", "work_class": "revision_ci",
            "basis": "weighted", "mode": "shadow", "since_epoch_s": 100, "until_epoch_s": 200, "limit": 5}),
        json!({"type": "get_execution_route_decisions", "execution_id": "exec_one"}),
        json!({"type": "get_router_state"}),
    ] {
        let request: FrontendRequest = serde_json::from_value(wire.clone()).unwrap();
        let encoded = serde_json::to_value(&request).unwrap();
        for (key, value) in wire.as_object().unwrap() {
            assert_eq!(&encoded[key], value, "{key}");
        }
        let contract = request_contract(&request);
        assert_eq!(contract.worker, WorkerAccess::Allow);
        assert_eq!(contract.progression, ProgressionAccess::Deny);
        assert_eq!(contract.admission, AdmissionLane::Bulk);
        assert_eq!(contract.replay, ReplayContract::Always);
    }
    let request: FrontendRequest = serde_json::from_value(json!({"type": "list_route_decisions"})).unwrap();
    let FrontendRequest::ListRouteDecisions { filter } = request else {
        panic!("wrong request")
    };
    assert_eq!(filter, RouteDecisionFilter::default());
}

#[test]
fn decision_results_preserve_waits_retained_summaries_and_snapshot_text() {
    let snapshot = r#"{"candidates":[{"driver":"codex","verdict":"rejected"}]}"#;
    let decision = RouteDecision::builder()
        .id(7)
        .execution_id("exec_one")
        .decided_at(100)
        .mode("shadow")
        .policy_digest("v1:test")
        .work_class("revision_ci")
        .band("finish")
        .tier("standard")
        .basis("wait")
        .wait_reason("quota held")
        .next_eligible_at(200)
        .snapshot_json(snapshot)
        .build();
    for retained in [false, true] {
        let mut row = decision.clone();
        if retained {
            row.snapshot_json = None;
        }
        let event = FrontendEvent::ExecutionRouteDecisions {
            execution_id: "exec_one".into(),
            decisions: vec![row.clone()],
        };
        let encoded = serde_json::to_value(event).unwrap();
        assert_eq!(encoded["type"], "execution_route_decisions");
        assert_eq!(encoded["decisions"][0]["wait_reason"], "quota held");
        assert_eq!(encoded["decisions"][0]["next_eligible_at"], 200);
        assert!(encoded["decisions"][0]["chosen_driver"].is_null());
        let FrontendEvent::ExecutionRouteDecisions { decisions, .. } = serde_json::from_value(encoded).unwrap() else {
            panic!("wrong event")
        };
        assert_eq!(decisions, vec![row]);
    }
}

#[test]
fn router_state_keeps_unknown_capacity_distinct_from_zero() {
    let wire = json!({"type": "router_state", "report": {
        "generated_at_epoch_s": 100, "policy_digest": "v1:test", "single_driver_classes": [],
        "drivers": [{"driver": "bedrock", "enabled": true, "health": "healthy", "holds": [],
            "running_workers": 1, "band": "held", "sustainable_workers_milli": null,
            "concurrency": {"limit": 1, "occupancy": 1, "reason": "cap reached", "next_eligible_at": 160},
            "allowances": []}]
    }});
    let event: FrontendEvent = serde_json::from_value(wire.clone()).unwrap();
    assert_eq!(serde_json::to_value(event).unwrap(), wire);
}

#[test]
fn router_state_carries_funded_credit_coverage() {
    let wire = json!({"type": "router_state", "report": {
        "generated_at_epoch_s": 100, "policy_digest": "v1:test", "single_driver_classes": [],
        "drivers": [{"driver": "claude", "enabled": true, "health": "healthy", "holds": [],
            "running_workers": 1, "band": "open", "sustainable_workers_milli": 1200,
            "concurrency": null,
            "credit_coverage": {"enabled": true, "available": true},
            "allowances": []}]
    }});
    let event: FrontendEvent = serde_json::from_value(wire.clone()).unwrap();
    assert_eq!(serde_json::to_value(event).unwrap(), wire);
}
