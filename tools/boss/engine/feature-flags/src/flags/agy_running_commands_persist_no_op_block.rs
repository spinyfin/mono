use crate::FeatureFlagSpec;

pub const AGY_RUNNING_COMMANDS_PERSIST_NO_OP_BLOCK_FLAG: &str = "agy_running_commands_persist_no_op_block";

pub const RANK: u32 = 1000;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: AGY_RUNNING_COMMANDS_PERSIST_NO_OP_BLOCK_FLAG,
    description: "An Antigravity `run_command` that started without a guard denial (`PostToolUseFailure`) \
                  and has no `PostToolUse` yet keeps blocking `no-changes-needed` declarations across idle \
                  boundaries until a matching `PostToolUse` resolves it. Denied calls still clear after one \
                  refusal. OFF restores read-and-clear for running commands as well.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
