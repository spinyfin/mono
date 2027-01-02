import AppKit
import Combine
import SwiftUI
import XCTest
@testable import Boss

@MainActor
final class AppIdleModelTests: XCTestCase {
    func testAgentsRenderWorkspaceChangesWithoutAnotherLiveEvent() async throws {
        let workspace = WorkersWorkspaceModel()
        let live = LiveWorkerStateStore()
        let scenario = BossIdleScenario()
        defer { scenario.close() }
        let worker = try XCTUnwrap(scenario.model.liveWorkerStates.byRunID["idle-run-0"])
        live.update(states: [worker])
        var snapshots: [String: WorkerSlotSnapshot] = [:]
        var view = WorkersDetailView(workspace: workspace, liveStates: live,
            remotePanes: scenario.model.remotePaneViewer, isVisible: true)
        view.onSlotRender = { snapshots[$0] = $1 }
        view.terminalContent = { _, _, _, _ in AnyView(Color.black) }
        let host = NSHostingView(rootView: view)
        host.frame = NSRect(x: 0, y: 0, width: 900, height: 600)
        func capture(_ name: String) throws {
            guard let directory = ProcessInfo.processInfo.environment["TEST_UNDECLARED_OUTPUTS_DIR"],
                  let bitmap = host.bitmapImageRepForCachingDisplay(in: host.bounds) else { return }
            host.cacheDisplay(in: host.bounds, to: bitmap)
            try XCTUnwrap(bitmap.representation(using: .png, properties: [:]))
                .write(to: URL(fileURLWithPath: directory).appendingPathComponent("agents-\(name).png"))
        }
        func settle() async throws {
            try await Task.sleep(for: .milliseconds(150))
            host.layoutSubtreeIfNeeded()
        }
        try await settle()
        XCTAssertEqual(snapshots[worker.runId]?.bodyKind, .viewerMissing)
        _ = workspace.attachWorkerPane(EngineAttachRequest(runId: worker.runId, slotId: 1,
            sessionName: "fixture", tmuxSocketPath: "/tmp/fixture.sock", summary: nil, taskTitle: nil))
        try await settle()
        try capture("attached")
        XCTAssertEqual(snapshots[worker.runId]?.bodyKind, .terminal)
        XCTAssertTrue(snapshots[worker.runId]?.session === workspace.viewersByRunId[worker.runId]?.session)
        _ = workspace.detachWorkerPane(runId: worker.runId)
        try await settle()
        XCTAssertEqual(snapshots[worker.runId]?.bodyKind, .viewerMissing)
        _ = workspace.attachWorkerPane(EngineAttachRequest(runId: worker.runId, slotId: 999,
            sessionName: "fixture", tmuxSocketPath: "/tmp/fixture.sock", summary: nil, taskTitle: nil))
        try await settle()
        XCTAssertEqual(snapshots[worker.runId]?.viewerAttachFailure, workspace.viewerAttachFailuresByRunId[worker.runId])
        try capture("failure")
        XCTAssertNotNil(snapshots[worker.runId]?.viewerAttachFailure)
        // A retained viewer remains on screen after the live membership ends.
        _ = workspace.attachWorkerPane(EngineAttachRequest(runId: worker.runId, slotId: 1,
            sessionName: "fixture", tmuxSocketPath: "/tmp/fixture.sock", summary: nil, taskTitle: nil))
        live.update(states: [])
        try await settle()
        workspace.requestExecutionLabels(forReleasedRuns: [worker.runId])
        let label = ExecutionWorkLabel(executionId: worker.runId, status: .resolved,
            workItemTitle: "Latest finished title")
        workspace.applyExecutionLabels([label])
        try await settle()
        try capture("finished")
        XCTAssertEqual(snapshots[worker.runId]?.finishedLabel, label)
        XCTAssertEqual(snapshots[worker.runId]?.cachedPersona, "Spock")
        _ = workspace.detachWorkerPane(runId: worker.runId)
    }

    func testBriefChangesReachSelectionAndSearchWithoutInvalidatingClosedRows() throws {
        let scenario = BossIdleScenario()
        defer { scenario.close() }
        var task = try XCTUnwrap(scenario.model.task(withID: "idle-task-0"))
        let model = scenario.model
        let card = WorkCardRenderState(model: model, id: task.id, column: .doing, style: .classic)
        let list = WorkPresentationValue(updates: model.presentationUpdates) { NavigatorChromeValue(model: model) }
        var cardChanges = 0
        var listChanges = 0
        let subscriptions = [card.objectWillChange.sink { cardChanges += 1 },
            list.objectWillChange.sink { listChanges += 1 }]
        defer { withExtendedLifetime(subscriptions) {} }
        task.description = "Distinctive updated brief"
        task.updatedAt = "1797292801"
        model.applyEventForTest(.workItemUpdated(item: .task(task)))
        model.presentationUpdates.flush()
        XCTAssertEqual(cardChanges, 0)
        XCTAssertEqual(listChanges, 0)
        model.selectWorkCard(task.id)
        model.presentationUpdates.flush()
        XCTAssertEqual(card.value?.task.description, task.description)
        XCTAssertEqual(card.value?.task.updatedAt, task.updatedAt)
        task.description = "Another live edit"
        model.applyEventForTest(.workItemUpdated(item: .task(task)))
        model.presentationUpdates.flush()
        XCTAssertEqual(card.value?.task.description, task.description)
        model.workSearchText = "Another live edit"
        XCTAssertEqual(model.navigatorSnapshot.rowIDs, [task.id])
        model.selectNavigatorRoot(task.id)
        XCTAssertEqual(model.navigatorSelectedTask?.description, task.description)
        task.description = "No longer matches"
        model.applyEventForTest(.workItemUpdated(item: .task(task)))
        XCTAssertTrue(model.navigatorSnapshot.rowIDs.isEmpty)
    }

    func testReplayedChatStateAndItemsDoNotInvalidateTheConversation() throws {
        let model = CoordinatorChatPerformanceFixture.model(historyItems: 50)
        let item = try XCTUnwrap(model.items.last)
        var publications = 0
        let subscription = model.objectWillChange.sink { publications += 1 }
        defer { subscription.cancel() }
        for _ in 0..<20 {
            model.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1", update: .state(model.connectionState)))
            model.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1", update: .item(item)))
        }
        XCTAssertEqual(publications, 0)
        let changed = CoordinatorChatItem(id: item.id, seq: item.seq, updatedSeq: item.updatedSeq + 1,
            tsMs: item.tsMs, kind: .thought(CoordinatorChatThoughtItem(text: "New information")))
        model.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1", update: .item(changed)))
        XCTAssertEqual(model.items.last, changed)
        XCTAssertGreaterThan(publications, 0)
    }

    func testBriefEditDoesNotInvalidateAgentButRemainsAvailableInBrief() throws {
        let scenario = BossIdleScenario()
        defer { scenario.close() }
        let model = scenario.model
        var task = try XCTUnwrap(model.task(withID: "idle-task-0"))
        model.setWorkViewMode(.navigator)
        model.selectNavigatorRoot(task.id)
        XCTAssertEqual(model.navigator.tab, .agent)
        let header = NavigatorDetailState(model: model)
        let agent = NavigatorTabState(model: model, root: task, slot: .agent)
        var changes = 0
        let subscriptions = [header.objectWillChange.sink { changes += 1 }, agent.objectWillChange.sink { changes += 1 }]
        defer { withExtendedLifetime(subscriptions) {} }
        task.description = "Updated while the agent is visible"
        task.updatedAt = "1797292803"
        model.applyEventForTest(.workItemUpdated(item: .task(task)))
        model.presentationUpdates.flush()
        XCTAssertEqual(changes, 0)
        model.navigator.tab = .activity
        let brief = NavigatorTabValue(model: model, root: try XCTUnwrap(model.navigatorSelectedTask), slot: .activity)
        XCTAssertEqual(brief.document?.description, task.description)
    }

    func testProgressAnimationStopsAndRestartsWithoutChangingTheSymbol() throws {
        let view = ProgressSymbolView()
        view.configure(name: "person.crop.circle.fill", size: 13, weight: .semibold, color: .systemBlue, pulsing: true)
        let image = try XCTUnwrap(view.image)
        XCTAssertNotNil(view.layer?.animation(forKey: "progress"))
        view.configure(name: "person.crop.circle.fill", size: 13, weight: .semibold, color: .systemBlue, pulsing: false)
        XCTAssertNil(view.layer?.animation(forKey: "progress"))
        XCTAssertEqual(view.layer?.opacity, 1)
        XCTAssertTrue(view.image === image)
        view.configure(name: "person.crop.circle.fill", size: 13, weight: .semibold, color: .systemBlue, pulsing: true)
        XCTAssertNotNil(view.layer?.animation(forKey: "progress"))
        XCTAssertTrue(view.image === image)
    }

    func testWorkerStatusUpdatesTheIconsWithoutInvalidatingTheDetailHeader() throws {
        let scenario = BossIdleScenario()
        defer { scenario.close() }
        let model = scenario.model
        model.setWorkViewMode(.navigator)
        model.selectNavigatorRoot("idle-task-0")
        let header = NavigatorDetailState(model: model)
        let previous = header.value.statuses
        var headerChanges = 0
        var iconChanges = 0
        let subscriptions = [header.objectWillChange.sink { headerChanges += 1 },
            header.status.objectWillChange.sink { iconChanges += 1 }]
        defer { withExtendedLifetime(subscriptions) {} }
        let worker = WorkerLiveState(name: "Spock", slotId: 1, runId: "idle-run-0", model: "gpt-6",
            shellPid: 0, lastEventAt: nil, currentTool: "Read", lastToolEndedAt: nil,
            activity: .working, liveStatus: "Reading updated source", liveStatusAt: nil,
            recoveryStatus: nil, tmuxHosted: true, workItemId: "idle-task-0")
        model.applyEventForTest(.workerLiveStatesList(states: [worker], doingSections: ["idle-task-0": .coding]))
        model.presentationUpdates.flush()
        XCTAssertEqual(headerChanges, 0)
        XCTAssertGreaterThan(iconChanges, 0)
        XCTAssertNotEqual(header.value.statuses, previous)
    }

    func testBriefPatchKeepsAncestryIndexButReadsCurrentFollowupText() throws {
        let scenario = BossIdleScenario()
        defer { scenario.close() }
        let model = scenario.model
        var followup = WorkTask(id: "idle-followup", productID: "idle-product", projectID: "idle-project-0",
            kind: "followup", name: "Follow-up", description: "Original detail", status: "todo",
            priority: "medium", ordinal: 500, prURL: nil, deletedAt: nil, createdAt: "100", updatedAt: "100")
        followup.createdVia = "deferred-scope:idle-task-0:review"
        model.applyEventForTest(.workItemUpdated(item: .task(followup)))
        let index = model.deferredWorkIndex
        XCTAssertEqual(model.deferredScopeAttentions(forWorkItemID: "idle-task-0").first?.item.convertedTaskID, followup.id)
        followup.description = "Latest follow-up detail"
        followup.updatedAt = "1797292802"
        model.applyEventForTest(.workItemUpdated(item: .task(followup)))
        XCTAssertTrue(model.deferredWorkIndex === index)
        XCTAssertEqual(model.deferredScopeAttentions(forWorkItemID: "idle-task-0").first?.item.bodyMarkdown, followup.description)
        followup.createdVia = "deferred-scope:idle-task-1:review"
        model.applyEventForTest(.workItemUpdated(item: .task(followup)))
        XCTAssertTrue(model.deferredScopeAttentions(forWorkItemID: "idle-task-0").isEmpty)
        XCTAssertEqual(model.deferredScopeAttentions(forWorkItemID: "idle-task-1").first?.item.convertedTaskID, followup.id)
    }

    func testMissingCPUReadsDoNotBecomeLifetimeCPU() {
        XCTAssertEqual(AppIdleThreadCPU.milliseconds(from: nil, to: 600), -1)
        XCTAssertEqual(AppIdleThreadCPU.milliseconds(from: 600, to: nil), -1)
        XCTAssertEqual(AppIdleThreadCPU.milliseconds(from: 600, to: 600.025), 25, accuracy: 0.001)
        XCTAssertEqual(AppIdleTypingSample.percentile([], 95), -1)
        XCTAssertEqual(AppIdleTypingSample.percentile([-1, -1], 95), -1)
        XCTAssertEqual(AppIdleTypingSample.percentile([-1, 25], 95), 25)
    }

    func testTypingSampleLineCarriesLatenciesHostAndLoad() {
        let sample = AppIdleTypingSample(
            latenciesMs: [10, 12, 50, 11, 13],
            scheduleMs: [8, 9, 48, 9, 10],
            scheduleCpuMs: [4, 5, 40, 5, 6],
            workMs: [2, 3, 2, 2, 3],
            workCpuMs: [1, 2, 2, 1, 2],
            insertMs: [1, 2, 1, 1, 2],
            layoutMs: [1, 1, 1, 1, 1],
            stalls: ["APPIDLE_TYPING_STALL key=0 phase=insert frames=blocking_function"],
            mainCPUMs: 40,
            wallMs: 5_000,
            replayedEvents: 75,
            host: "ci-host.local",
            processors: 10,
            loadAverage: (4.5, 3.2, 2.1),
            mainPriorityMin: 97
        )
        XCTAssertTrue(sample.line.hasPrefix("APPIDLE_TYPING_SAMPLE "))
        XCTAssertTrue(sample.failureDetails.contains("frames=blocking_function"))
        XCTAssertEqual(sample.p95Ms, 50)
        XCTAssertEqual(sample.maxMs, 50)
        for token in [
            "p95_ms=50.00",
            "max_ms=50.00",
            "main_cpu_ms=40.00",
            "wall_ms=5000.00",
            "replayed_events=75",
            "host=ci-host.local",
            "processors=10",
            "loadavg=4.50,3.20,2.10",
            "inputs=5",
            "latencies_ms=10.00,12.00,50.00,11.00,13.00",
            "schedule_p95_ms=48.00",
            "schedule_ms=8.00,9.00,48.00,9.00,10.00",
            "schedule_cpu_ms=4.00,5.00,40.00,5.00,6.00",
            "work_ms=2.00,3.00,2.00,2.00,3.00",
            "work_cpu_ms=1.00,2.00,2.00,1.00,2.00",
            "insert_ms=1.00,2.00,1.00,1.00,2.00",
            "layout_ms=1.00,1.00,1.00,1.00,1.00",
            "work_p95_ms=3.00",
            "work_cpu_p95_ms=2.00",
            // Running is queued plus own CPU; off CPU is the rest of the latency.
            "run_ms=5.00,7.00,42.00,6.00,8.00",
            "off_cpu_ms=5.00,5.00,8.00,5.00,5.00",
            "main_priority_min=97",
        ] {
            XCTAssertTrue(sample.line.contains(token), token)
        }
    }
}
