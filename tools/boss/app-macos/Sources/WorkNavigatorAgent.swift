import SwiftUI

/// The Agent tab: the selected root's live agent pane, or a plain statement
/// of what happened to its last run. The pane views are the ones the Agents
/// view uses; this view only decides which of them, if any, is true to show.
struct WorkNavigatorAgent: View {
    let context: NavigatorDetailContext
    var workspace: WorkersWorkspaceModel?
    /// Overridable so tests can exercise the real timeout without waiting for
    /// the production bound.
    var connectingTimeout: Duration = NavigatorAgentState.connectingTimeout
    @State private var timedOutConnectionKey: String?
    private var model: ChatViewModel { context.model }
    private var root: WorkTask { context.root }
    private var projection: NavigatorRoot? { root.navigator?.root }
    private var selected: NavigatorActivity? { model.navigatorSelectedActivity(for: root) }
    private var liveActivities: [NavigatorActivity] { projection?.activities ?? [] }

    var body: some View {
        let _ = NavigatorWorkCounters.shared.record(.agentBody)
        VStack(alignment: .leading, spacing: 8) {
            if let selected, showsActivityPickerRow {
                activityPicker(selected)
            }
            content
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
        .accessibilityIdentifier("navigator-agent")
        .task(id: connectingTimeoutKey) {
            // A different execution (or a worker appearing) starts a fresh
            // attempt. Clearing first also prevents a previous execution's
            // timeout from leaking into this one.
            timedOutConnectionKey = nil
            guard let connectingTimeoutKey else { return }
            do { try await Task.sleep(for: connectingTimeout) } catch { return }
            guard !Task.isCancelled else { return }
            timedOutConnectionKey = connectingTimeoutKey
        }
    }

    // MARK: State

    /// Execution kinds that are not the task's agent (the review guide run).
    private static let nonAgentExecutionKinds: Set<String> = ["pr_review_guide"]

    /// Failure and variant facts are shared with the Activity tab.
    private var activity: WorkNavigatorActivity { WorkNavigatorActivity(context: context) }
    var variant: NavigatorActivityVariant { activity.variant }

    private var baseInputs: NavigatorAgentInputs {
        let failed = activity.variant == .failed
        var inputs = NavigatorAgentInputs()
        inputs.selected = selected
        inputs.selectedIsListed = selected.map { chosen in
            liveActivities.contains { $0.executionId == chosen.executionId }
        } ?? false
        inputs.worker = selected.flatMap { liveWorker(for: $0)?.activity }
        inputs.starting = projection?.reason.wait?.kind == "starting"
        inputs.failedWait = failed
        inputs.failureSummary = failed ? activity.failureText : nil
        inputs.failureTranscript = failed ? activity.failureTranscript : nil
        if let last = lastExecution {
            inputs.lastRun = NavigatorActivity(executionId: last.id, taskId: last.workItemId, runId: last.runId)
            inputs.lastRunFailed = WorkNavigatorActivity.isFailedStatus(last.status)
        }
        return inputs
    }

    var inputs: NavigatorAgentInputs {
        var inputs = baseInputs
        inputs.connectingTimedOut = timedOutConnectionKey != nil
            && timedOutConnectionKey == inputs.selected?.executionId
            && inputs.selectedIsListed && inputs.worker == nil
            && !inputs.starting && !inputs.failedWait
        return inputs
    }

    /// Identifies a connecting attempt for the timeout task. It deliberately
    /// ignores `connectingTimedOut`, so crossing the deadline does not restart
    /// the task; it changes only when the execution or its evidence changes.
    private var connectingTimeoutKey: String? {
        let inputs = baseInputs
        guard let selected = inputs.selected, inputs.selectedIsListed,
              inputs.worker == nil, !inputs.starting, !inputs.failedWait else { return nil }
        return selected.executionId
    }

    var state: NavigatorAgentState { NavigatorAgentState.resolve(inputs) }

    /// Live workers are keyed by execution id. The activity's `runId` is the
    /// work-run row (`run_…`) and must not be used as a fallback.
    func liveWorker(for activity: NavigatorActivity) -> WorkerLiveState? {
        model.liveWorkerStates.byRunID[activity.executionId]
    }

    /// Execution statuses that are queued work, not a run.
    private static let pendingExecutionStatuses: Set<String> = ["queued", "ready", "waiting_dependency"]

    /// Whether an execution record is an actual run (or a recorded failure to
    /// start one), as opposed to queued work that has not begun.
    static func isActualRun(_ execution: ExecutionVM) -> Bool {
        if WorkNavigatorActivity.isFailedStatus(execution.status) { return true }
        if pendingExecutionStatuses.contains(execution.status) { return false }
        return execution.runId != nil || execution.startedDate != nil || execution.endedDate != nil
    }

    /// The newest recorded run of any task in the family.
    private var lastExecution: ExecutionVM? {
        model.navigatorFamily(of: root)
            .flatMap { model.executionsByTaskID[$0.id] ?? [] }
            .filter { !Self.nonAgentExecutionKinds.contains($0.kind) && Self.isActualRun($0) }
            .max { ($0.endedDate ?? $0.startedDate ?? .distantPast) < ($1.endedDate ?? $1.startedDate ?? .distantPast) }
    }

    // MARK: Content

    @ViewBuilder
    private var content: some View {
        switch state {
        case .live:
            pane(starting: false)
        case .spawning:
            pane(starting: true)
        case .connecting:
            NavigatorAgentNotice(headline: "Connecting to the agent pane…", systemImage: "terminal",
                                 detail: nil, transcript: nil)
        case .unavailable(let reason):
            NavigatorAgentNotice(headline: "Agent pane unavailable", systemImage: "exclamationmark.triangle",
                                 detail: reason, transcript: nil)
        case .ended(let transcript):
            NavigatorAgentNotice(headline: "The last run has ended.", systemImage: "stop.circle",
                                 detail: nil, transcript: transcript)
        case .failed(let summary, let transcript):
            NavigatorAgentNotice(headline: "The last run failed.", systemImage: "exclamationmark.triangle",
                                 detail: summary ?? "No error details were recorded.", transcript: transcript)
        case .neverStarted:
            NavigatorAgentNotice(headline: "No agent has run for this task yet.", systemImage: "terminal",
                                 detail: nil, transcript: nil)
        }
    }

    /// The selected run, only while the engine still lists it. A retained
    /// pick that has left the list belongs to an earlier run, never to the
    /// one now starting, so it is not mounted as the agent pane.
    private var listedSelection: NavigatorActivity? { mountedRun }

    /// The run a pane may be mounted (and attached) for, if any.
    var mountedRun: NavigatorActivity? { inputs.selectedIsListed ? selected : nil }

    @ViewBuilder
    private func pane(starting: Bool) -> some View {
        if let selected = listedSelection,
           model.workerConversations.conversationRuns.contains(selected.executionId) {
            WorkerConversationLivePane(
                store: model.workerConversations, liveStates: model.liveWorkerStates,
                runId: selected.executionId, isVisible: isSlotActive
            )
            .id(selected.executionId)
        } else if let selected = listedSelection, let host = remoteHost(for: selected) {
            WorkNavigatorRemotePane(
                model: model.remotePaneViewer, selected: selected, host: host,
                ended: selectedRunEnded, isActive: isSlotActive
            )
        } else if let selected = listedSelection, let workspace {
            WorkNavigatorTerminalSlot(
                selected: selected, ended: selectedRunEnded, isLive: isLiveSelected, isActive: isSlotActive,
                workspace: workspace,
                pendingText: starting ? "Starting the agent…" : "Connecting to the agent pane…"
            )
        } else {
            NavigatorAgentNotice(
                headline: starting ? "Starting the agent…" : "Connecting to the agent pane…",
                systemImage: starting ? "hourglass" : "terminal", detail: nil, transcript: nil
            )
        }
    }

    var isSlotActive: Bool {
        context.isActive ?? (model.navigationMode == .work
            && model.navigator.mode == .navigator && model.navigator.tab == .agent)
    }

    /// Host label when the selected run's worker lives on another machine.
    /// Remote workers have no local terminal, so no viewer attach applies.
    func remoteHost(for activity: NavigatorActivity) -> String? {
        guard let live = liveWorker(for: activity), live.isSpokeHosted else { return nil }
        return live.hostId ?? "remote host"
    }

    // MARK: Run picker

    var isLiveSelected: Bool {
        guard let selected, liveActivities.contains(where: { $0.executionId == selected.executionId }) else {
            return false
        }
        guard let live = liveWorker(for: selected) else { return false }
        switch live.activity {
        case .spawning, .working, .waitingForInput, .waitingOnWork, .waitOverdue, .idle: return true
        case .errored, .terminated: return false
        }
    }

    /// Sticky picker choice that has left the live activity list.
    var selectedExecutionEnded: Bool {
        guard let selected else { return false }
        return !liveActivities.contains(where: { $0.executionId == selected.executionId })
    }

    @ViewBuilder
    private func activityPicker(_ selected: NavigatorActivity) -> some View {
        HStack(spacing: 8) {
            if pickerActivities.count > 1 {
                Picker("Current activity", selection: Binding(
                    get: { selected.executionId },
                    set: { model.setNavigatorActivity(executionID: $0, rootID: root.id) }
                )) {
                    ForEach(pickerActivities, id: \.executionId) { activity in
                        Text(activityLabel(activity)).tag(activity.executionId)
                    }
                }
                .labelsHidden()
                .frame(maxWidth: 360)
                .accessibilityIdentifier("navigator-activity-picker")
            }
            if let notice = endedNotice {
                Text(notice)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .accessibilityIdentifier("navigator-execution-ended")
            }
        }
    }

    /// "New revision available" only when a different live activity has
    /// replaced the one in view; resting states just report that it ended.
    var endedNotice: String? {
        guard selectedExecutionEnded, let selected else { return nil }
        let replaced = activity.variant == .working
            && liveActivities.contains(where: { $0.executionId != selected.executionId })
        return replaced ? "Execution ended; new revision available" : "Execution ended"
    }

    /// The selected run is over, either gone from the live list or reported
    /// terminated/errored by the live worker state.
    var selectedRunEnded: Bool {
        if selectedExecutionEnded { return true }
        guard let selected, let live = liveWorker(for: selected) else {
            return false
        }
        switch live.activity {
        case .errored, .terminated: return true
        case .spawning, .working, .waitingForInput, .waitingOnWork, .waitOverdue, .idle: return false
        }
    }

    var showsActivityPickerRow: Bool { pickerActivities.count > 1 || endedNotice != nil }

    private var pickerActivities: [NavigatorActivity] {
        var items = liveActivities
        if let selected, !items.contains(where: { $0.executionId == selected.executionId }) {
            items.insert(selected, at: 0)
        }
        return items
    }

    private func activityLabel(_ activity: NavigatorActivity) -> String {
        let taskName = model.task(withID: activity.taskId)?.name ?? activity.taskId
        let live = liveWorker(for: activity)
        if let name = live?.displayName {
            return "\(taskName) · \(name)"
        }
        return taskName
    }
}

/// A plain statement standing in for an agent pane that does not exist.
struct NavigatorAgentNotice: View {
    let headline: String
    let systemImage: String
    let detail: String?
    let transcript: TranscriptViewerRef?
    @Environment(\.openWindow) private var openWindow

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Label(headline, systemImage: systemImage)
                .font(.callout)
            if let detail {
                EngineText(detail)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .textSelection(.enabled)
            }
            if let transcript {
                Button("Open transcript") { openWindow(id: "transcript-viewer", value: transcript) }
                    .buttonStyle(.link)
                    .accessibilityIdentifier("navigator-open-transcript")
            }
        }
        .foregroundStyle(.secondary)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
        .padding(.top, 4)
        .accessibilityIdentifier("navigator-agent-status")
    }
}

struct NavigatorPaneNotice: View {
    let text: String
    let systemImage: String

    var body: some View {
        Label(text, systemImage: systemImage)
            .font(.callout)
            .foregroundStyle(.secondary)
            .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .center)
            .background(Color(nsColor: .black).opacity(0.85))
            .accessibilityIdentifier("navigator-terminal-unavailable")
    }
}

/// The embedded agent pane. Observes the workspace so a late attach
/// re-renders it, and applies the Agents view's availability rules: the
/// refusal reason, a user-driven re-attach request, and an ended run that
/// keeps its transcript reachable.
struct WorkNavigatorTerminalSlot: View {
    let selected: NavigatorActivity
    let ended: Bool
    let isLive: Bool
    var isActive: Bool
    @ObservedObject var workspace: WorkersWorkspaceModel
    /// Shown while a live run has no hosted terminal yet. The caller says
    /// whether the run is spawning or only waiting for the pane to attach.
    var pendingText = "Connecting to the agent pane…"
    @Environment(\.openWindow) private var openWindow

    enum Presentation: Equatable {
        case terminal
        case ended
        case attachFailure(String)
        case unavailable
    }

    /// Which branch the slot renders. A viewer whose session has no host view
    /// yet (a non-PTY or still-launching attach) is not a terminal.
    static func presentation(hasHostedSession: Bool, ended: Bool, failure: String?) -> Presentation {
        if hasHostedSession { return .terminal }
        if ended { return .ended }
        if let failure { return .attachFailure(failure) }
        return .unavailable
    }

    /// A user-driven attach is only asked for while the slot is in view, the
    /// run is live, and no viewer exists yet.
    static func shouldRequestAttach(isActive: Bool, isLive: Bool, ended: Bool, hasSession: Bool) -> Bool {
        isActive && isLive && !ended && !hasSession
    }

    @State private var attachOwner = UUID().uuidString
    var runId: String { selected.executionId }
    var session: TerminalPaneSession? { workspace.viewer(forRunId: runId)?.session }

    var presentation: Presentation { presentation(for: session) }

    func presentation(for session: TerminalPaneSession?) -> Presentation {
        Self.presentation(hasHostedSession: session?.hostView != nil, ended: ended,
                          failure: workspace.viewerAttachFailuresByRunId[runId])
    }

    func updateAttachRequest(owner: String) {
        if Self.shouldRequestAttach(isActive: isActive, isLive: isLive, ended: ended, hasSession: session != nil) {
            requestAttachIfNeeded(owner: owner)
        } else {
            workspace.resetViewerAttachRequests(owner: owner)
        }
    }

    var body: some View {
        Group {
            if let session {
                // Host creation publishes only on the session, so a child that
                // observes it must stay mounted while the host is still nil.
                NavigatorSlotSessionContent(session: session, slot: self)
            } else {
                content(session: nil)
            }
        }
        .onAppear { updateAttachRequest(owner: attachOwner) }
        .onDisappear { workspace.resetViewerAttachRequests(owner: attachOwner) }
        .onChange(of: isActive) { _, _ in
            updateAttachRequest(owner: attachOwner)
        }
        .onChange(of: isLive) { _, _ in updateAttachRequest(owner: attachOwner) }
        .onChange(of: ended) { _, _ in updateAttachRequest(owner: attachOwner) }
        .onChange(of: runId) { old, _ in
            workspace.endViewerAttachRequest(forRun: old, owner: attachOwner)
            requestAttachIfNeeded(owner: attachOwner)
        }
    }

    @ViewBuilder
    func content(session: TerminalPaneSession?) -> some View {
        let presentation = presentation(for: session)
        if presentation == .terminal, let session {
            VStack(alignment: .leading, spacing: 4) {
                if !isLive {
                    Text("Showing the last session. It is not a live agent.")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                EmbeddedWorkerTerminalView(session: session, isActive: isActive)
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                    .accessibilityIdentifier("navigator-terminal")
            }
        } else if presentation == .ended {
            VStack(spacing: 8) {
                Label("Execution ended.", systemImage: "stop.circle")
                    .font(.callout)
                    .foregroundStyle(.secondary)
                Button("Open transcript") {
                    openWindow(id: "transcript-viewer", value: TranscriptViewerRef(
                        taskId: selected.taskId, preselectExecutionId: selected.executionId
                    ))
                }
                .buttonStyle(.link)
                .accessibilityIdentifier("navigator-open-transcript")
            }
            .frame(maxWidth: .infinity, alignment: .leading)
        } else if case .attachFailure(let reason) = presentation {
            NavigatorPaneNotice(text: "Agent pane could not attach: \(reason)", systemImage: "exclamationmark.triangle")
        } else {
            NavigatorPaneNotice(text: pendingText, systemImage: "terminal")
        }
    }

    func requestAttachIfNeeded(owner: String) {
        guard Self.shouldRequestAttach(isActive: isActive, isLive: isLive, ended: ended, hasSession: session != nil)
        else { return }
        workspace.requestViewerAttach(forRuns: [runId], owner: owner)
    }
}

/// The slot's body once a viewer session exists. It observes the session,
/// which is the only thing that publishes when the host view is attached.
struct NavigatorSlotSessionContent: View {
    @ObservedObject var session: TerminalPaneSession
    let slot: WorkNavigatorTerminalSlot

    var body: some View {
        slot.content(session: session)
            // A pane the Agents view never drew has no surface to borrow yet.
            .onChange(of: slot.isActive ? ObjectIdentifier(session) : nil, initial: true) { _, shown in
                if shown != nil { session.requestSurface() }
            }
    }
}

/// Read-only view of a worker hosted on another machine, through the same
/// remote-pane model the Agents view uses. Watching follows visibility.
struct WorkNavigatorRemotePane: View {
    @ObservedObject var model: RemotePaneViewerModel
    let selected: NavigatorActivity
    var runId: String { selected.executionId }
    @State private var watchOwner = UUID().uuidString
    @Environment(\.openWindow) private var openWindow
    let host: String
    let ended: Bool
    let isActive: Bool

    var body: some View {
        Group {
            if ended {
                VStack {
                    NavigatorPaneNotice(text: "Remote execution on \(host) ended.", systemImage: "stop.circle")
                    Button("Open transcript") { openWindow(id: "transcript-viewer", value: transcript) }
                        .buttonStyle(.link)
                }
            } else {
                RemotePaneViewerView(model: model, runId: runId, hostFallback: host)
                    .accessibilityIdentifier("navigator-remote-pane")
            }
        }
        .onChange(of: watchTarget, initial: true) { _, _ in updateWatch(owner: watchOwner) }
        .onDisappear { model.stopWatching(owner: watchOwner) }
    }

    var transcript: TranscriptViewerRef {
        TranscriptViewerRef(taskId: selected.taskId, preselectExecutionId: selected.executionId)
    }

    func updateWatch(owner: String) { model.watch(watchTarget, owner: owner) }

    var watchTarget: String? { isActive && !ended ? runId : nil }
}
