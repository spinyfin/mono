use crate::FeatureFlagSpec;

pub const AGY_OVERFLOW_OUTPUT_READS_FLAG: &str = "agy_overflow_output_reads";
pub const RANK: u32 = 1042;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: AGY_OVERFLOW_OUTPUT_READS_FLAG,
    description: "Let a local Antigravity worker read the full copy of its own truncated tool output, which is stored under the Boss data directory. The native settings stop denying reads of the whole data directory and instead deny its fixed state files; the authorization hook still refuses every other path there. Turn off to restore the directory-wide native read deny for newly spawned runs, without a restart.",
    category: "workers",
    default_enabled: true,
    capability_id: None,
};
