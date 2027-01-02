use crate::FeatureFlagSpec;

pub const AGENT_BAZEL_CONFIG_FLAG: &str = "agent_bazel_config";
pub const RANK: u32 = 1002;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: AGENT_BAZEL_CONFIG_FLAG,
    description: "When the engine spawns a worker in a checkout whose `.bazelrc` imports `.boss-agent.bazelrc`, write `common --config=agent` to that file so the worker's Bazel runs are quiet (no progress lines) and use the same Rust action-key flags as macOS CI (`--config=ci-strip`, pipelined compilation). Workers compile darwin_arm64 and reuse macOS CI's remote cache; Linux CI leaves pipelining off. Turn off to stop writing the file and remove a stale one at the next worker spawn; already-running workers keep the file until their next spawn. DEFAULT ON. Human checkouts are never affected.",
    category: "worker-isolation",
    default_enabled: true,
    capability_id: None,
};
