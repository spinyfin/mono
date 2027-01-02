import AppKit
import SwiftUI

/// The Activity window: the engine's feed of significant events, newest first.
/// The engine decides what appears, how it is grouped and worded; this view
/// passes the filters through and displays the answer.
struct ActivityFeedWindow: View {
    @EnvironmentObject private var chatModel: ChatViewModel
    /// Off for static captures, which preset the state and must not read.
    var loadsOnAppear = true
    /// Capture-only: expand this row so the Agents field is visible.
    var initiallyExpandedEventID: String? = nil
    /// Reports each row's top edge in the list's visible area, for hosted tests.
    var rowPositionProbe: ((String, CGFloat) -> Void)?

    var body: some View {
        WindowScopedContent(
            model: chatModel,
            identity: ActivityFeedWindowIdentity(
                loadsOnAppear: loadsOnAppear,
                initiallyExpandedEventID: initiallyExpandedEventID,
                hasRowProbe: rowPositionProbe != nil
            )
        ) {
            ActivityFeedWindowContent(
                loadsOnAppear: loadsOnAppear,
                initiallyExpandedEventID: initiallyExpandedEventID,
                rowPositionProbe: rowPositionProbe
            )
        }
        .equatable()
    }

    enum LinkAction: Equatable {
        case openURL(URL)
        case revealProject(id: String)
        case revealWorkItem(id: String)
        case openDocument(WorkItemHistoryLink.DocumentTarget, workItemId: String)
        case openCoordinator(target: String)
        case openTranscript(taskId: String, executionId: String)
        case none
    }

    static func resolveLinkAction(
        _ link: WorkItemHistoryLink,
        eventWorkItemId: String,
        isKnownProject: (String) -> Bool
    ) -> LinkAction {
        switch link.kind {
        case "pull_request", "origin":
            if let url = URL(string: link.target), let scheme = url.scheme, ["https", "http"].contains(scheme) {
                return .openURL(url)
            }
            if link.kind == "origin", isKnownProject(link.target) {
                return .revealProject(id: link.target)
            }
            return .revealWorkItem(id: link.target)
        case "work_item":
            return .revealWorkItem(id: link.target)
        case "document":
            return .openDocument(link.documentTarget(), workItemId: eventWorkItemId)
        case "coordinator_chat", "thread":
            return .openCoordinator(target: link.target)
        case "transcript":
            guard let target = link.transcriptTarget() else { return .none }
            return .openTranscript(
                taskId: target.workItemId ?? eventWorkItemId,
                executionId: target.executionId
            )
        default:
            return .none
        }
    }
}

private struct ActivityFeedWindowIdentity: Equatable {
    let loadsOnAppear: Bool
    let initiallyExpandedEventID: String?
    let hasRowProbe: Bool
}

private struct ActivityFeedWindowContent: View {
    @EnvironmentObject private var windowModel: WindowScopedModel
    private var model: ChatViewModel { windowModel.model }
    @Environment(\.openURL) private var openURL
    @Environment(\.openWindow) private var openWindow
    /// Off for static captures, which preset the state and must not read.
    var loadsOnAppear = true
    /// Capture-only: expand this row so the Agents field is visible.
    var initiallyExpandedEventID: String? = nil
    /// Reports each row's top edge in the list's visible area, for hosted tests.
    var rowPositionProbe: ((String, CGFloat) -> Void)?
    /// The row at the top of the list. The scroll view holds it in place when
    /// rows above it are dropped. Follow-head uses a top-edge target, not the
    /// first row, so the day header stays in view and the offset stays at 0.
    @State private var scrollPosition = ScrollPosition(idType: String.self)
    @AppStorage(SecondaryWindowMenu.activity.defaultsKey, store: BossDefaults.store) private var isOpen = false


    private static let topEdgePrefix = "activity-feed-top-"

    private func topEdgeID(_ generation: Int) -> String {
        Self.topEdgePrefix + String(generation)
    }

    private func isFeedRowID(_ id: String) -> Bool {
        !id.hasPrefix(Self.topEdgePrefix)
    }

    var body: some View {
        let state = model.activityFeed
        VStack(spacing: 0) {
            ActivityFeedFilterBar(model: model, state: state)
            Divider()
            content(state)
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                .overlay(alignment: .top) {
                    topOverlays(state)
                }
        }
        .frame(minWidth: 620, minHeight: 360)
        .accessibilityIdentifier("activity-feed-window")
        .onAppear {
            guard loadsOnAppear else { return }
            isOpen = true
            model.activityFeedAppeared()
        }
        .onDisappear {
            guard loadsOnAppear else { return }
            isOpen = false
            model.activityFeedDisappeared()
        }
        .onChange(of: model.selectedWorkProductID) { _, _ in
            if loadsOnAppear, windowModel.windowIsVisible { model.activityFeedSelectionChanged() }
        }
        .onChange(of: model.isConnected) { _, connected in
            guard loadsOnAppear, connected, windowModel.windowIsVisible else { return }
            model.activityFeedAppeared()
        }
        .onReceive(NSWorkspace.shared.notificationCenter.publisher(for: NSWorkspace.didWakeNotification)) { _ in
            noteWakeCatchUp()
        }
        .onReceive(NSWorkspace.shared.notificationCenter.publisher(for: NSWorkspace.screensDidWakeNotification)) { _ in
            noteWakeCatchUp()
        }
        .onChange(of: windowModel.windowIsVisible) { _, visible in
            // Hidden content does not re-evaluate, so a reconnect while covered
            // never hits onChange(isConnected). Catch up on every return.
            guard visible, loadsOnAppear else { return }
            model.activityFeedAppeared()
        }
    }

    private func noteWakeCatchUp() {
        guard loadsOnAppear, windowModel.windowIsVisible else { return }
        model.catchUpActivityFeedFromWake()
    }

    @ViewBuilder private func topOverlays(_ state: ActivityFeedState) -> some View {
        let showOffline = !model.isConnected
        let showError = state.error != nil && !state.isEmpty
        let showNewAbove = state.newAboveCount > 0
        let showBackToLatest = state.hasDroppedNewer && !showNewAbove
        if showOffline || showError || showNewAbove || showBackToLatest {
            VStack(spacing: 6) {
                if showOffline {
                    Label("Offline · reconnect to update activity", systemImage: "wifi.slash")
                        .font(.callout).foregroundStyle(.secondary)
                        .padding(.horizontal, 12).padding(.vertical, 6)
                        .background(.regularMaterial, in: Capsule())
                        .overlay(Capsule().strokeBorder(Color.primary.opacity(0.08), lineWidth: 1))
                }
                if showError { errorBanner(state) }
                if showNewAbove { jumpToNewButton(state.newAboveCount) }
                if showBackToLatest { backToLatestButton() }
            }
            .padding(.top, 8)
            .padding(.horizontal, 16)
        }
    }

    @ViewBuilder private func content(_ state: ActivityFeedState) -> some View {
        if state.disabled {
            ContentUnavailableView {
                Label("Activity is turned off", systemImage: "bell.slash")
            } description: {
                Text("The engine's activity feed is switched off. It returns when the feed is switched back on.")
            } actions: {
                Button("Check again") { model.reloadActivityFeed() }
            }
        } else if let error = state.error, state.isEmpty, !state.loading {
            ContentUnavailableView {
                Label("Activity could not be loaded", systemImage: "exclamationmark.triangle")
            } description: {
                Text(FriendlyDateProse.engine(error).text)
            } actions: {
                Button("Retry") { model.reloadActivityFeed() }
            }
        } else if !state.hasLoaded {
            ProgressView("Loading activity…").frame(maxWidth: .infinity, maxHeight: .infinity)
        } else if state.isEmpty, let cursor = state.nextCursor {
            if let error = state.olderError {
                ContentUnavailableView {
                    Label("Older activity could not be loaded", systemImage: "exclamationmark.triangle")
                } description: {
                    Text(FriendlyDateProse.engine(error).text)
                } actions: {
                    Button("Retry") { model.retryOlderActivity() }
                }
            } else {
                ProgressView("Loading older activity…")
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                    .id(cursor.seq)
                    .onAppear { model.loadOlderActivity() }
            }
        } else if state.isEmpty {
            ContentUnavailableView {
                Label("No activity yet", systemImage: "list.bullet.rectangle")
            } description: {
                Text(state.filters.isNarrowed
                     ? "No events match these filters."
                     : "Significant events appear here as work progresses.")
            } actions: {
                if state.filters.isNarrowed {
                    Button("Show all events") {
                        var filters = state.filters
                        filters.keyOnly = false
                        filters.types = []
                        model.setActivityFeedFilters(filters)
                    }
                }
            }
        } else {
            feed(state)
        }
    }

    private func feed(_ state: ActivityFeedState) -> some View {
        let showsProduct = state.filters.scope == .allProducts
        let firstSectionID = state.sections.first?.id
        return ScrollView {
            LazyVStack(alignment: .leading, spacing: 0, pinnedViews: []) {
                Color.clear
                    .frame(height: 16)
                    .id(topEdgeID(state.followHeadGeneration))
                ForEach(state.sections) { section in
                    Section {
                        ForEach(section.rows) { row in
                            ActivityFeedRowView(
                                row: row, showsProduct: showsProduct,
                                openLink: { link, _ in open(link, row: row) },
                                reveal: { reveal(row.event.event.workItemId, row: row) },
                                openRun: openTranscript,
                                initiallyExpanded: initiallyExpandedEventID == row.id
                            )
                            .onGeometryChange(for: CGFloat.self) { proxy in
                                proxy.frame(in: .scrollView).minY
                            } action: { top in
                                rowPositionProbe?(row.id, top)
                            }
                            // A small threshold, so a row taller than the
                            // viewport still counts while it is being read.
                            .onScrollVisibilityChange(threshold: 0.01) { isVisible in
                                state.viewport.noteRowVisibility(row.id, isVisible: isVisible)
                            }
                            // A destroyed row reports no visibility change.
                            .onDisappear {
                                state.viewport.noteRowVisibility(row.id, isVisible: false)
                            }
                        }
                    } header: {
                        Text(WorkItemHistoryPresentation.dayLabel(section.date))
                            .font(.headline)
                            .padding(.top, section.id == firstSectionID ? 0 : 14)
                            .padding(.bottom, 6)
                    }
                }
                footer(state)
            }
            .scrollTargetLayout()
            .padding(.horizontal, 16)
            .padding(.bottom, 16)
        }
        .scrollPosition($scrollPosition)
        .id(state.headRevision)
        .accessibilityIdentifier("activity-feed-list")
        .onScrollGeometryChange(for: CGFloat.self) { geo in
            geo.contentOffset.y
        } action: { _, offset in
            updatePin(atTop: offset <= 8)
        }
        .onChange(of: state.headRevision) { _, _ in
            scrollPosition.scrollTo(edge: .top)
        }
        .onChange(of: state.followHeadGeneration) { _, generation in
            // Unique top-edge id so equal `.top` targets are not dropped, then
            // the content edge so padding and the first day header stay in view.
            scrollPosition.scrollTo(id: topEdgeID(generation), anchor: .top)
            scrollPosition.scrollTo(edge: .top)
        }
        .onChange(of: scrollPosition) { _, position in
            guard let id = position.viewID(type: String.self), isFeedRowID(id) else { return }
            state.viewport.anchorRowID = id
            if id != state.events.first?.id {
                updatePin(atTop: false)
            }
        }
        .onDisappear { scrollPosition = ScrollPosition(idType: String.self) }
    }

    @ViewBuilder private func footer(_ state: ActivityFeedState) -> some View {
        if let error = state.olderError {
            HStack {
                Label("Older activity could not be loaded.", systemImage: "exclamationmark.triangle")
                    .foregroundStyle(.orange)
                    .help(FriendlyDateProse.engine(error).text)
                Button("Retry") { model.retryOlderActivity() }
            }
            .font(.callout)
            .padding(.top, 12)
        } else if state.loadingOlder {
            ProgressView().controlSize(.small)
                .frame(maxWidth: .infinity)
                .padding(.top, 12)
        } else if let cursor = state.nextCursor {
            // A new cursor is a new view, so it reads again while still on screen.
            Color.clear.frame(height: 1)
                .id(cursor.seq)
                .onAppear {
                    model.activityFeedFooterVisible = true
                    model.loadOlderActivity()
                }
                .onDisappear { model.activityFeedFooterVisible = false }
        }
    }

    private func errorBanner(_ state: ActivityFeedState) -> some View {
        HStack {
            Label("Activity could not be updated.", systemImage: "exclamationmark.triangle")
                .foregroundStyle(.orange)
                .help(FriendlyDateProse.engine(state.error ?? "").text)
            Button("Retry") { model.retryActivityFeed() }
        }
        .font(.callout)
        .padding(.horizontal, 12).padding(.vertical, 6)
        .background(.regularMaterial, in: Capsule())
        .overlay(Capsule().strokeBorder(Color.orange.opacity(0.35), lineWidth: 1))
    }

    private func jumpToNewButton(_ count: Int) -> some View {
        Button {
            scrollPosition.scrollTo(edge: .top)
            model.jumpToNewActivity()
        } label: {
            Label(count == 1 ? "1 new event" : "\(count) new events", systemImage: "arrow.up")
                .font(.callout)
                .padding(.horizontal, 12).padding(.vertical, 5)
                .background(.regularMaterial, in: Capsule())
                .overlay(Capsule().strokeBorder(Color.accentColor.opacity(0.4), lineWidth: 1))
        }
        .buttonStyle(.plain)
        .accessibilityIdentifier("activity-feed-jump-new")
        .help("Jump to the newest events. They are already in the list.")
    }

    /// Follow the head while the list is at offset zero; pin once the person
    /// has scrolled so a later insert cannot move the row they are reading.
    private func updatePin(atTop: Bool) {
        if model.activityFeed.pinVisibleRow == atTop {
            model.activityFeed.pinVisibleRow = !atTop
        }
        if atTop, model.activityFeed.newAboveCount > 0 {
            model.activityFeed.clearNewAbove()
        }
    }

    private func backToLatestButton() -> some View {
        Button {
            model.jumpToLatestActivity()
        } label: {
            Label("Showing older activity · Back to latest", systemImage: "arrow.up.to.line")
                .font(.callout)
                .padding(.horizontal, 12).padding(.vertical, 5)
                .background(.regularMaterial, in: Capsule())
                .overlay(Capsule().strokeBorder(Color.primary.opacity(0.12), lineWidth: 1))
        }
        .buttonStyle(.plain)
        .accessibilityIdentifier("activity-feed-back-to-latest")
    }

    private func open(_ link: WorkItemHistoryLink, row: ActivityFeedRow) {
        switch ActivityFeedWindow.resolveLinkAction(
            link,
            eventWorkItemId: row.event.event.workItemId,
            isKnownProject: { model.project(withID: $0) != nil }
        ) {
        case .openURL(let url):
            openURL(url)
        case .revealProject(let id):
            model.openPlannerInspector(projectID: id)
            bringMainWindowToFront()
        case .revealWorkItem(let itemID):
            reveal(itemID, row: row)
        case .openDocument(let doc, let workItemId):
            if let repo = doc.repoRemoteURL {
                let shortID = row.event.event.workItemShortId.map { "\($0)" } ?? workItemId
                model.openDesignDocViaEngine(
                    ref: DesignDocRef(repoRemoteURL: repo, path: doc.path, gitRef: doc.gitRef ?? "HEAD"),
                    title: link.label,
                    artifact: nil,
                    projectShortID: shortID
                )
                openWindow(id: "async-markdown-viewer")
            } else if let task = model.task(withID: workItemId) {
                model.openWorkItemDoc(task)
            } else {
                reveal(workItemId, row: row)
            }
        case .openCoordinator(let target):
            model.openCoordinatorConversation(target: target)
        case .openTranscript(let taskId, let executionId):
            model.requestTranscriptSelection(taskId: taskId, executionId: executionId, runId: nil)
            openWindow(id: "transcript-viewer", value: TranscriptViewerRef(
                taskId: taskId, preselectExecutionId: executionId, preselectRunId: nil))
        case .none:
            break
        }
    }

    private func openTranscript(_ run: ActivityActor.Run) {
        model.requestTranscriptSelection(taskId: run.workItemId, executionId: run.executionId, runId: run.runId)
        openWindow(id: "transcript-viewer", value: TranscriptViewerRef(
            taskId: run.workItemId,
            preselectExecutionId: run.executionId,
            preselectRunId: run.runId
        ))
    }

    private func reveal(_ itemID: String, row: ActivityFeedRow) {
        model.revealWorkCard(itemID, productID: row.event.product.id)
        bringMainWindowToFront()
    }

    private func bringMainWindowToFront() {
        if let main = MainWindowQuit.mainWindow(in: NSApp.windows) {
            if main.isMiniaturized { main.deminiaturize(nil) }
            main.makeKeyAndOrderFront(nil)
        }
    }
}

private struct ActivityFeedFilterBar: View {
    let model: ChatViewModel
    let state: ActivityFeedState

    var body: some View {
        HStack(spacing: 12) {
            Picker("Products", selection: binding(\.scope)) {
                Text(productName).tag(ActivityFeedFilters.Scope.selectedProduct)
                Text("All products").tag(ActivityFeedFilters.Scope.allProducts)
            }
            .pickerStyle(.segmented).labelsHidden().fixedSize()
            .accessibilityIdentifier("activity-feed-scope")
            Picker("Importance", selection: binding(\.keyOnly)) {
                Text("All events").tag(false)
                Text("Key events").tag(true)
            }
            .pickerStyle(.segmented).labelsHidden().fixedSize()
            .accessibilityIdentifier("activity-feed-importance")
            Menu {
                ForEach(ActivityEventType.allCases) { type in
                    Toggle(type.title, isOn: typeBinding(type))
                }
                Divider()
                Button("Any type") { set { $0.types = [] } }
                    .disabled(state.filters.types.isEmpty)
            } label: {
                Label(typeTitle, systemImage: "line.3.horizontal.decrease.circle")
            }
            .fixedSize()
            .accessibilityIdentifier("activity-feed-types")
            Spacer()
            if state.loading { ProgressView().controlSize(.small) }
            Button("Refresh", systemImage: "arrow.clockwise") {
                state.hasLoaded ? model.refreshActivityFeedNow() : model.reloadActivityFeed()
            }
            .buttonStyle(.borderless)
            .disabled(!model.isConnected || state.loading)
        }
        .padding(.horizontal, 16).padding(.vertical, 8)
    }

    private var productName: String {
        model.products.first { $0.id == model.currentSelectedProductID }?.name ?? "This product"
    }

    private var typeTitle: String {
        let types = ActivityEventType.allCases.filter(state.filters.types.contains)
        switch types.count {
        case 0: return "Any type"
        case 1: return types[0].title
        default: return "\(types.count) types"
        }
    }

    private func set(_ change: (inout ActivityFeedFilters) -> Void) {
        var filters = state.filters
        change(&filters)
        model.setActivityFeedFilters(filters)
    }

    private func binding<Value>(_ path: WritableKeyPath<ActivityFeedFilters, Value>) -> Binding<Value> {
        Binding(get: { state.filters[keyPath: path] }, set: { value in set { $0[keyPath: path] = value } })
    }

    private func typeBinding(_ type: ActivityEventType) -> Binding<Bool> {
        Binding(
            get: { state.filters.types.contains(type) },
            set: { on in set { if on { $0.types.insert(type) } else { $0.types.remove(type) } } }
        )
    }
}

/// One feed row: the history row (time, sentence, links) with the item it is
/// about underneath.
struct ActivityFeedRowView: View {
    let row: ActivityFeedRow
    let showsProduct: Bool
    let openLink: (WorkItemHistoryLink, WorkItemHistoryEvent) -> Void
    let reveal: () -> Void
    var openRun: ((ActivityActor.Run) -> Void)?
    var initiallyExpanded = false

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            WorkHistoryEventRow(row: row.presentation, ownPR: nil, openLink: openLink,
                                origin: nil, initiallyExpanded: initiallyExpanded,
                                itemName: row.event.itemName, actors: row.event.actors, openRun: openRun)
            HStack(spacing: 6) {
                Button(action: reveal) {
                    HStack(spacing: 6) {
                        if let id = row.event.itemIDLabel {
                            Text(id).foregroundStyle(.secondary).monospacedDigit()
                        }
                        Text(row.event.itemName ?? row.event.event.workItemId).lineLimit(1)
                    }
                }
                .buttonStyle(.link)
                .help("Show on the board")
                .accessibilityIdentifier("activity-item-" + row.event.event.workItemId)
                if showsProduct {
                    Text("· " + row.event.product.name).foregroundStyle(.secondary).lineLimit(1)
                }
                if row.event.importance == "key" {
                    Text("Key")
                        .font(.caption2.weight(.medium))
                        .padding(.horizontal, 5).padding(.vertical, 1)
                        .background(Color.accentColor.opacity(0.14), in: Capsule())
                }
            }
            .font(.callout)
            .padding(.leading, 26)
            .padding(.bottom, 6)
        }
    }
}
