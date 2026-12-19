use crate::FeatureFlagSpec;

/// Master switch for just-in-time merge-conflict resolution. See the
/// registry entry for the behaviour it gates.
pub const CONFLICT_RESOLUTION_DEFERRAL_FLAG: &str = "conflict_resolution_deferral";

pub const RANK: u32 = 250;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: CONFLICT_RESOLUTION_DEFERRAL_FLAG,
    description: "Resolve merge conflicts just in time (tools/boss/docs/conflict-resolution-deferral.md; \
             investigation: docs/investigations/merge-conflict-sources-and-remedies.md, idea E4). When on, a \
             conflict detected on a PR nobody has asked to merge is recorded in the `conflict_resolutions` ledger \
             as `deferred` and shown on the card as conflicted with its resolution waiting for a merge request, \
             but no rebase, resolver or agent runs for it. The deferred conflict is resolved through the normal \
             ladder and push gate once a merge is requested for the PR or a human asks for it; it is never \
             dropped and the PR is never reported clean while GitHub says it conflicts. Every PR is deferred while it is on. DEFAULT OFF: every conflict is resolved on detection. \
             Kill switch: set false and every deferred conflict is released to the normal resolution path on the \
             next merge-poller pass.",
    category: "conflict",
    default_enabled: false,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use crate::tests::make_store;
    use crate::*;
    use tempfile::TempDir;

    #[test]
    fn conflict_deferral_is_off_by_default_for_every_pr() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(!store.is_enabled(CONFLICT_RESOLUTION_DEFERRAL_FLAG));
        let arm = store.conflict_deferral_arm();
        assert_eq!(arm, ConflictDeferralArm::Off);
        assert!(!arm.defers());
        assert_eq!(arm.ledger_label(), None);
    }

    #[test]
    fn conflict_deferral_defers_every_pr_when_enabled() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        store.set(CONFLICT_RESOLUTION_DEFERRAL_FLAG, true).unwrap();
        let arm = store.conflict_deferral_arm();
        assert_eq!(arm, ConflictDeferralArm::Deferred);
        assert!(arm.defers());
        assert_eq!(arm.ledger_label(), Some("deferred"));
    }
}
