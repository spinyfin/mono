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
    var designPlanSignoff: WorkDesignPlanSignoff? = nil
    var onPresentMergeConfirmation: (() -> Void)? = nil
    var onMergeWhenReadyWithConsent: ((WorkDesignPlanSignoff?) -> Void)? = nil
    var onMergeWhenReady: (() -> Void)? = nil
    var isRequestingMerge = false
    var onOpenReviewGuide: (() -> Void)? = nil
    var onRetryReviewGuide: (() -> Void)? = nil
    var onAcceptDeferredScope: ((String) -> Void)? = nil
    var onCreateTaskFromDeferredScope: ((String) -> Void)? = nil

    static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.slice == rhs.slice
            && lhs.isRequestingMerge == rhs.isRequestingMerge
            && lhs.designPlanSignoff == rhs.designPlanSignoff
    }

    var hasActions: Bool {
        slice.showsDesignDocAffordance || slice.showsAttachmentsAffordance
            || slice.showsTerminalButton || slice.reviewGuidePresentation != nil
            || slice.showsMergeWhenReady || slice.showsDeferredScopeBadge
    }

    @State private var showsOverflow = false

    enum Action: String, CaseIterable {
        case reviewGuide, terminal, designDoc, attachments, deferredScope
    }

    private var secondaryActions: [Action] {
        Action.allCases.filter { action in
            switch action {
            case .reviewGuide: slice.reviewGuidePresentation != nil
            case .terminal: slice.showsTerminalButton && onOpenTerminal != nil
            case .designDoc: slice.showsDesignDocAffordance && slice.designDocPresentation != nil
            case .attachments: slice.showsAttachmentsAffordance
            case .deferredScope: slice.showsDeferredScopeBadge
            }
        }
    }

    var body: some View {
        if hasActions {
            HStack(spacing: 4) {
                if slice.showsMergeWhenReady {
                    MergeWhenReadyControl(
                        isRequesting: isRequestingMerge,
                        workItemID: mergeWorkItemID,
                        surface: "board_card",
                        designPlanSignoff: designPlanSignoff,
                        onPresentConfirmation: { onPresentMergeConfirmation?() },
                        onConfirmWithSignoff: { captured in
                            if let onMergeWhenReadyWithConsent {
                                onMergeWhenReadyWithConsent(captured)
                            } else {
                                onMergeWhenReady?()
                            }
                        }
                    )
                    .footerActionFrame("merge")
                    .fixedSize()
                }
                if !secondaryActions.isEmpty {
                    ViewThatFits(in: .horizontal) {
                        ForEach((0...secondaryActions.count).reversed(), id: \.self) { count in
                            HStack(spacing: 4) {
                                ForEach(Array(secondaryActions.prefix(count)), id: \.self) { action in
                                    control(action).footerActionFrame(action.rawValue)
                                }
                                if count < secondaryActions.count {
                                    overflowButton(actions: Array(secondaryActions.dropFirst(count)))
                                }
                            }
                            .fixedSize(horizontal: true, vertical: false)
                        }
                    }
                }
            }
            .frame(maxWidth: .infinity, alignment: .trailing)
            .frame(height: 24)
            .accessibilityElement(children: .contain)
            .accessibilityLabel("Card actions")
        }
    }

    private func overflowButton(actions: [Action]) -> some View {
        Button { showsOverflow = true } label: {
            FooterActionSymbol(systemName: "ellipsis")
                .frame(width: 24, height: 24)
                .contentShape(Rectangle())
        }
        .background(GeometryReader { proxy in
            Color.clear.preference(key: FooterOverflowFramePreferenceKey.self,
                                   value: [proxy.frame(in: .global)])
        })
        .buttonStyle(.plain)
        .help("More card actions")
        .accessibilityLabel("More card actions")
        .popover(isPresented: $showsOverflow) {
            HStack(spacing: 8) {
                ForEach(actions, id: \.self) { action in control(action) }
            }
            .padding(12)
        }
    }

    @ViewBuilder
    private func control(_ action: Action) -> some View {
        switch action {
        case .reviewGuide:
            if let presentation = slice.reviewGuidePresentation {
                ReviewGuideCardBadge(presentation: presentation,
                                     onOpen: { onOpenReviewGuide?() }, onRetry: { onRetryReviewGuide?() })
            }
        case .terminal:
            Button { onOpenTerminal?() } label: {
                FooterActionSymbol(systemName: "terminal")
                    .foregroundStyle(Color.secondary)
                    .accessibilityLabel(slice.terminalTooltip)
            }
            .buttonStyle(.plain)
            .help(slice.terminalTooltip)
        case .designDoc:
            if let presentation = slice.designDocPresentation {
                Button { onOpenDesignDoc?() } label: {
                    FooterActionSymbol(systemName: presentation.systemImage)
                        .foregroundStyle(presentation.tint)
                        .accessibilityLabel(presentation.accessibilityLabel)
                }
                .buttonStyle(.plain)
                .help(presentation.tooltip)
            }
        case .attachments:
            Button { onOpenAttachments?() } label: {
                FooterActionSymbol(systemName: "photo.on.rectangle.angled")
                    .foregroundStyle(Color.secondary)
                    .accessibilityLabel("View screenshots")
            }
            .buttonStyle(.plain)
            .help("View screenshots attached to this task")
        case .deferredScope:
            DeferredScopeCardBadge(
                items: slice.deferredScopeItems, actionInFlightIDs: slice.deferredScopeActionInFlightIDs,
                onAccept: { onAcceptDeferredScope?($0) }, onCreateTask: { onCreateTaskFromDeferredScope?($0) }
            )
        }
    }
}

struct FooterActionFramePreferenceKey: PreferenceKey {
    static let defaultValue: [String: CGRect] = [:]
    static func reduce(value: inout [String: CGRect], nextValue: () -> [String: CGRect]) {
        value.merge(nextValue(), uniquingKeysWith: { _, new in new })
    }
}

private extension View {
    func footerActionFrame(_ name: String) -> some View {
        self
            .frame(minWidth: 16, minHeight: 24)
            .background(GeometryReader { proxy in
                Color.clear.preference(key: FooterActionFramePreferenceKey.self,
                                       value: [name: proxy.frame(in: .global)])
            })
    }
}

/// A shared optical box keeps SF Symbols with different intrinsic heights centered.
struct FooterActionSymbol: View {
    let systemName: String
    var body: some View {
        Image(systemName: systemName)
            .font(.caption)
            .imageScale(.medium)
            .frame(width: 16, height: 16)
            .background(GeometryReader { proxy in
                Color.clear.preference(key: FooterSymbolFramePreferenceKey.self,
                                       value: [proxy.frame(in: .global)])
            })
    }
}

struct FooterSymbolFramePreferenceKey: PreferenceKey {
    static let defaultValue: [CGRect] = []
    static func reduce(value: inout [CGRect], nextValue: () -> [CGRect]) {
        value.append(contentsOf: nextValue())
    }
}
