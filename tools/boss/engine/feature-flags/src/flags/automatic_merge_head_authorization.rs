use crate::FeatureFlagSpec;

pub const AUTOMATIC_MERGE_HEAD_AUTHORIZATION_FLAG: &str = "automatic_merge_head_authorization";
pub const RANK: u32 = 1007;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: AUTOMATIC_MERGE_HEAD_AUTHORIZATION_FLAG,
    description: "Enable publication and reconciliation of the per-head automatic-merge authorization status on GitHub. Turning this off stops authorization status writes; automatic admission must remain closed for backends that require this gate. Human merge requests are unaffected.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
