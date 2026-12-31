import SwiftUI
import Textual

/// Singleton `Window("Gatekeeper Digest", id: "gatekeeper-digest")` content.
/// Reachable from the toolbar popover's `"Open full digest…"` link and the
/// `Window ▸ Gatekeeper Digest` menu item (`BossMacApp.swift`).
struct GatekeeperDigestWindow: View {
    @EnvironmentObject private var chatModel: ChatViewModel
    private let config: Config

    fileprivate struct Config: Equatable {
        var initialWindow: GatekeeperTimeWindow = .hours24
        var initialProductID: String?
        var initialFilter: GatekeeperDigestFilter = .all
        var initialExpandedEventIDs: Set<String> = []
        var initialNotesExpanded = false
        var now: Date?
        var skipLifecycleFetch = false
    }

    init(
        initialWindow: GatekeeperTimeWindow = .hours24,
        initialProductID: String? = nil,
        initialFilter: GatekeeperDigestFilter = .all,
        initialExpandedEventIDs: Set<String> = [],
        initialNotesExpanded: Bool = false,
        now: Date? = nil,
        skipLifecycleFetch: Bool = false
    ) {
        config = Config(
            initialWindow: initialWindow,
            initialProductID: initialProductID,
            initialFilter: initialFilter,
            initialExpandedEventIDs: initialExpandedEventIDs,
            initialNotesExpanded: initialNotesExpanded,
            now: now,
            skipLifecycleFetch: skipLifecycleFetch
        )
    }

    var body: some View {
        GatekeeperDigestWindowHost(model: chatModel, config: config).equatable()
    }

    private struct GatekeeperDigestWindowHost: View, @MainActor Equatable {
        let model: ChatViewModel
        let config: Config
        @StateObject private var scope: WindowScopedModel

        init(model: ChatViewModel, config: Config) {
            self.model = model
            self.config = config
            _scope = StateObject(wrappedValue: WindowScopedModel(model: model))
        }

        var body: some View {
            GatekeeperDigestWindowContent(config: config)
                .environmentObject(scope)
                .background(
                    WindowVisibilityProbe { visible in scope.setWindowVisible(visible) }
                        .frame(width: 0, height: 0)
                        .allowsHitTesting(false)
                )
        }

        static func == (lhs: Self, rhs: Self) -> Bool {
            lhs.model === rhs.model && lhs.config == rhs.config
        }
    }
}

private struct GatekeeperDigestWindowContent: View {
    @EnvironmentObject private var windowModel: WindowScopedModel
    private var model: ChatViewModel { windowModel.model }
    @AppStorage("boss.gatekeeperDigest.visible", store: BossDefaults.store) private var isOpen = false

    let config: GatekeeperDigestWindow.Config

    @State private var selectedWindow: GatekeeperTimeWindow
    @State private var selectedProductID: String?
    @State private var selectedFilter: GatekeeperDigestFilter
    @State private var expandedEventIDs: Set<String>
    @State private var notesExpanded: Bool = false

    /// Optional overrides for quiet capture fixtures and tests.
    private var now: Date? { config.now }
    private var skipLifecycleFetch: Bool { config.skipLifecycleFetch }

    init(config: GatekeeperDigestWindow.Config) {
        self.config = config
        _selectedWindow = State(initialValue: config.initialWindow)
        _selectedProductID = State(initialValue: config.initialProductID)
        _selectedFilter = State(initialValue: config.initialFilter)
        _expandedEventIDs = State(initialValue: config.initialExpandedEventIDs)
        _notesExpanded = State(initialValue: config.initialNotesExpanded)
    }

    private var currentDate: Date { now ?? Date() }

    private var productOptions: [(id: String, name: String)] {
        var seen: Set<String> = []
        var list: [(id: String, name: String)] = []
        for product in model.activeProducts {
            if seen.insert(product.id).inserted {
                list.append((id: product.id, name: product.name))
            }
        }
        for detail in model.gatekeeperDigest.events {
            let pid = detail.event.productID
            if seen.insert(pid).inserted {
                list.append((id: pid, name: model.gatekeeperProductName(productID: pid)))
            }
        }
        return list.sorted { $0.name.localizedCaseInsensitiveCompare($1.name) == .orderedAscending }
    }

    private var digest: GatekeeperDigest {
        selectedProductID == nil ? model.gatekeeperDigest : model.gatekeeperWindowDigest
    }

    private var isLoading: Bool {
        selectedProductID == nil ? model.isGatekeeperDigestLoading : model.gatekeeperWindowRequestID != nil
    }

    private func refresh() {
        model.refreshGatekeeperWindow(productID: selectedProductID)
        if selectedProductID == nil { model.refreshGatekeeperDigest() }
    }

    private var summary: GatekeeperDigestSummary {
        GatekeeperDigestSummary.compute(
            from: digest.events,
            window: selectedWindow,
            productID: selectedProductID,
            now: currentDate
        )
    }

    private var filteredDetails: [GatekeeperEventDetail] {
        GatekeeperDigestChrome.filteredEvents(
            from: digest.events,
            window: selectedWindow,
            productID: selectedProductID,
            filter: selectedFilter,
            now: currentDate
        )
    }

    private var isDegraded: Bool {
        GatekeeperDigestChrome.isDegraded(
            summary24h: summary,
            isUnhealthy: model.hasBgCoordinatorHealthIssue
        )
    }

    var body: some View {
        VStack(spacing: 0) {
            header
            Divider()
            content
        }
        .frame(minWidth: 720, minHeight: 460)
        .background(Color(nsColor: .windowBackgroundColor))
        .onAppear {
            isOpen = true
            model.isGatekeeperDigestWindowVisible = true
            if !skipLifecycleFetch {
                refresh()
            }
        }
        .onChange(of: selectedProductID) { _, _ in
            if !skipLifecycleFetch { refresh() }
        }
        .onDisappear {
            model.refreshGatekeeperWindow(productID: nil)
            isOpen = false
            model.isGatekeeperDigestWindowVisible = false
        }
    }

    private var header: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(alignment: .center, spacing: 10) {
                Image(systemName: isDegraded ? "exclamationmark.shield.fill" : "shield.lefthalf.filled")
                    .font(.title3)
                    .foregroundStyle(isDegraded ? Color.orange : Color.accentColor)
                VStack(alignment: .leading, spacing: 2) {
                    Text("Gatekeeper Digest")
                        .font(.headline)
                    Text(summary.headline)
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                        .monospacedDigit()
                }
                Spacer(minLength: 12)

                Picker("Timeframe", selection: $selectedWindow) {
                    ForEach(GatekeeperTimeWindow.allCases) { window in
                        Text(window.label).tag(window)
                    }
                }
                .pickerStyle(.segmented)
                .labelsHidden()
                .frame(width: 156)

                Picker("Product", selection: $selectedProductID) {
                    Text("All products").tag(Optional<String>.none)
                    ForEach(productOptions, id: \.id) { option in
                        Text(option.name).tag(Optional(option.id))
                    }
                }
                .labelsHidden()
                .frame(minWidth: 140, maxWidth: 220)

                Button {
                    refresh()
                } label: {
                    if isLoading {
                        ProgressView()
                            .controlSize(.small)
                    } else {
                        Label("Refresh", systemImage: "arrow.clockwise")
                            .labelStyle(.iconOnly)
                    }
                }
                .disabled(!model.isConnected || isLoading)
                .help("Refresh gatekeeper digest")
            }

            if isDegraded {
                GatekeeperDegradedBanner(
                    bypassedCount: summary.bypassed,
                    isUnhealthy: model.hasBgCoordinatorHealthIssue,
                    compact: false
                )
            }

            if let error = selectedProductID == nil ? model.gatekeeperDigestError : model.gatekeeperWindowError {
                HStack(spacing: 8) {
                    Label(error, systemImage: "exclamationmark.triangle")
                        .font(.caption)
                        .foregroundStyle(.orange)
                    Spacer(minLength: 0)
                    if model.isConnected {
                        Button("Retry") {
                            refresh()
                        }
                        .controlSize(.small)
                    }
                }
            }

            if let caption = summary.truncationCaption {
                Text(caption).font(.caption).foregroundStyle(.secondary)
            }

            GatekeeperFilterPillBar(selection: $selectedFilter, summary: summary)
        }
        .padding(.horizontal, 16)
        .padding(.vertical, 12)
    }

    @ViewBuilder
    private var content: some View {
        if isLoading && digest.events.isEmpty {
            VStack(spacing: 10) {
                ProgressView()
                Text("Loading gatekeeper activity…")
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
        } else if filteredDetails.isEmpty {
            emptyState
        } else {
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 12) {
                    if !digest.notes.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                        notesCard
                    }
                    ForEach(filteredDetails) { detail in
                        let hydrated = model.gatekeeperEventDetail(for: detail)
                        let isExpanded = expandedEventIDs.contains(detail.event.id)
                        GatekeeperDigestEventCard(
                            detail: hydrated,
                            workItemLabel: model.gatekeeperSubjectLabel(for: hydrated.event),
                            productName: hydrated.event.subject == nil && selectedProductID == nil
                                ? model.gatekeeperProductName(productID: detail.event.productID)
                                : nil,
                            isExpanded: isExpanded,
                            isLoadingDetail: model.gatekeeperEventLoadingIDs.contains(detail.event.id),
                            detailError: model.gatekeeperEventErrorsByID[detail.event.id],
                            now: currentDate,
                            targetLabel: { model.gatekeeperWorkItemLabel(workItemID: $0) },
                            onToggleExpand: {
                                if isExpanded {
                                    expandedEventIDs.remove(detail.event.id)
                                } else {
                                    expandedEventIDs.insert(detail.event.id)
                                    if !skipLifecycleFetch && model.isConnected {
                                        model.loadGatekeeperEventDetail(eventId: detail.event.id)
                                    }
                                }
                            },
                            onRevealWorkItem: { targetID in
                                _ = model.revealWorkCard(targetID, productID: hydrated.targetProductID(targetID))
                            }
                        )
                    }
                }
                .padding(16)
            }
        }
    }

    private var notesCard: some View {
        DisclosureGroup(isExpanded: $notesExpanded) {
            GatekeeperCoordinatorNotesMarkdown(markdown: digest.notes, style: .panel)
                .padding(.top, 6)
        } label: {
            Label("Background coordinator notes", systemImage: "note.text")
                .font(.subheadline.weight(.medium))
                .foregroundStyle(.secondary)
        }
        .disclosureGroupStyle(.fullRow)
        .padding(12)
        .background(
            RoundedRectangle(cornerRadius: 8)
                .fill(Color(nsColor: .controlBackgroundColor))
        )
        .overlay(
            RoundedRectangle(cornerRadius: 8)
                .strokeBorder(Color(nsColor: .separatorColor), lineWidth: 1)
        )
    }

    private var emptyState: some View {
        VStack(spacing: 8) {
            Image(systemName: "shield.lefthalf.filled")
                .font(.system(size: 32))
                .foregroundStyle(.tertiary)
            Text(selectedFilter == .all
                 ? "No gatekeeper activity in the last \(selectedWindow.label)"
                 : "No \(selectedFilter.label.lowercased()) events in the last \(selectedWindow.label)")
                .font(.headline)
            Text(selectedFilter == .all
                 ? "Worker questions intercepted by the background coordinator will appear here."
                 : "Try switching the disposition filter or widening the time range.")
                .font(.subheadline)
                .foregroundStyle(.secondary)
                .multilineTextAlignment(.center)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .padding(32)
    }
}

/// One event card in `GatekeeperDigestWindow`, with board-reveal link, action
/// chips, and expandable before/after inspection.
struct GatekeeperDigestEventCard: View {
    let detail: GatekeeperEventDetail
    let workItemLabel: String
    let productName: String?
    let isExpanded: Bool
    let isLoadingDetail: Bool
    let detailError: String?
    let now: Date
    let targetLabel: (String) -> String
    let onToggleExpand: () -> Void
    let onRevealWorkItem: (String) -> Void

    private var workerInput: GatekeeperWorkerInputPresentation {
        GatekeeperWorkerInputPresentation.parse(
            payloadJSON: detail.event.originalPayloadJSON,
            triggerKind: detail.event.triggerKind
        )
    }

    private var headlineText: String {
        if let summary = detail.event.decisionSummary,
           !summary.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            return summary
        }
        return workerInput.headline
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(alignment: .firstTextBaseline, spacing: 8) {
                GatekeeperDispositionBadge(event: detail.event)
                Text(detail.event.triggerKind.displayLabel)
                    .font(.caption)
                    .foregroundStyle(.secondary)

                Button {
                    onRevealWorkItem(detail.event.workItemID)
                } label: {
                    Label(workItemLabel, systemImage: "arrow.up.right.square")
                        .font(.subheadline.weight(.semibold))
                        .lineLimit(1)
                        .truncationMode(.tail)
                }
                .buttonStyle(.link)
                .help("Reveal work item on the board")

                if let productName {
                    Text("· \(productName)")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                }

                Spacer(minLength: 8)

                Text(AutomationTime.relative(detail.event.createdAt, now: now))
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .monospacedDigit()
                    .help(AutomationTime.absolute(detail.event.createdAt) ?? "Time unavailable")
            }

            if !isExpanded || detail.event.decisionSummary?.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty != false {
                GatekeeperOutcomeView(summary: headlineText, actionDetails: detail.actions.map(\.detailJSON))
            }

            HStack(alignment: .center, spacing: 8) {
                if !detail.headlineActionChips.isEmpty {
                    GatekeeperActionChipsWrap(kinds: detail.headlineActionChips)
                }
                Spacer(minLength: 8)
                FullRowDisclosureHeader(isExpanded: Binding(get: { isExpanded }, set: { _ in onToggleExpand() })) {
                    Text(isExpanded ? "Hide before & after" : "Inspect before & after")
                    .font(.caption.weight(.medium))
                }
                .accessibilityIdentifier("boss.gatekeeperEventToggle.\(detail.event.id)")
            }

            ForEach(detail.actions.filter { $0.actionKind == .fileBossBug || $0.actionKind == .linkBossBug }) { action in
                Button {
                    onRevealWorkItem(action.targetID)
                } label: {
                    let presentation = GatekeeperActionDetailPresentation.parse(action: action)
                    Label("\(presentation.chipLabel): \(presentation.summaryText ?? targetLabel(action.targetID))",
                          systemImage: "arrow.up.right.square")
                }
                .buttonStyle(.link)
            }

            if isExpanded {
                Divider()
                GatekeeperBeforeAfterInspector(
                    detail: detail,
                    workerInput: workerInput,
                    isLoadingDetail: isLoadingDetail,
                    detailError: detailError,
                    now: now,
                    targetLabel: targetLabel,
                    onRevealWorkItem: onRevealWorkItem
                )
            }
        }
        .padding(14)
        .background(
            RoundedRectangle(cornerRadius: 10)
                .fill(Color(nsColor: .controlBackgroundColor))
        )
        .overlay(
            RoundedRectangle(cornerRadius: 10)
                .strokeBorder(
                    detail.event.isPassthrough
                        ? Color.orange.opacity(0.45)
                        : Color(nsColor: .separatorColor),
                    lineWidth: 1
                )
        )
    }
}

/// Side-by-side before/after inspector showing the worker's verbatim question or
/// blocker input alongside the coordinator's recorded actions and rewritten card.
struct GatekeeperBeforeAfterInspector: View {
    let detail: GatekeeperEventDetail
    let workerInput: GatekeeperWorkerInputPresentation
    let isLoadingDetail: Bool
    let detailError: String?
    let now: Date
    let targetLabel: (String) -> String
    let onRevealWorkItem: (String) -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            if isLoadingDetail {
                HStack(spacing: 6) {
                    ProgressView()
                        .controlSize(.small)
                    Text("Refreshing event detail…")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
            }
            if let detailError {
                Label(detailError, systemImage: "exclamationmark.triangle")
                    .font(.caption)
                    .foregroundStyle(.orange)
            }

            HStack(alignment: .top, spacing: 12) {
                beforeColumn
                    .frame(maxWidth: .infinity, alignment: .topLeading)
                afterColumn
                    .frame(maxWidth: .infinity, alignment: .topLeading)
            }
        }
    }

    private var beforeColumn: some View {
        VStack(alignment: .leading, spacing: 6) {
            Label("Before · Verbatim worker input", systemImage: "text.quote")
                .font(.caption.weight(.semibold))
                .foregroundStyle(.secondary)

            VStack(alignment: .leading, spacing: 6) {
                Text(workerInput.headline)
                    .font(.callout.weight(.medium))
                    .textSelection(.enabled)
                    .fixedSize(horizontal: false, vertical: true)

                if let explanation = workerInput.explanation {
                    Text(explanation)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .textSelection(.enabled)
                        .fixedSize(horizontal: false, vertical: true)
                }

                if let runSummary = workerInput.runSummary {
                    Divider()
                    Text("Worker run summary: \(runSummary)")
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                        .textSelection(.enabled)
                        .fixedSize(horizontal: false, vertical: true)
                }

                if let rawFallback = workerInput.rawFallback {
                    Text(rawFallback)
                        .font(.system(.caption2, design: .monospaced))
                        .foregroundStyle(.secondary)
                        .textSelection(.enabled)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
            .padding(10)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(
                RoundedRectangle(cornerRadius: 6)
                    .fill(Color(nsColor: .textBackgroundColor))
            )
        }
    }

    private var afterColumn: some View {
        VStack(alignment: .leading, spacing: 6) {
            Label("After · Coordinator actions & outcome", systemImage: "shield.lefthalf.filled")
                .font(.caption.weight(.semibold))
                .foregroundStyle(.secondary)

            VStack(alignment: .leading, spacing: 8) {
                if let summary = detail.event.decisionSummary,
                   !summary.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                    GatekeeperOutcomeView(summary: summary, actionDetails: detail.actions.map(\.detailJSON), legacyFont: .callout.weight(.medium))
                }

                if detail.actions.isEmpty {
                    Text(detail.event.isPassthrough
                         ? "Bypassed coordinator — original worker question passed through unchanged."
                         : "No mutations recorded for this event.")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                } else {
                    ForEach(detail.actions) { action in
                        let parsed = GatekeeperActionDetailPresentation.parse(action: action)
                        VStack(alignment: .leading, spacing: 4) {
                            HStack(alignment: .firstTextBaseline, spacing: 6) {
                                GatekeeperActionChip(kind: action.actionKind)
                                if parsed.dependencyEdge == nil && !action.targetID.isEmpty && action.targetID != detail.event.workItemID {
                                    Button {
                                        onRevealWorkItem(action.targetID)
                                    } label: {
                                        Text(targetLabel(action.targetID))
                                            .font(.caption.weight(.medium))
                                            .lineLimit(1)
                                            .truncationMode(.tail)
                                    }
                                    .buttonStyle(.link)
                                }
                                Spacer(minLength: 4)
                                Text(AutomationTime.relative(action.createdAt, now: now))
                                    .help(FriendlyDate.absolute(action.createdAt) ?? "Time unavailable")
                                    .font(.caption2)
                                    .foregroundStyle(.secondary)
                                    .monospacedDigit()
                            }

                            if let edge = parsed.dependencyEdge {
                                GatekeeperDependencyEdgeView(
                                    edge: edge,
                                    targetLabel: targetLabel,
                                    onRevealWorkItem: onRevealWorkItem
                                )
                            } else if let rewrittenText = parsed.rewrittenQuestionText {
                                Text(rewrittenText)
                                    .font(.caption.weight(.semibold))
                                    .textSelection(.enabled)
                                    .fixedSize(horizontal: false, vertical: true)
                            }
                            if parsed.dependencyEdge == nil {
                                if let rewrittenExplanation = parsed.rewrittenExplanation {
                                    Text(rewrittenExplanation)
                                        .font(.caption)
                                        .foregroundStyle(.secondary)
                                        .textSelection(.enabled)
                                        .fixedSize(horizontal: false, vertical: true)
                                } else if let summaryText = parsed.summaryText,
                                          summaryText != detail.event.decisionSummary {
                                    if action.actionKind == .writeNotes {
                                        GatekeeperCoordinatorNotesMarkdown(markdown: summaryText, style: .compact)
                                    } else {
                                        Text(summaryText)
                                            .font(.caption)
                                            .foregroundStyle(.secondary)
                                            .textSelection(.enabled)
                                            .fixedSize(horizontal: false, vertical: true)
                                    }
                                }
                            }
                        }
                        .padding(8)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .background(
                            RoundedRectangle(cornerRadius: 6)
                                .fill(Color(nsColor: .textBackgroundColor))
                        )
                    }
                }
            }
            .padding(10)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(
                RoundedRectangle(cornerRadius: 6)
                    .fill(Color.primary.opacity(0.03))
            )
        }
    }
}

private struct GatekeeperDependencyEdgeView: View {
    let edge: GatekeeperDependencyEdgeDetail
    let targetLabel: (String) -> String
    let onRevealWorkItem: (String) -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            if let dependentID = edge.dependentID {
                edgeLinkRow(label: "Dependent", workItemID: dependentID)
            }
            if let prerequisiteID = edge.prerequisiteID {
                edgeLinkRow(label: "Prerequisite", workItemID: prerequisiteID)
            }
            if let reason = edge.reason {
                edgeTextRow(label: "Reason", value: reason)
            }
            if let before = edge.before {
                edgeTextRow(label: "Before", value: before.displayText)
            }
            if let after = edge.after {
                edgeTextRow(label: "After", value: after.displayText)
            }
        }
    }

    private func edgeLinkRow(label: String, workItemID: String) -> some View {
        HStack(alignment: .firstTextBaseline, spacing: 6) {
            Text("\(label):")
                .font(.caption.weight(.medium))
                .foregroundStyle(.secondary)
            Button {
                onRevealWorkItem(workItemID)
            } label: {
                Text(targetLabel(workItemID))
                    .font(.caption.weight(.medium))
                    .lineLimit(1)
                    .truncationMode(.tail)
            }
            .buttonStyle(.link)
        }
    }

    private func edgeTextRow(label: String, value: String) -> some View {
        HStack(alignment: .firstTextBaseline, spacing: 6) {
            Text("\(label):")
                .font(.caption.weight(.medium))
                .foregroundStyle(.secondary)
            Text(value)
                .font(.caption)
                .foregroundStyle(.secondary)
                .textSelection(.enabled)
                .fixedSize(horizontal: false, vertical: true)
        }
    }
}

/// Background-coordinator notes through the shared `StructuredText` +
/// `bossMarkdown()` renderer used by the transcript, comments, and release notes.
struct GatekeeperCoordinatorNotesMarkdown: View {
    enum Style {
        /// Full-width "Background coordinator notes" panel: matches `.callout` (12pt)
        /// body size and primary foreground colour.
        case panel
        /// Half-width After-column "Updated notes" card: matches `.caption` (10pt)
        /// body size and secondary foreground colour alongside sibling action cards.
        case compact

        /// Scale relative to macOS's 13pt system body font so prose, headings, and
        /// inline code stay proportional to the surrounding card typography.
        var fontScale: CGFloat {
            switch self {
            case .panel: return 12.0 / 13.0
            case .compact: return 10.0 / 13.0
            }
        }
    }

    let markdown: String
    var style: Style = .panel

    var body: some View {
        StructuredText(markdown: markdown)
            .bossMarkdown()
            .textual.fontScale(style.fontScale)
            .textual.textSelection(.enabled)
            .foregroundStyle(style == .compact ? .secondary : .primary)
            .frame(maxWidth: .infinity, alignment: .leading)
            .fixedSize(horizontal: false, vertical: true)
    }
}

private struct GatekeeperOutcomeView: View {
    let summary: String
    let actionDetails: [String]
    var legacyFont: Font = .body

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            ForEach(Array(GatekeeperOutcomePresentation.sections(summary, actionDetails: actionDetails).enumerated()), id: \.offset) { _, section in
                if section.label.isEmpty {
                    Text(section.text)
                        .font(legacyFont)
                        .textSelection(.enabled)
                } else {
                    VStack(alignment: .leading, spacing: 3) {
                        Text(section.label)
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(.secondary)
                        GatekeeperCoordinatorNotesMarkdown(markdown: section.text)
                    }
                }
            }
        }
        .fixedSize(horizontal: false, vertical: true)
    }
}
