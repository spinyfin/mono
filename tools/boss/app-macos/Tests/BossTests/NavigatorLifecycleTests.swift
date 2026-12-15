import AppKit
import SwiftUI
import XCTest
@testable import Boss

@MainActor
final class NavigatorLifecycleTests: XCTestCase {
    private func activity(_ execution: String = "attempt-a", task: String = "root") -> NavigatorActivity {
        NavigatorActivity(executionId: execution, taskId: task, runId: "run_\(execution)")
    }

    private func root(current: String? = nil, activities: [NavigatorActivity] = []) -> WorkTask {
        var task = NavigatorTestFixture.task()
        var revisions: [String: Any] = ["open": 0, "total": 0]
        if let current { revisions["current_task_id"] = current }
        task.navigator = NavigatorProjection.parse([
            "version": 1, "root_task_id": "root", "root": [
                "section": "working", "sort_key": "0", "default_detail": "activity", "reason_label": "Revising",
                "reason": ["type": "active", "activity": "revising"],
                "revisions": revisions,
                "activities": activities.map { ["execution_id": $0.executionId, "task_id": $0.taskId, "run_id": $0.runId!] },
            ],
        ])
        return task
    }

    private func view(_ model: ChatViewModel, workspace: WorkersWorkspaceModel) -> WorkNavigatorAgent {
        WorkNavigatorAgent(context: NavigatorDetailContext(
            model: model, root: model.navigatorSelectedTask!, ask: nil, isReadOnly: false
        ), workspace: workspace)
    }

    private func failureView(_ model: ChatViewModel) -> WorkNavigatorActivity {
        WorkNavigatorActivity(context: NavigatorDetailContext(
            model: model, root: model.navigatorSelectedTask!, ask: nil, isReadOnly: false
        ))
    }

    func testActivityActivationUsesNavigationModeWorkModeAndTab() {
        let model = NavigatorTestFixture.model([root()])
        model.selectWorkCard("root")
        model.setWorkViewMode(.navigator)
        model.navigationMode = .work
        model.navigator.tab = .agent
        let workspace = WorkersWorkspaceModel()
        XCTAssertTrue(view(model, workspace: workspace).isSlotActive)
        model.navigator.tab = .activity
        XCTAssertFalse(view(model, workspace: workspace).isSlotActive, "Only the Agent tab drives pane attach and watch")
        model.navigator.tab = .history
        XCTAssertFalse(view(model, workspace: workspace).isSlotActive)
        model.navigator.tab = .agent
        model.setWorkViewMode(.kanban)
        XCTAssertFalse(view(model, workspace: workspace).isSlotActive)
        model.setWorkViewMode(.navigator)
        model.navigationMode = .agents
        XCTAssertFalse(view(model, workspace: workspace).isSlotActive)
    }

    func testSlotResolvesDistinctViewersAndHostGate() throws {
        let workspace = WorkersWorkspaceModel()
        for (index, run) in ["attempt-a", "attempt-b"].enumerated() {
            _ = workspace.attachWorkerPane(EngineAttachRequest(
                runId: run, slotId: index + 1, sessionName: "boss-test-\(run)",
                tmuxSocketPath: "/state/boss/tmux.sock", summary: nil, taskTitle: nil
            ))
        }
        func slot(_ run: String, ended: Bool = false) -> WorkNavigatorTerminalSlot {
            WorkNavigatorTerminalSlot(selected: activity(run), ended: ended, isLive: true,
                                      isActive: true, workspace: workspace)
        }
        let first = slot("attempt-a"), second = slot("attempt-b")
        let session = try XCTUnwrap(first.session)
        XCTAssertFalse(session === second.session)
        XCTAssertEqual(first.presentation, .unavailable)
        XCTAssertEqual(slot("attempt-a", ended: true).presentation, .ended)
        let host = GhosttyTerminalHostView(
            runtime: GhosttyRuntime.shared, session: session, launchSpec: session.launchSpec,
            paneMonitorEnabled: false, surfaceCreationEnabled: false
        )
        session.hostView = host
        XCTAssertEqual(first.presentation, .terminal)
        XCTAssertEqual(second.presentation, .unavailable)
        var requests: [String] = []
        workspace.onViewerAttachRequested = { requests.append($0) }
        first.updateAttachRequest(owner: "hosted-slot")
        XCTAssertTrue(requests.isEmpty, "A hosted slot never requests an attach")
        host.tearDown()
    }

    func testFailedAttachHideShowAndSameRunOwnership() {
        let workspace = WorkersWorkspaceModel()
        var requests: [String] = []
        workspace.onViewerAttachRequested = { requests.append($0) }
        // A malformed attach supplies the production failure state without spawning a PTY.
        _ = workspace.attachWorkerPane(EngineAttachRequest(
            runId: "attempt-a", slotId: 1, sessionName: "", tmuxSocketPath: "",
            summary: nil, taskTitle: nil
        ))
        let active = WorkNavigatorTerminalSlot(selected: activity(), ended: false, isLive: true,
                                               isActive: true, workspace: workspace)
        active.updateAttachRequest(owner: "slot")
        active.updateAttachRequest(owner: "slot")
        XCTAssertEqual(requests, ["attempt-a"])
        if let failure = workspace.viewerAttachFailuresByRunId["attempt-a"] {
            XCTAssertEqual(active.presentation, .attachFailure(failure))
        } else { XCTFail("Expected attach refusal") }
        var hidden = active
        hidden.isActive = false
        hidden.updateAttachRequest(owner: "slot")
        active.updateAttachRequest(owner: "slot")
        XCTAssertEqual(requests, ["attempt-a", "attempt-a"])

        workspace.requestViewerAttach(forRuns: ["shared"], owner: "agents")
        workspace.requestViewerAttach(forRuns: ["shared"], owner: "navigator")
        workspace.resetViewerAttachRequests(owner: "navigator")
        workspace.requestViewerAttach(forRuns: ["shared"], owner: "agents")
        XCTAssertEqual(requests.filter { $0 == "shared" }.count, 1)
        let neverRequested = WorkNavigatorTerminalSlot(selected: activity("shared"), ended: false, isLive: false,
                                                       isActive: false, workspace: workspace)
        neverRequested.updateAttachRequest(owner: "never-requested-slot")
        workspace.endViewerAttachRequest(forRun: "shared", owner: "never-requested")
        workspace.requestViewerAttach(forRuns: ["shared"], owner: "agents")
        XCTAssertEqual(requests.filter { $0 == "shared" }.count, 1)
    }

    func testHiddenHistoryAndActiveFamilyTransitions() {
        let model = NavigatorTestFixture.model([root()])
        let consumer = WorkExecutionsConsumer()
        var list = WorkExecutionsList(model: model, taskIDs: ["root"], transcriptTaskID: "root", isActive: false)
        list.updateConsumer(consumer)
        XCTAssertEqual(consumer.registered, ["root"], "Hidden History still prefetches")
        XCTAssertTrue(model.hasOpenExecutionsConsumer(taskID: "root"))
        XCTAssertFalse(model.hasLiveExecutionsConsumer(taskID: "root"))
        list.isActive = true
        list.updateConsumer(consumer)
        XCTAssertEqual(consumer.registered, ["root"])
        XCTAssertTrue(model.hasLiveExecutionsConsumer(taskID: "root"))
        list = WorkExecutionsList(model: model, taskIDs: ["root", "revision"], transcriptTaskID: "root")
        list.updateConsumer(consumer)
        XCTAssertEqual(consumer.registered, ["root", "revision"])
        list.isActive = false
        list.updateConsumer(consumer)
        XCTAssertTrue(model.hasOpenExecutionsConsumer(taskID: "root"))
        XCTAssertFalse(model.hasLiveExecutionsConsumer(taskID: "root"))
        consumer.update(taskIDs: [], model: model)
        XCTAssertTrue(model.executionsConsumerTokensByTaskID.isEmpty)
    }

    func testHistoryOnlyRefreshesWhileVisibleAndForItsProduct() async {
        let model = NavigatorTestFixture.model([root()])
        model.selectWorkCard("root")
        model.navigationMode = .work
        model.setWorkViewMode(.navigator)
        model.isConnected = true
        var requests = 0
        model.engine.outboundRecorder = { payload in
            if payload["type"] as? String == "get_work_item_history" { requests += 1 }
        }
        let productID = model.navigatorSelectedTask!.productID
        model.navigator.tab = .activity
        model.refreshVisibleWorkItemHistory(productID: productID)
        XCTAssertEqual(requests, 0, "Brief does not request hidden history")
        model.navigator.tab = .history
        model.refreshVisibleWorkItemHistory(productID: "another-product")
        XCTAssertEqual(requests, 0, "Unrelated products do not refresh history")
        for _ in 0..<20 { model.refreshVisibleWorkItemHistory(productID: productID, delay: .zero) }
        XCTAssertEqual(requests, 0, "Invalidation bursts wait for the shared refresh")
        await model.workItemHistoryRefreshTask?.value
        XCTAssertEqual(requests, 1)
        model.refreshVisibleWorkItemHistory(productID: productID, delay: .zero)
        model.navigator.tab = .agent
        await model.workItemHistoryRefreshTask?.value
        model.refreshVisibleWorkItemHistory(productID: productID)
        XCTAssertEqual(requests, 1, "Leaving History stops refreshes")
        XCTAssertFalse(model.hasOpenExecutionsConsumer(taskID: "root"))
    }

    func testSwitchingCardsReplacesPendingHistoryRefreshForNewItem() async {
        let itemA = NavigatorTestFixture.task("item-a")
        let itemB = NavigatorTestFixture.task("item-b")
        let model = NavigatorTestFixture.model([itemA, itemB])
        model.selectWorkCard(itemA.id)
        model.navigationMode = .work
        model.setWorkViewMode(.navigator)
        model.navigator.tab = .history
        model.isConnected = true
        model.engine.simulateConnectedForTesting = true
        var requestedIDs: [String] = []
        model.engine.outboundRecorder = { payload in
            if payload["type"] as? String == "get_work_item_history",
               let workItemID = payload["work_item_id"] as? String {
                requestedIDs.append(workItemID)
            }
        }

        // Schedule a pending refresh for item A that has not yet fired.
        model.refreshVisibleWorkItemHistory(productID: itemA.productID, delay: .seconds(10))
        XCTAssertNotNil(model.workItemHistoryRefreshTask)
        XCTAssertEqual(model.workItemHistoryRefreshTaskID, itemA.id)

        // Switch to item B on the History tab and settle B's initial history request.
        model.selectWorkCard(itemB.id)
        model.navigator.tab = .history
        model.requestWorkItemHistory(itemB.id)
        let settledReport = WorkHistoryCaptureFixture.history(task: itemB, state: "history-empty")
        model.receiveWorkItemHistory(
            settledReport,
            requestId: model.workItemHistories[itemB.id]?.pendingRequestId
        )
        XCTAssertEqual(requestedIDs, [itemB.id])
        XCTAssertEqual(model.workItemHistories[itemB.id]?.loading, false)

        // Invalidate B before A's timer fires; B must get a trailing refresh.
        model.refreshVisibleWorkItemHistory(productID: itemB.productID, delay: .zero)
        XCTAssertEqual(model.workItemHistoryRefreshTaskID, itemB.id)
        await model.workItemHistoryRefreshTask?.value
        XCTAssertEqual(requestedIDs, [itemB.id, itemB.id], "Switching cards must not drop the newly selected item's trailing history refresh")
    }

    func testBriefPrefetchesExecutionsWithoutPrefetchingHistory() {
        let model = NavigatorTestFixture.model([root()])
        model.selectWorkCard("root")
        model.setWorkViewMode(.navigator)
        model.navigator.tab = .activity
        var requests: [String] = []
        model.engine.outboundRecorder = { payload in
            if let type = payload["type"] as? String,
               ["list_executions", "get_work_item_history"].contains(type) { requests.append(type) }
        }
        let host = NSHostingView(rootView: WorkNavigatorDetail(
            model: model, registry: .navigator(workspace: nil)
        ))
        host.frame = NSRect(x: 0, y: 0, width: 1000, height: 700)
        host.layoutSubtreeIfNeeded()
        RunLoop.current.run(until: Date().addingTimeInterval(0.05))
        host.layoutSubtreeIfNeeded()
        XCTAssertEqual(requests, ["list_executions"])
        XCTAssertTrue(model.hasOpenExecutionsConsumer(taskID: "root"))
        XCTAssertFalse(model.hasLiveExecutionsConsumer(taskID: "root"))
        withExtendedLifetime(host) {}
    }

    func testAgentTabLoadsLastRunWithoutPreseedingExecutionsCache() {
        let model = NavigatorTestFixture.model([root()])
        model.selectWorkCard("root")
        model.setWorkViewMode(.navigator)
        model.navigator.tab = .agent
        var requests: [String] = []
        model.engine.outboundRecorder = { payload in
            if let type = payload["type"] as? String,
               ["list_executions", "get_work_item_history"].contains(type) { requests.append(type) }
        }
        let workspace = WorkersWorkspaceModel()
        let host = NSHostingView(rootView: WorkNavigatorDetail(
            model: model, registry: .navigator(workspace: workspace)
        ))
        host.frame = NSRect(x: 0, y: 0, width: 1000, height: 700)
        host.layoutSubtreeIfNeeded()
        RunLoop.current.run(until: Date().addingTimeInterval(0.05))
        host.layoutSubtreeIfNeeded()
        XCTAssertEqual(requests, ["list_executions"])
        XCTAssertTrue(model.hasOpenExecutionsConsumer(taskID: "root"))
        let finished = ExecutionVM(
            id: "exec_last", workItemId: "root", kind: "task_implementation", status: "succeeded",
            driver: "claude", model: "claude-opus-4-6", effortLevel: nil, runId: "run_last",
            startedAt: "1790000100", endedAt: "1790000400",
            startedDate: Date(timeIntervalSince1970: 1_790_000_100),
            endedDate: Date(timeIntervalSince1970: 1_790_000_400)
        )
        model.applyEventForTest(.executionsList(taskId: "root", executions: [finished]))
        XCTAssertEqual(
            view(model, workspace: workspace).state,
            .ended(transcript: TranscriptViewerRef(taskId: "root", preselectExecutionId: "exec_last"))
        )
        withExtendedLifetime(host) {}
    }

    func testHistoryPrefetchReloadsAfterWorkError() {
        let model = NavigatorTestFixture.model([root()])
        var requests = 0
        model.engine.outboundRecorder = { payload in
            if payload["type"] as? String == "list_executions" { requests += 1 }
        }
        let token = UUID()
        model.beginExecutionsConsumer(taskID: "root", token: token, live: false)
        XCTAssertEqual(requests, 1)
        model.applyEventForTest(.workError(message: "engine busy", requestId: nil))
        XCTAssertTrue(model.executionsInFlightTaskIDs.isEmpty)
        XCTAssertNotNil(model.executionsLoadFailureByTaskID["root"])
        model.beginExecutionsConsumer(taskID: "root", token: token, live: false)
        XCTAssertEqual(requests, 2, "A WorkError must clear in-flight so begin re-requests")
    }

    func testHistoryPrefetchReconnectReloadsLostReply() {
        let model = NavigatorTestFixture.model([root()])
        var requests = 0
        model.engine.outboundRecorder = { payload in
            if payload["type"] as? String == "list_executions" { requests += 1 }
        }
        model.beginExecutionsConsumer(taskID: "root", token: UUID(), live: false)
        XCTAssertEqual(requests, 1)
        XCTAssertTrue(model.executionsInFlightTaskIDs.contains("root"))
        model.applyEventForTest(.disconnected)
        XCTAssertTrue(model.executionsInFlightTaskIDs.isEmpty)
        XCTAssertNil(model.executionsByTaskID["root"])
        model.engine.simulateConnectedForTesting = true
        model.applyEventForTest(.connected)
        XCTAssertEqual(requests, 2, "Reconnect must re-issue a prefetch whose reply was lost")
        XCTAssertTrue(model.executionsInFlightTaskIDs.contains("root"))
        model.applyEventForTest(.executionsList(taskId: "root", executions: []))
        XCTAssertNotNil(model.executionsByTaskID["root"])
    }

    func testHistoryPrefetchReconnectReloadsAfterMissedChanges() {
        let model = NavigatorTestFixture.model([root()])
        var requests = 0
        model.engine.outboundRecorder = { payload in
            if payload["type"] as? String == "list_executions" { requests += 1 }
        }
        model.beginExecutionsConsumer(taskID: "root", token: UUID(), live: false)
        model.applyEventForTest(.executionsList(taskId: "root", executions: []))
        XCTAssertEqual(requests, 1)
        XCTAssertNotNil(model.executionsByTaskID["root"])
        model.applyEventForTest(.disconnected)
        XCTAssertNil(model.executionsByTaskID["root"], "Disconnect must not keep pre-drop rows as loaded")
        XCTAssertTrue(model.executionsStaleTaskIDs.contains("root"))
        model.engine.simulateConnectedForTesting = true
        model.applyEventForTest(.connected)
        XCTAssertEqual(requests, 2, "Reconnect must reload registered consumers after missed changes")
        model.applyEventForTest(.executionsList(taskId: "root", executions: []))
        XCTAssertNotNil(model.executionsByTaskID["root"])
        XCTAssertFalse(model.executionsStaleTaskIDs.contains("root"))
    }

    func testRejectedStartAndRetryNeverQueueExecution() {
        for kind in ["start", "retry"] {
            let model = NavigatorTestFixture.model([root()])
            for index in 0..<EngineClient.maxUnsentActions {
                model.engine.sendUpdateWorkItem(id: "queued-\(index)", patch: ["description": "queued"])
            }
            XCTAssertFalse(model.canSubmitUserActions())
            model.performNavigatorCommand(NavigatorCommand(kind: kind, taskId: "root"))
            XCTAssertFalse(model.engine.hasUnsentAction(kind: "request_execution"))
        }
    }

    func testRemoteOwnershipSwitchesAndHiddenRemoval() {
        let model = RemotePaneViewerModel()
        var subscribed: [String] = [], unsubscribed: [String] = []
        model.subscribe = { subscribed += $0 }
        model.unsubscribe = { unsubscribed += $0 }
        for (outgoing, incoming) in [("work", "agents"), ("agents", "work")] {
            model.watch("a", owner: outgoing)
            model.watch("b", owner: incoming)
            model.stopWatching(owner: outgoing)
            model.stopWatching(owner: outgoing)
            XCTAssertEqual(model.watching, ["b"])
            XCTAssertFalse(unsubscribed.suffix(1).contains(RemotePaneViewerModel.topic(runId: "b")))
            model.stopWatching(owner: incoming)
        }
        XCTAssertEqual(subscribed.count, 4)
        XCTAssertEqual(unsubscribed.count, 4)
    }

    func testEndedRemoteSelectionKeepsTranscriptWhileAnotherActivityIsLive() {
        let selected = activity()
        let model = NavigatorTestFixture.model([root(activities: [selected])])
        model.selectWorkCard("root")
        model.setWorkViewMode(.navigator)
        NavigatorTestFixture.snapshot(model, [root(activities: [activity("attempt-b")])])
        let pane = WorkNavigatorRemotePane(model: model.remotePaneViewer, selected: selected,
                                           host: "spoke", ended: true, isActive: true)
        XCTAssertNil(pane.watchTarget)
        XCTAssertEqual(pane.transcript.taskId, "root")
        XCTAssertEqual(pane.transcript.preselectExecutionId, "attempt-a")
        pane.updateWatch(owner: "work")
        XCTAssertTrue(model.remotePaneViewer.watching.isEmpty)
        let active = WorkNavigatorRemotePane(model: model.remotePaneViewer, selected: activity("attempt-b"),
                                             host: "spoke", ended: false, isActive: true)
        active.updateWatch(owner: "work")
        XCTAssertEqual(model.remotePaneViewer.watching, ["attempt-b"])
        let hidden = WorkNavigatorRemotePane(model: model.remotePaneViewer, selected: activity("attempt-b"),
                                             host: "spoke", ended: false, isActive: false)
        hidden.updateWatch(owner: "work")
        XCTAssertTrue(model.remotePaneViewer.watching.isEmpty)
    }

    func testDraftRetirementWhileAnotherRootSelectedAndReleaseOnCancelOrSave() {
        for advances in [false, true] {
            for saves in [false, true] {
                let first = NavigatorTestFixture.task("first", rootID: "root")
                let second = NavigatorTestFixture.task("second", rootID: "root")
                let other = NavigatorTestFixture.task("other")
                let model = NavigatorTestFixture.model([root(current: "first"), first, other])
                model.isConnected = true
                model.selectWorkCard("root")
                model.setWorkViewMode(.navigator)
                model.beginNavigatorBriefEdit(first)
                model.setNavigatorBriefText(first.id, text: "kept draft")
                model.selectNavigatorRoot("other")
                let updated = root(current: advances ? "second" : nil)
                NavigatorTestFixture.snapshot(model, [updated, first, second, other])
                model.selectNavigatorRoot("root")
                XCTAssertEqual(model.navigatorDocumentTask(for: updated).id, "first")
                XCTAssertEqual(model.navigatorBriefText(for: first), "kept draft")
                if saves { XCTAssertTrue(model.saveNavigatorBrief(first)) }
                else { model.cancelNavigatorBriefEdit(first) }
                XCTAssertEqual(model.navigatorDocument(for: "root"), advances ? .currentAsk : .original)
            }
        }
    }

    func testFailureTranscriptUsesRuntimeAttemptAndFailedRevisionWithoutDispatchMarker() {
        let model = NavigatorTestFixture.model([root(activities: [activity()])])
        model.selectWorkCard("root")
        model.setWorkViewMode(.navigator)
        func runtime(_ task: String, execution: String, status: String) -> WorkTaskRuntime {
            WorkTaskRuntime(workItemID: task, executionStatus: status, runStatus: nil,
                            executionID: execution, dispatchWaitReason: nil, dispatchWaitSince: nil)
        }
        model.taskRuntimesByID["root"] = runtime("root", execution: "attempt-b", status: "failed")
        XCTAssertEqual(failureView(model).failureTranscript.preselectExecutionId, "attempt-b")
        let revision = NavigatorTestFixture.task("revision", rootID: "root")
        NavigatorTestFixture.snapshot(model, [root(current: "revision"), revision])
        model.taskRuntimesByID["revision"] = runtime("revision", execution: "revision-run", status: "orphaned")
        XCTAssertEqual(failureView(model).failureTranscript.taskId, "revision")
        XCTAssertEqual(failureView(model).failureTranscript.preselectExecutionId, "revision-run")
    }
}
