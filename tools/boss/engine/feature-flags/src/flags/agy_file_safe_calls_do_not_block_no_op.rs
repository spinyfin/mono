use crate::FeatureFlagSpec;

pub const AGY_FILE_SAFE_CALLS_DO_NOT_BLOCK_NO_OP_FLAG: &str = "agy_file_safe_calls_do_not_block_no_op";

pub const RANK: u32 = 1000;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: AGY_FILE_SAFE_CALLS_DO_NOT_BLOCK_NO_OP_FLAG,
    description: "An Antigravity call that cannot change files (schedule, search_web, file reads and the like) \
                  and has no completion does not make the engine refuse the worker's no-changes-needed \
                  declaration. Shell commands and every other tool still do. OFF restores refusal for any \
                  call without a completion.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
