//! Pure routing policy. All external state is supplied as values; no storage,
//! clock, environment, provider probes, or launch operations are consulted.
//! This first policy admits every qualified, enabled candidate without a hold,
//! with equal weights inside each preference group. It has no engine callers.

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
    let mut overlays: Vec<_> = request.overlays.iter().map(DeclaredOverlay::record).collect();
    let mut candidates = candidates::enumerate(request, fleet, policy, &mut overlays);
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
        let digest = Sha256::digest(format!("router:pick:v1:{}", request.work_item_id));
        let mut bytes = [0; 8];
        bytes.copy_from_slice(&digest[..8]);
        let point = (u64::from_be_bytes(bytes) >> 11) as f64 / (1_u64 << 53) as f64;
        let index = eligible[(point * eligible.len() as f64) as usize];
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
        pick = Some(Pick { point, group });
        let basis = if !request.pins.is_empty() {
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
        decided_at: request.decided_at.clone(),
        mode: request.mode,
        policy: policy.digest(),
        work_class: request.work.class(),
        band: request.work.band(),
        tier: policy
            .fit
            .get(&request.work.class())
            .map(|fit| resolution::tier(request, fit.tier))
            .unwrap_or(Tier::Legacy),
        signals: request.signals.clone(),
        pins: request.pins.clone(),
        overlays,
        candidates,
        pick,
        basis,
        legacy_driver: request.legacy_driver.clone(),
        outcome,
    }
}
