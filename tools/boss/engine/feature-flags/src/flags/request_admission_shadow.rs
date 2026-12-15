use crate::FeatureFlagSpec;

pub const REQUEST_ADMISSION_SHADOW_FLAG: &str = "request_admission_shadow";
pub const RANK: u32 = 470;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: REQUEST_ADMISSION_SHADOW_FLAG,
    description: "Store typed request fields and observational content findings beside owner questions. Default on. Turning this off stops recording request metadata; existing card validation and owner-visible wording remain unchanged. This switch never enables enforcement of the new content lints.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
