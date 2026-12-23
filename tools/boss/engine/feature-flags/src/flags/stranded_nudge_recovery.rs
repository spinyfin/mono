use crate::FeatureFlagSpec;

pub const RANK: u32 = 1000;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "stranded_nudge_recovery",
    description: "Never leave an idle worker waiting for a nudge that nothing will send. Build-wait wording is matched in the final assistant message only; a build-wait hold is recorded durably and rechecked by the merge poller, so its time limit expires without another Stop and across an engine restart; and the message telling a worker its done report was refused carries the reason and is not held back by build-wait or background-process suppression. Off restores the previous behaviour.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
