use crate::FeatureFlagSpec;

pub const TERMINAL_RUN_CLOSURE_FLAG: &str = "terminal_run_closure";
pub const RANK: u32 = 1001;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: TERMINAL_RUN_CLOSURE_FLAG,
    description: "Close runs when quota-held reviewers or obsolete remediation executions are cancelled, and repair historical active rows once at startup. Off preserves prior settlement behavior; committed repairs are retained.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
