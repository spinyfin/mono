//! Claude families captured under Antigravity 1.5.23 on 2026-12-04.
//! See `testdata/claude_1.5.23/README.md` for provenance and evidence limits.
//! Two families (sonnet, opus) with three effort rungs each resolve to one of six
//! vendor IDs; only Claude models are offered, no GPT.

use boss_protocol::{EffortLevel, ReasoningMode, ReviewModelTier};

pub(super) use boss_driver_model_compat::agy_third_party::{FAMILIES, OPUS, SONNET, entry};

pub(super) fn model_id_rung(model: &str) -> Option<&'static str> {
    entry(model)?.1
}

pub(super) fn model_belongs_to_driver(model: &str) -> bool {
    boss_driver_model_compat::agy_third_party::accepts_model(model)
}

/// Exact IDs keep their rung; aliases/families default to medium. Larger
/// effort requests clamp to the captured high ceiling, never inventing an ID.
pub(super) fn resolve_model_effort(model: &str, effort: Option<&str>) -> (String, Option<&'static str>) {
    let Some((family, rung)) = entry(model) else {
        return (model.to_owned(), None);
    };
    let rung = rung.unwrap_or(match effort {
        Some("low") => "low",
        Some("high" | "xhigh" | "max") => "high",
        _ => "medium",
    });
    (format!("{family}-{rung}"), Some(rung))
}

pub(super) fn effort_value_for_level(level: EffortLevel) -> Option<&'static str> {
    Some(match level {
        EffortLevel::Trivial => "low",
        EffortLevel::Small => "medium",
        EffortLevel::Medium | EffortLevel::Large | EffortLevel::Max => "high",
    })
}

pub(super) fn default_model_for_level(_level: EffortLevel) -> &'static str {
    SONNET
}

pub(super) fn model_for_reasoning(reasoning: ReasoningMode) -> &'static str {
    match reasoning {
        ReasoningMode::Standard => SONNET,
        ReasoningMode::Investigation => OPUS,
    }
}

pub(super) fn review_model_for_tier(_tier: ReviewModelTier) -> &'static str {
    SONNET
}
