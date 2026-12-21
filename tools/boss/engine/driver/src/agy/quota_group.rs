//! Separate model menus over the same Antigravity harness.

use crate::{DriverDescriptor, ModelMenu};

use super::{AGY_DESCRIPTOR, AGY_LEGACY_DESCRIPTOR, model_menu, model_menu_3p};

/// Provider allowance selected by an Antigravity driver instance.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AgyQuotaGroup {
    #[default]
    Gemini,
    ThirdParty,
}

impl AgyQuotaGroup {
    pub(super) fn descriptor(self) -> &'static DriverDescriptor {
        match self {
            Self::Gemini if crate::agy_helium_default_enabled() => &AGY_DESCRIPTOR,
            Self::Gemini => &AGY_LEGACY_DESCRIPTOR,
            Self::ThirdParty => &AGY_3P_DESCRIPTOR,
        }
    }
}

// Registered in `DriverRegistry::default` as the `agy-3p` traffic share.
static AGY_3P_DESCRIPTOR: DriverDescriptor = DriverDescriptor {
    name: boss_protocol::DRIVER_SLUG_AGY_3P,
    label: boss_protocol::DRIVER_LABEL_AGY_3P,
    model_menu: ModelMenu {
        resolve_model_effort: Some(model_menu_3p::resolve_model_effort),
        work_type_policy: None,
        engine_default: model_menu_3p::SONNET,
        effort_value_for_level: model_menu_3p::effort_value_for_level,
        default_model_for_level: model_menu_3p::default_model_for_level,
        model_for_reasoning: model_menu_3p::model_for_reasoning,
        review_model_for_tier: model_menu_3p::review_model_for_tier,
        design_investigation_model: None,
        investigation_routing: None,
        prompt_addendum_for_level: model_menu::prompt_addendum_for_level,
        model_requires_auto_permissions: model_menu::model_requires_auto_permissions,
        model_belongs_to_driver: model_menu_3p::model_belongs_to_driver,
    },
    ..AGY_DESCRIPTOR
};
