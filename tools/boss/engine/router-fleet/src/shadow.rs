//! Runs the routing policy over stored facts for shadow decisions.

use anyhow::{Context, Result};
use boss_engine_router::{
    DecisionMode, FleetSnapshot, Pin, PinSource, PinTarget, Policy, ReviewRole, RouteOutcome, RouteRequest, Signals,
    WorkClass, WorkContext,
};
use boss_protocol::{CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX, ExecutionKind, ReviewBatchMemberRole, TaskKind};
use boss_work_db::{PreparedShadowFleet, RouterFleetInputs, ShadowRoute, ShadowRouteRequest, ShadowRouter};
use serde::Serialize;

use crate::prepared::PreparedFleetSnapshot;
use crate::snapshot::map_fleet_snapshot;

/// The current policy behind work-db's shadow routing.
#[derive(Debug, Default)]
pub struct PolicyShadowRouter {
    policy: Policy,
}

impl ShadowRouter for PolicyShadowRouter {
    fn route(&self, fleet: &RouterFleetInputs, request: &ShadowRouteRequest, now_epoch_s: i64) -> Result<ShadowRoute> {
        let fleet = map_fleet_snapshot(fleet.clone(), now_epoch_s);
        route_with_snapshot(&self.policy, &fleet, request, now_epoch_s)
    }

    fn prepare_fleet(&self, fleet: &RouterFleetInputs) -> Option<Box<dyn PreparedShadowFleet>> {
        Some(Box::new(PreparedPolicyFleet {
            policy: self.policy.clone(),
            fleet: PreparedFleetSnapshot::new(fleet),
        }))
    }
}

struct PreparedPolicyFleet {
    policy: Policy,
    fleet: PreparedFleetSnapshot,
}

impl PreparedShadowFleet for PreparedPolicyFleet {
    fn route(&self, request: &ShadowRouteRequest, now_epoch_s: i64) -> Result<ShadowRoute> {
        self.fleet
            .with_snapshot(&request.execution_id, now_epoch_s, |snapshot| {
                route_with_snapshot(&self.policy, snapshot, request, now_epoch_s)
            })
    }
}

fn route_with_snapshot(
    policy: &Policy,
    fleet: &FleetSnapshot,
    request: &ShadowRouteRequest,
    now_epoch_s: i64,
) -> Result<ShadowRoute> {
    let decision = boss_engine_router::route(&route_request(request, now_epoch_s), fleet, policy);
    let (chosen, wait) = match &decision.outcome {
        RouteOutcome::Route { route } => (Some(route), None),
        RouteOutcome::Wait {
            reason,
            next_eligible_at,
        } => (None, Some((reason, *next_eligible_at))),
    };
    Ok(ShadowRoute::builder()
        .policy_digest(policy.digest())
        .work_class(serde_name(decision.work_class)?)
        .band(serde_name(decision.band)?)
        .tier(serde_name(decision.tier)?)
        .maybe_chosen_driver(chosen.map(|choice| choice.driver.clone()))
        .maybe_chosen_model(chosen.map(|choice| choice.model.clone()))
        .maybe_chosen_effort(chosen.and_then(|choice| choice.effort.clone()))
        .basis(serde_name(decision.basis)?)
        .maybe_wait_reason(wait.map(|(reason, _)| reason.clone()))
        .maybe_next_eligible_at(wait.and_then(|(_, at)| at))
        .decision_json(serde_json::to_value(&decision)?)
        .build())
}

/// The snake_case name a unit enum value serializes to.
fn serde_name(value: impl Serialize) -> Result<String> {
    serde_json::to_value(value)?
        .as_str()
        .map(str::to_owned)
        .context("routing value does not serialize to a name")
}

fn route_request(request: &ShadowRouteRequest, now_epoch_s: i64) -> RouteRequest {
    let work = WorkContext {
        execution_kind: request.execution_kind.clone(),
        task_kind: request.task_kind.clone(),
        created_via: request.created_via.clone(),
        review_role: review_role(request),
        critical: request.critical,
    };
    let signals = Signals {
        effort_level: request.effort_level,
        reasoning: request.reasoning,
        product: request.product.clone(),
        family: Some(request.family.clone()),
        family_ci_fix_loops: ci_fix_loops(&request.family_revision_created_via),
        family_revisions: count(request.family_revision_created_via.len()),
        family_first_driver: request.family_first_driver.clone(),
    };
    let pin = |source, target| Pin { source, target };
    let pins = [
        request
            .pinned_driver
            .clone()
            .map(|driver| pin(PinSource::Owner, PinTarget::Driver(driver))),
        request
            .pinned_model
            .clone()
            .map(|model| pin(PinSource::Owner, PinTarget::Model(model))),
        // Both driver pins would bind, so the row's own driver replaces the
        // product default, as it does on the legacy path.
        request
            .product_default_driver
            .clone()
            .filter(|_| request.pinned_driver.is_none())
            .map(|driver| pin(PinSource::ProductDefault, PinTarget::Driver(driver))),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>();
    // No overlays: declared experiment route effects are not materialised, so a
    // shadow decision must not enrol a family in one.
    RouteRequest::builder()
        .work_item_id(request.work_item_id.clone())
        .decided_at(now_epoch_s.to_string())
        .mode(DecisionMode::Shadow)
        .work(work)
        .signals(signals)
        .pins(pins)
        .maybe_review_profile(request.review_profile)
        .maybe_review_effort(request.review_effort)
        .maybe_product_default_model(request.product_default_model.clone())
        .design_reasoning_effort_xhigh(request.design_reasoning_effort_xhigh)
        .maybe_legacy_driver(request.legacy_driver.clone())
        .build()
}

fn review_role(request: &ShadowRouteRequest) -> Option<ReviewRole> {
    if let Some(member) = request.review_member_role {
        return Some(match member {
            ReviewBatchMemberRole::Supervisor => ReviewRole::Supervisor,
            ReviewBatchMemberRole::PostMergeReviewer => ReviewRole::PostMerge,
            ReviewBatchMemberRole::AgyReviewer
            | ReviewBatchMemberRole::ClaudeReviewer
            | ReviewBatchMemberRole::CodexReviewer
            | ReviewBatchMemberRole::GrokReviewer => ReviewRole::Member,
        });
    }
    (request.execution_kind == ExecutionKind::PrReview).then(|| {
        if request.created_via.starts_with(CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX) {
            ReviewRole::PostMerge
        } else {
            ReviewRole::Solo
        }
    })
}

/// Revisions in the family that were raised to fix CI.
fn ci_fix_loops(created_via: &[String]) -> u32 {
    let loops = created_via.iter().filter(|created_via| {
        WorkContext {
            execution_kind: ExecutionKind::RevisionImplementation,
            task_kind: TaskKind::Revision,
            created_via: (*created_via).clone(),
            review_role: None,
            critical: false,
        }
        .class()
            == WorkClass::RevisionCi
    });
    count(loops.count())
}

fn count(value: usize) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}
