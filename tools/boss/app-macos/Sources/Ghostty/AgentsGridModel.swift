import CoreGraphics
import Foundation
import PaneLayout

/// Joins engine local membership with the run-keyed viewer map and drives
/// `PaneLayoutModel`. Cell, page, and order stay app-local; run id is
/// identity. The project/type filter starts at `.all` on every launch (this
/// model is created fresh with the view) and is never persisted.
@MainActor
final class AgentsGridModel: ObservableObject {
    static let geometryQuietInterval: TimeInterval = 0.3

    @Published private(set) var layout: PaneLayoutModel
    @Published private(set) var poolStrip = AgentsGridModel.defaultPoolStrip
    @Published private(set) var feedUnavailable = false
    /// Attached viewers whose run is not in any layout cell (engine
    /// released and compacted, detach not yet arrived). Keep their
    /// surfaces mounted until `DetachWorkerPane`.
    private var viewers: [String: WorkerSlot] = [:]
    var unplacedViewers: [WorkerSlot] {
        viewers.values.filter { $0.session != nil && !placedRunIds(in: layout).contains($0.runId ?? "") }
            .sorted { $0.slotId < $1.slotId }
    }
    /// Display names for projects seen on live members, keyed by project id.
    @Published private(set) var projectNames: [String: String] = [:]
    /// Projects with at least one live local member, in display order.
    @Published private(set) var memberProjects: [AgentProject] = []
    private var inLiveResize = false
    private var engineTerminalRunIds: Set<String> = []
    private var conversationRunIds: Set<String> = []
    var onViewerAttachRequested: (([String]) -> Void)?

    func requestViewersForVisiblePage() {
        guard layout.isVisible else { return }
        onViewerAttachRequested?(viewerlessRunIdsOnSelectedPage)
    }

    @Published private var personaByRun: [String: String] = [:]
    // Start time is immutable during normal live-status updates. Keep its
    // parsed value while the run is present, including while Agents is hidden;
    // membership, waiting state, and viewer ownership still update immediately.
    private var startsByRun: [String: (stamp: String?, date: Date)] = [:]
    private var layoutMembers: [String: PaneMember] = [:]
    /// Base persona names held by every accepted live state, local or
    /// remote. Remote workers draw from the same engine persona pool but
    /// never get a cell here, so this is kept apart from `personaByRun`.
    private var liveBusyPersonas: Set<String> = []
    private var pendingArea: PaneSize?
    private var lastCell = PaneSize(width: 0, height: 0)
    private var quietTask: Task<Void, Never>?

    static let defaultPoolStrip = "Interactive 0/\(WorkersWorkspaceModel.workerSlotCount) · Automation 0/\(WorkersWorkspaceModel.automationSlotCount) · Review 0/\(WorkersWorkspaceModel.maxReviewSlotCount)"

    /// Provisional metrics for the fixed 10pt worker font. Membership can
    /// arrive without any attached viewer, so pagination must not depend on
    /// libghostty creating a surface. A real cell measurement replaces these.
    static let fallbackCell = PaneSize(width: 6, height: 13)

    init(
        policy: PaneCapacityPolicy = .standard,
        geometry: PaneGeometry = PaneGeometry(
            area: PaneSize(width: 0, height: 0),
            cell: AgentsGridModel.fallbackCell
        ),
        isVisible: Bool = true
    ) {
        lastCell = geometry.cell
        layout = PaneLayoutModel(policy: policy, geometry: geometry, isVisible: isVisible)
    }

    func personaName(for runId: String) -> String? {
        personaByRun[runId]
    }

    /// Idle crew for the page's empty rectangles. Personas already assigned
    /// to any agent (visible, retained as a placeholder, or running on a
    /// remote host) are excluded.
    func idleCells(for page: PaneLayoutPage) -> [IdleGridCell] {
        let retained = personaByRun.values.map { TrekPortraitGrid.name(forPersona: $0) ?? $0 }
        return IdleGridCellPlanner.cells(
            for: page,
            busyPersonas: liveBusyPersonas.union(retained),
            seedRunIds: Array(placedRunIds(in: layout))
        )
    }

    func setVisible(_ visible: Bool) {
        guard visible != layout.isVisible else { return }
        replaceLayout { $0.setVisible(visible) }
    }

    func selectPage(_ page: Int) {
        replaceLayout { $0.selectPage(page) }
    }

    func tidy() {
        replaceLayout { $0.tidy() }
    }

    // MARK: - Filters

    /// Project choices: projects with live members, any project still checked
    /// (so it can be unchecked), and always Unfiled. Unfiled sorts last.
    var projectOptions: [AgentProject] {
        var options = Set(memberProjects)
        options.formUnion(layout.filter.projects ?? [])
        options.insert(.unfiled)
        return options.sorted { lhs, rhs in
            switch (lhs, rhs) {
            case (.unfiled, .unfiled): return false
            case (.unfiled, _): return false
            case (_, .unfiled): return true
            default: return projectLabel(lhs).localizedCaseInsensitiveCompare(projectLabel(rhs)) == .orderedAscending
            }
        }
    }

    /// Every badge kind is offered, including Unknown, so a worker with a
    /// missing or unrecognised wire type can always be filtered to. The
    /// menu labels are each kind's `badgeLabel`, the verb the pane shows.
    var typeOptions: [AgentType] { AgentType.allCases }

    func projectLabel(_ project: AgentProject) -> String {
        switch project {
        case .unfiled: return "Unfiled"
        case .project(let id): return projectNames[id].flatMap { $0.isEmpty ? nil : $0 } ?? id
        }
    }

    func toggleProject(_ project: AgentProject) {
        var next = layout.filter
        next.toggle(project: project)
        setFilter(next)
    }

    func toggleType(_ type: AgentType) {
        var next = layout.filter
        next.toggle(type: type)
        setFilter(next)
    }

    func clearFilter() {
        setFilter(.all)
    }

    /// A filter change ends the layout epoch. It only changes which members
    /// get cells; viewers, membership and execution are untouched.
    func setFilter(_ filter: PaneFilter) {
        replaceLayout { $0.setFilter(filter) }
    }

    /// Run outlined after an explicit focus request, so the reader can find
    /// the cell. Cleared after `highlightDuration`.
    @Published private(set) var highlightedRunId: String?
    /// Transient notice that a focus request cleared a hiding filter.
    @Published private(set) var filterClearedBanner: String?
    static let highlightDuration: TimeInterval = 3
    private var highlightTask: Task<Void, Never>?

    /// Reveal path for `bossctl agents focus` and Doing-card clicks: clear a
    /// hiding filter (with a banner), select the run's page, focus it, and
    /// outline it. Viewer-less members are revealed too; their card is the
    /// focus target.
    @discardableResult
    func reveal(runId: String) -> PaneRevealOutcome {
        var outcome = PaneRevealOutcome.notMember
        replaceLayout { outcome = $0.reveal(runId: runId) }
        guard outcome != .notMember else { return outcome }
        highlightedRunId = runId
        filterClearedBanner = outcome == .revealedClearingFilter
            ? "Filter cleared to show \(personaByRun[runId] ?? "this agent")."
            : nil
        highlightTask?.cancel()
        highlightTask = Task { [weak self] in
            try? await Task.sleep(nanoseconds: UInt64(AgentsGridModel.highlightDuration * 1_000_000_000))
            guard !Task.isCancelled else { return }
            self?.highlightedRunId = nil
            self?.filterClearedBanner = nil
        }
        return outcome
    }

    func setFocusedRun(_ runId: String?) {
        replaceLayout { $0.setFocusedRun(runId) }
    }

    /// Live members placed on the selected page that have no viewer yet, in
    /// cell order. These are the runs whose cards read "Connecting…" when
    /// the page is shown, and the ones the view asks the engine to attach.
    /// Off-page members are left to the engine's own retry: their surfaces
    /// would be mounted invisibly, and asking for them when their page is
    /// selected keeps each request tied to something the user can see.
    /// A run shown as a conversation needs no viewer.
    var viewerlessRunIdsOnSelectedPage: [String] {
        guard let page = layout.currentPage else { return [] }
        return page.cells.compactMap { cell in
            if case .occupied(let member) = cell.content, !member.hasViewer, !engineTerminalRunIds.contains(member.runId), !conversationRunIds.contains(member.runId) {
                return member.runId
            }
            return nil
        }
    }

    /// Authoritative membership + current viewer map, ordered around tab
    /// visibility. Going hidden hides first and coming back shows last, so
    /// a snapshot that arrives while Agents is hidden applies at once (the
    /// layout's hidden rule: released runs compact away, no placeholder)
    /// and re-entering Agents repacks current membership, never stale
    /// membership. Callers must call this on every input change, hidden or
    /// not — visibility is a rendering concern, not a reason to stop
    /// ingesting state.
    func apply(
        isVisible: Bool,
        states: [WorkerLiveState],
        viewers: [String: WorkerSlot],
        interactivePoolSize: Int,
        automationPoolSize: Int,
        reviewPoolSize: Int,
        feedUnavailable: Bool = false
    ) {
        if !isVisible { setVisible(false) }
        apply(
            states: states,
            viewers: viewers,
            interactivePoolSize: interactivePoolSize,
            automationPoolSize: automationPoolSize,
            reviewPoolSize: reviewPoolSize,
            feedUnavailable: feedUnavailable
        )
        if isVisible { setVisible(true) }
    }

    /// Run ids whose surfaces must be mounted: every placed run (occupied or
    /// placeholder) plus every attached viewer. A released run that the
    /// layout compacted away stays mounted, hidden, until `DetachWorkerPane`
    /// removes its viewer; a run that is neither placed nor attached is not
    /// rendered at all. This set is derived from current inputs only, so no
    /// earlier render can keep a finished run on screen.
    func renderRunIds(attached: some Collection<String>) -> [String] {
        placedRunIds(in: layout).union(attached).sorted()
    }

    func apply(
        states: [WorkerLiveState],
        viewers: [String: WorkerSlot],
        interactivePoolSize: Int,
        automationPoolSize: Int,
        reviewPoolSize: Int,
        feedUnavailable: Bool = false
    ) {
        if self.feedUnavailable != feedUnavailable {
            self.feedUnavailable = feedUnavailable
        }
        self.viewers = viewers
        let local = states.filter(\.isLocalMember)
        engineTerminalRunIds = Set(local.filter { WorkerSlotLiveSlice($0).isEngineTerminal }.map(\.runId))
        conversationRunIds = Set(local.filter(\.conversationFeed).map(\.runId))
        let busy = Set(states.compactMap { TrekPortraitGrid.name(forPersona: $0.name) })
        if liveBusyPersonas != busy { liveBusyPersonas = busy }
        var nextPersonas = personaByRun
        for state in local {
            if let name = state.name, !name.isEmpty {
                nextPersonas[state.runId] = name
            }
        }

        var names: [String: String] = [:]
        for state in local {
            if let id = state.projectId, !id.isEmpty, let name = state.projectName, !name.isEmpty {
                names[id] = name
            }
        }
        if projectNames != names { projectNames = names }
        let projects = Array(Set(local.map(\.agentProject)))
        if Set(memberProjects) != Set(projects) { memberProjects = projects }

        let members = local.map { state in
            let start: Date
            if let cached = startsByRun[state.runId], cached.stamp == state.startedAt {
                start = cached.date
            } else {
                AppIdleMeasurement.active?.work["grid_date_parse", default: 0] += 1
                start = state.startedAt.flatMap(WorkerStaleness.parse) ?? .distantFuture
                startsByRun[state.runId] = (state.startedAt, start)
            }
            return PaneMember(
                runId: state.runId,
                startedAt: start,
                project: state.agentProject,
                type: state.badgeType,
                isWaiting: state.activity.needsHuman,
                isWaitingOnJob: state.isWaitingOnJob,
                hasViewer: viewers[state.runId]?.session != nil
            )
        }
        let nextMembers = Dictionary(uniqueKeysWithValues: members.map { ($0.runId, $0) })
        if layoutMembers != nextMembers {
            layoutMembers = nextMembers
            replaceLayout { $0.updateMembers(members) }
        } else {
            // Status prose does not change cells. In particular, a hidden
            // layout must not repack all runs for an unchanged membership.
            // Viewer retry requests still follow their existing policy.
            requestViewersForVisiblePage()
        }
        let localRunIds = Set(local.map(\.runId))
        startsByRun = startsByRun.filter { localRunIds.contains($0.key) }

        let needed = Set(local.map(\.runId))
            .union(placedRunIds(in: layout))
            .union(viewers.keys)
        nextPersonas = nextPersonas.filter { needed.contains($0.key) }
        if personaByRun != nextPersonas { personaByRun = nextPersonas }

        let strip = Self.poolStrip(
            states: local,
            interactivePoolSize: interactivePoolSize,
            automationPoolSize: automationPoolSize,
            reviewPoolSize: reviewPoolSize
        )
        if poolStrip != strip {
            poolStrip = strip
        }
    }

    func noteArea(width: Double, height: Double, inLiveResize: Bool) {
        guard width > 0, height > 0, width.isFinite, height.isFinite else { return }
        pendingArea = PaneSize(width: width, height: height)
        self.inLiveResize = inLiveResize
        if inLiveResize {
            quietTask?.cancel()
            quietTask = nil
            return
        }
        if !layout.geometry.isMeasured {
            applyPendingGeometry()
        } else {
            scheduleQuietApply()
        }
    }

    func noteCellSize(width: Double, height: Double) {
        guard width > 0, height > 0, width.isFinite, height.isFinite else { return }
        lastCell = PaneSize(width: width, height: height)
        applyPendingGeometry()
    }

    func liveResizeWillStart() {
        inLiveResize = true
        quietTask?.cancel()
        quietTask = nil
    }

    func liveResizeDidEnd() {
        inLiveResize = false
        quietTask?.cancel()
        quietTask = nil
        applyPendingGeometry()
    }

    /// Test seam: skip the 300 ms quiet window.
    func flushGeometryForTesting() {
        liveResizeDidEnd()
    }

    /// Frame and visibility for a run's surface within `area`. Pane
    /// rectangles use the same `policy.gap` the capacity and shape math
    /// scores with. A run in no cell (released, detach pending) gets a usable
    /// hidden frame.
    func placement(for runId: String, area: CGSize) -> (frame: CGRect, visible: Bool) {
        Self.placement(for: runId, area: area, layout: layout)
    }

    static func placement(for runId: String, area: CGSize, layout: PaneLayoutModel) -> (frame: CGRect, visible: Bool) {
        placements(area: area, layout: layout)[runId] ?? unplacedFrame(area: area)
    }

    static func unplacedFrame(area: CGSize) -> (frame: CGRect, visible: Bool) {
        (CGRect(x: 0, y: 0, width: max(420, area.width), height: max(356, area.height)), false)
    }

    /// Pagination computes capacity and shapes. Resolve it once for the whole
    /// collection, rather than rebuilding every page for each mounted surface.
    static func placements(area: CGSize, layout: PaneLayoutModel) -> [String: (frame: CGRect, visible: Bool)] {
        var result: [String: (frame: CGRect, visible: Bool)] = [:]
        let gap = CGFloat(layout.policy.gap)
        for page in layout.pages {
            for cell in page.cells {
                let id: String?
                switch cell.content {
                case .occupied(let member): id = member.runId
                case .placeholder(let run): id = run
                case .empty: id = nil
                }
                guard let id else { continue }
                let columns = CGFloat(page.shape.columns)
                let rows = CGFloat(page.shape.rows)
                let width = max(1, (area.width - (columns - 1) * gap) / columns)
                let height = max(1, (area.height - (rows - 1) * gap) / rows)
                let position = page.shape.position(ofLocalIndex: cell.localIndex)
                let frame = CGRect(
                    x: CGFloat(position.column) * (width + gap),
                    y: CGFloat(position.row) * (height + gap),
                    width: width,
                    height: height
                )
                result[id] = (frame, page.index == layout.selectedPage)
            }
        }
        return result
    }

    static func poolStrip(
        states: [WorkerLiveState],
        interactivePoolSize: Int,
        automationPoolSize: Int,
        reviewPoolSize: Int
    ) -> String {
        let overflow = states.filter { WorkersWorkspaceModel.overflowSlotRange.contains($0.slotId) }.count
        let main = states.filter { $0.pool == "main" && !WorkersWorkspaceModel.overflowSlotRange.contains($0.slotId) }.count
        let automation = states.filter { $0.pool == "automation" }.count
        let review = states.filter { $0.pool == "review" }.count
        return "Interactive \(main)/\(interactivePoolSize) · Automation \(automation)/\(automationPoolSize) · Review \(review)/\(reviewPoolSize)"
            + (overflow > 0 ? " · Overflow \(overflow)/\(WorkersWorkspaceModel.overflowSlotRange.count)" : "")
    }

    private func scheduleQuietApply() {
        quietTask?.cancel()
        quietTask = Task { [weak self] in
            let nanos = UInt64(AgentsGridModel.geometryQuietInterval * 1_000_000_000)
            try? await Task.sleep(nanoseconds: nanos)
            guard !Task.isCancelled else { return }
            self?.applyPendingGeometry()
        }
    }

    private func applyPendingGeometry() {
        guard !inLiveResize else { return }
        let area = pendingArea ?? layout.geometry.area
        let cell = (lastCell.width > 0 && lastCell.height > 0) ? lastCell : layout.geometry.cell
        replaceLayout { $0.updateGeometry(PaneGeometry(area: area, cell: cell)) }
    }

    private func replaceLayout(_ mutate: (inout PaneLayoutModel) -> Void) {
        var next = layout
        mutate(&next)
        if next != layout {
            layout = next
        }
        requestViewersForVisiblePage()
    }

    private func placedRunIds(in layout: PaneLayoutModel) -> Set<String> {
        var ids = Set<String>()
        for page in layout.pages {
            for cell in page.cells {
                switch cell.content {
                case .occupied(let member):
                    ids.insert(member.runId)
                case .placeholder(let runId):
                    ids.insert(runId)
                case .empty:
                    break
                }
            }
        }
        return ids
    }
}

/// The single assembly point for the grid's inputs, shared by
/// `WorkersDetailView` and the tests so neither can drift from the other.
extension AgentsGridModel {
    /// Feeds the current workspace and live-state inputs to the grid.
    func sync(isVisible: Bool, workspace: WorkersWorkspaceModel, liveStates: LiveWorkerStateStore,
              states: [String: WorkerLiveState]? = nil, feedUnavailable: Bool? = nil) {
        AppIdleMeasurement.active?.work["grid_sync", default: 0] += 1
        apply(
            isVisible: isVisible,
            states: Array((states ?? liveStates.byRunID).values),
            viewers: workspace.viewersByRunId,
            interactivePoolSize: workspace.interactivePoolSize,
            automationPoolSize: workspace.automationPoolSize,
            reviewPoolSize: workspace.reviewSlotCount,
            feedUnavailable: feedUnavailable ?? liveStates.feedUnavailable
        )
    }

    /// Current render state for one mounted surface, from the current
    /// workspace and live-state inputs.
    func renderSnapshot(
        runId: String,
        workspace: WorkersWorkspaceModel,
        liveStates: LiveWorkerStateStore
    ) -> WorkerSlotSnapshot {
        WorkerSlotSnapshot.render(
            runId: runId,
            viewer: workspace.viewersByRunId[runId],
            liveState: liveStates.byRunID[runId],
            cachedPersona: personaName(for: runId),
            viewerAttachFailure: workspace.viewerAttachFailuresByRunId[runId],
            finishedLabel: workspace.executionLabelsByRunId[runId]
        )
    }

    /// Runs the render rule draws as finished — mounted but absent from the
    /// engine's live snapshot. Their title and PR come from the engine's
    /// durable execution record, so the view asks for labels for exactly
    /// these.
    func releasedRunIds(attached: some Collection<String>, liveStates: LiveWorkerStateStore) -> [String] {
        renderRunIds(attached: attached).filter { liveStates.byRunID[$0] == nil }
    }
}
