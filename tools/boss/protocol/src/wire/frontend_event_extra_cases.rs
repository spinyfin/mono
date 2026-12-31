//! Activity-feed wire cases, split out to keep the main table under the
//! file-size limit.

use super::*;

pub(super) fn tag_cases() -> Vec<TagCase> {
    vec![
        TagCase {
            label: "CandidateUpdated",
            event: FrontendEvent::CandidateUpdated {
                candidate: candidate_details(),
            },
            expected_tag: "candidate_updated",
        },
        TagCase {
            label: "RouteDecisions",
            event: FrontendEvent::RouteDecisions { decisions: vec![] },
            expected_tag: "route_decisions",
        },
        TagCase {
            label: "ExecutionRouteDecisions",
            event: FrontendEvent::ExecutionRouteDecisions {
                execution_id: "exec_one".into(),
                decisions: vec![],
            },
            expected_tag: "execution_route_decisions",
        },
        TagCase {
            label: "RouterState",
            event: FrontendEvent::RouterState {
                report: crate::RouterStateReport {
                    generated_at_epoch_s: 100,
                    policy_digest: "policy".into(),
                    drivers: vec![],
                    single_driver_classes: vec![],
                },
            },
            expected_tag: "router_state",
        },
        TagCase {
            label: "ActivityFeed",
            event: FrontendEvent::ActivityFeed {
                feed: Box::new(crate::ActivityFeed {
                    events: vec![],
                    next_cursor: None,
                }),
            },
            expected_tag: "activity_feed",
        },
        TagCase {
            label: "CandidatesList",
            event: FrontendEvent::CandidatesList {
                product_id: "prod_1".into(),
                candidates: vec![candidate_details()],
            },
            expected_tag: "candidates_list",
        },
    ]
}
