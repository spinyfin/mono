//! Every model id Boss configures by exact version needs a price row, or an
//! entry in [`UNPRICED`] saying why it has none. The ids are read from the
//! definitions that dispatch them.

use std::collections::BTreeSet;

use boss_cost_pricing::price_for_model;
use boss_engine_driver::test_support::agy_helium_default_override;
use boss_engine_driver::{DriverRegistry, ModelMenu, agy, codex, kiro};
use boss_engine_utility_model::ALL_TASKS;
use boss_protocol::{EffortLevel, ReasoningMode, ReviewModelTier};

/// Ids that deliberately have no price row.
const UNPRICED: &[(&str, &str)] = &[
    (
        boss_engine_driver::opencode::openrouter_models::DEEPSEEK_FLASH_MODEL,
        "OpenRouter reports actual cost per request; provider-dependent prices exclude the 5.5% card-credit purchase fee",
    ),
    (
        boss_engine_driver::opencode::openrouter_models::ERGO_MODEL,
        "OpenRouter reports actual cost per request; provider-dependent prices exclude the 5.5% card-credit purchase fee",
    ),
    (kiro::KIRO_ERGO_MODEL, "Kiro bills provider credits, not tokens"),
    (kiro::KIRO_SONNET_MODEL, "Kiro bills provider credits, not tokens"),
    (kiro::KIRO_OPUS_MODEL, "Kiro bills provider credits, not tokens"),
    (
        "gemini-3.8-flash",
        "accepted by the Antigravity menu but no selector dispatches it; no list rate recorded yet",
    ),
    (
        "gemini-4-argon",
        "accepted by the Antigravity menu but no selector dispatches it; no list rate recorded yet",
    ),
];

/// Collect every id `menu` can hand to a dispatch.
fn menu_models(menu: &ModelMenu, ids: &mut BTreeSet<&'static str>) {
    ids.insert(menu.engine_default);
    for &reasoning in ReasoningMode::ALL {
        ids.insert((menu.model_for_reasoning)(reasoning));
    }
    for tier in [
        ReviewModelTier::Fast,
        ReviewModelTier::Balanced,
        ReviewModelTier::Strong,
    ] {
        ids.insert((menu.review_model_for_tier)(tier));
    }
    let levels = || std::iter::once(None).chain(EffortLevel::ALL.iter().copied().map(Some));
    for level in levels() {
        if let Some(level) = level {
            ids.insert((menu.default_model_for_level)(level));
        }
        if let Some(route) = menu.investigation_routing {
            ids.extend(route(level).model);
        }
        if let Some(design) = menu.design_investigation_model {
            for reasoning in std::iter::once(None).chain(ReasoningMode::ALL.iter().copied().map(Some)) {
                ids.insert(design(reasoning, level));
            }
        }
        if let Some(policy) = menu.work_type_policy {
            ids.insert((policy.standard_model_for_effort)(level));
        }
    }
    if let Some(policy) = menu.work_type_policy {
        ids.insert(policy.pool_fallback_model);
        ids.extend(policy.revision_models.iter().map(|(_, model)| *model));
        ids.extend(policy.kind_models.iter().map(|(_, model)| *model));
        ids.extend(policy.execution_models.iter().map(|(_, model)| *model));
    }
}

fn configured_models() -> BTreeSet<&'static str> {
    let mut ids: BTreeSet<&'static str> = ALL_TASKS.iter().map(|task| task.default_model()).collect();
    // Both states of the flags that swap a driver's menu.
    for flag in [false, true] {
        let _helium = agy_helium_default_override(flag);
        let registry = DriverRegistry::default();
        for slug in registry.slugs() {
            let driver = registry.get(slug).expect("listed slug resolves");
            menu_models(&driver.descriptor().model_menu, &mut ids);
        }
    }
    // Ids dispatched or accepted outside the menu selectors.
    ids.insert(codex::SOL_MODEL);
    ids.extend(kiro::QUALIFIED_KIRO_MODELS);
    ids.extend(
        boss_engine_driver::opencode::openrouter_models::ALL_MODELS
            .iter()
            .copied(),
    );
    ids.extend(agy::catalogue_families());
    // A bare family alias (`opus`) names no version; every versioned id is
    // hyphenated.
    ids.retain(|id| id.contains('-'));
    ids
}

#[test]
fn every_configured_model_has_a_price_or_a_reason() {
    let exempt: BTreeSet<&str> = UNPRICED.iter().map(|(model, _)| *model).collect();
    let missing: Vec<_> = configured_models()
        .into_iter()
        .filter(|model| price_for_model(model).is_none() && !exempt.contains(model))
        .collect();
    assert!(
        missing.is_empty(),
        "no price row for {missing:?}; add one to MODEL_PRICING from the provider's published page, \
         or list it in UNPRICED with a reason"
    );
}

#[test]
fn unpriced_entries_are_still_configured_and_still_unpriced() {
    let configured = configured_models();
    for (model, reason) in UNPRICED {
        assert!(configured.contains(model), "{model} is no longer configured; drop it");
        assert!(price_for_model(model).is_none(), "{model} is priced now; drop it");
        assert!(!reason.is_empty(), "{model} needs a reason");
    }
}
