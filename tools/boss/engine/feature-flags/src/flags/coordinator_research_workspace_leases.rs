use crate::FeatureFlagSpec;

pub const COORDINATOR_RESEARCH_WORKSPACE_LEASES_FLAG: &str = "coordinator_research_workspace_leases";
pub const RANK: u32 = 470;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: COORDINATOR_RESEARCH_WORKSPACE_LEASES_FLAG,
    description: "Lease coordinator research workspaces through the engine (`bossctl workspace lease`). Default on. Disable to refuse new engine-mediated leases; the refusal tells the research subagent to use `cube workspace lease` directly, as before, so it takes effect in running sessions. Releasing an already recorded lease stays allowed.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
