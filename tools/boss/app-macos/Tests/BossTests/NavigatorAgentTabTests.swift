import AppKit
import SwiftUI
import XCTest
@testable import Boss

@MainActor
final class NavigatorAgentTabTests: XCTestCase {
    private func ref(_ execution: String = "exec_local") -> TranscriptViewerRef {
        TranscriptViewerRef(taskId: "root", preselectExecutionId: execution)
    }

    private func activity(_ execution: String = "exec_local") -> NavigatorActivity {
        NavigatorActivity(executionId: execution, taskId: "root", runId: "run_local")
    }

    private func root(
        section: String, detail: String = "activity", waitKind: String? = nil,
        activities: [[String: Any]] = [["execution_id": "exec_local", "task_id": "root", "run_id": "run_local"]],
        failed: Bool = false
    ) -> WorkTask {
        var task = NavigatorTestFixture.task("root", section: section)
        var reason: [String: Any] = ["type": waitKind == nil ? "active" : "wait", "activity": "revising"]
        if let waitKind { reason["wait"] = ["kind": waitKind] }
        task.navigator = NavigatorProjection.parse([
            "version": 1, "root_task_id": "root", "root": [
                "section": section, "sort_key": "0", "default_detail": detail,
                "reason": reason, "reason_label": "Reason",
                "revisions": ["open": 0, "total": 0], "activities": activities,
            ],
        ])
        if failed {
            task.dispatchFailedReason = "cube_workspace_lease_failed"
            task.dispatchFailedError = "could not lease a workspace"
        }
        return task
    }

    private func model(
        _ root: WorkTask, worker: WorkerActivity? = nil,
        executions: [ExecutionVM] = [],
        workerExecutionID: String? = nil,
        hostID: String? = nil
    ) -> ChatViewModel {
        let model = NavigatorTestFixture.model([root])
        model.selectWorkCard("root")
        model.setWorkViewMode(.navigator)
        if let worker {
            let executionID = workerExecutionID
                ?? root.navigator?.root?.activities.first?.executionId
                ?? "exec_local"
            model.applyEventForTest(.workerLiveStatesList(states: [WorkerLiveState(
                name: "Riker", slotId: 3, runId: executionID, model: "claude-opus", shellPid: 0,
                lastEventAt: nil, currentTool: nil, lastToolEndedAt: nil, activity: worker,
                liveStatus: nil, liveStatusAt: nil, recoveryStatus: nil, tmuxHosted: true,
                hostId: hostID
            )]))
        }
        if !executions.isEmpty { model.executionsByTaskID["root"] = executions }
        return model
    }

    private func execution(status: String, id: String = "exec_last") -> ExecutionVM {
        ExecutionVM(id: id, workItemId: "root", kind: "task", status: status, driver: nil, model: nil,
                    effortLevel: nil, runId: "run_\(id)", startedAt: "1", endedAt: "2",
                    startedDate: Date(timeIntervalSince1970: 1), endedDate: Date(timeIntervalSince1970: 2))
    }

    private func agent(
        _ model: ChatViewModel, workspace: WorkersWorkspaceModel? = nil,
        connectingTimeout: Duration = NavigatorAgentState.connectingTimeout
    ) -> WorkNavigatorAgent {
        WorkNavigatorAgent(context: NavigatorDetailContext(
            model: model, root: model.navigatorSelectedTask!, ask: nil, isReadOnly: false
        ), workspace: workspace, connectingTimeout: connectingTimeout)
    }

    // MARK: Hosted connecting timeout

    /// Hosts `WorkNavigatorAgent` directly and re-renders it when the model or
    /// live-worker store changes, the same inputs the app's detail stack feeds
    /// it. The injected timeout is the only substituted part.
    private struct HostedAgentProbe: View {
        @ObservedObject var model: ChatViewModel
        @ObservedObject var liveWorkers: LiveWorkerStateStore
        let workspace: WorkersWorkspaceModel?
        let connectingTimeout: Duration

        var body: some View {
            WorkNavigatorAgent(
                context: NavigatorDetailContext(
                    model: model, root: model.navigatorSelectedTask!, ask: nil, isReadOnly: false
                ),
                workspace: workspace,
                connectingTimeout: connectingTimeout
            )
        }
    }

    private func liveWorker(executionID: String, activity: WorkerActivity = .working) -> WorkerLiveState {
        WorkerLiveState(
            name: "Riker", slotId: 3, runId: executionID, model: "claude-opus", shellPid: 0,
            lastEventAt: nil, currentTool: nil, lastToolEndedAt: nil, activity: activity,
            liveStatus: nil, liveStatusAt: nil, recoveryStatus: nil, tmuxHosted: true, hostId: nil
        )
    }

    private func hostedAgent(
        _ model: ChatViewModel, workspace: WorkersWorkspaceModel?,
        connectingTimeout: Duration
    ) -> NSHostingView<HostedAgentProbe> {
        let host = NSHostingView(rootView: HostedAgentProbe(
            model: model,
            liveWorkers: model.liveWorkerStates,
            workspace: workspace,
            connectingTimeout: connectingTimeout
        ))
        host.frame = NSRect(x: 0, y: 0, width: 700, height: 500)
        host.layoutSubtreeIfNeeded()
        return host
    }

    private func spin(_ host: NSView, for interval: TimeInterval) {
        let deadline = Date().addingTimeInterval(interval)
        while Date() < deadline {
            host.layoutSubtreeIfNeeded()
            RunLoop.current.run(until: min(Date().addingTimeInterval(0.01), deadline))
        }
    }

    @discardableResult
    private func waitUntil(
        _ timeout: TimeInterval, host: NSView, _ condition: () -> Bool
    ) -> Bool {
        let deadline = Date().addingTimeInterval(timeout)
        while Date() < deadline {
            host.layoutSubtreeIfNeeded()
            if condition() { return true }
            RunLoop.current.run(until: Date().addingTimeInterval(0.01))
        }
        return condition()
    }

    private func agentShows(_ host: NSView, _ text: String) -> Bool {
        AccessibilityTestHelpers.findFirst(in: host) { node in
            (AccessibilityTestHelpers.value(of: node) as? String)?.contains(text) == true
        } != nil
    }

    private func withEnhancedAccessibility<T>(_ body: () throws -> T) rethrows -> T {
        try AccessibilityTestHelpers.withAccessibilityTree(body)
    }

    // MARK: Default tab

    func testWorkingRootsOpenOnAgentAndOthersKeepTheirDefault() {
        let cases: [(String, WorkTask, NavigatorDetailSlot)] = [
            ("working with a live run", root(section: "working"), .agent),
            ("starting run", root(section: "backlog", waitKind: "starting", activities: []), .agent),
            ("in review keeps Review", root(section: "working", detail: "review"), .review),
            ("done", root(section: "landed", activities: []), .activity),
            ("backlog", root(section: "backlog", activities: []), .activity),
            ("working with no run", root(section: "working", activities: []), .activity),
        ]
        for (label, task, expected) in cases {
            let model = model(task)
            XCTAssertEqual(
                NavigatorDefaultTab.slot(for: task.navigator!.root!, section: model.navigatorSection(for: task)),
                expected, label
            )
            XCTAssertEqual(model.navigator.tab, expected, "\(label): selecting the root applies the rule")
            XCTAssertTrue(model.navigator.tabs.contains(.agent), "\(label): Agent is always offered")
        }
    }

    func testManualTabChoiceSticksWhileTheRootStaysSelected() {
        let task = root(section: "working")
        let model = model(task)
        XCTAssertEqual(model.navigator.tab, .agent)
        model.navigator.tab = .history
        model.selectNavigatorRoot("root")
        NavigatorTestFixture.snapshot(model, [task])
        XCTAssertEqual(model.navigator.tab, .history, "Reselecting or refreshing does not reset a manual choice")
        model.navigator.tab = .activity
        NavigatorTestFixture.snapshot(model, [root(section: "working", activities: [])])
        XCTAssertEqual(model.navigator.tab, .activity)
    }

    // MARK: Agent tab states

    func testLiveWorkerShowsThePane() {
        for worker in [WorkerActivity.working, .waitingForInput, .waitingOnWork, .waitOverdue, .idle] {
            let state = agent(model(root(section: "working"), worker: worker)).state
            XCTAssertEqual(state, .live, "\(worker)")
            XCTAssertTrue(state.showsPane)
        }
    }

    func testLiveWorkerKeyedByExecutionIDResolvesAndRequestsAttach() throws {
        let workspace = WorkersWorkspaceModel()
        var requested: [String] = []
        workspace.onViewerAttachRequested = { requested.append($0) }
        let view = agent(model(root(section: "working"), worker: .working), workspace: workspace)
        XCTAssertEqual(view.state, .live)
        let selected = try XCTUnwrap(view.mountedRun)
        XCTAssertNotEqual(selected.executionId, selected.runId,
                          "The fixture must mirror the engine's separate execution and work-run ids")
        let slot = WorkNavigatorTerminalSlot(
            selected: selected, ended: false, isLive: true, isActive: true, workspace: workspace
        )
        slot.updateAttachRequest(owner: "agent-test")
        XCTAssertEqual(requested, [selected.executionId],
                       "The viewer attach request must use the execution id, not the work-run id")
    }

    func testLiveWorkerKeyedByWorkRunIdDoesNotResolve() {
        let view = agent(model(root(section: "working"), worker: .working, workerExecutionID: "run_local"))
        XCTAssertEqual(view.state, .connecting, "A work-run row id must not resolve a live worker")
        XCTAssertFalse(view.isLiveSelected)
    }

    func testRemoteWorkerIsDetectedByExecutionID() {
        let remoteRoot = root(section: "working", activities: [
            ["execution_id": "exec_remote", "task_id": "root", "run_id": "run_remote"],
        ])
        let remote = model(
            remoteRoot, worker: .working, workerExecutionID: "exec_remote", hostID: "spoke-1"
        )
        let activity = remote.navigatorSelectedActivity(for: remoteRoot)!
        XCTAssertEqual(agent(remote).remoteHost(for: activity), "spoke-1")

        let keyedByWorkRun = model(
            remoteRoot, worker: .working, workerExecutionID: "run_remote", hostID: "spoke-1"
        )
        XCTAssertNil(agent(keyedByWorkRun).remoteHost(for: activity))
    }

    func testSpawningOnlyOnPositiveEvidence() {
        XCTAssertEqual(agent(model(root(section: "working"), worker: .spawning)).state, .spawning)
        let starting = root(section: "backlog", waitKind: "starting", activities: [])
        XCTAssertEqual(agent(model(starting)).state, .spawning, "The engine's starting wait is positive evidence")
        XCTAssertEqual(agent(model(root(section: "working"))).state, .connecting,
                       "Listed by the engine but absent from the worker store is unknown, not starting")
    }

    func testListedRunWithNoWorkerReport() {
        var inputs = NavigatorAgentInputs()
        inputs.selected = activity()
        inputs.selectedIsListed = true
        XCTAssertEqual(NavigatorAgentState.resolve(inputs), .connecting)
        XCTAssertFalse(NavigatorAgentState.connecting.showsPane)

        inputs.connectingTimedOut = true
        guard case .unavailable(let reason) = NavigatorAgentState.resolve(inputs) else {
            return XCTFail("A listed run with no live worker must leave the connecting state")
        }
        XCTAssertEqual(reason, NavigatorAgentState.connectingTimeoutReason)
        XCTAssertTrue(reason.contains("no live worker"))
        XCTAssertTrue(reason.contains("\(NavigatorAgentState.connectingTimeoutSeconds)"))
        XCTAssertFalse(NavigatorAgentState.resolve(inputs).showsPane)

        inputs.failedWait = true
        inputs.failureSummary = "boom"
        guard case .failed(let summary, _) = NavigatorAgentState.resolve(inputs) else {
            return XCTFail("A failed wait outranks a missing worker report")
        }
        XCTAssertEqual(summary, "boom")

        inputs.failedWait = false
        inputs.starting = true
        XCTAssertEqual(NavigatorAgentState.resolve(inputs), .spawning)

        inputs.connectingTimedOut = true
        XCTAssertEqual(NavigatorAgentState.resolve(inputs), .spawning,
                       "A starting wait outranks the connecting timeout")
        inputs.starting = false
        inputs.failedWait = true
        guard case .failed = NavigatorAgentState.resolve(inputs) else {
            return XCTFail("A failed wait outranks the connecting timeout")
        }
    }

    func testConnectingTimeoutExitsConnectingStateInAHostedView() {
        let model = model(root(section: "working"))
        let host = hostedAgent(model, workspace: nil, connectingTimeout: .milliseconds(250))
        withExtendedLifetime(host) {
            withEnhancedAccessibility {
                XCTAssertTrue(
                    agentShows(host, "Connecting to the agent pane"),
                    "A listed run with no worker starts connecting"
                )
                XCTAssertTrue(
                    waitUntil(2, host: host) { self.agentShows(host, "Agent pane unavailable") },
                    "The injected timeout must fire and leave the connecting state"
                )
                XCTAssertTrue(
                    agentShows(host, "no live worker"),
                    "The unavailable state explains that no live worker reported"
                )
            }
        }
    }

    func testLiveWorkerBeforeConnectingDeadlineStaysLive() {
        let workspace = WorkersWorkspaceModel()
        var requested: [String] = []
        workspace.onViewerAttachRequested = { requested.append($0) }
        let model = model(root(section: "working"))
        model.navigationMode = .work
        model.navigator.tab = .agent
        let host = hostedAgent(model, workspace: workspace, connectingTimeout: .milliseconds(150))
        withExtendedLifetime(host) {
            spin(host, for: 0.03)
            model.applyEventForTest(.workerLiveStatesList(states: [liveWorker(executionID: "exec_local")]))
            model.presentationUpdates.flush()
            XCTAssertTrue(
                waitUntil(1, host: host) { requested.contains("exec_local") },
                "The live worker must mount the pane and attach on the execution id"
            )
            XCTAssertTrue(
                requested.allSatisfy { $0 == "exec_local" },
                "Attach requests must never fall back to the work-run row id"
            )
            spin(host, for: 0.2)
            withEnhancedAccessibility {
                XCTAssertFalse(
                    agentShows(host, "Agent pane unavailable"),
                    "A worker that arrived before the deadline must not be timed out"
                )
            }
        }
    }

    func testSelectionChangeBeforeDeadlineStartsAFreshConnectingAttempt() {
        let twoRuns = root(section: "working", activities: [
            ["execution_id": "exec_a", "task_id": "root", "run_id": "run_a"],
            ["execution_id": "exec_b", "task_id": "root", "run_id": "run_b"],
        ])
        let model = model(twoRuns)
        let host = hostedAgent(model, workspace: nil, connectingTimeout: .milliseconds(400))
        withExtendedLifetime(host) {
            spin(host, for: 0.1)
            model.setNavigatorActivity(executionID: "exec_b", rootID: "root")
            model.presentationUpdates.flush()
            // Past exec_a's original deadline, before exec_b's restarted one.
            spin(host, for: 0.33)
            withEnhancedAccessibility {
                XCTAssertTrue(
                    agentShows(host, "Connecting to the agent pane"),
                    "A stale timer for the previous execution must not time out the new selection"
                )
                XCTAssertFalse(agentShows(host, "Agent pane unavailable"))
                XCTAssertTrue(
                    waitUntil(2, host: host) { self.agentShows(host, "Agent pane unavailable") },
                    "The new execution's own deadline must still fire"
                )
            }
        }
    }

    func testNoMountedPaneForARunWithoutAWorker() {
        let view = agent(model(root(section: "working")))
        XCTAssertFalse(view.isLiveSelected)
        let live = agent(model(root(section: "working"), worker: .working))
        XCTAssertTrue(live.isLiveSelected)
        XCTAssertFalse(live.selectedRunEnded)
        let terminated = agent(model(root(section: "working"), worker: .terminated))
        XCTAssertFalse(terminated.isLiveSelected)
        XCTAssertTrue(terminated.selectedRunEnded)
    }

    func testEndedRunStatesItAndLinksTheTranscript() {
        XCTAssertEqual(agent(model(root(section: "working"), worker: .terminated)).state, .ended(transcript: ref()))
        let gone = root(section: "backlog", activities: [])
        let state = agent(model(gone, executions: [execution(status: "completed")])).state
        XCTAssertEqual(state, .ended(transcript: TranscriptViewerRef(taskId: "root", preselectExecutionId: "exec_last")))
        XCTAssertFalse(state.showsPane)
    }

    func testFailedRunCarriesItsErrorAndTranscript() {
        let errored = agent(model(root(section: "working"), worker: .errored)).state
        guard case .failed(_, let transcript) = errored else { return XCTFail("\(errored)") }
        XCTAssertEqual(transcript, ref())

        let dispatchFailed = root(section: "backlog", waitKind: "failed", activities: [], failed: true)
        let state = agent(model(dispatchFailed)).state
        guard case .failed(let summary, _) = state else { return XCTFail("\(state)") }
        XCTAssertEqual(summary, "could not lease a workspace")

        let lastFailed = root(section: "backlog", activities: [])
        let afterFail = agent(model(lastFailed, executions: [execution(status: "failed")])).state
        guard case .failed = afterFail else { return XCTFail("\(afterFail)") }
    }

    func testNeverStartedHasNoRunToShowOrLink() {
        let state = agent(model(root(section: "backlog", activities: []))).state
        XCTAssertEqual(state, .neverStarted)
        XCTAssertFalse(state.showsPane)
    }

    func testAStartingRunReplacesTheOneThatEndedBeforeIt() {
        var inputs = NavigatorAgentInputs()
        inputs.selected = activity("old")
        inputs.starting = true
        XCTAssertEqual(NavigatorAgentState.resolve(inputs), .spawning)

        // The retained old pick has left the live list, so it is not mounted.
        let starting = root(section: "backlog", waitKind: "starting", activities: [])
        let model = model(starting)
        model.setNavigatorActivity(executionID: "old", rootID: "root")
        let view = agent(model)
        XCTAssertEqual(view.state, .spawning)
        XCTAssertFalse(view.inputs.selectedIsListed)
        XCTAssertNil(view.mountedRun, "The previous run is neither shown nor attached while a retry starts")
    }

    // MARK: Last run

    private func queued(_ status: String, id: String = "queued") -> ExecutionVM {
        ExecutionVM(id: id, workItemId: "root", kind: "task", status: status, driver: nil, model: nil,
                    effortLevel: nil, runId: nil, startedAt: nil, endedAt: nil,
                    startedDate: nil, endedDate: nil)
    }

    func testQueuedExecutionsAreNotARun() {
        let resting = root(section: "backlog", activities: [])
        for status in ["queued", "ready", "waiting_dependency"] {
            let state = agent(model(resting, executions: [queued(status)])).state
            XCTAssertEqual(state, .neverStarted, status)
        }
        let withHistory = agent(model(resting, executions: [
            execution(status: "completed"), queued("queued"),
        ])).state
        XCTAssertEqual(withHistory, .ended(transcript: TranscriptViewerRef(taskId: "root", preselectExecutionId: "exec_last")))
        let preStartFailure = agent(model(resting, executions: [queued("failed", id: "never-ran")])).state
        guard case .failed = preStartFailure else { return XCTFail("\(preStartFailure)") }
    }

    // MARK: No stale footer

    func testActivityTabNoLongerHostsThePaneOrAStartingStrip() {
        let model = model(root(section: "working"), worker: .working)
        let view = WorkNavigatorActivity(context: NavigatorDetailContext(
            model: model, root: model.navigatorSelectedTask!, ask: nil, isReadOnly: false
        ))
        XCTAssertEqual(view.variant, .working)
        let host = NSHostingView(rootView: view.frame(width: 500, height: 400))
        host.frame = NSRect(x: 0, y: 0, width: 500, height: 400)
        for _ in 0..<3 {
            host.layoutSubtreeIfNeeded()
            RunLoop.current.run(until: Date().addingTimeInterval(0.02))
        }
        _ = NSApplication.shared.perform(
            NSSelectorFromString("accessibilitySetValue:forAttribute:"),
            with: NSNumber(value: true), with: "AXEnhancedUserInterface"
        )
        defer {
            _ = NSApplication.shared.perform(
                NSSelectorFromString("accessibilitySetValue:forAttribute:"),
                with: NSNumber(value: false), with: "AXEnhancedUserInterface"
            )
        }
        XCTAssertNil(findAX(host) { $0.id == "navigator-terminal-unavailable" || $0.id == "navigator-terminal" })
        XCTAssertNil(findAX(host) { $0.label.contains("Agent starting") })
    }

    private struct AXInfo { let id: String; let label: String }

    private func findAX(_ element: Any, _ match: (AXInfo) -> Bool) -> NSObject? {
        guard let node = element as? NSObject, let ax = node as? any NSAccessibilityProtocol else { return nil }
        let info = AXInfo(id: ax.accessibilityIdentifier() ?? "", label: ax.accessibilityLabel() ?? "")
        if match(info) { return node }
        for child in ax.accessibilityChildren() ?? [] {
            if let found = findAX(child, match) { return found }
        }
        return nil
    }
}
