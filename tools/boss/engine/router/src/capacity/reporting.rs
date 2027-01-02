//! Read-only projection using the same allowance and burn calculations as routing.

use std::collections::BTreeSet;

use boss_protocol::{
    ExecutionKind, RouteAllowanceState, RouteConcurrencyCap, RouteCreditCoverage, RouteDriverState, RouteHold,
    RouteSingleDriverClass, RouteWindowState, RouterStateReport, TaskKind,
};
use serde::Serialize;

use super::*;
use crate::{DecisionMode, WorkContext};

pub fn router_state(fleet: &FleetSnapshot, policy: &Policy) -> RouterStateReport {
    let request = RouteRequest::builder()
        .work_item_id("capacity-report")
        .decided_at(fleet.now_epoch_s.to_string())
        .mode(DecisionMode::Shadow)
        .work(
            WorkContext::builder()
                .execution_kind(ExecutionKind::TaskImplementation)
                .task_kind(TaskKind::Task)
                .build(),
        )
        .build();
    let drivers = fleet
        .drivers
        .iter()
        .map(|(driver, state)| {
            let allowances: Vec<_> = AllowanceId::bindings(driver)
                .iter()
                .map(|&id| {
                    let view = assess_allowance(id, Band::Start, fleet, policy);
                    RouteAllowanceState {
                        allowance: name(id),
                        consumers: id.consumers().iter().map(|s| (*s).to_owned()).collect(),
                        running_workers: view.occupancy,
                        band: name(view.band),
                        sustainable_workers_milli: if view.unknown { None } else { view.sustainable_milli },
                        windows: unique_windows(fleet, id)
                            .into_iter()
                            .map(|window| window_state(window, fleet, policy))
                            .collect(),
                    }
                })
                .collect();
            let mut sustainable = allowances
                .iter()
                .try_fold(u32::MAX, |acc, allowance| {
                    allowance.sustainable_workers_milli.map(|value| acc.min(value))
                })
                .filter(|_| !allowances.is_empty());
            if let Some(cap) = &state.concurrency {
                sustainable = sustainable.map(|value| value.min(cap.limit.saturating_mul(1_000)));
            }
            let held = !state.holds.is_empty();
            let band = if held || state.concurrency.as_ref().is_some_and(|cap| cap.at_limit()) {
                CapacityBand::Held
            } else {
                driver_capacity(driver, &request, fleet, policy).band
            };
            RouteDriverState {
                driver: driver.clone(),
                enabled: state.enabled,
                health: if held { "held" } else { "healthy" }.into(),
                holds: state
                    .holds
                    .iter()
                    .map(|hold| RouteHold {
                        reason: hold.reason.clone(),
                        next_eligible_at: hold.next_eligible_at,
                    })
                    .collect(),
                concurrency: state.concurrency.as_ref().map(|cap| RouteConcurrencyCap {
                    limit: cap.limit,
                    occupancy: cap.occupancy,
                    next_eligible_at: cap.next_eligible_at,
                    reason: cap.reason.clone(),
                }),
                credit_coverage: state.credit_coverage.as_ref().map(|coverage| RouteCreditCoverage {
                    enabled: coverage.enabled,
                    available: coverage.available,
                }),
                running_workers: state.running,
                band: name(band),
                sustainable_workers_milli: sustainable,
                allowances,
            }
        })
        .collect();
    let single_driver_classes = policy
        .fit
        .iter()
        .filter_map(|(class, fit)| {
            let drivers: BTreeSet<_> = fit.groups.iter().flatten().collect();
            if drivers.len() != 1 {
                return None;
            }
            Some(RouteSingleDriverClass {
                work_class: name(class),
                driver: (*drivers.first().expect("one driver")).clone(),
            })
        })
        .collect();
    RouterStateReport {
        generated_at_epoch_s: fleet.now_epoch_s,
        policy_digest: policy.digest(),
        drivers,
        single_driver_classes,
    }
}

fn window_state(window: &QuotaWindow, fleet: &FleetSnapshot, policy: &Policy) -> RouteWindowState {
    let id = window.allowance;
    let estimate = estimate_burn(&fleet.burn_intervals, id, &window.id, &policy.capacity);
    let (percentage, credit, measured) = if id == AllowanceId::KiroPlan {
        (
            None,
            credit_burn(id, window, fleet, policy),
            window
                .credit_burn_milli_per_worker_hour
                .filter(|value| *value > 0)
                .or(estimate.credit_milli_per_worker_hour)
                .is_some(),
        )
    } else {
        (
            percentage_burn(id, window, fleet, policy),
            None,
            window
                .burn_bps_per_worker_hour
                .filter(|value| *value > 0)
                .or(estimate.bps_per_worker_hour)
                .is_some(),
        )
    };
    RouteWindowState {
        id: window.id.clone(),
        window_minutes: (window.window_minutes > 0).then_some(window.window_minutes),
        role: name(window.role),
        status: name(window.status),
        included_budget: name(window.included_budget),
        observed_at_epoch_s: window.observed_at_epoch_s,
        used_bps: window.used_bps,
        credits_used_milli: window.credits_used_milli,
        credits_total_milli: window.credits_total_milli,
        resets_at_epoch_s: reset_horizon(window),
        resets_at_date: window.resets_at_date.clone(),
        reset_is_bound: window.reset_is_bound,
        burn_bps_per_worker_hour: percentage,
        credit_burn_milli_per_worker_hour: credit,
        burn_source: if percentage.is_none() && credit.is_none() {
            "unknown"
        } else if measured {
            "measured"
        } else {
            "prior"
        }
        .into(),
    }
}

/// These values are serde unit enums; keep their wire names consistent with
/// recorded decisions without a second enum-name table.
fn name(value: impl Serialize) -> String {
    serde_json::to_value(value)
        .expect("routing enum serializes")
        .as_str()
        .expect("routing unit enum is a string")
        .to_owned()
}
