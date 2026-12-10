// Feature flag `followup_proposals_seam`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 180;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "followup_proposals_seam",
    description: "Count worker_proposals.fallback_hit.followup_task when completion reads a follow-up from the structured-output artifact that no proposal covered. Counting also requires worker_proposals. Follow-up proposal guidance and submission are unconditional; this flag does not control fallback ingestion. Transcript FOLLOWUPS blocks and the LLM extraction backstop are not used.",
    category: "attentions",
    default_enabled: false,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use crate::tests::make_store;
    use tempfile::TempDir;

    #[test]
    fn followup_proposals_seam_defaults_off_and_can_be_enabled() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(
            !store.is_enabled("followup_proposals_seam"),
            "followup_proposals_seam must default disabled"
        );
        let snap = store.snapshot_all(None);
        let seam = snap
            .iter()
            .find(|s| s.name == "followup_proposals_seam")
            .expect("followup_proposals_seam must be in registry");
        assert!(!seam.default_enabled);
        assert_eq!(seam.category, "attentions");

        store.set("followup_proposals_seam", true).unwrap();
        assert!(store.is_enabled("followup_proposals_seam"));
        let store2 = make_store(&tmp);
        store2.load().unwrap();
        assert!(store2.is_enabled("followup_proposals_seam"));
    }
}
