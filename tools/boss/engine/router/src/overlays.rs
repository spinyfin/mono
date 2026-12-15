//! Callers perform arm assignment and flag/lane/first-driver eligibility.
//! Only explicitly declared route effects are interpreted here.

use boss_engine_effort::SpawnResolutionInput;
use boss_protocol::{EffortLevel, ExecutionKind, ReasoningMode};
use serde::{Deserialize, Serialize};

use crate::{Choice, WorkClass};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Arm {
    Control,
    Treatment,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteEffect {
    InvestigationRouting,
    CiFixEffortStepDown,
    PostMergeBalanced,
    CodexReasoningEffortStepDown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeclaredOverlay {
    pub key: String,
    pub arm: Arm,
    /// None explicitly represents an experiment with no routing effect.
    pub effect: Option<RouteEffect>,
    /// Eligibility frozen by admission; an empty list applies to no driver.
    pub eligible_drivers: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverlayRecord {
    pub key: String,
    pub arm: Arm,
    pub effect: Option<RouteEffect>,
    /// Only effective changes, after precedence and driver-specific clamping.
    pub effective: Vec<Choice>,
}

impl DeclaredOverlay {
    pub(crate) fn record(&self) -> OverlayRecord {
        OverlayRecord {
            key: self.key.clone(),
            arm: self.arm,
            effect: self.effect,
            effective: vec![],
        }
    }

    pub(crate) fn apply<'a>(
        &self,
        driver: &str,
        class: WorkClass,
        balanced_model: &'a str,
        owner_model: bool,
        input: &mut SpawnResolutionInput<'a>,
    ) {
        if self.arm != Arm::Treatment || !self.eligible_drivers.iter().any(|d| d == driver) {
            return;
        }
        match self.effect {
            Some(RouteEffect::InvestigationRouting) => input.investigation_routing = true,
            Some(RouteEffect::CiFixEffortStepDown)
                if matches!(input.execution_kind, Some(ExecutionKind::RevisionImplementation))
                    && input
                        .created_via
                        .is_some_and(|via| via.starts_with(boss_protocol::CREATED_VIA_CI_FIX_PREFIX))
                    && input.reasoning == Some(ReasoningMode::Standard) =>
            {
                input.effort_level = input.effort_level.map(|effort| match effort {
                    EffortLevel::Trivial | EffortLevel::Small => effort,
                    EffortLevel::Medium => EffortLevel::Small,
                    EffortLevel::Large => EffortLevel::Medium,
                    EffortLevel::Max => EffortLevel::Large,
                });
            }
            Some(RouteEffect::PostMergeBalanced)
                if class == WorkClass::ReviewPostMerge && driver == "claude" && !owner_model =>
            {
                input.model_override = Some(balanced_model);
            }
            Some(RouteEffect::CodexReasoningEffortStepDown) => input.codex_reasoning_effort = true,
            _ => {}
        }
    }
}
