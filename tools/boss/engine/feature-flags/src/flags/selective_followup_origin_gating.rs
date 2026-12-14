// Feature flag `selective_followup_origin_gating`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Stable key for selective follow-up origin-dependency gating.
pub const SELECTIVE_FOLLOWUP_ORIGIN_GATING_FLAG: &str = "selective_followup_origin_gating";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 468;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: SELECTIVE_FOLLOWUP_ORIGIN_GATING_FLAG,
    description: "Create a `blocks` dependency edge (or cross-product source-PR hold) from an \
         accepted follow-up proposal to its unfinished originating work item only when the \
         follow-up explicitly sets `depends_on_origin` (and never when doing so would form a \
         cycle in the blocking chain with an existing CI-fix or blocker relationship, recording \
         an audit entry when skipped). Independent follow-ups and `main` fixes default to no \
         edge. DEFAULT ON. Kill switch: set false to restore legacy unconditional origin gating \
         for all accepted follow-ups from unfinished origins.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use crate::tests::make_store;
    use tempfile::TempDir;

    #[test]
    fn selective_followup_origin_gating_defaults_on_and_can_be_disabled() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(
            store.is_enabled(super::SELECTIVE_FOLLOWUP_ORIGIN_GATING_FLAG),
            "selective_followup_origin_gating must default enabled"
        );
        store.set(super::SELECTIVE_FOLLOWUP_ORIGIN_GATING_FLAG, false).unwrap();
        assert!(!store.is_enabled(super::SELECTIVE_FOLLOWUP_ORIGIN_GATING_FLAG));
        let store2 = make_store(&tmp);
        store2.load().unwrap();
        assert!(!store2.is_enabled(super::SELECTIVE_FOLLOWUP_ORIGIN_GATING_FLAG));
    }
}
