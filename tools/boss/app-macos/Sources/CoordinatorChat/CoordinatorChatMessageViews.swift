import SwiftUI
import Textual

// MARK: - Completed Item Row

/// Renders one completed or in-place-updated `CoordinatorChatItem`.
///
/// Conforms to `Equatable` so `.equatable()` inside the transcript stack skips
/// body evaluation and markdown reparsing for completed rows while a later
/// coordinator reply streams.
struct CoordinatorChatItemRow: View, @MainActor Equatable {
    @Environment(\.coordinatorChatToolRunExpansion) private var toolRunExpansion
    @Environment(\.coordinatorChatDetailsStartExpanded) private var startsExpanded
    @Environment(\.coordinatorChatTailFollowControl) private var tailFollow

    let item: CoordinatorChatItem
    var entryID: String? = nil
    var agentItems: [CoordinatorChatItem] = []
    /// Set when this row stands for a folded run of calls; `item` is then the
    /// member whose id the run took.
    var toolRun: CoordinatorChatToolRun? = nil
    var peerAgent: CoordinatorChatAgentItem? = nil
    var coordinatorIsWaiting = false
    var generation: String? = nil
    /// This app's in-flight or failed answer to the item's permission request.
    var permissionAnswer: CoordinatorChatPermissionAnswerState?
    /// Whether an answer could reach the engine right now.
    var canAnswerPermission = false
    /// Sends the chosen option for a permission request: (requestId, optionId).
    /// Not part of equality: the closure only forwards to the model.
    var onAnswerPermission: (String, String) -> Void = { _, _ in }
    var threadBadges: [CoordinatorChatThreadBadge] = []
    var showsJumpToFullChat = false
    var isExpanded: Bool? = nil
    var onSetExpanded: ((Bool) -> Void)? = nil
    var onSelectThread: (String) -> Void = { _ in }
    var onShowInFullChat: () -> Void = {}

    static func == (lhs: Self, rhs: Self) -> Bool {
        guard lhs.item == rhs.item
            && lhs.entryID == rhs.entryID
            && lhs.agentItems == rhs.agentItems
            && lhs.toolRun == rhs.toolRun
            && lhs.peerAgent?.sessionId == rhs.peerAgent?.sessionId
            && lhs.peerAgent?.name == rhs.peerAgent?.name
            && lhs.coordinatorIsWaiting == rhs.coordinatorIsWaiting
            && lhs.generation == rhs.generation
            && lhs.permissionAnswer == rhs.permissionAnswer
            && lhs.threadBadges == rhs.threadBadges
            && lhs.showsJumpToFullChat == rhs.showsJumpToFullChat
            && lhs.isExpanded == rhs.isExpanded
        else { return false }
        if case .permissionRequest = lhs.item.kind {
            return lhs.canAnswerPermission == rhs.canAnswerPermission
        }
        return true
    }

    /// Activity rows carry the thread strip only in a filtered view, where
    /// they need a way back to the full chat.
    private var activityJumpStrip: CoordinatorChatThreadJumpStrip {
        CoordinatorChatThreadJumpStrip(
            badges: threadBadges,
            showsJumpToFullChat: showsJumpToFullChat,
            onSelectThread: onSelectThread,
            onShowInFullChat: onShowInFullChat
        )
    }

    @ViewBuilder
    var body: some View {
        if let toolRun {
            CoordinatorChatToolRunView(run: toolRun)
                .modifier(activityJumpStrip)
        } else {
            itemBody
        }
    }

    private func pinnedExpansion() -> Binding<Bool>? {
        toolRunExpansion?.binding(
            forCall: entryID ?? item.id,
            default: startsExpanded,
            control: tailFollow
        )
    }

    @ViewBuilder
    private var itemBody: some View {
        switch item.kind {
        case let .message(message):
            CoordinatorChatMessageCard(
                message: message,
                entryID: entryID,
                peerAgent: peerAgent,
                generation: generation,
                threadBadges: threadBadges,
                showsJumpToFullChat: showsJumpToFullChat,
                isExpanded: isExpanded,
                onSetExpanded: onSetExpanded,
                onSelectThread: onSelectThread,
                onShowInFullChat: onShowInFullChat
            )
        case let .turnBoundary(boundary):
            CoordinatorChatTurnBoundaryView(
                boundary: boundary,
                entryID: entryID,
                threadBadges: threadBadges,
                showsJumpToFullChat: showsJumpToFullChat,
                isExpanded: isExpanded,
                onSetExpanded: onSetExpanded,
                onSelectThread: onSelectThread,
                onShowInFullChat: onShowInFullChat
            )
        case let .notice(notice):
            CoordinatorChatNoticeView(
                notice: notice,
                threadBadges: threadBadges,
                showsJumpToFullChat: showsJumpToFullChat,
                onSelectThread: onSelectThread,
                onShowInFullChat: onShowInFullChat
            )
        case let .agent(agent):
            CoordinatorChatAgentRow(item: item, agent: agent, items: agentItems, coordinatorIsWaiting: coordinatorIsWaiting)
                .modifier(activityJumpStrip)
        case let .toolCall(tool):
            Group {
                if let agent = CoordinatorChatAgentItem.legacy(tool) {
                    CoordinatorChatAgentRow(item: item, agent: agent, items: agentItems, coordinatorIsWaiting: coordinatorIsWaiting)
                } else {
                    CoordinatorChatToolRow(
                        tool: tool,
                        startedAtMs: item.tsMs,
                        expansion: pinnedExpansion()
                    )
                }
            }
            .modifier(activityJumpStrip)
        case let .thought(thought):
            CoordinatorChatThoughtRow(
                thought: thought,
                expansion: pinnedExpansion()
            )
            .modifier(activityJumpStrip)
        case let .permissionRequest(request):
            CoordinatorChatPermissionCard(
                request: request,
                answer: permissionAnswer,
                canAnswer: canAnswerPermission,
                onAnswer: { onAnswerPermission(request.requestId, $0) }
            )
            .modifier(activityJumpStrip)
        case .usage:
            EmptyView()
        case let .unknown(rawType):
            CoordinatorChatGenericCollapsedRow(
                icon: "ellipsis.circle",
                iconColor: .secondary,
                title: rawType.isEmpty ? "Activity" : "Activity (\(rawType))",
                subtitle: "item #\(item.seq)",
                detailSections: [("Metadata", "id: \(item.id)\nseq: \(item.seq)\nupdated_seq: \(item.updatedSeq)")]
            )
            .modifier(activityJumpStrip)
        }
    }
}

// MARK: - Message Card

/// Shares expansion bookkeeping across compact rows and preview messages.
@MainActor
func setCoordinatorChatMessageExpanded(
    _ next: Bool, current: Bool, entryID: String?, expansionKey: String? = nil,
    control: CoordinatorChatTailFollowControl?, update: (Bool) -> Void
) {
    guard next != current else { return }
    if next { control?.willExpandMessage(entryID, expansionKey: expansionKey) }
    else { control?.willCollapseMessage(entryID, expansionKey: expansionKey) }
    update(next)
}

struct CoordinatorChatCompactAutomaticMessage<Content: View>: View {
    let presentation: CoordinatorChatLargeMessagePresentation
    @ViewBuilder let content: () -> Content
    let label: String
    let icon: String
    let expanded: Bool
    let setExpanded: (Bool) -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 6) {
                HStack(spacing: 6) {
                    Label(label, systemImage: icon)
                        .lineLimit(1)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                    Text("·")
                        .font(.caption)
                        .foregroundStyle(.tertiary)
                    Text(presentation.title)
                        .font(.caption.weight(.medium))
                        .foregroundStyle(.primary)
                        .lineLimit(1)
                        .truncationMode(.tail)
                    Spacer(minLength: 6)
                    Text(presentation.sizeLabel)
                        .font(.caption2.monospacedDigit())
                        .foregroundStyle(.secondary)
                        .fixedSize()
                }
                .contentShape(Rectangle())
                .onTapGesture {
                    setExpanded(!expanded)
                }

                Button {
                    setExpanded(!expanded)
                } label: {
                    HStack(spacing: 3) {
                        Text(expanded ? "Close" : "Open")
                        Image(systemName: expanded ? "chevron.up" : "chevron.down")
                            .font(.system(size: 8.5, weight: .semibold))
                    }
                    .font(.caption2.weight(.medium))
                    .foregroundStyle(Color.accentColor)
                    .padding(.horizontal, 7)
                    .padding(.vertical, 2.5)
                    .background(
                        RoundedRectangle(cornerRadius: 5, style: .continuous)
                            .fill(Color.accentColor.opacity(0.09))
                    )
                    .overlay(
                        RoundedRectangle(cornerRadius: 5, style: .continuous)
                            .stroke(Color.accentColor.opacity(0.24), lineWidth: 1)
                    )
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .fixedSize()
                .accessibilityIdentifier("coordinator-chat-message-toggle")
                .accessibilityLabel(expanded ? "Collapse message" : presentation.expandLabel)
            }
            .help("\(label) · \(presentation.title)")

            if expanded {
                Divider()
                content()

                Button {
                    setExpanded(false)
                } label: {
                    HStack(spacing: 4) {
                        Text("Collapse message")
                        Image(systemName: "chevron.up")
                            .font(.system(size: 8.5, weight: .semibold))
                    }
                    .font(.caption.weight(.medium))
                    .foregroundStyle(Color.accentColor)
                    .padding(.horizontal, 8)
                    .padding(.vertical, 4)
                    .background(
                        RoundedRectangle(cornerRadius: 6, style: .continuous)
                            .fill(Color.accentColor.opacity(0.08))
                    )
                    .overlay(
                        RoundedRectangle(cornerRadius: 6, style: .continuous)
                            .stroke(Color.accentColor.opacity(0.22), lineWidth: 1)
                    )
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityIdentifier("coordinator-chat-message-collapse-bottom")
                .accessibilityLabel("Collapse message")
            }
        }
    }
}

private struct CoordinatorChatMessageCard: View {
    @Environment(\.coordinatorChatRenderProbe) private var renderProbe
    @Environment(\.coordinatorChatSpeakers) private var speakers
    @Environment(\.coordinatorChatTailFollowControl) private var tailFollowControl
    let message: CoordinatorChatMessageItem
    var entryID: String? = nil
    var peerAgent: CoordinatorChatAgentItem? = nil
    var generation: String? = nil
    var threadBadges: [CoordinatorChatThreadBadge] = []
    var showsJumpToFullChat = false
    var isExpanded: Bool? = nil
    var onSetExpanded: ((Bool) -> Void)? = nil
    var onSelectThread: (String) -> Void = { _ in }
    var onShowInFullChat: () -> Void = {}

    @State private var localIsExpanded: Bool? = nil

    private var resolvedIsExpanded: Bool {
        localIsExpanded ?? isExpanded ?? false
    }

    private func setExpanded(_ next: Bool) {
        setCoordinatorChatMessageExpanded(next, current: resolvedIsExpanded, entryID: entryID, control: tailFollowControl) { value in
            localIsExpanded = value
            onSetExpanded?(value)
        }
    }

    var body: some View {
        let _ = renderProbe.map { $0.messageEvaluations += 1 }
        cardContent
            .onChange(of: isExpanded) { _, next in
                localIsExpanded = next
            }
    }

    @ViewBuilder
    private var cardContent: some View {
        switch message.role {
        case .operator:
            VStack(alignment: .leading, spacing: 6) {
                roleHeader(label: speakers.operatorName, icon: "person.fill", tint: .accentColor)
                if !message.text.isEmpty {
                    CoordinatorChatCollapsibleMessageBody(
                        rawText: message.text,
                        role: .operator,
                        entryID: entryID,
                        isExpanded: isExpanded,
                        onSetExpanded: onSetExpanded
                    )
                }
                CoordinatorChatSentImageStrip(urls: storedImageURLs)
                badgeStrip
            }
            .padding(10)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(
                RoundedRectangle(cornerRadius: 8, style: .continuous)
                    .fill(Color.accentColor.opacity(0.09))
            )
            .overlay(
                RoundedRectangle(cornerRadius: 8, style: .continuous)
                    .stroke(Color.accentColor.opacity(0.22), lineWidth: 1)
            )

        case .coordinator:
            VStack(alignment: .leading, spacing: 6) {
                HStack(spacing: 6) {
                    roleHeader(label: speakers.agentName, icon: "sparkles", tint: .secondary)
                }
                CoordinatorChatCollapsibleMessageBody(
                    rawText: message.text,
                    linkify: true,
                    role: .coordinator,
                    entryID: entryID,
                    isExpanded: isExpanded,
                    onSetExpanded: onSetExpanded
                )
                badgeStrip
            }
            .padding(.vertical, 4)
            .frame(maxWidth: .infinity, alignment: .leading)

        case .engine:
            automaticMessageCard(
                label: speakers.engineName,
                icon: "gearshape",
                fillOpacity: 0.07,
                strokeOpacity: 0.18
            )

        case .peer:
            CoordinatorChatTurnSourceView(
                source: CoordinatorChatTurnSource(peerMessage: message, agent: peerAgent),
                hasResponse: false,
                entryID: entryID,
                threadBadges: threadBadges,
                showsJumpToFullChat: showsJumpToFullChat,
                isExpanded: isExpanded,
                onSetExpanded: onSetExpanded,
                onSelectThread: onSelectThread,
                onShowInFullChat: onShowInFullChat
            )

        case .unknown:
            automaticMessageCard(
                label: "Message",
                icon: "text.bubble",
                fillOpacity: 0.06,
                strokeOpacity: 0
            )
        }
    }

    @ViewBuilder
    private func automaticMessageCard(
        label: String,
        icon: String,
        fillOpacity: Double,
        strokeOpacity: Double
    ) -> some View {
        let presentation = CoordinatorChatLargeMessagePresentation(text: message.text, role: message.role)
        let expanded = resolvedIsExpanded
        let compactCollapsed = presentation.isCompactAutomatic && !expanded
        VStack(alignment: .leading, spacing: 6) {
            if presentation.isCompactAutomatic {
                CoordinatorChatCompactAutomaticMessage(
                    presentation: presentation, content: {
                        CoordinatorChatMarkdownBlockView(markdown: message.text, allowCodeBlockCopy: true)
                            .equatable()
                    }, label: label, icon: icon,
                    expanded: expanded, setExpanded: setExpanded
                )
            } else {
                roleHeader(label: label, icon: icon, tint: .secondary)
                CoordinatorChatMarkdownBlockView(markdown: message.text)
                    .equatable()
            }
            CoordinatorChatSentImageStrip(urls: storedImageURLs)
            badgeStrip
        }
        .padding(.horizontal, 10)
        .padding(.vertical, compactCollapsed ? 7 : 10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .fill(Color.secondary.opacity(fillOpacity))
        )
        .overlay(
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .stroke(Color.secondary.opacity(strokeOpacity), lineWidth: strokeOpacity > 0 ? 1 : 0)
        )
    }

    private var storedImageURLs: [URL] {
        message.images.compactMap {
            CoordinatorChatImagePaths.fileURL(generation: generation, relativePath: $0.path)
        }
    }

    @ViewBuilder
    private var badgeStrip: some View {
        CoordinatorChatThreadBadgeStrip(
            badges: threadBadges,
            showsJumpToFullChat: showsJumpToFullChat,
            onSelect: onSelectThread,
            onShowInFullChat: onShowInFullChat
        )
    }

    private func roleHeader(label: String, icon: String, tint: Color) -> some View {
        HStack(spacing: 4) {
            Image(systemName: icon)
                .font(.caption2.weight(.semibold))
                .foregroundStyle(tint)
            Text(label)
                .font(.caption.weight(.semibold))
                .foregroundStyle(tint)
        }
    }
}

/// Renders a message's markdown body, collapsing messages above
/// `CoordinatorChatLargeMessagePresentation` thresholds behind a
/// "Show full message (N KB)" / "Collapse message" control.
struct CoordinatorChatCollapsibleMessageBody: View {
    let rawText: String
    var linkify = false
    var role: CoordinatorChatMessageRole = .coordinator
    var entryID: String? = nil
    var isExpanded: Bool? = nil
    var onSetExpanded: ((Bool) -> Void)? = nil

    @Environment(\.coordinatorChatTailFollowControl) private var tailFollowControl
    @State private var localIsExpanded: Bool? = nil

    private var resolvedIsExpanded: Bool {
        localIsExpanded ?? isExpanded ?? false
    }

    private func setExpanded(_ next: Bool) {
        setCoordinatorChatMessageExpanded(next, current: resolvedIsExpanded, entryID: entryID, control: tailFollowControl) { value in
            localIsExpanded = value
            onSetExpanded?(value)
        }
    }

    var body: some View {
        collapsibleContent
            .onChange(of: isExpanded) { _, next in
                localIsExpanded = next
            }
    }

    @ViewBuilder
    private var collapsibleContent: some View {
        let presentation = CoordinatorChatLargeMessagePresentation(text: rawText, role: role)
        let expanded = resolvedIsExpanded
        let usesCoordWidth = role == .coordinator
        if !presentation.isCollapsible {
            CoordinatorChatMarkdownBlockView(
                markdown: formattedMarkdown(rawText),
                usesCoordinatorColumnWidth: usesCoordWidth
            )
            .equatable()
        } else {
            let displayed = expanded ? rawText : presentation.previewText
            VStack(alignment: .leading, spacing: 8) {
                if !displayed.isEmpty {
                    CoordinatorChatMarkdownBlockView(
                        markdown: formattedMarkdown(displayed),
                        allowCodeBlockCopy: expanded,
                        usesCoordinatorColumnWidth: usesCoordWidth
                    )
                    .equatable()
                }
                FullRowDisclosureHeader(isExpanded: Binding(get: { expanded }, set: { next in
                    setExpanded(next)
                })) {
                    HStack(spacing: 5) {
                        Text(expanded ? "Collapse message" : presentation.expandLabel)
                            .font(.caption.weight(.medium))
                    }
                    .foregroundStyle(Color.accentColor)
                    .padding(.horizontal, 8)
                    .padding(.vertical, 4)
                    .background(
                        RoundedRectangle(cornerRadius: 6, style: .continuous)
                            .fill(Color.accentColor.opacity(0.08))
                    )
                    .overlay(
                        RoundedRectangle(cornerRadius: 6, style: .continuous)
                            .stroke(Color.accentColor.opacity(0.22), lineWidth: 1)
                    )
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityIdentifier("coordinator-chat-message-toggle")
                .accessibilityLabel(expanded ? "Collapse message" : presentation.expandLabel)
            }
        }
    }

    private func formattedMarkdown(_ text: String) -> String {
        linkify ? CoordinatorChatLinks.linkify(text) : text
    }
}

// MARK: - Streaming Row (Split Settled Blocks + Rate-Bounded Tail)

/// Renders the in-progress streaming coordinator message.
///
/// Already-complete top-level markdown blocks live in `settledBlocks` as
/// individually `Equatable` views so only `activeTail` is re-parsed on each
/// rate-bounded publish tick.
struct CoordinatorChatStreamingRow: View, @MainActor Equatable {
    @Environment(\.coordinatorChatSpeakers) private var speakers
    let display: CoordinatorChatStreamingDisplay

    static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.display == rhs.display
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 6) {
                Image(systemName: "sparkles")
                    .font(.caption2.weight(.semibold))
                    .foregroundStyle(.secondary)
                Text(speakers.agentName)
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.secondary)
                ProgressView()
                    .controlSize(.mini)
                    .scaleEffect(0.75)
                Text("streaming")
                    .font(.caption2)
                    .foregroundStyle(.orange)
            }

            ForEach(display.settledBlocks) { block in
                CoordinatorChatMarkdownBlockView(
                    markdown: block.markdown,
                    usesCoordinatorColumnWidth: true
                )
                .equatable()
            }

            if !display.activeTail.isEmpty {
                CoordinatorChatMarkdownBlockView(
                    markdown: display.activeTail,
                    usesCoordinatorColumnWidth: true
                )
            }
        }
        .padding(.vertical, 4)
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}

/// Empty leaf layout used for an off-screen always-mounted markdown block once
/// every segment has parsed and recorded its exact height at the current column width.
private struct CoordinatorChatFrozenMarkdownLayout: Layout {
    let cache: CoordinatorChatMarkdownSizeCache
    let entryID: String?
    let blockMarkdown: String
    let allowCodeBlockCopy: Bool
    let dynamicTypeSize: DynamicTypeSize
    let segmentSources: [String]
    let spacing: CGFloat
    let expectedHalfWidth: Int
    let frozenHeight: CGFloat

    func sizeThatFits(proposal: ProposedViewSize, subviews: Subviews, cache _: inout ()) -> CGSize {
        let fallbackWidth = CGFloat(expectedHalfWidth) / 2.0
        guard let proposedWidth = proposal.width, proposedWidth.isFinite else {
            return CGSize(width: fallbackWidth, height: frozenHeight)
        }
        if proposedWidth <= 1 {
            return CGSize(width: max(0, proposedWidth), height: frozenHeight)
        }
        let actualHalfWidth = CoordinatorChatMarkdownSizeCache.halfPointWidth(proposedWidth)
        guard actualHalfWidth > 2 else {
            return CGSize(width: proposedWidth, height: frozenHeight)
        }
        if actualHalfWidth == expectedHalfWidth {
            return CGSize(width: proposedWidth, height: frozenHeight)
        }
        if let existing = cache.totalHeightAndAdoptWidth(
            blockMarkdown: blockMarkdown,
            segmentSources: segmentSources,
            allowCodeBlockCopy: allowCodeBlockCopy,
            dynamicTypeSize: dynamicTypeSize,
            halfPointWidth: actualHalfWidth,
            spacing: spacing
        ) {
            return CGSize(width: proposedWidth, height: existing)
        }
        cache.noteFrozenWidthMismatch(entryID: entryID)
        let scale = min(1.6, max(0.5, CGFloat(expectedHalfWidth) / CGFloat(actualHalfWidth)))
        return CGSize(width: proposedWidth, height: frozenHeight * scale)
    }

    func placeSubviews(in _: CGRect, proposal _: ProposedViewSize, subviews _: Subviews, cache _: inout ()) {}
}

/// Records each parsed segment's exact placed height once per layout pass
/// without `.onGeometryChange` or `PreferenceKey` feedback passes.
private struct CoordinatorChatMeasuredMarkdownLayout: Layout {
    let cache: CoordinatorChatMarkdownSizeCache?
    let entryID: String?
    let segmentSource: String
    let allSegmentSources: [String]
    let spacing: CGFloat
    let blockMarkdown: String
    let allowCodeBlockCopy: Bool
    let dynamicTypeSize: DynamicTypeSize
    let isOffscreen: Bool
    let hasSeededColumnWidth: Bool

    func sizeThatFits(proposal: ProposedViewSize, subviews: Subviews, cache _: inout ()) -> CGSize {
        subviews.first?.sizeThatFits(proposal) ?? .zero
    }

    func placeSubviews(in bounds: CGRect, proposal: ProposedViewSize, subviews: Subviews, cache _: inout ()) {
        guard let subview = subviews.first else { return }
        if let cache,
           bounds.width.isFinite,
           bounds.width > 1,
           bounds.height.isFinite
        {
            cache.recordSegment(
                entryID: entryID,
                height: bounds.height,
                segmentSource: segmentSource,
                allSegmentSources: allSegmentSources,
                spacing: spacing,
                blockMarkdown: blockMarkdown,
                allowCodeBlockCopy: allowCodeBlockCopy,
                dynamicTypeSize: dynamicTypeSize,
                proposedWidth: bounds.width,
                isOffscreen: isOffscreen,
                hasSeededColumnWidth: hasSeededColumnWidth
            )
        }
        subview.place(
            at: bounds.origin,
            anchor: .topLeading,
            proposal: ProposedViewSize(width: bounds.width, height: proposal.height)
        )
    }
}

/// Reusable `Equatable` wrapper around `StructuredText(markdown:).bossMarkdown()`.
///
/// Splits document-level fenced code blocks out of prose so each of those
/// blocks' copy buttons reads its exact raw text from the message model.
/// Fences nested in lists or quotes stay in the markdown segment; copy binds
/// each rendered block to a source slice by parser source line, then by unique
/// text. Reference definitions from the original message are prepended onto
/// prose segments so they keep resolving across a split.
struct CoordinatorChatMarkdownBlockView: View, @MainActor Equatable {
    private static let segmentSpacing: CGFloat = 8

    @Environment(\.bossMarkdownViewportActive) private var viewportActive
    @Environment(\.coordinatorChatAllowOffscreenFreeze) private var allowOffscreenFreeze
    @Environment(\.coordinatorChatOffscreenFreezeRevision) private var offscreenFreezeRevision
    @Environment(\.coordinatorChatFreezeEntryID) private var freezeEntryID
    @Environment(\.coordinatorChatTailFollowControl) private var tailFollowControl
    @Environment(\.dynamicTypeSize) private var dynamicTypeSize

    let markdown: String
    var allowCodeBlockCopy = true
    var usesCoordinatorColumnWidth = false

    static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.markdown == rhs.markdown
            && lhs.allowCodeBlockCopy == rhs.allowCodeBlockCopy
            && lhs.usesCoordinatorColumnWidth == rhs.usesCoordinatorColumnWidth
    }

    var body: some View {
        let _ = offscreenFreezeRevision
        let segments = CoordinatorChatMarkdownSegments.split(markdown)
        let definitions = segments.count > 1 ? CoordinatorChatMarkdownSegments.linkReferenceDefinitions(in: markdown) : ""
        let sources = segments.map { Self.segmentSource($0, definitions: definitions) }
        if !viewportActive,
           allowOffscreenFreeze,
           let sizeCache = tailFollowControl?.markdownSizeCache,
           let frozen = sizeCache.frozenBlockSize(
               entryID: freezeEntryID,
               markdown: markdown,
               allowCodeBlockCopy: allowCodeBlockCopy,
               dynamicTypeSize: dynamicTypeSize,
               segmentSources: sources,
               spacing: Self.segmentSpacing
           ),
           frozen.halfPointWidth > 2,
           frozen.height.isFinite
        {
            let _ = sizeCache.noteEntryFrozen(freezeEntryID, docHalfWidth: frozen.docHalfWidth)
            CoordinatorChatFrozenMarkdownLayout(
                cache: sizeCache,
                entryID: freezeEntryID,
                blockMarkdown: markdown,
                allowCodeBlockCopy: allowCodeBlockCopy,
                dynamicTypeSize: dynamicTypeSize,
                segmentSources: sources,
                spacing: Self.segmentSpacing,
                expectedHalfWidth: frozen.halfPointWidth,
                frozenHeight: frozen.height
            ) {}
        } else if segments.count == 1 {
            measuredSegmentView(segments[0], source: sources[0], allSources: sources, definitions: "")
                .environment(\.bossMarkdownUsesCoordinatorColumnWidth, usesCoordinatorColumnWidth)
        } else {
            VStack(alignment: .leading, spacing: Self.segmentSpacing) {
                ForEach(Array(segments.enumerated()), id: \.offset) { index, segment in
                    measuredSegmentView(segment, source: sources[index], allSources: sources, definitions: definitions)
                }
            }
            .environment(\.bossMarkdownUsesCoordinatorColumnWidth, usesCoordinatorColumnWidth)
        }
    }

    private static func segmentSource(_ segment: CoordinatorChatMarkdownSegment, definitions: String) -> String {
        switch segment {
        case let .markdown(prose):
            return "m:" + CoordinatorChatMarkdownSegments.proseByInsertingReferenceDefinitions(
                prose,
                definitions: definitions
            )
        case let .codeBlock(block):
            return "c:" + block.fenceMarkdown
        }
    }

    @ViewBuilder
    private func measuredSegmentView(
        _ segment: CoordinatorChatMarkdownSegment,
        source: String,
        allSources: [String],
        definitions: String
    ) -> some View {
        if let entryID = freezeEntryID {
            let sizeCache = tailFollowControl?.markdownSizeCache
            CoordinatorChatMeasuredMarkdownLayout(
                cache: sizeCache,
                entryID: entryID,
                segmentSource: source,
                allSegmentSources: allSources,
                spacing: Self.segmentSpacing,
                blockMarkdown: markdown,
                allowCodeBlockCopy: allowCodeBlockCopy,
                dynamicTypeSize: dynamicTypeSize,
                isOffscreen: !viewportActive,
                hasSeededColumnWidth: usesCoordinatorColumnWidth && (sizeCache?.coordinatorColumnWidth != nil)
            ) {
                segmentView(segment, definitions: definitions)
            }
        } else {
            segmentView(segment, definitions: definitions)
        }
    }

    @ViewBuilder
    private func segmentView(
        _ segment: CoordinatorChatMarkdownSegment,
        definitions: String
    ) -> some View {
        switch segment {
        case .markdown(let prose):
            let rendered = CoordinatorChatMarkdownSegments.proseByInsertingReferenceDefinitions(
                prose,
                definitions: definitions
            )
            let nested = allowCodeBlockCopy ? CoordinatorChatMarkdownSegments.fencedSources(in: rendered) : []
            if nested.isEmpty {
                StructuredText(markdown: rendered)
                    .environment(\.codeBlockCopyEnabled, false)
                    .environment(\.codeBlockFencedSources, [])
                    .bossMarkdown()
                    .textual.textSelection(.enabled)
                    .frame(maxWidth: .infinity, alignment: .leading)
            } else {
                StructuredText(
                    rendered,
                    parser: AttributedStringMarkdownParser(
                        baseURL: nil,
                        options: .init(appliesSourcePositionAttributes: true)
                    )
                )
                .environment(\.codeBlockCopyEnabled, true)
                .environment(\.codeBlockFencedSources, nested)
                .bossMarkdown()
                .textual.textSelection(.enabled)
                .frame(maxWidth: .infinity, alignment: .leading)
            }
        case .codeBlock(let block):
            StructuredText(markdown: block.fenceMarkdown)
                .environment(\.codeBlockCopyEnabled, allowCodeBlockCopy)
                .environment(\.codeBlockRawText, allowCodeBlockCopy ? block.rawCode : nil)
                .bossMarkdown()
                .textual.textSelection(.enabled)
                .frame(maxWidth: .infinity, alignment: .leading)
        }
    }
}

// MARK: - Turn Boundary

private struct CoordinatorChatTurnBoundaryView: View {
    @Environment(\.coordinatorChatSpeakers) private var speakers
    let boundary: CoordinatorChatTurnBoundaryItem
    var entryID: String? = nil
    var threadBadges: [CoordinatorChatThreadBadge] = []
    var showsJumpToFullChat = false
    var isExpanded: Bool? = nil
    var onSetExpanded: ((Bool) -> Void)? = nil
    var onSelectThread: (String) -> Void = { _ in }
    var onShowInFullChat: () -> Void = {}

    private var label: String {
        var parts: [String] = []
        switch boundary.origin {
        case .peer:
            parts.append("Message from another agent")
        case .taskNotification:
            parts.append("Background task")
        case .engine:
            parts.append(speakers.engineTurnLabel)
        case .human:
            parts.append("Turn ended")
        case .unknown, nil:
            parts.append(boundary.agentInitiated ? "Autonomous turn" : "Turn ended")
        }

        if let stop = boundary.stopReason,
           !stop.isEmpty,
           stop != "end_turn",
           stop != "completed" {
            parts.append(stop.replacingOccurrences(of: "_", with: " "))
        }
        return parts.joined(separator: " · ")
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            if CoordinatorChatTurnSource.isExternal(boundary) {
                CoordinatorChatTurnSourceView(
                    source: CoordinatorChatTurnSource(boundary: boundary),
                    hasResponse: boundary.sourceHasResponse,
                    entryID: entryID,
                    threadBadges: threadBadges,
                    showsJumpToFullChat: showsJumpToFullChat,
                    isExpanded: isExpanded,
                    onSetExpanded: onSetExpanded,
                    onSelectThread: onSelectThread,
                    onShowInFullChat: onShowInFullChat
                )
            } else {
                HStack(spacing: 8) {
                    VStack { Divider() }
                    Text(label)
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                        .fixedSize()
                        .textSelection(.enabled)
                    VStack { Divider() }
                }
            }
            if CoordinatorChatTurnSource.isExternal(boundary),
               let stop = boundary.stopReason, !stop.isEmpty,
               stop != "end_turn", stop != "completed" {
                Text("\(speakers.agentName): \(stop.replacingOccurrences(of: "_", with: " "))")
                    .font(.caption2)
                    .foregroundStyle(.secondary)
                    .textSelection(.enabled)
            }
            if let error = boundary.error, !error.isEmpty {
                Text(CoordinatorChatTurnSource.isExternal(boundary) ? "\(speakers.agentName) error: \(error)" : error)
                    .font(.caption)
                    .foregroundStyle(.red)
                    .textSelection(.enabled)
                    .frame(maxWidth: .infinity, alignment: .leading)
            }
            if !CoordinatorChatTurnSource.isExternal(boundary) {
                CoordinatorChatThreadBadgeStrip(
                    badges: threadBadges,
                    showsJumpToFullChat: showsJumpToFullChat,
                    onSelect: onSelectThread,
                    onShowInFullChat: onShowInFullChat
                )
            }
        }
        .padding(.vertical, 2)
    }
}

// MARK: - Notices

private struct CoordinatorChatNoticeView: View {
    @Environment(\.coordinatorChatSpeakers) private var speakers
    let notice: CoordinatorChatNoticeItem
    var threadBadges: [CoordinatorChatThreadBadge] = []
    var showsJumpToFullChat = false
    var onSelectThread: (String) -> Void = { _ in }
    var onShowInFullChat: () -> Void = {}

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            switch notice.noticeKind {
            case .sessionStarted:
                CoordinatorChatDividerPill(
                    icon: "play.circle",
                    text: notice.text.isEmpty ? speakers.sessionStartedLabel : notice.text,
                    tint: .secondary
                )
            case .compaction:
                CoordinatorChatDividerPill(
                    icon: "scissors",
                    text: compactionText,
                    tint: .accentColor
                )
            case .error:
                calloutNotice(
                    icon: "exclamationmark.triangle.fill",
                    title: "Error",
                    detail: notice.text,
                    hint: nil,
                    tint: .red
                )
            case .loginRequired:
                calloutNotice(
                    icon: "person.crop.circle.badge.exclamationmark",
                    title: speakers.loginRequiredTitle,
                    detail: notice.text,
                    hint: speakers.loginRequiredHint,
                    tint: .orange
                )
            case .info, .unknown:
                CoordinatorChatDividerPill(
                    icon: "info.circle",
                    text: notice.text,
                    tint: .secondary,
                    linkify: true
                )
            }
            CoordinatorChatThreadBadgeStrip(
                badges: threadBadges,
                showsJumpToFullChat: showsJumpToFullChat,
                onSelect: onSelectThread,
                onShowInFullChat: onShowInFullChat
            )
            .padding(.horizontal, 12)
        }
    }

    private var compactionText: String {
        if !notice.text.isEmpty { return notice.text }
        if let pre = notice.preTokens, let post = notice.postTokens {
            return "Context compacted (\(pre) → \(post) tokens)"
        }
        return "Context compacted"
    }

    private func calloutNotice(
        icon: String,
        title: String,
        detail: String,
        hint: String?,
        tint: Color
    ) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(spacing: 6) {
                Image(systemName: icon)
                    .foregroundStyle(tint)
                Text(title)
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(tint)
            }
            if !detail.isEmpty {
                Text(detail)
                    .font(.caption)
                    .foregroundStyle(.primary)
                    .fixedSize(horizontal: false, vertical: true)
            }
            if let hint {
                Text(hint)
                    .font(.caption2)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
        .padding(10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .fill(tint.opacity(0.10))
        )
        .overlay(
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .stroke(tint.opacity(0.32), lineWidth: 1)
        )
        .textSelection(.enabled)
    }
}

/// Shared rules and caption pill for live notices and historical boundaries.
private struct CoordinatorChatDividerPill: View {
    let icon: String
    let text: String
    let tint: Color
    var lineLimit = 3
    var isSessionBoundary = false
    var linkify = false

    private var displayText: AttributedString {
        guard linkify else { return AttributedString(text) }
        return (try? AttributedString(
            markdown: CoordinatorChatLinks.linkify(text),
            options: .init(interpretedSyntax: .inlineOnlyPreservingWhitespace)
        )) ?? AttributedString(text)
    }

    var body: some View {
        HStack(spacing: 8) {
            VStack { Divider() }
                .frame(minWidth: 12)
            HStack(spacing: 5) {
                Image(systemName: icon)
                    .font(.caption2.weight(.semibold))
                Text(displayText)
                    .font(.caption2.weight(.medium))
                    .multilineTextAlignment(.center)
                    .fixedSize(horizontal: false, vertical: true)
                    .lineLimit(lineLimit)
                    .textSelection(.enabled)
            }
            .foregroundStyle(tint)
            .padding(.horizontal, isSessionBoundary ? 9 : 8)
            .padding(.vertical, 3)
            .background(
                RoundedRectangle(cornerRadius: 10, style: .continuous)
                    .fill(tint.opacity(isSessionBoundary ? 0.09 : 0.08))
            )
            .overlay(
                RoundedRectangle(cornerRadius: 10, style: .continuous)
                    .stroke(tint.opacity(isSessionBoundary ? 0.18 : 0), lineWidth: 0.75)
            )
            .layoutPriority(1)
            VStack { Divider() }
                .frame(minWidth: 12)
        }
        .padding(.vertical, isSessionBoundary ? 4 : 2)
    }
}

// MARK: - Cross-Session & Compaction Dividers

/// Compact boundary pill marking a coordinator restart, manual reset, context
/// rotation, auto-upgrade, or driver switch between sessions in the perpetual
/// chat timeline.
struct CoordinatorChatSessionDividerView: View, @MainActor Equatable {
    let divider: CoordinatorChatSessionDivider

    var body: some View {
        CoordinatorChatDividerPill(
            icon: "arrow.clockwise.circle", text: divider.displayLabel,
            tint: .secondary, lineLimit: 2, isSessionBoundary: true
        )
        .help(divider.tooltipDetail)
        .accessibilityElement(children: .combine)
        .accessibilityLabel(divider.displayLabel)
        .accessibilityIdentifier("coordinator-chat-session-divider-\(divider.sessionId)")
    }
}

/// Compact context-compaction divider rendered ahead of historical turns whose
/// `compaction_before` flag is set without an adjacent compaction notice item.
struct CoordinatorChatCompactionDividerView: View, @MainActor Equatable {
    let id: String

    var body: some View {
        CoordinatorChatDividerPill(
            icon: "scissors", text: "Context compacted", tint: .accentColor, lineLimit: 2
        )
        .accessibilityElement(children: .combine)
        .accessibilityLabel("Context compacted")
        .accessibilityIdentifier("coordinator-chat-compaction-divider-\(id)")
    }
}

// MARK: - Generic Collapsed Row

/// Generic collapsed disclosure row used for usage snapshots and any
/// unrecognized future item kind.
private struct CoordinatorChatGenericCollapsedRow: View {
    let icon: String
    let iconColor: Color
    let title: String
    let subtitle: String?
    let detailSections: [(String, String)]

    @State private var isExpanded = false

    var body: some View {
        DisclosureGroup(isExpanded: $isExpanded) {
            if detailSections.isEmpty {
                Text("No details")
                    .font(.caption2)
                    .foregroundStyle(.secondary)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(.top, 4)
            } else {
                VStack(alignment: .leading, spacing: 6) {
                    ForEach(Array(detailSections.enumerated()), id: \.offset) { _, section in
                        VStack(alignment: .leading, spacing: 2) {
                            Text(section.0)
                                .font(.caption2.weight(.semibold))
                                .foregroundStyle(.secondary)
                            Text(section.1)
                                .font(.system(.caption, design: .monospaced))
                                .foregroundStyle(.primary)
                                .textSelection(.enabled)
                                .frame(maxWidth: .infinity, alignment: .leading)
                        }
                    }
                }
                .padding(.top, 6)
            }
        } label: {
            HStack(spacing: 6) {
                Image(systemName: icon)
                    .font(.caption)
                    .foregroundStyle(iconColor)
                Text(title)
                    .font(.caption.weight(.medium))
                    .foregroundStyle(.primary)
                    .lineLimit(1)
                    .truncationMode(.tail)
                Spacer(minLength: 6)
                if let subtitle, !subtitle.isEmpty {
                    Text(subtitle)
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                }
            }
            .contentShape(Rectangle())
        }
        .disclosureGroupStyle(.fullRow)
        .padding(.horizontal, 10)
        .padding(.vertical, 7)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .fill(Color.secondary.opacity(0.07))
        )
        .overlay(
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .stroke(Color.secondary.opacity(0.16), lineWidth: 1)
        )
    }
}
