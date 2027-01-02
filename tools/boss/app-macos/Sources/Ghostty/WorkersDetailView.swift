import AppKit
import PaneLayout
import SwiftUI

/// Agents-tab shell. Observes the workspace (viewer map), ingests live-state
/// membership without a broad view subscription, and receives tab visibility from
/// `ContentView`. It does **not** observe `ChatViewModel`. Closures stay
/// outside `==` so a parent rebuild of the toggle handler cannot defeat
/// `.equatable()` at the call site.
///
/// Every attached run stays in the `ZStack` so ordinary pagination is a
/// display filter with no immediate teardown. Off-page and unplaced attached
/// surfaces stay mounted at zero opacity until they have been off screen past
/// `TerminalPaneSession.defaultOffscreenReleaseDelay` (unless in use or the
/// `release_offscreen_terminal_surfaces` kill switch is off), at which point
/// their surface and tmux client are freed and recreated when shown again.
///
/// Each run observes its own live value and derives its `WorkerSlotSnapshot`
/// from that value and the current viewer map (`WorkerSlotSnapshot.render`). A run the engine has
/// released is therefore the finished placeholder — or gone — the moment
/// the inputs say so, whether or not Agents was visible when the release,
/// detach, or slot reuse arrived. `.equatable()` on `WorkerSlotView` still
/// skips unchanged slot bodies because the snapshot is a value.
struct WorkersDetailView: View, @MainActor Equatable {
    @ObservedObject var workspace: WorkersWorkspaceModel
    let liveStates: LiveWorkerStateStore
    // Deliberately not observed: only `RemoteWorkersPanel` reads it, so a
    // snapshot must not invalidate the rest of the Agents tab.
    let remotePanes: RemotePaneViewerModel
    // Read per slot, so a conversation change invalidates only its own pane.
    let conversations: WorkerConversationStore?
    let isVisible: Bool
    let releaseOffscreenSurfacesEnabled: Bool
    let onRevealWorkItem: (String, String) -> Void

    // Hosted regression tests can inspect the rendered snapshot and substitute
    // a native terminal probe without starting a real terminal surface.
    var onSlotRender: ((String, WorkerSlotSnapshot) -> Void)?
    var terminalContent: WorkerSlotView.WorkerTerminalContent?

    @StateObject private var grid = AgentsGridModel()
    @State private var emptyFlavorCycle = Int.random(in: 0...10_000)
    @State private var remoteWorkers: [WorkerLiveState] = []

    init(
        workspace: WorkersWorkspaceModel,
        liveStates: LiveWorkerStateStore,
        remotePanes: RemotePaneViewerModel,
        isVisible: Bool,
        releaseOffscreenSurfacesEnabled: Bool = true,
        conversations: WorkerConversationStore? = nil,
        onRevealWorkItem: @escaping (String, String) -> Void = { _, _ in }
    ) {
        self.workspace = workspace
        self.liveStates = liveStates
        self.remotePanes = remotePanes
        self.conversations = conversations
        self.isVisible = isVisible
        self.releaseOffscreenSurfacesEnabled = releaseOffscreenSurfacesEnabled
        self.onRevealWorkItem = onRevealWorkItem
    }

    static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.workspace === rhs.workspace
            && lhs.liveStates === rhs.liveStates
            && lhs.remotePanes === rhs.remotePanes
            && lhs.conversations === rhs.conversations
            && lhs.isVisible == rhs.isVisible
            && lhs.releaseOffscreenSurfacesEnabled == rhs.releaseOffscreenSurfacesEnabled
    }

    var body: some View {
        let _ = AppIdleMeasurement.active?.work["agents_body", default: 0] += 1
        VStack(spacing: 0) {
            agentsHeader
            Divider()
            paneArea
            if !remoteWorkers.isEmpty {
                Divider()
                RemoteWorkersPanel(model: remotePanes, workers: remoteWorkers, isVisible: isVisible)
            }
        }
        .background(Color(nsColor: .separatorColor))
        .onAppear(perform: bindAndSync)
        .onDisappear { workspace.resetViewerAttachRequests(owner: "agents") }
        .task(id: isVisible) {
            guard isVisible else { return }
            while !Task.isCancelled {
                try? await Task.sleep(for: .seconds(5))
                guard !Task.isCancelled else { return }
                workspace.requestExecutionLabels(forReleasedRuns: releasedRunIds)
            }
        }
        .onChange(of: isVisible) { _, visible in
            if !visible { workspace.resetViewerAttachRequests(owner: "agents") }
            syncGrid()
            if visible {
                workspace.refreshExecutionLabels(forReleasedRuns: releasedRunIds)
            }
        }
        .onReceive(liveStates.$byRunID.combineLatest(liveStates.$feedUnavailable)) { states, unavailable in
            // Ingest membership even while hidden, without invalidating the
            // whole native layout for one worker's status text. Published
            // values arrive before the store changes, so use the supplied data.
            grid.sync(isVisible: isVisible, workspace: workspace, liveStates: liveStates,
                states: states, feedUnavailable: unavailable)
            workspace.requestExecutionLabels(forReleasedRuns:
                grid.renderRunIds(attached: workspace.viewersByRunId.keys).filter { states[$0] == nil })
            let remote = states.values
                .filter { $0.isSpokeHosted && $0.activity != .terminated && $0.activity != .errored }
                .sorted { ($0.startedAt ?? "", $0.runId) < ($1.startedAt ?? "", $1.runId) }
            if remoteWorkers != remote { remoteWorkers = remote }
        }
        .onChange(of: workspace.viewersByRunId) { _, _ in syncGrid() }
        .onChange(of: workspace.viewerAttachFailuresByRunId) { _, _ in syncGrid() }
        .onChange(of: workspace.interactivePoolSize) { _, _ in syncGrid() }
        .onChange(of: workspace.automationPoolSize) { _, _ in syncGrid() }
        .onChange(of: workspace.reviewSlotCount) { _, _ in syncGrid() }
        .onReceive(NotificationCenter.default.publisher(for: NSWindow.willStartLiveResizeNotification)) { _ in
            grid.liveResizeWillStart()
        }
        .onReceive(NotificationCenter.default.publisher(for: NSWindow.didEndLiveResizeNotification)) { _ in
            grid.liveResizeDidEnd()
        }
    }

    private var agentsHeader: some View {
        AgentsToolbar(grid: grid, feedUnavailable: grid.feedUnavailable)
    }

    // A single flat collection owns surfaces for their entire attached lifetime.
    private var paneArea: some View {
        let layout = grid.layout
        return GeometryReader { geo in
            ZStack(alignment: .topLeading) {
                AgentSurfaceCollection(
                    runIds: grid.renderRunIds(attached: workspace.viewersByRunId.keys),
                    layout: layout,
                    area: geo.size
                ) { runId, isOnSelectedPage in
                    AgentSurfaceSlot(
                        workspace: workspace, liveStates: liveStates, runId: runId,
                        viewer: workspace.viewersByRunId[runId],
                        viewerAttachFailure: workspace.viewerAttachFailuresByRunId[runId],
                        finishedLabel: workspace.executionLabelsByRunId[runId],
                        cachedPersona: grid.personaName(for: runId),
                        // `isVisible` is false whenever another screen is
                        // showing: this view stays mounted under it at
                        // opacity 0, so its surfaces must be told to stop.
                        isCellVisible: WorkerSlotView.cellVisible(
                            screenVisible: isVisible, onSelectedPage: isOnSelectedPage
                        ),
                        releaseOffscreenSurfacesEnabled: releaseOffscreenSurfacesEnabled,
                        isHighlighted: grid.highlightedRunId == runId,
                        onRevealWorkItem: onRevealWorkItem,
                        onSlotRender: onSlotRender, terminalContent: terminalContent,
                        conversations: conversations
                    )
                }
                idleCells(area: geo.size)
                if grid.layout.isEmpty { emptyState }
            }
        }
        .background(paneSizeReader)
    }

    private func cellFrame(page: PaneLayoutPage, localIndex: Int, area: CGSize) -> CGRect {
        let width = max(1, (area.width - CGFloat(page.shape.columns - 1)) / CGFloat(page.shape.columns))
        let height = max(1, (area.height - CGFloat(page.shape.rows - 1)) / CGFloat(page.shape.rows))
        let position = page.shape.position(ofLocalIndex: localIndex)
        return CGRect(x: CGFloat(position.column) * (width + 1), y: CGFloat(position.row) * (height + 1), width: width, height: height)
    }

    private var emptyState: some View {
        let crew = TrekPortraitGrid.workerNames
        let character = crew[abs(emptyFlavorCycle) % max(crew.count, 1)]
        return IdleCrewView(persona: character, title: grid.layout.filter.isActive && grid.layout.hiddenCount > 0
                ? "No agents match the filter" : "No agents running", flavorCycle: emptyFlavorCycle)
    }

    /// Decorative fillers for the selected page's unassigned rectangles.
    /// Hit testing is off so they never take focus or clicks from real panes.
    @ViewBuilder
    private func idleCells(area: CGSize) -> some View {
        if !grid.layout.isEmpty, let page = grid.layout.pages.first(where: { $0.index == grid.layout.selectedPage }) {
            ForEach(grid.idleCells(for: page), id: \.localIndex) { idle in
                let frame = cellFrame(page: page, localIndex: idle.localIndex, area: area)
                IdleCrewView(persona: idle.persona, title: idle.persona, flavorCycle: idle.flavorCycle, compact: true)
                    .frame(width: frame.width, height: frame.height)
                    .offset(x: frame.minX, y: frame.minY)
                    .allowsHitTesting(false)
                    .accessibilityHidden(true)
            }
        }
    }

    private var paneSizeReader: some View {
        GeometryReader { geo in
            Color.clear.preference(key: AgentsPaneSizeKey.self, value: geo.size)
        }
        .onPreferenceChange(AgentsPaneSizeKey.self) { size in
            Task { @MainActor in
                let liveResize = NSApp.windows.contains { $0.inLiveResize }
                grid.noteArea(width: size.width, height: size.height, inLiveResize: liveResize)
            }
        }
    }

    private func bindAndSync() {
        if let cell = workspace.runtime.lastCellSize {
            grid.noteCellSize(width: cell.width, height: cell.height)
        }
        workspace.runtime.onCellSizeChanged = { [grid] width, height in
            Task { @MainActor in
                grid.noteCellSize(width: width, height: height)
            }
        }
        workspace.runtime.onWorkerFocus = { [grid] sessionId in
            grid.setFocusedRun(String(sessionId.dropFirst("run-".count)))
        }
        Self.bindAgentReveal(grid: grid, workspace: workspace, liveStates: liveStates)
        workspace.isConversationRun = { [conversations, liveStates] runId in
            conversations?.isConversationRun(runId, live: liveStates.byRunID[runId].map(WorkerSlotLiveSlice.init)) == true
        }
        grid.onViewerAttachRequested = { [weak workspace] runs in
            workspace?.requestViewerAttach(forRuns: runs, owner: "agents")
        }
        syncGrid()
    }

    static func bindAgentReveal(
        grid: AgentsGridModel,
        workspace: WorkersWorkspaceModel,
        liveStates: LiveWorkerStateStore
    ) {
        workspace.agentsRevealHandler = { [grid, weak workspace, liveStates] runId in
            guard let workspace else { return .notMember }
            // Make membership current before validating the request; the
            // successful reveal will then switch navigation to Agents.
            grid.setVisible(true)
            Self.applyMembership(grid: grid, workspace: workspace, liveStates: liveStates, isVisible: true)
            return grid.reveal(runId: runId)
        }
    }

    /// Feeds every input change to the grid, visible or hidden. Hidden
    /// changes apply immediately under the layout's hidden rule; the only
    /// thing visibility gates is what is drawn.
    private func syncGrid() {
        Self.applyMembership(grid: grid, workspace: workspace, liveStates: liveStates, isVisible: isVisible)
        workspace.requestExecutionLabels(forReleasedRuns: releasedRunIds)
    }

    /// Runs drawn as finished. Their work item is named by the engine's
    /// durable record, not by live state the engine has dropped.
    private var releasedRunIds: [String] {
        grid.releasedRunIds(attached: workspace.viewersByRunId.keys, liveStates: liveStates)
    }

    private static func applyMembership(
        grid: AgentsGridModel,
        workspace: WorkersWorkspaceModel,
        liveStates: LiveWorkerStateStore,
        isVisible: Bool
    ) {
        grid.sync(isVisible: isVisible, workspace: workspace, liveStates: liveStates)
    }
}

/// A live-status publication changes only its run's subtree. Native surfaces
/// retain the collection's run identity across paging and membership changes.
// Workspace/grid data is passed as values by the observing parent. Holding
// only their object identities here would let SwiftUI skip an attach or label
// change while the per-run live value stays equal.
private struct AgentSurfaceSlot: View {
    let workspace: WorkersWorkspaceModel
    let liveStates: LiveWorkerStateStore
    let viewer: WorkerSlot?
    let viewerAttachFailure: String?
    let finishedLabel: ExecutionWorkLabel?
    let cachedPersona: String?
    let runId: String
    let isCellVisible: Bool
    let releaseOffscreenSurfacesEnabled: Bool
    let isHighlighted: Bool
    let onRevealWorkItem: (String, String) -> Void
    let onSlotRender: ((String, WorkerSlotSnapshot) -> Void)?
    let terminalContent: WorkerSlotView.WorkerTerminalContent?
    let conversations: WorkerConversationStore?
    @State private var live: WorkerLiveState?

    init(workspace: WorkersWorkspaceModel, liveStates: LiveWorkerStateStore,
         runId: String, viewer: WorkerSlot?, viewerAttachFailure: String?,
         finishedLabel: ExecutionWorkLabel?, cachedPersona: String?,
         isCellVisible: Bool, releaseOffscreenSurfacesEnabled: Bool, isHighlighted: Bool,
         onRevealWorkItem: @escaping (String, String) -> Void,
         onSlotRender: ((String, WorkerSlotSnapshot) -> Void)?,
         terminalContent: WorkerSlotView.WorkerTerminalContent?,
         conversations: WorkerConversationStore?) {
        self.workspace = workspace
        self.liveStates = liveStates
        self.viewer = viewer
        self.viewerAttachFailure = viewerAttachFailure
        self.finishedLabel = finishedLabel
        self.cachedPersona = cachedPersona
        self.runId = runId
        self.isCellVisible = isCellVisible
        self.releaseOffscreenSurfacesEnabled = releaseOffscreenSurfacesEnabled
        self.isHighlighted = isHighlighted
        self.onRevealWorkItem = onRevealWorkItem
        self.onSlotRender = onSlotRender
        self.terminalContent = terminalContent
        self.conversations = conversations
        _live = State(initialValue: liveStates.byRunID[runId])
    }

    var body: some View {
        let _ = AppIdleMeasurement.active?.work["agent_slot_body", default: 0] += 1
        let snapshot = WorkerSlotSnapshot.render(runId: runId, viewer: viewer,
            liveState: live, cachedPersona: cachedPersona,
            viewerAttachFailure: viewerAttachFailure, finishedLabel: finishedLabel,
            conversationRun: conversations?.conversationRuns.contains(runId) == true)
        let _ = onSlotRender?(runId, snapshot)
        WorkerSlotView(runtime: workspace.runtime, snapshot: snapshot, isCellVisible: isCellVisible,
            releaseOffscreenSurfacesEnabled: releaseOffscreenSurfacesEnabled,
            isHighlighted: isHighlighted, focusCoordinator: workspace.agentFocus, focusRunId: runId,
            onRevealWorkItem: onRevealWorkItem, terminalContent: terminalContent,
            conversations: conversations)
            .equatable()
            .onReceive(liveStates.$byRunID.map { $0[runId] }.removeDuplicates()) { live = $0 }
    }
}

private struct AgentsPaneSizeKey: PreferenceKey {
    static let defaultValue: CGSize = .zero
    static func reduce(value: inout CGSize, nextValue: () -> CGSize) {
        value = nextValue()
    }
}

/// Builds a pane's terminal surface the first time its cell draws it, keeps
/// it mounted across quick page flips, and releases it once it has been off
/// screen and unused past the idle delay (recreating it on the next draw).
private struct DeferredTerminalSurface<Content: View>: View {
    @ObservedObject var session: TerminalPaneSession
    let isDrawn: Bool
    let releaseOffscreenEnabled: Bool
    @ViewBuilder let content: () -> Content

    private struct VisibilityToken: Equatable {
        let sessionId: ObjectIdentifier
        let isDrawn: Bool
        let releaseOffscreenEnabled: Bool
    }

    var body: some View {
        Group {
            if isDrawn || session.surfaceRequested {
                content()
            } else {
                Color.black
            }
        }
        // Keyed on session, draw state, and kill switch so re-attach or a
        // flag toggle reconciles the off-screen release timer immediately.
        .onChange(
            of: VisibilityToken(
                sessionId: ObjectIdentifier(session),
                isDrawn: isDrawn,
                releaseOffscreenEnabled: releaseOffscreenEnabled
            ),
            initial: true
        ) { _, token in
            session.setSurfaceVisibilityState(
                isDrawn: token.isDrawn,
                releaseOffscreenEnabled: token.releaseOffscreenEnabled
            )
        }
    }
}

/// One worker slot. Equatable over `WorkerSlotSnapshot` so
/// `.equatable()` at the call site skips body evaluation when this
/// slot's own data has not changed. Closures are outside `==`.
///
/// The libghostty `NSViewRepresentable` lives in `WorkerPaneTerminalView`,
/// which observes the session independently: skipping this body's
/// evaluation leaves that representable mounted (no `dismantleNSView`).
struct WorkerSlotView: View, @MainActor Equatable {
    let runtime: GhosttyRuntime
    let snapshot: WorkerSlotSnapshot
    @State private var showsWorkerDetails = false
    /// True only while the Agents screen is showing and this slot's cell is
    /// on the selected page. Stops the terminal surface's renderer immediately
    /// without unmounting it; if the pane remains off screen and unused past
    /// the idle delay (and the kill switch is on), its surface is released.
    var isCellVisible = true
    /// Live value of `release_offscreen_terminal_surfaces`.
    var releaseOffscreenSurfacesEnabled = true
    /// Outline shown on the cell a focus request just revealed.
    var isHighlighted = false
    var focusCoordinator: AgentFocusCoordinator?
    var focusRunId: String?
    var onRevealWorkItem: ((String, String) -> Void)? = nil
    /// Source of the conversation body; the pane observes it itself.
    var conversations: WorkerConversationStore?
    /// Builds the terminal surface for a slot that has a session. Production
    /// leaves this `nil` and renders `WorkerPaneTerminalView`; tests inject a
    /// counting probe to observe the representable's create/dismantle
    /// lifecycle without a live libghostty surface. Outside `==`, like the
    /// other closure.
    let terminalContent: WorkerTerminalContent?

    /// Arguments: runtime, session, live-state-present, surface-visible. The
    /// visibility is computed once in `terminal(_:)` for both branches.
    typealias WorkerTerminalContent = @MainActor (GhosttyRuntime, TerminalPaneSession, Bool, Bool) -> AnyView

    init(
        runtime: GhosttyRuntime,
        snapshot: WorkerSlotSnapshot,
        isCellVisible: Bool = true,
        releaseOffscreenSurfacesEnabled: Bool = true,
        isHighlighted: Bool = false,
        focusCoordinator: AgentFocusCoordinator? = nil,
        focusRunId: String? = nil,
        onRevealWorkItem: ((String, String) -> Void)? = nil,
        terminalContent: WorkerTerminalContent? = nil,
        conversations: WorkerConversationStore? = nil
    ) {
        self.runtime = runtime
        self.snapshot = snapshot
        self.isCellVisible = isCellVisible
        self.releaseOffscreenSurfacesEnabled = releaseOffscreenSurfacesEnabled
        self.isHighlighted = isHighlighted
        self.focusCoordinator = focusCoordinator
        self.focusRunId = focusRunId
        self.onRevealWorkItem = onRevealWorkItem
        self.terminalContent = terminalContent
        self.conversations = conversations
    }

    /// A cell is visible only while the Agents screen is showing and the cell
    /// is on the selected page.
    static func cellVisible(screenVisible: Bool, onSelectedPage: Bool) -> Bool {
        screenVisible && onSelectedPage
    }

    /// The surface stays mounted at opacity 0 under a placeholder or
    /// viewer-missing card until the off-screen release delay elapses, so
    /// only a terminal body in a visible cell draws.
    static func surfaceVisible(isCellVisible: Bool, bodyKind: WorkerSlotSnapshot.BodyKind) -> Bool {
        isCellVisible && bodyKind == .terminal
    }

    static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.runtime === rhs.runtime
            && lhs.snapshot == rhs.snapshot
            && lhs.isCellVisible == rhs.isCellVisible
            && lhs.releaseOffscreenSurfacesEnabled == rhs.releaseOffscreenSurfacesEnabled
            && lhs.isHighlighted == rhs.isHighlighted
            && lhs.focusCoordinator === rhs.focusCoordinator
            && lhs.focusRunId == rhs.focusRunId
            && lhs.conversations === rhs.conversations
    }

    var body: some View {
        VStack(spacing: 0) {
            slotHeader
                .opacity(snapshot.isPlaceholder || snapshot.isExited ? 0.55 : 1)
            Divider()
            slotBody
        }
        .background(Color(nsColor: .windowBackgroundColor))
        .overlay {
            if isHighlighted {
                Rectangle()
                    .strokeBorder(Color.accentColor, lineWidth: 3)
                    .allowsHitTesting(false)
            }
        }
    }

    private var slotBody: some View {
        WorkerSlotBody(
            snapshot: snapshot,
            terminal: { terminal($0) },
            placeholder: { placeholderCard },
            viewerMissing: { viewerMissingCard },
            conversation: { conversationBody }
        )
    }

    @ViewBuilder
    private var conversationBody: some View {
        Group {
            if let conversations, let runId = snapshot.runId {
                // Off-screen panes stop following their run, like a hidden
                // terminal stops rendering.
                WorkerConversationPane(store: conversations, runId: runId, live: snapshot.live, isVisible: isCellVisible)
            } else {
                Text("This worker's conversation is not available here.")
                    .foregroundStyle(.secondary)
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
            }
        }
        .background { cardFocusTarget }
    }

    @ViewBuilder
    private var cardFocusTarget: some View {
        if let focusCoordinator, let focusRunId {
            AgentCardFocusTarget(coordinator: focusCoordinator, runId: focusRunId)
        }
    }

    private func terminal(_ session: TerminalPaneSession) -> some View {
        // The surface stays mounted at opacity 0 under a placeholder or
        // viewer-missing card (rendering stopped) and is released only once
        // off screen and unused past the idle delay.
        let surfaceVisible = Self.surfaceVisible(isCellVisible: isCellVisible, bodyKind: snapshot.bodyKind)
        return DeferredTerminalSurface(
            session: session,
            isDrawn: surfaceVisible,
            releaseOffscreenEnabled: releaseOffscreenSurfacesEnabled
        ) {
            if let terminalContent {
                terminalContent(runtime, session, snapshot.live != nil, surfaceVisible)
            } else {
                WorkerPaneTerminalView(
                    runtime: runtime,
                    session: session,
                    liveStatePresent: snapshot.live != nil,
                    isSurfaceVisible: surfaceVisible
                )
            }
        }
        .onChange(of: snapshot.displayName, initial: true) { _, name in
            session.setWorkerName(name)
        }
    }

    private var placeholderCard: some View {
        VStack(spacing: 8) {
            Spacer()
            personaPortrait(large: false)
            Text("\(snapshot.displayName) finished")
                .font(.callout.weight(.medium))
                .foregroundStyle(Color.white.opacity(0.7))
            // The same work item label the header shows, resolved by the
            // engine from the durable execution record.
            Text(snapshot.finishedSubtitle)
                .font(.callout)
                .foregroundStyle(Color.white.opacity(0.55))
                .multilineTextAlignment(.center)
                .padding(.horizontal, 16)
                .lineLimit(3)
            Spacer()
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .background(Color(nsColor: .black))
        .opacity(0.55)
    }

    private var viewerMissingCard: some View {
        VStack(spacing: 10) {
            Spacer()
            personaPortrait(large: true)
            Text(snapshot.displayName)
                .font(.title3.weight(.semibold))
                .foregroundStyle(Color.white.opacity(0.85))
            if WorkersWorkspaceModel.overflowSlotRange.contains(snapshot.slotId) {
                Text("Overflow").font(.caption).foregroundStyle(.orange)
            }
            if let badge = snapshot.headerBadge {
                AgentTypeBadge(type: badge, raw: snapshot.live?.agentType)
            }
            if let live = snapshot.live, let label = snapshot.statusPillLabel {
                statusPill(label, color: liveActivityColor(live))
            }
            // "Connecting…" only while nothing is known to have failed; a
            // refused or failed attach shows its reason (see
            // `WorkerSlotSnapshot.viewerMissingMessage`).
            Text(snapshot.viewerMissingMessage)
                .font(.callout)
                .foregroundStyle(snapshot.isViewerConnecting ? Color.white.opacity(0.6) : Color.orange.opacity(0.9))
                .multilineTextAlignment(.center)
                .padding(.horizontal, 16)
                .lineLimit(4)
                .accessibilityLabel(snapshot.isViewerConnecting ? "Connecting to the worker's terminal" : "Terminal not attached: \(snapshot.viewerMissingMessage)")
            Spacer()
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .background(Color(nsColor: .black))
        .background { cardFocusTarget }
    }

    @ViewBuilder
    private func personaPortrait(large: Bool) -> some View {
        if let nsImage = TrekIconAssets.portrait(forPersona: persona) {
            Image(nsImage: nsImage)
                .resizable()
                .interpolation(.none)
                .aspectRatio(contentMode: .fit)
                .frame(maxWidth: large ? 220 : 96, maxHeight: large ? 240 : 120)
                .opacity(0.85)
        } else if persona != nil {
            fallbackPortrait(size: large ? 96 : 64)
                .foregroundStyle(Color.white.opacity(0.4))
        }
    }

    private var persona: String? { snapshot.live?.name ?? snapshot.cachedPersona }

    /// For the names past the portrait roster.
    private func fallbackPortrait(size: CGFloat) -> some View {
        Image(systemName: "person.crop.circle.fill")
            .resizable()
            .aspectRatio(contentMode: .fit)
            .frame(width: size, height: size)
    }

    private var slotHeader: some View {
        HStack(spacing: 8) {
            if let nsImage = TrekIconAssets.portrait(forPersona: persona) {
                Image(nsImage: nsImage)
                    .resizable()
                    .interpolation(.none)
                    .aspectRatio(contentMode: .fit)
                    .frame(width: 28, height: 28)
                    .clipShape(RoundedRectangle(cornerRadius: 3, style: .continuous))
            } else if persona != nil {
                fallbackPortrait(size: 28)
                    .foregroundStyle(.secondary)
            }

            VStack(alignment: .leading, spacing: 1) {
                slotTaskLine

                slotSubtitle

                if snapshot.hasHeaderMetadataLine {
                    slotMetadataLine
                }
            }

            Spacer(minLength: 0)

            if let worker = snapshot.live, !snapshot.isPlaceholder {
                Button {
                    showsWorkerDetails.toggle()
                } label: {
                    Image(systemName: "info.circle")
                }
                .buttonStyle(.plain)
                .foregroundStyle(.secondary)
                .help("Worker details")
                .accessibilityLabel("Worker details")
                .popover(isPresented: $showsWorkerDetails) {
                    WorkerDetailsView(worker: worker)
                }
            }

            if WorkersWorkspaceModel.overflowSlotRange.contains(snapshot.slotId) {
                Text("Overflow").font(.caption).foregroundStyle(.orange)
            }
            if let badge = snapshot.headerBadge {
                AgentTypeBadge(type: badge, raw: snapshot.live?.agentType)
            }

            // Prefer engine-supplied LiveWorkerState — its activity is
            // driven by hook events rather than a screen-scrape that
            // always rendered "Agent Unknown". Fall back to a session-
            // observing pill until the worker's first hook fires, so
            // `.equatable()` skipping this body does not freeze the
            // fallback chrome.
            if let label = snapshot.statusPillLabel {
                // Normal work needs no extra badge beside the agent kind.
                if snapshot.showsStatusPill {
                    statusPill(label, color: snapshot.isPlaceholder ? .secondary : liveActivityColor(snapshot.live))
                }
            } else if let session = snapshot.session {
                WorkerSlotFallbackMonitorPill(session: session)
            }
        }
        .padding(.horizontal, 8)
        .padding(.vertical, snapshot.hasHeaderMetadataLine ? 4 : 6)
        .help(slotTooltip)
    }

    private var headerSeparator: some View {
        Text("·")
            .font(.caption2)
            .foregroundStyle(.tertiary)
            .layoutPriority(2)
    }

    /// Compact third header line: product · project · `T<n>` · `repo#n`,
    /// followed by the running driver and confirmed model (`OpenRouter · Ergo 1.0`).
    /// Single line; the project truncates first, then a long model id
    /// (middle ellipsis), then the work id and PR. Omitted entirely when
    /// the pane has neither work links nor a worker identity.
    @ViewBuilder
    private var slotMetadataLine: some View {
        let links = snapshot.headerWorkLinks
        let identity = snapshot.workerIdentity
        HStack(spacing: 4) {
            if let links {
                // Product first (short ids are unique only within a product),
                // then the project, which gives way first when the row is too
                // long.
                if let productName = links.productName {
                    Text(productName)
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                        .layoutPriority(1)
                        .accessibilityLabel("Product \(productName)")
                    headerSeparator
                }
                if let projectName = links.projectName {
                    Text(projectName)
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                        .truncationMode(.tail)
                        .layoutPriority(0)
                        .accessibilityLabel("Project \(projectName)")
                    headerSeparator
                }
                Button {
                    if let productId = links.productId {
                        onRevealWorkItem?(links.workItemId, productId)
                    }
                } label: {
                    Text(links.shortIdLabel)
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                }
                .buttonStyle(.plain)
                .pointerStyle(.link)
                .disabled(links.productId == nil)
                .layoutPriority(3)
                .help(links.title)
                .accessibilityLabel("ID \(links.shortIdLabel)")

                if let prURL = links.prURL, let prLabel = links.prLabel {
                    headerSeparator
                    if let url = URL(string: prURL) {
                        Link(destination: url) {
                            Text(prLabel)
                                .font(.caption2)
                                .foregroundStyle(.secondary)
                                .lineLimit(1)
                        }
                        .buttonStyle(.plain)
                        .pointerStyle(.link)
                        .layoutPriority(3)
                        .help(prURL)
                        .accessibilityLabel(prLabel)
                    }
                }
                if identity != nil {
                    headerSeparator
                }
            }
            if let identity, let text = identity.displayText {
                Text(text)
                    .font(.caption2)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                    .truncationMode(.middle)
                    .layoutPriority(2)
                    .help(identity.tooltip ?? text)
                    .accessibilityLabel(identity.accessibilityLabel ?? text)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    private func liveActivityColor(_ live: WorkerSlotLiveSlice?) -> Color {
        if live?.hungSince != nil { return .orange }
        if live?.activity == .idle, live?.isWaitingOnJob == true { return .secondary }
        switch live?.activity {
        case .working: return .blue
        case .waitingForInput: return .orange
        case .waitingOnWork: return .teal
        case .waitOverdue: return .yellow
        case .idle: return .green
        case .spawning: return .secondary
        case .errored: return .red
        case .terminated, nil: return .secondary
        }
    }

    private var slotTooltip: String {
        var parts: [String] = []
        if let runId = snapshot.runId {
            parts.append("run \(runId)")
        }
        parts.append("slot \(snapshot.slotId)")
        if let pool = snapshot.live?.pool, !pool.isEmpty {
            parts.append(pool)
        }
        if let project = snapshot.live?.projectName, !project.isEmpty {
            parts.append(project)
        } else if snapshot.runId != nil {
            parts.append("Unfiled")
        }
        if let identity = snapshot.workerIdentity,
           let modelID = identity.exactModelID,
           identity.modelDisplayName != nil {
            parts.append("model \(modelID)")
        }
        return parts.joined(separator: " · ")
    }

    /// First line in the titlebar — the overall task this worker is
    /// on. When ANTHROPIC_API_KEY is available and Claude generated a
    /// gerund phrase, it renders as `"<Name> is <gerund>"` (e.g.
    /// "Riker is fixing the fencer scraper"). When the key is absent
    /// or summarization failed, the engine sends the raw task title
    /// and this renders as `"<Name>: <title>"` (e.g. "Crusher:
    /// kanban: revision cards render broken") — grammatically correct
    /// and identifying the task without the gerund connector.
    @ViewBuilder
    private var slotTaskLine: some View {
        Text(snapshot.headerTitle)
            .font(.caption.weight(.semibold))
            .foregroundStyle(.secondary)
            .lineLimit(1)
            .help(snapshot.runId ?? "")
    }

    /// Second line in the titlebar — the engine's real-time
    /// live-status sentence (refreshed by the summarizer in
    /// `tools/boss/engine/live-status-runtime/src/live_status.rs`). When no live status is
    /// available we fall through to the activity label and then to "idle"
    /// so the line still anchors the pane visually. A finished pane shows
    /// its work item's title instead. The static
    /// pane-summary gerund is rendered on the first line via
    /// `slotTaskLine` and intentionally not duplicated here.
    @ViewBuilder
    private var slotSubtitle: some View {
        if snapshot.isPlaceholder {
            // A released run has no live state; the engine names its work
            // item from the durable record. Never the run id.
            Text(snapshot.finishedSubtitle)
                .font(.caption2)
                .foregroundStyle(.secondary)
                .lineLimit(1)
                .help(snapshot.finishedSubtitle)
                .accessibilityLabel(snapshot.finishedSubtitle)
        } else if snapshot.live?.activity == .terminated {
            Text("Exited")
                .font(.caption2)
                .foregroundStyle(.secondary)
        } else if snapshot.live?.hungSince != nil {
            Label("Hung — inspect or restart worker", systemImage: "hourglass")
                .font(.caption2)
                .foregroundStyle(.orange)
        } else if let recovering = snapshot.live?.recoveryStatus,
           !recovering.isEmpty
        {
            // Transient-recovery banner wins outright: it means the
            // worker looks idle but is actually being auto-resumed
            // after a Claude API error, which is exactly the case a
            // stale/generic "idle" subtitle would hide.
            HStack(alignment: .firstTextBaseline, spacing: 4) {
                Image(systemName: "arrow.triangle.2.circlepath")
                    .font(.caption2)
                    .foregroundStyle(.orange)
                TimelineView(.periodic(from: .now, by: 15)) { context in
                    Text(snapshot.live?.recoveryCaption(now: context.date) ?? recovering)
                        .accessibilityLabel("Recovering: \(snapshot.live?.recoveryCaption(now: context.date) ?? recovering)")
                }
                    .font(.caption2)
                    .foregroundStyle(.orange)
                    .lineLimit(1)
                    .help(FriendlyDate.absolute(epochSeconds: snapshot.live?.recoveryResumeAt) ?? snapshot.runId ?? "")
            }
        } else if let wait = snapshot.live?.waitCaption {
            HStack(alignment: .firstTextBaseline, spacing: 4) {
                if snapshot.live?.activity == .waitOverdue {
                    WorkerWaitingIndicator(
                        activity: snapshot.live?.activity,
                        lastEventAt: snapshot.live?.lastEventAt
                    )
                } else {
                    Image(systemName: "clock")
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                }
                Text(wait)
                    .font(.caption2)
                    .foregroundStyle(snapshot.live?.activity == .waitOverdue ? .yellow : .secondary)
                    .lineLimit(1)
                    .help(snapshot.runId ?? "")
                    .accessibilityLabel(wait)
            }
        } else if let live = snapshot.live?.liveStatus,
           !live.isEmpty
        {
            HStack(alignment: .firstTextBaseline, spacing: 4) {
                WorkerWaitingIndicator(
                    activity: snapshot.live?.activity,
                    lastEventAt: snapshot.live?.lastEventAt
                )
                Text(live)
                    .font(.caption2)
                    .foregroundStyle(liveStatusColor)
                    .lineLimit(1)
                    .help(snapshot.runId ?? "")
                    .accessibilityLabel("Live status: \(live)")
            }
        } else if snapshot.runId != nil {
            // No live-status sentence yet: say what the worker is doing in
            // words rather than printing the run id.
            Text(snapshot.live?.activity.agentsPaneLabel ?? "Starting")
                .font(.caption2)
                .foregroundStyle(.secondary)
                .lineLimit(1)
        } else {
            Text("idle")
                .font(.caption2)
                .foregroundStyle(.tertiary)
                .lineLimit(1)
        }
    }

    /// Match the Doing-card colour mapping: red for errored runs,
    /// tertiary for idle, `.secondary` otherwise. `waitingForInput`
    /// is no longer tinted accent-blue — it surfaces the explicit
    /// `WorkerWaitingIndicator` icon + tooltip in `slotSubtitle`
    /// instead, so the meaning is not carried by hue alone.
    private var liveStatusColor: Color {
        switch snapshot.live?.activity {
        case .errored:
            return .red
        case .idle:
            return Color(nsColor: .tertiaryLabelColor)
        default:
            return .secondary
        }
    }
}

struct AgentTypeBadge: View {
    let type: AgentType
    let raw: String?

    private var label: String { type.badgeLabel }

    var body: some View {
        Text(type == .unknown && !(raw ?? "").isEmpty ? "Unknown: \(raw ?? "")" : label)
            .font(.caption2.weight(.semibold))
            .lineLimit(1)
            .padding(.horizontal, 6)
            .padding(.vertical, 2)
            .background(color.opacity(0.16))
            .foregroundStyle(color)
            .clipShape(RoundedRectangle(cornerRadius: 4, style: .continuous))
            .help(helpText)
            .accessibilityLabel(type == .unknown ? "Unknown agent type \(raw ?? "")" : label)
    }

    private var color: Color {
        switch type {
        case .coding: .blue
        case .design: .purple
        case .review, .guide, .consolidation: .orange
        case .automation: .teal
        case .answer: .green
        case .unknown: .red
        }
    }

    private var helpText: String {
        if type == .unknown, let raw, !raw.isEmpty {
            return "Unknown agent type: \(raw)"
        }
        return label
    }
}

/// Fallback titlebar pill driven by the session's pane-monitor scrape.
/// Observes the session so it still updates while `WorkerSlotView` is
/// skipped by `.equatable()`. Only mounted when no `LiveWorkerState`
/// has arrived yet (the pre-hook window).
private struct WorkerSlotFallbackMonitorPill: View {
    @ObservedObject var session: TerminalPaneSession

    var body: some View {
        if session.paneMonitorState != .working {
            statusPill(
                session.paneMonitorState.label,
                color: paneMonitorStateColor(session.paneMonitorState)
            )
        }
    }
}

private func statusPill(_ text: String, color: Color) -> some View {
    Text(text)
        .font(.caption2.weight(.medium))
        .lineLimit(1)
        .padding(.horizontal, 8)
        .padding(.vertical, 4)
        .background(color.opacity(0.14))
        .foregroundStyle(color)
        .clipShape(Capsule())
}

private func paneMonitorStateColor(_ state: PaneMonitorState) -> Color {
    switch state {
    case .working: .blue
    case .ready: .green
    case .notDetected: .secondary
    case .unavailable: .orange
    }
}

private struct WorkerPaneTerminalView: View {
    let runtime: GhosttyRuntime
    @ObservedObject var session: TerminalPaneSession
    /// `true` once the engine has pushed a `LiveWorkerState` for this
    /// worker, which makes the titlebar pill hook-driven and the
    /// per-pane 0.5s viewport screen-scrape redundant.
    let liveStatePresent: Bool
    let isSurfaceVisible: Bool

    var body: some View {
        // Once the engine pushes a LiveWorkerState for this worker the
        // titlebar pill renders hook-driven activity and the per-pane
        // 0.5s viewport screen-scrape becomes redundant. Gate the
        // monitor so it only runs as the pre-hook fallback. Passing the
        // gate as a plain input (rather than mutating a @Published on
        // the session) keeps the reconcile out of the render pass —
        // including the spawn case where live state is already present
        // by the time this pane mounts (e.g. a re-render after a run
        // resumed).
        GhosttyTerminalView(
            runtime: runtime,
            session: session,
            launchSpec: session.launchSpec,
            paneMonitorEnabled: !liveStatePresent,
            isSurfaceVisible: isSurfaceVisible
        )
        .background(Color(nsColor: .black))
    }
}
