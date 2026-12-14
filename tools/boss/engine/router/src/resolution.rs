use boss_engine_driver::{DriverRegistry, ModelMenu};
use boss_engine_effort::{
    PoolModelTier, SpawnConfig, SpawnResolutionError, SpawnResolutionInput, resolve_spawn_config_in,
};
use boss_protocol::{EffortLevel, ReviewModelTier};

use crate::{Choice, OverlayRecord, PinTarget, Rejection, RouteRequest, Tier, TierRule, WorkClass};

pub(crate) fn tier(request: &RouteRequest, rule: TierRule) -> Tier {
    match rule {
        TierRule::Row => {
            if boss_engine_effort::is_design_or_investigation_tier(
                Some(&request.work.task_kind),
                request.signals.reasoning,
            ) {
                Tier::DesignInvestigation
            } else if request.signals.reasoning.is_some() {
                Tier::Standard
            } else {
                Tier::Legacy
            }
        }
        TierRule::Standard | TierRule::ReviewSupervisor => Tier::Standard,
        TierRule::Strong | TierRule::ReviewGuide => Tier::Strong,
        TierRule::ReviewSolo => Tier::ReviewFast,
        TierRule::ReviewPostMerge => Tier::ReviewStrong,
        TierRule::ReviewProfile => match request.review_profile.map(|p| p.model_tier()) {
            Some(ReviewModelTier::Fast) => Tier::ReviewFast,
            Some(ReviewModelTier::Balanced) => Tier::ReviewBalanced,
            Some(ReviewModelTier::Strong) | None => Tier::ReviewStrong,
        },
    }
}

pub(crate) fn resolve(
    request: &RouteRequest,
    driver: &str,
    menu: &ModelMenu,
    rule: TierRule,
    registry: &DriverRegistry,
    overlays: &mut [OverlayRecord],
) -> Result<SpawnConfig, (Rejection, String)> {
    let mut model_pin = None;
    for pin in &request.pins {
        match &pin.target {
            PinTarget::Driver(pinned) if pinned != driver => {
                return Err((Rejection::OwnerPin, format!("pinned to {pinned}")));
            }
            PinTarget::Model(model) => {
                if model.trim().is_empty() {
                    return Err((Rejection::OwnerPin, "model pin is empty".into()));
                }
                if model_pin.is_some_and(|previous| previous != model) {
                    return Err((Rejection::OwnerPin, "conflicting model pins".into()));
                }
                model_pin = Some(model);
            }
            _ => {}
        }
    }
    let review_tier = match rule {
        TierRule::ReviewProfile => Some(
            request
                .review_profile
                .ok_or((
                    Rejection::MissingReviewProfile,
                    "review classification is required".into(),
                ))?
                .model_tier(),
        ),
        TierRule::ReviewSolo => Some(ReviewModelTier::Fast),
        TierRule::ReviewSupervisor => Some(ReviewModelTier::Balanced),
        TierRule::ReviewPostMerge => Some(ReviewModelTier::Strong),
        _ => None,
    };
    let role_model = review_tier
        .map(|tier| (menu.review_model_for_tier)(tier))
        .or_else(|| (rule == TierRule::ReviewGuide).then_some(boss_engine_driver::codex::ASTRA_MODEL));
    if rule == TierRule::ReviewGuide && model_pin.is_some_and(|model| Some(model.as_str()) != role_model) {
        return Err((
            Rejection::OwnerPin,
            "model pin conflicts with the enforced review guide profile".into(),
        ));
    }
    // An unclassified document row can otherwise fall through the legacy
    // resolver's kind floor, which does not enforce dedicated-tier eligibility.
    if matches!(request.work.class(), WorkClass::Design | WorkClass::Investigation)
        && model_pin.is_none()
        && menu.design_investigation_model.is_none()
    {
        return Err((
            Rejection::PendingTierQualification,
            "driver has no qualified document tier".into(),
        ));
    }
    let effort = match rule {
        TierRule::ReviewGuide => Some(EffortLevel::Small),
        TierRule::ReviewSolo | TierRule::ReviewPostMerge => Some(EffortLevel::Medium),
        TierRule::ReviewProfile | TierRule::ReviewSupervisor => request.review_effort,
        _ => request.signals.effort_level,
    };
    let mut input = SpawnResolutionInput::builder()
        .task_driver(driver)
        .execution_kind(&request.work.execution_kind)
        .created_via(&request.work.created_via)
        .kind(&request.work.task_kind)
        .maybe_effort_level(effort)
        .maybe_reasoning(request.signals.reasoning)
        .maybe_product_default_model(request.product_default_model.as_deref())
        .maybe_model_override(model_pin.map(String::as_str).or(role_model))
        .maybe_pool_model_override(match rule {
            TierRule::Strong => Some(PoolModelTier::Strong),
            TierRule::Standard => Some(PoolModelTier::Standard),
            _ => None,
        })
        .design_reasoning_effort_xhigh(request.design_reasoning_effort_xhigh)
        .build();
    let mut config = resolve_spawn_config_in(registry, &input).map_err(refusal)?;
    for (overlay, record) in request.overlays.iter().zip(overlays) {
        overlay.apply(
            driver,
            request.work.class(),
            (menu.review_model_for_tier)(ReviewModelTier::Balanced),
            model_pin.is_some(),
            &mut input,
        );
        let updated = resolve_spawn_config_in(registry, &input).map_err(refusal)?;
        if config.model != updated.model || config.effort_value != updated.effort_value {
            record.effective.push(choice(&updated));
        }
        config = updated;
    }
    Ok(config)
}

pub(crate) fn choice(config: &SpawnConfig) -> Choice {
    Choice {
        driver: config.driver.clone(),
        model: config.model.clone(),
        effort: config.effort_value.map(str::to_owned),
    }
}

fn refusal(error: SpawnResolutionError) -> (Rejection, String) {
    let reason = error.to_string();
    let rejection = match error {
        SpawnResolutionError::IneligibleDesignInvestigationDriver { .. } => Rejection::PendingTierQualification,
        SpawnResolutionError::UnknownDriver(_) => Rejection::UnknownDriver,
        SpawnResolutionError::IncompatibleModel { .. } | SpawnResolutionError::UnsupportedExplicitEffort { .. } => {
            Rejection::ModelResolution
        }
    };
    (rejection, reason)
}
