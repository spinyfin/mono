import SwiftUI

// ===========================================================================
// Metadata badge strip (priority / effort / project / dependency, …).
//
// Equatable over its own slice of [[WorkCardSnapshot]]. Action closures
// stay outside `==` so handler-identity churn does not force a re-layout
// of the strip (design entry 9; same closure rule as `WorkBoardCardView`).
// ===========================================================================

/// Inputs the badge strip paints. Presence booleans + the small values
/// each chip needs; closures are on the view, not the slice.
struct WorkBoardCardBadgeStripSlice: Equatable {
    let showsHighPriorityChip: Bool
    let showsCriticalPriorityChip: Bool
    let showsEffortChip: Bool
    let effortLevel: String?
    let showsReasoningChip: Bool
    let showsDeferredBadge: Bool
    let showsHumanDrivenBadge: Bool
    let showsProjectBadge: Bool
    let projectName: String?
    let blockedBadgeText: String?
    let blockedBadgeTooltip: String?
    let blockedBadgeHasMoreInfo: Bool
    let isDependencyBlockedBadge: Bool
    let showsAutoBlockedChain: Bool
    let autoBlockTooltip: String
    let showsRepoChip: Bool
    let repoChip: RepoChipPresentation?
    let showsAutomationBadge: Bool
    let showsPlannerStagedBadge: Bool
    let showsExternalRefLink: Bool
    let externalRefLink: ExternalRefLinkPresentation?
    let showsDesignDocAffordance: Bool
    let designDocPresentation: ProjectDesignDocAffordancePresentation?
    let reviewGuidePresentation: ReviewGuideCardPresentation?
    let showsAttachmentsAffordance: Bool
    let showsTerminalButton: Bool
    let terminalTooltip: String
    let showsMergeWhenReady: Bool
    let showsDeferredScopeBadge: Bool
    let deferredScopeItems: [DeferredScopeAttention]
    let deferredScopeActionInFlightIDs: Set<String>

    init(snapshot: WorkCardSnapshot) {
        self.showsHighPriorityChip = snapshot.showsHighPriorityChip
        self.showsCriticalPriorityChip = snapshot.showsCriticalPriorityChip
        self.showsEffortChip = snapshot.showsEffortChip
        self.effortLevel = snapshot.effortLevel
        self.showsReasoningChip = snapshot.showsReasoningChip
        self.showsDeferredBadge = snapshot.showsDeferredBadge
        self.showsHumanDrivenBadge = snapshot.showsHumanDrivenBadge
        self.showsProjectBadge = snapshot.showsProjectBadge
        self.projectName = snapshot.projectName
        self.blockedBadgeText = snapshot.blockedBadgeText
        self.blockedBadgeTooltip = snapshot.blockedBadgeTooltip
        self.blockedBadgeHasMoreInfo = snapshot.blockedBadgeHasMoreInfo
        self.isDependencyBlockedBadge = snapshot.isDependencyBlockedBadge
        self.showsAutoBlockedChain = snapshot.showsAutoBlockedChain
        self.autoBlockTooltip = snapshot.autoBlockTooltip
        self.showsRepoChip = snapshot.showsRepoChip
        self.repoChip = snapshot.repoChip
        self.showsAutomationBadge = snapshot.showsAutomationBadge
        self.showsPlannerStagedBadge = snapshot.showsPlannerStagedBadge
        self.showsExternalRefLink = snapshot.showsExternalRefLink
        self.externalRefLink = snapshot.externalRefLink
        self.showsDesignDocAffordance = snapshot.showsDesignDocAffordance
        self.designDocPresentation = snapshot.designDocPresentation
        self.reviewGuidePresentation = snapshot.reviewGuidePresentation
        self.showsAttachmentsAffordance = snapshot.showsAttachmentsAffordance
        self.showsTerminalButton = snapshot.showsTerminalButton
        self.terminalTooltip = snapshot.terminalTooltip
        self.showsMergeWhenReady = snapshot.showsMergeWhenReady
        self.showsDeferredScopeBadge = snapshot.showsDeferredScopeBadge
        self.deferredScopeItems = snapshot.deferredScopeItems
        self.deferredScopeActionInFlightIDs = snapshot.deferredScopeActionInFlightIDs
    }
}

/// Metadata above the separate status and action rows.
struct WorkBoardCardBadgeStrip: View, @MainActor Equatable {
    let slice: WorkBoardCardBadgeStripSlice
    var onDepBadgeHover: ((Bool) -> Void)? = nil

    static func == (lhs: Self, rhs: Self) -> Bool { lhs.slice == rhs.slice }

    var body: some View {
        // Wrap the whole metadata cluster so a full badge set flows onto
        // additional lines within the lane width instead of overflowing
        // past the card's right edge and clipping (#1172).
        FlowLayout(horizontalSpacing: 6, verticalSpacing: 4) {
            if slice.showsCriticalPriorityChip {
                PriorityChip(priority: .critical)
            } else if slice.showsHighPriorityChip {
                PriorityChip(priority: .high)
            }
            if slice.showsEffortChip, let effortLevel = slice.effortLevel {
                EffortChip(effortLevel: effortLevel)
            }
            if slice.showsReasoningChip {
                ReasoningChip()
            }
            if slice.showsDeferredBadge {
                FutureScopeBadge()
            }
            if slice.showsHumanDrivenBadge {
                HumanDrivenBadge()
            }
            if slice.showsProjectBadge, let projectName = slice.projectName {
                Text(projectName).font(.caption2).padding(.horizontal, 6).padding(.vertical, 3)
                    .background(Color.secondary.opacity(0.22), in: RoundedRectangle(cornerRadius: 4))
            }
            if let blockedText = slice.blockedBadgeText {
                WorkStatusBadge(text: blockedText, tooltip: slice.blockedBadgeTooltip,
                                hasMoreInfo: slice.blockedBadgeHasMoreInfo)
                    .onHover { if slice.isDependencyBlockedBadge { onDepBadgeHover?($0) } }
            }
            if slice.showsAutoBlockedChain {
                Image(systemName: "link")
                    .font(.caption2.weight(.semibold))
                    .foregroundStyle(.orange)
                    .help(slice.autoBlockTooltip)
                    .accessibilityLabel("Auto-blocked by dependencies")
                    .accessibilityValue(slice.autoBlockTooltip)
                    .onHover { hovering in
                        onDepBadgeHover?(hovering)
                    }
            }
            if slice.showsRepoChip, let repoChip = slice.repoChip {
                RepoChipView(presentation: repoChip)
            }
            if slice.showsAutomationBadge {
                Image(systemName: "wand.and.stars")
                    .font(.caption2.weight(.semibold))
                    .foregroundStyle(.purple)
                    .help("Created by automation")
                    .accessibilityLabel("Created by automation")
            }
            if slice.showsPlannerStagedBadge {
                Image(systemName: "sparkle.magnifyingglass")
                    .font(.caption2.weight(.semibold))
                    .foregroundStyle(.indigo)
                    .help("Staged by the Planner — release the project to begin dispatch")
                    .accessibilityLabel("Staged by the Planner")
            }
            if slice.showsExternalRefLink, let extRef = slice.externalRefLink {
                ExternalRefLinkView(presentation: extRef)
            }

        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}
