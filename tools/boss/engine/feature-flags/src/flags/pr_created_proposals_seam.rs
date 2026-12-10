use crate::FeatureFlagSpec;

pub const RANK: u32 = 220;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "pr_created_proposals_seam",
    description: "Read the pr_created worker_proposals row before falling back to the legacy \
             hook-observed StagedPrUrlCache / driver-final-message-prose / cold gh pr list --head \
             reconstruction ladder in on_stop_inner / recheck_for_pr. When on, an execution that already \
             carries an Applied pr_created proposal (submitted via `boss propose pr-created --url ...`, \
             run after the worker's `cube pr create`/`cube pr update` terminal action) finalizes straight \
             from that proposal's URL after independently re-verifying that the PR head ref matches the \
             execution's expected branch (or, for a revision, that it matches the chain-root binding). If \
             that check fails, it falls back to the legacy ladder; otherwise the durable row replaces the \
             in-memory staging cache between the worker's push and this Stop. When no such proposal \
             exists, the legacy ladder still runs exactly as before, and every time it finalizes via that \
             ladder instead of the proposal the worker_proposals.fallback_hit.pr_created counter \
             increments and a WARN logs — \
             the counter is this seam's explicit exit criterion for eventually deleting the staging-cache \
             / cold-reconstruction fallback. The PROBE_NO_PR re-prompt is unaffected either way — it \
             handles \"no PR exists at all\", which no declaration can fix. DEFAULT OFF: enable after the \
             proposal path is validated in staging. Kill switch: set false to restore \
             the pre-migration staging-cache/cold-reconstruction-only behavior exactly, prompt included.",
    category: "completion",
    default_enabled: false,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use crate::tests::make_store;
    use tempfile::TempDir;

    #[test]
    fn pr_created_proposals_seam_defaults_off_and_can_be_enabled() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(
            !store.is_enabled("pr_created_proposals_seam"),
            "pr_created_proposals_seam must default disabled"
        );
        let snap = store.snapshot_all(None);
        let seam = snap
            .iter()
            .find(|s| s.name == "pr_created_proposals_seam")
            .expect("pr_created_proposals_seam must be in registry");
        assert!(!seam.default_enabled);
        assert_eq!(seam.category, "completion");

        store.set("pr_created_proposals_seam", true).unwrap();
        assert!(store.is_enabled("pr_created_proposals_seam"));
        let store2 = make_store(&tmp);
        store2.load().unwrap();
        assert!(store2.is_enabled("pr_created_proposals_seam"));
    }
}
