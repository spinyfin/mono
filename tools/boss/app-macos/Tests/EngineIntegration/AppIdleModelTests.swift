import AppKit
import Combine
import XCTest
@testable import Boss

@MainActor
final class AppIdleModelTests: XCTestCase {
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
}
