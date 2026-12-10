use crate::FeatureFlagSpec;

/// Master switch for just-in-time merge-conflict resolution. See the
/// registry entry for the behaviour it gates.
pub const CONFLICT_RESOLUTION_DEFERRAL_FLAG: &str = "conflict_resolution_deferral";

/// Restricts [`CONFLICT_RESOLUTION_DEFERRAL_FLAG`] to the treatment arm of
/// the PR-number-parity experiment. See the registry entry.
pub const CONFLICT_RESOLUTION_DEFERRAL_AB_SPLIT_FLAG: &str = "conflict_resolution_deferral_ab_split";

pub const RANK: u32 = 250;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: CONFLICT_RESOLUTION_DEFERRAL_FLAG,
    description: "Resolve merge conflicts just in time (tools/boss/docs/conflict-resolution-deferral.md; \
             investigation: docs/investigations/merge-conflict-sources-and-remedies.md, idea E4). When on, a \
             conflict detected on a PR nobody has asked to merge is recorded in the `conflict_resolutions` ledger \
             as `deferred` and shown on the card as conflicted with its resolution waiting for a merge request, \
             but no rebase, resolver or agent runs for it. The deferred conflict is resolved through the normal \
             ladder and push gate once a merge is requested for the PR or a human asks for it; it is never \
             dropped and the PR is never reported clean while GitHub says it conflicts. Which PRs this applies to is decided \
             by `conflict_resolution_deferral_ab_split`. DEFAULT OFF: every conflict is resolved on detection. \
             Kill switch: set false and every deferred conflict is released to the normal resolution path on the \
             next merge-poller pass.",
    category: "conflict",
    default_enabled: false,
    capability_id: None,
};

pub const COMPANIONS: &[(u32, FeatureFlagSpec)] = &[(
    260,
    FeatureFlagSpec {
        name: CONFLICT_RESOLUTION_DEFERRAL_AB_SPLIT_FLAG,
        description: "Run `conflict_resolution_deferral` as an A/B experiment split by PR-number parity \
             (investigation: docs/investigations/merge-conflict-sources-and-remedies.md, experiment 5). When on, \
             only odd-numbered PRs are deferred (treatment arm); even-numbered PRs, and PRs whose number cannot \
             be read, are resolved on detection (control arm). Each ledger row records the arm it was assigned, \
             so the arms can be compared on resolutions per merged PR, time from merge request to merge, and \
             how often a deferred conflict needed a human. Has no effect while `conflict_resolution_deferral` \
             is off. DEFAULT ON, so enabling deferral starts the experiment; set false to defer every PR.",
        category: "conflict",
        default_enabled: true,
        capability_id: None,
    },
)];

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
        // The split defaults on so that enabling deferral starts the experiment.
        assert!(store.is_enabled(CONFLICT_RESOLUTION_DEFERRAL_AB_SPLIT_FLAG));
        for pr_number in [None, Some(1), Some(2), Some(3559), Some(3560)] {
            let arm = store.conflict_deferral_arm(pr_number);
            assert_eq!(arm, ConflictDeferralArm::Off, "pr {pr_number:?}");
            assert!(!arm.defers());
            assert_eq!(arm.ledger_label(), None);
        }
    }

    #[test]
    fn conflict_deferral_splits_by_pr_number_parity() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        store.set(CONFLICT_RESOLUTION_DEFERRAL_FLAG, true).unwrap();

        for odd in [1, 3559, 100_001] {
            let arm = store.conflict_deferral_arm(Some(odd));
            assert_eq!(arm, ConflictDeferralArm::Deferred, "pr {odd}");
            assert!(arm.defers());
            assert_eq!(arm.ledger_label(), Some("deferred"));
        }
        for even in [0, 2, 3560] {
            let arm = store.conflict_deferral_arm(Some(even));
            assert_eq!(arm, ConflictDeferralArm::Control, "pr {even}");
            assert!(!arm.defers());
            assert_eq!(arm.ledger_label(), Some("control"));
        }
        // A PR the experiment cannot classify keeps the established behaviour.
        assert_eq!(store.conflict_deferral_arm(None), ConflictDeferralArm::Control);
    }

    #[test]
    fn conflict_deferral_without_the_split_defers_every_pr() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        store.set(CONFLICT_RESOLUTION_DEFERRAL_FLAG, true).unwrap();
        store.set(CONFLICT_RESOLUTION_DEFERRAL_AB_SPLIT_FLAG, false).unwrap();
        for pr_number in [None, Some(2), Some(3559), Some(3560)] {
            assert_eq!(
                store.conflict_deferral_arm(pr_number),
                ConflictDeferralArm::Deferred,
                "pr {pr_number:?}"
            );
        }
    }

    #[test]
    fn conflict_deferral_split_alone_changes_nothing() {
        // The split only chooses among PRs once deferral itself is on.
        assert_eq!(
            ConflictDeferralArm::assign(false, true, Some(3559)),
            ConflictDeferralArm::Off
        );
        assert_eq!(
            ConflictDeferralArm::assign(false, false, Some(3559)),
            ConflictDeferralArm::Off
        );
    }
}
