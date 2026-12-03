import SwiftUI

/// Commands occupy a separate, consistently placed row beneath the status icons.
struct WorkBoardCardActionRow: View, @MainActor Equatable {
    let slice: WorkBoardCardBadgeStripSlice
    var onOpenDesignDoc: (() -> Void)? = nil
    var onOpenAttachments: (() -> Void)? = nil
    var onOpenTerminal: (() -> Void)? = nil
    var onMergeWhenReady: (() -> Void)? = nil
    var isRequestingMerge = false
    var compact = false
    var onOpenReviewGuide: (() -> Void)? = nil
    var onRetryReviewGuide: (() -> Void)? = nil
    var onAcceptDeferredScope: ((String) -> Void)? = nil
    var onCreateTaskFromDeferredScope: ((String) -> Void)? = nil

    static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.slice == rhs.slice && lhs.isRequestingMerge == rhs.isRequestingMerge && lhs.compact == rhs.compact
    }

    var hasActions: Bool {
        slice.showsDesignDocAffordance || slice.showsAttachmentsAffordance
            || slice.showsTerminalButton || slice.reviewGuidePresentation != nil
            || slice.showsMergeWhenReady || slice.showsDeferredScopeBadge
    }

    var body: some View {
        if hasActions {
            FlowLayout(horizontalSpacing: 14, verticalSpacing: 4) {
                // Doc-link icon. Eligibility is already encoded in
                // `showsDesignDocAffordance` + `designDocPresentation`.
                if slice.showsDesignDocAffordance,
                   let presentation = slice.designDocPresentation {
                    Button {
                        onOpenDesignDoc?()
                    } label: {
                        Image(systemName: presentation.systemImage)
                            .font(.caption)
                            .foregroundStyle(presentation.tint)
                            .accessibilityLabel(presentation.accessibilityLabel)
                    }
                    .buttonStyle(.plain)
                    .help(presentation.tooltip)
                }
                if slice.showsAttachmentsAffordance {
                    Button {
                        onOpenAttachments?()
                    } label: {
                        Image(systemName: "photo.on.rectangle.angled")
                            .font(.caption)
                            .foregroundStyle(Color.secondary)
                            .accessibilityLabel("View screenshots")
                    }
                    .buttonStyle(.plain)
                    .help("View screenshots attached to this task")
                }
                if slice.showsTerminalButton, let openTerminal = onOpenTerminal {
                    Button {
                        openTerminal()
                    } label: {
                        Image(systemName: "terminal")
                            .font(.caption)
                            .foregroundStyle(Color.secondary)
                            .accessibilityLabel(slice.terminalTooltip)
                    }
                    .buttonStyle(.plain)
                    .help(slice.terminalTooltip)
                }
                if let presentation = slice.reviewGuidePresentation {
                    ReviewGuideCardBadge(
                        presentation: presentation,
                        onOpen: { onOpenReviewGuide?() },
                        onRetry: { onRetryReviewGuide?() }
                    )
                }
                if slice.showsMergeWhenReady {
                    MergeWhenReadyControl(isRequesting: isRequestingMerge, onConfirm: { onMergeWhenReady?() })
                }
                if slice.showsDeferredScopeBadge {
                    DeferredScopeCardBadge(
                        items: slice.deferredScopeItems,
                        actionInFlightIDs: slice.deferredScopeActionInFlightIDs,
                        onAccept: { onAcceptDeferredScope?($0) },
                        onCreateTask: { onCreateTaskFromDeferredScope?($0) }
                    )
                }
            }
            .frame(maxWidth: compact ? nil : .infinity, alignment: .leading)
            .padding(.top, compact ? 0 : 4)
            .overlay(alignment: .top) { if !compact { Divider() } }
            .accessibilityElement(children: .contain)
            .accessibilityLabel("Card actions")
        }
    }
}
