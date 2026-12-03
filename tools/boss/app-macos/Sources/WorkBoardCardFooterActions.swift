import SwiftUI

struct FooterOverflowFramePreferenceKey: PreferenceKey {
    static let defaultValue: [CGRect] = []
    static func reduce(value: inout [CGRect], nextValue: () -> [CGRect]) {
        value.append(contentsOf: nextValue())
    }
}

/// Commands share the footer between the PR links and the short id.
struct WorkBoardCardFooterActions: View, @MainActor Equatable {
    let slice: WorkBoardCardBadgeStripSlice
    var onOpenDesignDoc: (() -> Void)? = nil
    var onOpenAttachments: (() -> Void)? = nil
    var onOpenTerminal: (() -> Void)? = nil
    var mergeWorkItemID: String? = nil
    var onMergeWhenReady: (() -> Void)? = nil
    var isRequestingMerge = false
    var onOpenReviewGuide: (() -> Void)? = nil
    var onRetryReviewGuide: (() -> Void)? = nil
    var onAcceptDeferredScope: ((String) -> Void)? = nil
    var onCreateTaskFromDeferredScope: ((String) -> Void)? = nil

    static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.slice == rhs.slice && lhs.isRequestingMerge == rhs.isRequestingMerge
    }

    var hasActions: Bool {
        slice.showsDesignDocAffordance || slice.showsAttachmentsAffordance
            || slice.showsTerminalButton || slice.reviewGuidePresentation != nil
            || slice.showsMergeWhenReady || slice.showsDeferredScopeBadge
    }

    @State private var showsOverflow = false

    var body: some View {
        if hasActions {
            ViewThatFits(in: .horizontal) {
                actionControls.fixedSize(horizontal: true, vertical: false)
                Button { showsOverflow = true } label: {
                    Image(systemName: "ellipsis")
                        .font(.caption)
                        .frame(width: 16, height: 16)
                }
                .background(GeometryReader { proxy in
                    Color.clear.preference(key: FooterOverflowFramePreferenceKey.self,
                                           value: [proxy.frame(in: .global)])
                })
                .buttonStyle(.plain)
                .help("More card actions")
                .accessibilityLabel("More card actions")
                .popover(isPresented: $showsOverflow) {
                    actionControls
                        .frame(width: 260)
                        .padding(12)
                }
            }
            // Reserve room for the PR links and id; overflow never adds a row.
            .frame(maxWidth: 96, alignment: .trailing)
            .frame(height: 16)
        }
    }

    @ViewBuilder
    private var actionControls: some View {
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
                    MergeWhenReadyControl(
                        isRequesting: isRequestingMerge,
                        workItemID: mergeWorkItemID,
                        surface: "board_card",
                        onConfirm: { onMergeWhenReady?() }
                    )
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
            .accessibilityElement(children: .contain)
            .accessibilityLabel("Card actions")
        }
    }
}
