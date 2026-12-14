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
    let unmetPrerequisites: [WaitBlockerRef]
    let showsAutoBlockedChain: Bool
    let autoBlockTooltip: String
    let showsRepoChip: Bool
    let repoChip: RepoChipPresentation?
    let automationBadge: AutomationProvenancePresentation?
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
        self.unmetPrerequisites = snapshot.unmetPrerequisites
        self.showsAutoBlockedChain = snapshot.showsAutoBlockedChain
        self.autoBlockTooltip = snapshot.autoBlockTooltip
        self.showsRepoChip = snapshot.showsRepoChip
        self.repoChip = snapshot.repoChip
        self.automationBadge = snapshot.automationBadge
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

/// Which metadata chips a task shows. One rule shared by the kanban card
/// snapshot and the Navigator detail header.
struct WorkCardChipPresence: Equatable {
    let priority: WorkPriority
    let effortLevel: String?
    let showsReasoning: Bool
    let showsDeferred: Bool
    let showsHumanDriven: Bool

    init(task: WorkTask) {
        priority = WorkPriority.parse(task.priority)
        effortLevel = EffortChipMapping.normalized(task.effortLevel)
        showsReasoning = task.reasoning == "investigation"
        showsDeferred = task.deferred
        showsHumanDriven = task.humanDriven
    }

    var showsCriticalPriority: Bool { priority == .critical }
    var showsHighPriority: Bool { priority == .high }
    var hasAny: Bool {
        showsCriticalPriority || showsHighPriority || effortLevel != nil
            || showsReasoning || showsDeferred || showsHumanDriven
    }
}

/// The chip views themselves, inlined into the caller's layout (a flow layout
/// on the card, an HStack in the Navigator header).
enum WorkCardChips {
    @ViewBuilder
    static func content(
        critical: Bool, high: Bool, effortLevel: String?, reasoning: Bool, deferred: Bool, humanDriven: Bool
    ) -> some View {
        if critical {
            PriorityChip(priority: .critical)
        } else if high {
            PriorityChip(priority: .high)
        }
        if let effortLevel {
            EffortChip(effortLevel: effortLevel)
        }
        if reasoning {
            ReasoningChip()
        }
        if deferred {
            FutureScopeBadge()
        }
        if humanDriven {
            HumanDrivenBadge()
        }
    }
}

/// Metadata above the status icons and footer.
struct WorkBoardCardBadgeStrip: View, @MainActor Equatable {
    let slice: WorkBoardCardBadgeStripSlice
    var onDepBadgeHover: ((Bool) -> Void)? = nil
    var onOpenAutomation: (() -> Void)? = nil

    static func == (lhs: Self, rhs: Self) -> Bool { lhs.slice == rhs.slice }

    var body: some View {
        // Wrap the whole metadata cluster so a full badge set flows onto
        // additional lines within the lane width instead of overflowing
        // past the card's right edge and clipping (#1172).
        FlowLayout(horizontalSpacing: 6, verticalSpacing: 4) {
            WorkCardChips.content(
                critical: slice.showsCriticalPriorityChip,
                high: slice.showsHighPriorityChip,
                effortLevel: slice.showsEffortChip ? slice.effortLevel : nil,
                reasoning: slice.showsReasoningChip,
                deferred: slice.showsDeferredBadge,
                humanDriven: slice.showsHumanDrivenBadge
            )
            if slice.showsProjectBadge, let projectName = slice.projectName {
                Text(projectName).font(.caption2).padding(.horizontal, 6).padding(.vertical, 3)
                    .background(Color.secondary.opacity(0.22), in: RoundedRectangle(cornerRadius: 4))
            }
            if let blockedText = slice.blockedBadgeText {
                WorkStatusBadge(text: blockedText, tooltip: slice.blockedBadgeTooltip,
                                hasMoreInfo: slice.blockedBadgeHasMoreInfo)
                    .onHover { if slice.isDependencyBlockedBadge { onDepBadgeHover?($0) } }
            }
            if !slice.unmetPrerequisites.isEmpty {
                UnmetPrerequisitesBadge(
                    prerequisites: slice.unmetPrerequisites,
                    compact: slice.isDependencyBlockedBadge,
                    onHover: onDepBadgeHover
                )
            } else if slice.showsAutoBlockedChain {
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
            if let automation = slice.automationBadge {
                AutomationProvenanceBadge(presentation: automation, onOpen: onOpenAutomation)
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

/// Pure formatting helpers for the engine-projected `unmetPrerequisites` badge
/// and popover, kept free of SwiftUI state so unit tests can assert directly.
enum UnmetPrerequisitesPresentation {
    static func badgeLabel(count: Int) -> String {
        count == 1 ? "1 prerequisite" : "\(count) prerequisites"
    }

    static func statusLabel(for ref: WaitBlockerRef) -> String {
        if let state = ref.stateLabel?.trimmingCharacters(in: .whitespacesAndNewlines), !state.isEmpty {
            return state
        }
        return ref.status.replacingOccurrences(of: "_", with: " ")
    }

    static func tooltip(for prerequisites: [WaitBlockerRef]) -> String {
        guard !prerequisites.isEmpty else { return "Waiting on prerequisites" }
        let summary = prerequisites
            .map { "\($0.title) (\(statusLabel(for: $0)))" }
            .joined(separator: ", ")
        return "Waiting on: \(summary)"
    }
}

/// Dependency indicator driven directly by `task.unmetPrerequisites` from the
/// engine's board/card projection. Shown on every card with at least one unmet
/// `blocks` prerequisite regardless of its own status (backlog, parked, queued,
/// blocked). Clicking opens [[UnmetPrerequisitesPopover]] naming each unmet
/// prerequisite by name and status.
struct UnmetPrerequisitesBadge: View {
    let prerequisites: [WaitBlockerRef]
    /// When the card already shows the blocked `"Dependency"` pill, render the
    /// compact link icon so the label isn't duplicated while keeping the
    /// clickable popover and frontier highlight.
    var compact: Bool = false
    var onHover: ((Bool) -> Void)? = nil

    @State private var showingPopover = false

    private var tooltip: String {
        UnmetPrerequisitesPresentation.tooltip(for: prerequisites)
    }

    private var label: String {
        UnmetPrerequisitesPresentation.badgeLabel(count: prerequisites.count)
    }

    var body: some View {
        Button {
            showingPopover = true
        } label: {
            if compact {
                Image(systemName: "link")
                    .font(.caption2.weight(.semibold))
                    .foregroundStyle(.orange)
            } else {
                HStack(spacing: 4) {
                    Image(systemName: "link")
                        .font(.caption2.weight(.semibold))
                    Text(label)
                        .font(.caption.weight(.semibold))
                        .lineLimit(1)
                }
                .fixedSize(horizontal: false, vertical: true)
                .foregroundStyle(.orange)
                .padding(.horizontal, 7)
                .padding(.vertical, 3)
                .background(Color.orange.opacity(0.14), in: Capsule())
                .overlay(
                    Capsule().strokeBorder(Color.orange.opacity(0.4), lineWidth: 0.5)
                )
            }
        }
        .buttonStyle(.plain)
        .help(tooltip)
        .accessibilityLabel("Waiting on \(label)")
        .accessibilityValue(tooltip)
        .accessibilityIdentifier("unmet-prerequisites-badge")
        .onHover { hovering in
            onHover?(hovering)
        }
        .popover(isPresented: $showingPopover, arrowEdge: .bottom) {
            UnmetPrerequisitesPopover(prerequisites: prerequisites)
        }
    }
}

/// Popover listing every engine-projected unmet prerequisite by name and status
/// (with an optional clickable PR link when the prerequisite has an open PR).
struct UnmetPrerequisitesPopover: View {
    let prerequisites: [WaitBlockerRef]

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 6) {
                Image(systemName: "link")
                    .font(.subheadline.weight(.semibold))
                    .foregroundStyle(.orange)
                Text(prerequisites.count == 1 ? "Unmet prerequisite" : "Unmet prerequisites")
                    .font(.headline)
            }

            VStack(alignment: .leading, spacing: 8) {
                ForEach(prerequisites, id: \.workItemID) { prereq in
                    VStack(alignment: .leading, spacing: 3) {
                        HStack(alignment: .firstTextBaseline, spacing: 6) {
                            Image(systemName: prereq.kind == "project" ? "folder" : "checkmark.circle")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                            Text(prereq.title)
                                .font(.body.weight(.medium))
                                .lineLimit(2)
                                .truncationMode(.tail)
                            if let shortID = prereq.shortID {
                                Text("\(prereq.kind == "project" ? "P" : "T")\(shortID)")
                                    .font(.system(.caption2, design: .monospaced))
                                    .foregroundStyle(.secondary)
                            }
                            Spacer(minLength: 6)
                            Text(UnmetPrerequisitesPresentation.statusLabel(for: prereq))
                                .font(.caption)
                                .foregroundStyle(.secondary)
                                .padding(.horizontal, 6)
                                .padding(.vertical, 2)
                                .background(
                                    Capsule(style: .continuous)
                                        .fill(Color(nsColor: .quaternaryLabelColor).opacity(0.18))
                                )
                        }
                        if let prURL = prereq.prURL, !prURL.isEmpty {
                            PRURLLink(urlString: prURL, font: .caption)
                                .padding(.leading, 18)
                        }
                    }
                }
            }
        }
        .padding(14)
        .frame(width: 340, alignment: .leading)
        .accessibilityIdentifier("unmet-prerequisites-popover")
    }
}
