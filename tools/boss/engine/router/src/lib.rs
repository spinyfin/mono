//! Pure routing policy. All external state is supplied as values; no storage,
//! clock, environment, provider probes, or launch operations are consulted.
//! This first policy admits every qualified, enabled candidate, with equal
//! weights inside each preference group, and holds one that has an active hold
//! or has reached its concurrency cap. It has no engine callers.

mod candidates;
mod decision;
mod overlays;
mod policy;
mod request;
mod resolution;
mod work;

pub use decision::*;
pub use overlays::*;
pub use policy::*;
pub use request::*;
pub use work::*;

use sha2::{Digest, Sha256};

/// Always returns a route or an explained wait, including unsupported pins,
/// missing fleet entries, and incomplete policy inputs. Equal inputs produce
/// byte-identical JSON decisions; registry hash-map ordering is never used.
pub fn route(request: &RouteRequest, fleet: &FleetSnapshot, policy: &Policy) -> RouteDecision {
    let normalized = normalize_product_default_pins(request);
    let mut overlays: Vec<_> = normalized.overlays.iter().map(DeclaredOverlay::record).collect();
    let mut candidates = candidates::enumerate(&normalized, fleet, policy, &mut overlays);
    let group = candidates
        .iter()
        .filter(|c| c.verdict == Verdict::Admissible)
        .filter_map(|c| c.group)
        .min();
    let mut pick = None;
    let (basis, outcome) = if let Some(group) = group {
        let eligible: Vec<_> = candidates
            .iter()
            .enumerate()
            .filter(|(_, c)| c.verdict == Verdict::Admissible && c.group == Some(group))
            .map(|(index, _)| index)
            .collect();
        // Distinct from experiment:{key}:{family}, stable across Rust versions.
        let digest = Sha256::digest(format!("router:pick:v1:{}", normalized.work_item_id));
        let mut bytes = [0; 8];
        bytes.copy_from_slice(&digest[..8]);
        let point = u64::from_be_bytes(bytes) >> 11;
        let pick_record = Pick { point, group };
        let index = eligible[(pick_record.unit_point() * eligible.len() as f64) as usize];
        let chosen = &mut candidates[index];
        chosen.verdict = Verdict::Chosen;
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
            .filter(|c| c.rejection == Some(Rejection::Held))
            .filter_map(|c| c.next_eligible_at)
            .min();
        (
            Basis::Wait,
            RouteOutcome::Wait {
                reason: "no admissible candidate; see candidate verdicts".into(),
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
