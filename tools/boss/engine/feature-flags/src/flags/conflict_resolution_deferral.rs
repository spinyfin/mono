use crate::*;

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

pub const COMPANIONS: &[(u32, FeatureFlagSpec)] = &[
(260, FeatureFlagSpec {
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
        }),
];
