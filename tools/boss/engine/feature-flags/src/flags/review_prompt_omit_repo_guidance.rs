use crate::FeatureFlagSpec;

/// Kill switch for leaving the repo's `BOSS.md` out of `pr_review` and
/// `pr_review_guide` prompts. Off puts the block back in both.
pub const REVIEW_PROMPT_OMIT_REPO_GUIDANCE_FLAG: &str = "review_prompt_omit_repo_guidance";

pub const RANK: u32 = 349;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: REVIEW_PROMPT_OMIT_REPO_GUIDANCE_FLAG,
    description: "Leave the repo's BOSS.md out of PR-review and review-guide prompts, which only read code. Implementation prompts carry it either way. Turning it off puts the file back into review prompts composed afterwards.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
