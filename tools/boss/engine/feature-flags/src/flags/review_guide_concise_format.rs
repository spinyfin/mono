use crate::FeatureFlagSpec;

/// Kill switch for the short review-guide format. Off restores the previous
/// prompts and source rendering on both generation paths, and skips the
/// verdict and concrete change-reference checks that only the short prompts ask for.
pub const REVIEW_GUIDE_CONCISE_FORMAT_FLAG: &str = "review_guide_concise_format";

pub const RANK: u32 = 348;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: REVIEW_GUIDE_CONCISE_FORMAT_FLAG,
    description: "Write review guides in the short format (Orientation, one-line problems and fixes, core implementation, behavioural evidence only, with length limits) and send the generator less input. Applies to agent-session and single-call guides. Turning it off restores the previous format for guides generated afterwards, skips the performance verdict and concrete change-reference checks, and does not rewrite published guides.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::store;

    #[test]
    fn concise_review_guides_are_on_until_switched_off() {
        let (_tmp, store) = store();
        assert!(store.is_enabled(REVIEW_GUIDE_CONCISE_FORMAT_FLAG));
        store.set(REVIEW_GUIDE_CONCISE_FORMAT_FLAG, false).unwrap();
        assert!(!store.is_enabled(REVIEW_GUIDE_CONCISE_FORMAT_FLAG));
    }
}
