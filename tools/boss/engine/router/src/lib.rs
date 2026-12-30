//! Pure routing policy. All external state is supplied as values; no storage,
//! clock, environment, provider probes, or launch operations are consulted.
//! Capacity admission and weighted selection respect active provider holds and
//! per-driver concurrency caps. It has no engine callers.

mod burn;
mod candidates;
mod capacity;
mod decision;
mod ledger;
mod overlays;
mod policy;
mod request;
mod resolution;
mod work;

pub use burn::*;
pub use decision::*;
pub use overlays::*;
pub use policy::*;
pub use request::*;
pub use work::*;

pub use capacity::{active_seconds_until, conservative_date_reset_epoch, router_state};

use sha2::{Digest, Sha256};

/// Always returns a route or an explained wait, including unsupported pins,
/// missing fleet entries, and incomplete policy inputs. Equal inputs produce
/// byte-identical JSON decisions; registry hash-map ordering is never used.
pub fn route(request: &RouteRequest, fleet: &FleetSnapshot, policy: &Policy) -> RouteDecision {
    let normalized = normalize_product_default_pins(request);
    let request = &normalized;
    let mut snapshot = fleet.clone();
    snapshot.admission = capacity::observe_all(&snapshot, &policy.capacity);
    let mut overlays: Vec<_> = request.overlays.iter().map(DeclaredOverlay::record).collect();
    let mut candidates = candidates::enumerate(request, &snapshot, policy, &mut overlays);
    capacity::apply_band_admission(request, policy, &mut candidates);
    refuse_metered_within_finish_hold(request, policy, &snapshot, &mut candidates);
    let group = candidates
        .iter()
        .filter(|c| c.verdict == Verdict::Admissible)
        .filter_map(|c| c.group)
        .min();
    let mut pick = None;
    let (basis, outcome) = if let Some(group) = group {
        let mut eligible: Vec<_> = candidates
            .iter()
            .enumerate()
            .filter(|(_, c)| c.verdict == Verdict::Admissible && c.group == Some(group))
            .map(|(index, _)| index)
            .collect();
        let mut spendable_first = false;
        if policy.capacity.pacing && request.work.band() == Band::Finish {
            let best = eligible.iter().map(|&index| candidates[index].band).min();
            if let Some(best) = best {
                eligible.retain(|&index| candidates[index].band == best);
                spendable_first = matches!(best, CapacityBand::Paced | CapacityBand::Reserved);
            }
        }
        capacity::apply_weight_fallback(&mut candidates, &eligible, spendable_first);
        // Distinct from experiment:{key}:{family}, stable across Rust versions.
        let digest = Sha256::digest(format!("router:pick:v1:{}", normalized.work_item_id));
        let mut bytes = [0; 8];
        bytes.copy_from_slice(&digest[..8]);
        let point = u64::from_be_bytes(bytes) >> 11;
        let pick_record = Pick { point, group };
        let weights: Vec<u32> = eligible.iter().map(|&index| candidates[index].weight).collect();
        let index = eligible[capacity::pick_weighted(&weights, pick_record.unit_point())];
        let chosen = &mut candidates[index];
        chosen.verdict = Verdict::Chosen;
        if chosen.bounded_admission {
            snapshot.admission = capacity::consume_bounded(&chosen.driver, request.work.band(), &snapshot, policy);
        }
        let choice = Choice {
            driver: chosen.driver.clone(),
            model: chosen
                .model
                .clone()
                .expect("admissible candidates have resolved models"),
            effort: chosen.effort.clone(),
        };
        pick = Some(pick_record);
        let has_driver_pin = normalized
            .pins
            .iter()
            .any(|pin| matches!(pin.target, PinTarget::Driver(_)));
        let has_owner_model_pin = normalized
            .pins
            .iter()
            .any(|pin| pin.source == PinSource::Owner && matches!(pin.target, PinTarget::Model(_)));
        let pin_removed_candidate = candidates
            .iter()
            .any(|c| matches!(c.rejection, Some(Rejection::OwnerPin | Rejection::ModelResolution)));
        let basis = if has_driver_pin || (has_owner_model_pin && pin_removed_candidate) {
            Basis::Pin
        } else if group > 0 {
            Basis::NextGroup
        } else if eligible.len() == 1 {
            Basis::OnlyCandidate
        } else {
            Basis::Weighted
        };
        (basis, RouteOutcome::Route { route: choice })
    } else {
        let next_eligible_at = candidates
            .iter()
            .filter(|c| {
                matches!(
                    c.rejection,
                    Some(Rejection::Held | Rejection::BudgetStop | Rejection::Metered | Rejection::Paced)
                )
            })
            .filter_map(|c| c.next_eligible_at)
            .min();
        (
            Basis::Wait,
            RouteOutcome::Wait {
                reason: wait_reason(&candidates),
                next_eligible_at,
            },
        )
    };
    RouteDecision {
        decided_at: normalized.decided_at.clone(),
        mode: normalized.mode,
        policy: policy.digest(),
        work_class: normalized.work.class(),
        band: normalized.work.band(),
        tier: policy
            .fit
            .get(&normalized.work.class())
            .map(|fit| resolution::tier(&normalized, fit.tier))
            .unwrap_or(Tier::Legacy),
        signals: normalized.signals.clone(),
        pins: normalized.pins,
        overlays,
        candidates,
        pick,
        basis,
        legacy_driver: normalized.legacy_driver,
        admission: snapshot.admission,
        outcome,
    }
}

fn normalize_product_default_pins(request: &RouteRequest) -> RouteRequest {
    let mut normalized = request.clone();
    let mut product_default = normalized
        .product_default_model
        .as_deref()
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .map(str::to_owned);
    let mut pins = Vec::with_capacity(request.pins.len());
    for pin in &request.pins {
        match (pin.source, &pin.target) {
            (PinSource::ProductDefault, PinTarget::Model(model)) => {
                let model = model.trim();
                if model.is_empty() {
                    continue;
                }
                if product_default.as_deref().is_some_and(|previous| previous != model) {
                    // Retain the conflicting pin so candidate resolution rejects it.
                    pins.push(pin.clone());
                } else {
                    product_default = Some(model.to_owned());
                }
            }
            _ => pins.push(pin.clone()),
        }
    }
    normalized.product_default_model = product_default;
    normalized.pins = pins;
    normalized
}

fn wait_reason(candidates: &[Candidate]) -> String {
    if candidates
        .iter()
        .any(|c| c.rejection == Some(Rejection::AdmissionConsumed))
    {
        "quota reading unavailable; bounded admission used".into()
    } else if candidates.iter().any(|c| c.rejection == Some(Rejection::StaleCap)) {
        "stale quota reading; capped at one concurrent worker".into()
    } else if candidates.iter().any(|c| c.rejection == Some(Rejection::BudgetStop)) {
        "included budget depleted".into()
    } else {
        "no admissible candidate; see candidate verdicts".into()
    }
}

fn refuse_metered_within_finish_hold(
    request: &RouteRequest,
    policy: &Policy,
    fleet: &FleetSnapshot,
    candidates: &mut [Candidate],
) {
    if request.work.critical || request.work.band() != Band::Finish {
        return;
    }
    let deadline = fleet.now_epoch_s.saturating_add(policy.capacity.finish_hold_secs);
    let soonest = candidates
        .iter()
        .filter(|c| {
            matches!(
                c.rejection,
                None | Some(
                    Rejection::Held
                        | Rejection::BudgetStop
                        | Rejection::Paced
                        | Rejection::Reserved
                        | Rejection::Metered
                )
            ) && matches!(
                c.band,
                CapacityBand::Held | CapacityBand::Metered | CapacityBand::Reserved | CapacityBand::Paced
            )
        })
        .filter_map(|c| c.next_eligible_at)
        .filter(|epoch| *epoch > fleet.now_epoch_s && *epoch <= deadline)
        .min();
    let Some(soonest) = soonest else {
        return;
    };
    let has_included = candidates.iter().any(|c| {
        c.verdict == Verdict::Admissible
            && matches!(
                c.band,
                CapacityBand::Open | CapacityBand::Paced | CapacityBand::Reserved
            )
    });
    if has_included {
        return;
    }
    for candidate in candidates.iter_mut() {
        if candidate.verdict == Verdict::Admissible
            && candidate.band == CapacityBand::Metered
            && !request.pins_driver(&candidate.driver)
        {
            candidate.next_eligible_at = Some(soonest);
            candidate.reject(Rejection::Metered, "waiting for an included budget to reset");
        }
    }
}
