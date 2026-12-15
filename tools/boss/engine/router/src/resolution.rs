use boss_engine_driver::{DriverRegistry, ModelMenu};
use boss_engine_effort::{
    PoolModelTier, ReviewSpawnRole, SpawnConfig, SpawnResolutionError, SpawnResolutionInput, resolve_spawn_config_in,
    review_role_defaults, sol,
};
use boss_protocol::{ReviewBatchPhase, ReviewModelTier, TaskKind};

use crate::{Choice, OverlayRecord, PinSource, PinTarget, Rejection, RouteRequest, Tier, TierRule, WorkClass};

pub(crate) fn tier(request: &RouteRequest, rule: TierRule) -> Tier {
    match rule {
        TierRule::Row => {
            let reasoning = if request.work.class() == WorkClass::AutomationTriage {
                Some(boss_engine_effort::AUTOMATION_TRIAGE_REASONING)
            } else {
                request.signals.reasoning
            };
            if boss_engine_effort::is_design_or_investigation_tier(Some(&request.work.task_kind), reasoning) {
                Tier::DesignInvestigation
            } else if reasoning.is_some() {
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
    let mut product_default_model = request
        .product_default_model
        .as_deref()
        .map(str::trim)
        .filter(|model| !model.is_empty());
    for pin in &request.pins {
        match (&pin.source, &pin.target) {
            (_, PinTarget::Driver(pinned)) if pinned != driver => {
                return Err((Rejection::OwnerPin, format!("pinned to {pinned}")));
            }
            (PinSource::ProductDefault, PinTarget::Model(model)) => {
                let model = model.trim();
                if model.is_empty() {
                    continue;
                }
                if product_default_model.is_some_and(|previous| previous != model) {
                    return Err((Rejection::OwnerPin, "conflicting product default models".into()));
                }
                product_default_model = Some(model);
            }
            (_, PinTarget::Model(model)) => {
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
    let role_defaults = review_spawn_role(rule).map(review_role_defaults);
    let role_model = match rule {
        TierRule::ReviewProfile => {
            let profile = request.review_profile.ok_or((
                Rejection::MissingReviewProfile,
                "review classification is required".into(),
            ))?;
            Some(
                sol::review_member_model(driver, ReviewBatchPhase::PreMerge, profile)
                    .unwrap_or_else(|| (menu.review_model_for_tier)(profile.model_tier())),
            )
        }
        _ => role_defaults.and_then(|defaults| {
            defaults
                .fixed_model
                .or_else(|| defaults.model_tier.map(menu.review_model_for_tier))
        }),
    };
    if rule == TierRule::ReviewGuide && model_pin.is_some_and(|model| Some(model.as_str()) != role_model) {
        return Err((
            Rejection::OwnerPin,
            "model pin conflicts with the enforced review guide profile".into(),
        ));
    }
    // An unclassified document row can otherwise fall through the legacy
    // resolver's kind floor, which does not enforce dedicated-tier eligibility.
    // DesignPostmortem reuses ProjectDesign dispatch but is ordinary-tier work.
    if matches!(request.work.class(), WorkClass::Design | WorkClass::Investigation)
        && request.work.task_kind != TaskKind::DesignPostmortem
        && model_pin.is_none()
        && menu.design_investigation_model.is_none()
    {
        return Err((
            Rejection::PendingTierQualification,
            "driver has no qualified document tier".into(),
        ));
    }
    let is_triage = request.work.class() == WorkClass::AutomationTriage;
    if is_triage {
        product_default_model = None;
    }
    let (effort, reasoning) = if is_triage {
        let (effort, reasoning) = boss_engine_effort::automation_triage_model_defaults();
        (Some(effort), Some(reasoning))
    } else {
        let effort = match role_defaults {
            Some(defaults) => defaults.fixed_effort.or(request.review_effort),
            None => request.signals.effort_level,
        };
        (effort, request.signals.reasoning)
    };
    let mut input = SpawnResolutionInput::builder()
        .task_driver(driver)
        .execution_kind(&request.work.execution_kind)
        .created_via(&request.work.created_via)
        .kind(&request.work.task_kind)
        .maybe_effort_level(effort)
        .maybe_reasoning(reasoning)
        .maybe_product_default_model(product_default_model)
        .maybe_model_override(model_pin.map(String::as_str).or(role_model))
        .maybe_pool_model_override(match rule {
            TierRule::Strong => Some(PoolModelTier::Strong),
            TierRule::Standard => Some(PoolModelTier::Standard),
            _ => None,
        })
        .design_reasoning_effort_xhigh(request.design_reasoning_effort_xhigh && role_defaults.is_none())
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
    if let Some(defaults) = role_defaults {
        defaults.apply_effort_source(&mut config);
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

fn review_spawn_role(rule: TierRule) -> Option<ReviewSpawnRole> {
    match rule {
        TierRule::ReviewProfile => Some(ReviewSpawnRole::Member),
        TierRule::ReviewSolo => Some(ReviewSpawnRole::Solo),
        TierRule::ReviewSupervisor => Some(ReviewSpawnRole::Supervisor),
        TierRule::ReviewPostMerge => Some(ReviewSpawnRole::PostMerge),
        TierRule::ReviewGuide => Some(ReviewSpawnRole::Guide),
        TierRule::Row | TierRule::Standard | TierRule::Strong => None,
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
