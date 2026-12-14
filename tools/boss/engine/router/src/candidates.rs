use std::collections::BTreeSet;

use boss_engine_driver::DriverRegistry;

use crate::{
    Candidate, CapacityBand, DRIVERS, Fit, FleetSnapshot, OverlayRecord, PinTarget, Policy, Rejection, RouteRequest,
    Verdict,
};

pub(crate) fn enumerate(
    request: &RouteRequest,
    fleet: &FleetSnapshot,
    policy: &Policy,
    overlays: &mut [OverlayRecord],
) -> Vec<Candidate> {
    let registry = DriverRegistry::default();
    let fit = policy.fit.get(&request.work.class());
    let mut drivers: BTreeSet<&str> = DRIVERS.iter().copied().collect();
    drivers.extend(fleet.drivers.keys().map(String::as_str));
    if let Some(fit) = fit {
        drivers.extend(fit.groups.iter().flatten().map(String::as_str));
    }
    for pin in &request.pins {
        if let PinTarget::Driver(driver) = &pin.target {
            drivers.insert(driver);
        }
    }
    drivers
        .into_iter()
        .map(|driver| {
            let mut candidate = Candidate::builder()
                .driver(driver)
                .band(CapacityBand::Open)
                .weight(1)
                .verdict(Verdict::Admissible)
                .build();
            if let Err((rejection, reason)) = evaluate(&mut candidate, request, fleet, fit, &registry, overlays, policy)
            {
                candidate.reject(rejection, reason);
            }
            candidate
        })
        .collect()
}

fn evaluate(
    candidate: &mut Candidate,
    request: &RouteRequest,
    fleet: &FleetSnapshot,
    fit: Option<&Fit>,
    registry: &DriverRegistry,
    overlays: &mut [OverlayRecord],
    policy: &Policy,
) -> Result<(), (Rejection, String)> {
    let driver = &candidate.driver;
    let registered = registry
        .get(driver)
        .ok_or((Rejection::UnknownDriver, "driver is not registered".into()))?;
    let state = fleet.drivers.get(driver).ok_or((
        Rejection::Unavailable,
        "driver is absent from the fleet snapshot".into(),
    ))?;
    // A switched-off driver is never automatically routed. An owner pin
    // that names it still reaches it, subject to capability, qualification,
    // resolution, and hold checks.
    if !state.enabled && !request.pins_driver(driver) {
        return Err((Rejection::SwitchedOff, "routing switch is off".into()));
    }
    // Check both row and execution requirements. Document executions still need
    // their document contract if a caller supplies a generic task kind.
    let resolver = boss_engine_driver::CapabilityResolver::new(registered.as_ref());
    resolver
        .check_dispatch(&request.work.task_kind, Some(&request.work.execution_kind))
        .map_err(|error| (Rejection::MissingCapability, error.to_string()))?;
    let document_kind = match request.work.class() {
        crate::WorkClass::Design => Some(boss_protocol::TaskKind::Design),
        crate::WorkClass::Investigation => Some(boss_protocol::TaskKind::Investigation),
        _ => None,
    };
    if let Some(kind) = document_kind {
        resolver
            .check_dispatch(&kind, Some(&request.work.execution_kind))
            .map_err(|error| (Rejection::MissingCapability, error.to_string()))?;
    }
    let fit = fit.ok_or((Rejection::MissingFit, "no fit table entry for this work class".into()))?;
    candidate.group = fit.groups.iter().position(|group| group.contains(driver));
    if candidate.group.is_none() {
        return Err((
            Rejection::PendingRoleQualification,
            "driver is not qualified for this role".into(),
        ));
    }
    let config = crate::resolution::resolve(
        request,
        driver,
        &registered.descriptor().model_menu,
        fit.tier,
        registry,
        overlays,
    )?;
    candidate.model = Some(config.model);
    candidate.effort = config.effort_value.map(str::to_owned);
    candidate.model_source = Some(config.model_source.as_str().into());
    candidate.effort_source = Some(config.effort_source.as_str().into());
    let concurrency_hold = state.concurrency.as_ref().filter(|cap| cap.at_limit());
    if !state.holds.is_empty() || concurrency_hold.is_some() {
        candidate.band = CapacityBand::Held;
        // Every hold (including an active concurrency cap) must clear. An
        // indefinite hold prevents a promised time.
        let mut next_times = Vec::with_capacity(state.holds.len() + usize::from(concurrency_hold.is_some()));
        next_times.extend(state.holds.iter().map(|hold| hold.next_eligible_at));
        let mut reasons: Vec<String> = state.holds.iter().map(|hold| hold.reason.clone()).collect();
        if let Some(cap) = concurrency_hold {
            next_times.push(cap.next_eligible_at);
            reasons.push(
                cap.reason
                    .clone()
                    .unwrap_or_else(|| format!("concurrency cap reached ({}/{})", cap.occupancy, cap.limit)),
            );
        }
        candidate.next_eligible_at = next_times
            .into_iter()
            .collect::<Option<Vec<_>>>()
            .and_then(|times| times.into_iter().max());
        return Err((Rejection::Held, reasons.join("; ")));
    }
    let cap = crate::capacity::driver_capacity(driver, request, fleet, policy);
    candidate.band = cap.band;
    candidate.weight = cap.weight;
    candidate.spendable_bps = cap.spendable_bps;
    candidate.capacity_unknown = cap.unknown;
    candidate.bounded_admission = cap.bounded_admission;
    if candidate.next_eligible_at.is_none() {
        candidate.next_eligible_at = cap.next_eligible_at;
    }
    if let Some((rejection, reason)) = cap.refusal {
        return Err((rejection, reason));
    }
    if cap.reason.is_some() {
        candidate.reason = cap.reason;
    }
    Ok(())
}
