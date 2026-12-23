import AppKit
import Darwin
import Foundation
import GhosttyKit
import PaneLayout

@MainActor
final class WorkersWorkspaceModel: ObservableObject {
    /// Interactive/main pool capacity. Mirrors `MAX_WORKER_POOL_SIZE`.
    /// Slot ids are engine capacity handles; they are not Agents-view pages.
    static let workerSlotCount = 32
    /// Main indexes 1...16 use slot ids 1...16, directly below the automation
    /// range. Mirrors the lower main range of the engine's legacy slot codec
    /// (`boss_protocol::worker_identity`).
    static let lowerMainSlotRange = 1...16
    /// Main indexes 17...32 use slot ids 45...60, above the progression range,
    /// so the automation/review/progression slot ids never moved when the main
    /// pool grew past 16.
    static let upperMainSlotRange = 45...60
    /// Eight slots reserved for explicit CLI launches at main-pool capacity.
    static let overflowSlotRange = 61...68
    /// Automation pool occupies slot IDs immediately above the lower main range.
    /// Matches MAX_AUTOMATION_POOL_SIZE in coordinator.rs.
    static let automationSlotCount = 8
    static let automationSlotBase = lowerMainSlotRange.upperBound + 1   // 17
    static let automationSlotRange = automationSlotBase...(automationSlotBase + automationSlotCount - 1)  // 17...24
    /// Review pool occupies slot IDs immediately above the automation pool.
    /// The count is set dynamically via configureSlots(workerCount:automationCount:reviewCount:)
    /// when the engine pushes EnginePoolConfig on RegisterAppSession.
    /// The initial value of 16 matches DEFAULT_REVIEW_POOL_SIZE in coordinator.rs.
    static let reviewSlotBase = automationSlotBase + automationSlotCount   // 25
    /// Maximum review pool width. Mirrors `MAX_REVIEW_POOL_SIZE` in
    /// `engine/storage-values/src/pool_policy.rs`; the engine reserves this
    /// many slot ids for review even when fewer are configured.
    static let maxReviewSlotCount = 16
    /// Progression pool width. Mirrors `MAX_PROGRESSION_POOL_SIZE` in
    /// `engine/storage-values/src/pool_policy.rs`. If either engine constant
    /// changes, change these with it, or the engine will request slots the
    /// viewer rejects as unknown.
    static let progressionSlotCount = 4
    /// Progression follows the full review range, independent of the
    /// configured review count.
    static let progressionSlotBase = reviewSlotBase + maxReviewSlotCount   // 41
    static let progressionSlotRange = progressionSlotBase...(progressionSlotBase + progressionSlotCount - 1)  // 41...44

    /// Engine-pushed pool sizes for the Agents pool strip. Existing
    /// viewers survive capacity changes until detached.
    @Published private(set) var interactivePoolSize: Int = WorkersWorkspaceModel.workerSlotCount
    @Published private(set) var automationPoolSize: Int = 8
    @Published private(set) var reviewSlotCount: Int = 16

    var reviewSlotRange: ClosedRange<Int> {
        WorkersWorkspaceModel.reviewSlotBase...(WorkersWorkspaceModel.reviewSlotBase + reviewSlotCount - 1)
    }

    let runtime: GhosttyRuntime
    /// Authoritative viewer identity, keyed by run id. Layout cells are
    /// a separate presentation concern in `AgentsGridModel`.
    @Published private(set) var viewersByRunId: [String: WorkerSlot] = [:]
    /// Why this app refused the engine's most recent `AttachWorkerPane` for
    /// a run, keyed by run id. Written on every rejection in
    /// `attachWorkerPane`, cleared by a later successful attach or a detach
    /// for the same run. The Agents card renders it so a live worker whose
    /// viewer this app turned away shows the reason instead of
    /// "Connecting…".
    @Published private(set) var viewerAttachFailuresByRunId: [String: String] = [:]
    /// Asks the engine to send `AttachWorkerPane` for a run again. Wired by
    /// `ContentView` to `ChatViewModel.requestWorkerPaneAttach(runId:)`;
    /// `nil` in builds without an engine connection (tests).
    var onViewerAttachRequested: ((String) -> Void)?
    /// Runs a re-attach has already been requested for since the Agents
    /// view last became visible. One request per run per visibility
    /// episode: the engine answers with an attach (which clears the entry)
    /// or with a failure reason on the live-state topic — either way a
    /// repeat request would add nothing. Cleared when the view is hidden so
    /// bringing it back asks again.
    private var requestedViewerRunIds: Set<String> = []
    private var viewerRequestsByOwner: [String: Set<String>] = [:]

    /// The engine's work-item labels for runs it has released, keyed by run id
    /// (the execution id). A released run has no live state, so its finished
    /// pane resolves its title and PR here instead; this is only the engine's
    /// last answer, refreshed on work-item changes and session registration so
    /// a renamed work item or a newly bound PR is picked up.
    @Published private(set) var executionLabelsByRunId: [String: ExecutionWorkLabel] = [:]
    /// Asks the engine to resolve labels for runs. Wired by `ContentView` to
    /// `ChatViewModel.requestExecutionLabels(runIds:)`; `nil` in builds
    /// without an engine connection (tests).
    var onExecutionLabelsRequested: (([String]) -> Void)?
    /// Requests expire so lost, rejected or undecodable replies are retried.
    private var requestedLabelRunIds: Set<String> = []
    private var labelRequestDates: [String: Date] = [:]
    private var releasedLabelRunIds: Set<String> = []

    /// Session registration or a work-item mutation invalidates the last answer.
    func invalidateExecutionLabels() {
        refreshExecutionLabels(forReleasedRuns: releasedLabelRunIds.sorted())
    }

    init() {
        self.runtime = GhosttyRuntime.shared
    }

    /// Ask the engine for the label of every released run in `runIds` that has
    /// neither a label nor an outstanding request. Also drops labels for runs
    /// no longer rendered, so the map is bounded by what is on screen.
    func requestExecutionLabels(forReleasedRuns runIds: [String], now: Date = Date()) {
        let wanted = Set(runIds)
        releasedLabelRunIds = wanted
        let expired = Set(labelRequestDates.filter { now.timeIntervalSince($0.value) >= 10 }.keys)
        labelRequestDates = labelRequestDates.filter { wanted.contains($0.key) && now.timeIntervalSince($0.value) < 10 }
        requestedLabelRunIds.formIntersection(Set(labelRequestDates.keys))
        if executionLabelsByRunId.keys.contains(where: { !wanted.contains($0) }) {
            executionLabelsByRunId = executionLabelsByRunId.filter { wanted.contains($0.key) }
        }
        requestedLabelRunIds.formIntersection(wanted)
        let missing = runIds.filter {
            (executionLabelsByRunId[$0] == nil
                || executionLabelsByRunId[$0]?.status != .resolved || expired.contains($0))
                && !requestedLabelRunIds.contains($0)
        }
        guard !missing.isEmpty else { return }
        requestedLabelRunIds.formUnion(missing)
        for id in missing { labelRequestDates[id] = now }
        onExecutionLabelsRequested?(missing)
    }

    /// The Agents view came into sight: ask again for every released run so a
    /// title or PR that changed since the last answer is picked up. The
    /// previous labels stay on screen until the new ones arrive.
    func refreshExecutionLabels(forReleasedRuns runIds: [String]) {
        releasedLabelRunIds = Set(runIds)
        requestedLabelRunIds = Set(runIds)
        labelRequestDates = Dictionary(uniqueKeysWithValues: Set(runIds).map { ($0, Date()) })
        guard !runIds.isEmpty else { return }
        onExecutionLabelsRequested?(runIds)
    }

    /// Store the engine's answer. Only runs this model asked about are kept,
    /// so a late reply for a run that has since left the view cannot grow the
    /// map.
    func applyExecutionLabels(_ labels: [ExecutionWorkLabel]) {
        var next = executionLabelsByRunId
        for label in labels where requestedLabelRunIds.contains(label.executionId) {
            next[label.executionId] = label
        }
        // Keep unresolved replies throttled until the request expires. They may
        // represent a temporary database read failure, so never cache them forever.
        let resolvedIds = labels.filter { $0.status == .resolved }.map(\.executionId)
        requestedLabelRunIds.subtract(resolvedIds)
        for id in resolvedIds { labelRequestDates.removeValue(forKey: id) }
        if next != executionLabelsByRunId {
            executionLabelsByRunId = next
        }
    }

    /// Request the engine re-attach viewers for live members the Agents
    /// view is showing without a terminal. Call when a page or the view
    /// itself comes into sight, never from a timer: the engine retries a
    /// failed attach on its own bounded schedule, and this is the
    /// user-driven path for anything that schedule gave up on. Runs that
    /// already have a viewer, or that were asked for in this visibility
    /// episode, are skipped.
    func requestViewerAttach(forRuns runIds: [String], owner: String = "agents") {
        for runId in runIds {
            guard viewersByRunId[runId]?.session == nil else { continue }
            viewerRequestsByOwner[owner, default: []].insert(runId)
            guard !requestedViewerRunIds.contains(runId) else { continue }
            requestedViewerRunIds.insert(runId)
            onViewerAttachRequested?(runId)
        }
    }

    /// The Agents view went out of sight: the next time it shows, every
    /// still-viewerless member may be asked for again.
    func resetViewerAttachRequests(owner: String = "agents") {
        let runs = viewerRequestsByOwner.removeValue(forKey: owner) ?? []
        for run in runs where !viewerRequestsByOwner.values.contains(where: { $0.contains(run) }) {
            requestedViewerRunIds.remove(run)
        }
    }

    /// A single surface stopped showing one run: allow it to be asked for
    /// again without clearing requests other surfaces still own.
    func endViewerAttachRequest(forRun runId: String, owner: String = "agents") {
        viewerRequestsByOwner[owner]?.remove(runId)
        if !viewerRequestsByOwner.values.contains(where: { $0.contains(runId) }) {
            requestedViewerRunIds.remove(runId)
        }
    }

    private func recordViewerAttachFailure(runId: String, reason: String) {
        if viewerAttachFailuresByRunId[runId] != reason {
            viewerAttachFailuresByRunId[runId] = reason
        }
    }

    private func clearViewerAttachFailure(runId: String) {
        guard viewerAttachFailuresByRunId[runId] != nil else { return }
        viewerAttachFailuresByRunId.removeValue(forKey: runId)
    }

    /// Update pool capacities from the engine's EnginePoolConfig push.
    /// Called every time the app registers a session, so the slot ranges
    /// always mirror the live engine rather than independently-maintained
    /// constants. Existing viewers survive capacity changes until detached.
    func configureSlots(workerCount: Int, automationCount: Int, reviewCount: Int) {
        if interactivePoolSize != workerCount {
            interactivePoolSize = workerCount
        }
        if automationPoolSize != automationCount {
            automationPoolSize = automationCount
        }
        if reviewSlotCount != reviewCount {
            reviewSlotCount = reviewCount
        }
    }

    /// Attach a Ghostty surface to an already-running tmux worker. The app
    /// supplies neither the worker's environment nor its working directory:
    /// those were fixed when the engine created the detached tmux session.
    /// Closing this surface must therefore not report a worker death.
    ///
    /// The engine is the source of truth for slot allocation: `hostAttachedPane`
    /// honors the requested slot or fails — it never picks a different slot.
    func attachWorkerPane(_ request: EngineAttachRequest) -> EngineAttachResult {
        guard !request.tmuxSocketPath.isEmpty, request.tmuxSocketPath.hasPrefix("/") else {
            recordViewerAttachFailure(runId: request.runId, reason: "the engine supplied an invalid tmux socket path")
            return .failure(.internalFailure("engine supplied an invalid tmux socket path"))
        }
        let launch = WorkerViewerLaunch(attaching: request)
        switch hostAttachedPane(launch) {
        case .success:
            clearViewerAttachFailure(runId: request.runId)
            requestedViewerRunIds.remove(request.runId)
            return .success
        case .failure(let error):
            recordViewerAttachFailure(runId: request.runId, reason: Self.viewerAttachFailureReason(error))
            return .failure(error)
        }
    }

    /// Whether `slotId` is one of the engine's main-pool slot ids: 1...16 or
    /// 45...68, including overflow. The slots between belong to other pools.
    static func isMainSlot(_ slotId: Int) -> Bool {
        lowerMainSlotRange.contains(slotId) || upperMainSlotRange.contains(slotId) || overflowSlotRange.contains(slotId)
    }

    func viewer(forRunId runId: String) -> WorkerSlot? {
        viewersByRunId[runId]
    }

    /// Card-ready wording for an attach this app refused. Names the
    /// occupying run on `slotBusy` because that is the one fact a reader
    /// needs to recognise a stale pane squatting on the slot.
    static func viewerAttachFailureReason(_ error: EngineSpawnError) -> String {
        switch error {
        case .slotBusy(let occupyingRunId):
            if let occupyingRunId, !occupyingRunId.isEmpty {
                return "its slot is still hosting run \(occupyingRunId)"
            }
            return "its slot is still hosting another pane"
        case .noAvailableSlot:
            return "no viewer slot was available"
        case .internalFailure(let message):
            return message
        }
    }

    /// Host an attached worker pane in the slot the engine has claimed for
    /// this worker (`request.slotId`). An existing run keeps its surface and
    /// original slot metadata and succeeds before slot allocation checks.
    ///
    /// Main-pool slots occupy `lowerMainSlotRange` and `upperMainSlotRange`;
    /// automation-pool slots occupy \(automationSlotBase)...\(automationSlotBase + automationSlotCount - 1).
    ///
    /// Returns:
    ///  - `.failure(.internalFailure)` if `slotId` is outside the known
    ///    ranges (engine asked for a slot that doesn't exist on this app).
    ///  - `.failure(.slotBusy)` if the requested slot already hosts
    ///    a session (engine and app disagree about what's free —
    ///    the engine should reconcile rather than retry blindly).
    private func hostAttachedPane(_ request: WorkerViewerLaunch) -> EngineSpawnResult {
        // Reconnection/retry must preserve the exact surface, even if slot
        // metadata changed. Run identity alone selects an existing viewer.
        if let existing = viewersByRunId[request.runId] {
            return .success(slotId: existing.slotId)
        }
        let slotId = request.slotId
        guard Self.isMainSlot(slotId)
                || Self.automationSlotRange.contains(slotId)
                || reviewSlotRange.contains(slotId)
                || Self.progressionSlotRange.contains(slotId) else {
            return .failure(.internalFailure("engine requested unknown slot \(slotId)"))
        }
        if let occupant = viewersByRunId.values.first(where: { $0.slotId == slotId }) {
            return .failure(.slotBusy(occupyingRunId: occupant.runId))
        }

        let launchSpec = TerminalLaunchSpec(
            fontSize: 10.0,
            workingDirectory: FileManager.default.homeDirectoryForCurrentUser.path,
            initialInput: request.initialInput,
            env: []
        )
        let session = TerminalPaneSession(
            id: "run-\(request.runId)",
            role: .worker(slot: slotId),
            launchSpec: launchSpec
        )
        viewersByRunId[request.runId] = WorkerSlot(
            slotId: slotId,
            session: session,
            runId: request.runId,
            summary: request.summary,
            taskTitle: request.taskTitle
        )

        SpawnDiagnosticsLog.shared.spawnRequested(
            runId: request.runId,
            slotId: slotId,
            sessionName: request.sessionName,
            tmuxSocketPath: request.tmuxSocketPath
        )
        return .success(slotId: slotId)
    }

    /// Detach a tmux viewer surface. The worker process is owned by the
    /// detached tmux session, not by Ghostty, so this does not inspect or
    /// signal any foreground process — it only tears down the app's own
    /// viewer bookkeeping.
    func detachWorkerPane(runId: String) -> EngineReleaseResult {
        // A detach means the engine has given up on this run's viewer, so a
        // refusal recorded for it is stale whether or not a viewer exists —
        // a viewer-less run's reason must not outlive the engine's intent.
        clearViewerAttachFailure(runId: runId)
        requestedViewerRunIds.remove(runId)
        guard let viewer = viewersByRunId[runId], let session = viewer.session else {
            return .failure(.unknownSlot)
        }
        // Prevent a display-change retry from recreating a released surface.
        session.markReleased()
        viewersByRunId.removeValue(forKey: runId)
        return .success
    }

    /// Report every slot currently hosting a session, across all three
    /// pools, regardless of whether the engine has a live-tracked run
    /// for it. Answers `EngineRequestKind.listHostedPanes` — the
    /// engine diffs this against its own live-worker registry to
    /// surface "husk" panes for `bossctl agents list --all`.
    func listHostedPanes() -> [EngineHostedPaneEntry] {
        viewersByRunId.values.sorted { $0.slotId < $1.slotId }.compactMap { slot in
            guard slot.session != nil, let runId = slot.runId else { return nil }
            return EngineHostedPaneEntry(
                slotId: slot.slotId,
                runId: runId,
                summary: slot.summary,
                taskTitle: slot.taskTitle
            )
        }
    }

    let agentFocus = AgentFocusCoordinator()

    /// Installed by the Agents view. Applies the run-keyed reveal (filter
    /// clear, page select, outline) on the view's grid model, forcing the
    /// grid visible and current first so a request that arrives while another
    /// mode is showing still resolves against live membership.
    var agentsRevealHandler: ((String) -> PaneRevealOutcome)?
    /// Whether a run's cell shows its conversation; its terminal, if any, is
    /// hidden and must not take focus.
    var isConversationRun: ((String) -> Bool)?

    /// Run-keyed focus used by `bossctl agents focus` and Doing-card clicks.
    /// Reveals the run's cell in the Agents view, then focuses its terminal
    /// once layout has placed it. Success acknowledges reveal; the bounded
    /// asynchronous responder attempt logs its final outcome. New requests
    /// cancel superseded focus attempts; a run without a viewer is revealed as its
    /// viewer-missing card. A run unknown to both membership and the
    /// viewer map fails as `.unknownSlot`.
    func revealAgent(runId: String) -> EngineFocusResult {
        let outcome = agentsRevealHandler?(runId) ?? .notMember
        let viewer = viewersByRunId[runId]
        guard outcome != .notMember || viewer != nil else {
            return .failure(.unknownSlot)
        }
        agentFocus.request(runId: runId) { [weak self] in
            guard let self else { return .failure(.unknownSlot) }
            if self.viewersByRunId[runId]?.session != nil, self.isConversationRun?(runId) != true {
                return self.focusWorkerPane(runId: runId)
            }
            return self.agentFocus.focusCard(runId: runId)
        }
        return .success
    }

    /// Bring the slot's libghostty surface to first responder and
    /// raise the host window. Mirrors the user-click path in
    /// `GhosttyTerminalHostView.mouseDown` (which also calls
    /// `makeFirstResponder(self)`), then activates the application so
    /// the window is visible if it was minimised or behind another
    /// app. Used by `bossctl agents focus`.
    func focusWorkerPane(runId: String) -> EngineFocusResult {
        guard let session = viewersByRunId[runId]?.session else {
            return .failure(.unknownSlot)
        }
        guard let host = session.hostView else {
            return .failure(.internalFailure("pane has no live surface"))
        }
        guard let window = host.window else {
            // No host window means the pane isn't on screen yet
            // (NSView never moved into a window). The slot is
            // allocated but unrenderable, so refuse instead of
            // silently no-op'ing.
            return .failure(.internalFailure("pane has no host window"))
        }
        NSApp.activate(ignoringOtherApps: true)
        if window.isMiniaturized {
            window.deminiaturize(nil)
        }
        window.makeKeyAndOrderFront(nil)
        guard window.makeFirstResponder(host) else {
            return .failure(.internalFailure("pane refused keyboard focus"))
        }
        return .success
    }
}

struct WorkerSlot: Identifiable, Equatable {
    let slotId: Int
    var session: TerminalPaneSession?
    var runId: String?
    /// Short present-continuous gerund phrase the engine generated for
    /// this run via Claude (e.g. `"fixing the fencer scraper"`).
    /// Rendered in the pane titlebar as `"<WorkerName> is <phrase>"`.
    /// Present only when ANTHROPIC_API_KEY was available and the
    /// Claude call succeeded. When nil, `taskTitle` is used instead.
    var summary: String?
    /// Raw work-item title (the task's name column). Used when
    /// `summary` is nil — rendered as `"<WorkerName>: <taskTitle>"`
    /// so the header still identifies the task without a gerund.
    var taskTitle: String?

    var id: Int { slotId }

    static func == (lhs: WorkerSlot, rhs: WorkerSlot) -> Bool {
        lhs.slotId == rhs.slotId
            && lhs.runId == rhs.runId
            && lhs.summary == rhs.summary
            && lhs.taskTitle == rhs.taskTitle
            && lhs.session === rhs.session
    }
}

extension WorkerViewerLaunch {
    /// Viewer-launch parameters derived from `AttachWorkerPane`.
    ///
    /// The tmux client's working directory (the current user's home) is
    /// applied in `hostAttachedPane`, not carried here — the attach RPC
    /// does not include a worker workspace path. Spawn diagnostics must
    /// record `sessionName` and `tmuxSocketPath` instead of treating that
    /// directory as `workspace_path`.
    init(attaching request: EngineAttachRequest) {
        self.init(
            runId: request.runId,
            slotId: request.slotId,
            initialInput: "exec tmux -S \(bossShellQuote(request.tmuxSocketPath)) attach-session -t \(bossShellQuote(request.sessionName))\n",
            summary: request.summary,
            taskTitle: request.taskTitle,
            sessionName: request.sessionName,
            tmuxSocketPath: request.tmuxSocketPath
        )
    }
}
