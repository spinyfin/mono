import AppKit
import SwiftUI
import XCTest
@testable import Boss

@MainActor
final class NavigatorPerformanceTests: NavigatorPerformanceFixture {
    func testOpenRevisionIndexDropsCompletedRevision() {
        let root = NavigatorTestFixture.task(project: "alpha")
        var revision = NavigatorTestFixture.task("revision", project: "alpha", rootID: root.id)
        revision.parentTaskId = root.id
        let model = NavigatorTestFixture.model([root, revision])
        XCTAssertEqual(model.activeRevisions(forParentID: root.id).map(\.id), [revision.id])

        revision.status = "done"
        model.applyIncrementalTaskUpdate(revision, isChore: false)

        XCTAssertTrue(model.activeRevisions(forParentID: root.id).isEmpty)
    }

    func testOpenRevisionIndexMovesReparentedRevision() {
        let root = NavigatorTestFixture.task(project: "alpha")
        let other = NavigatorTestFixture.task("other", project: "alpha")
        var revision = NavigatorTestFixture.task("revision", project: "alpha", rootID: root.id)
        revision.parentTaskId = root.id
        let model = NavigatorTestFixture.model([root, other, revision])
        XCTAssertEqual(model.activeRevisions(forParentID: root.id).map(\.id), [revision.id])
        XCTAssertTrue(model.activeRevisions(forParentID: other.id).isEmpty)

        revision.parentTaskId = other.id
        model.applyIncrementalTaskUpdate(revision, isChore: false)

        XCTAssertTrue(model.activeRevisions(forParentID: root.id).isEmpty)
        XCTAssertEqual(model.activeRevisions(forParentID: other.id).map(\.id), [revision.id])
    }

    func testOpenRevisionIndexFollowsChangedHiddenDoneReference() {
        let root = NavigatorTestFixture.task(project: "alpha")
        let other = NavigatorTestFixture.task("other", project: "alpha")
        var hidden = NavigatorTestFixture.task("hidden", project: "alpha", rootID: root.id)
        hidden.status = "done"
        hidden.parentTaskId = root.id
        var revision = NavigatorTestFixture.task("revision", project: "alpha", rootID: root.id)
        revision.parentTaskId = hidden.id
        let model = NavigatorTestFixture.model([root, other, revision])
        XCTAssertTrue(model.activeRevisions(forParentID: root.id).isEmpty)

        model.applyDoneMetadata(WorkDoneMetadata(references: [hidden]), productID: root.productID)
        XCTAssertNil(model.task(withID: hidden.id), "The intermediate Done row must stay outside the task index")
        XCTAssertEqual(model.activeRevisions(forParentID: root.id).map(\.id), [revision.id])
        XCTAssertTrue(model.activeRevisions(forParentID: other.id).isEmpty)

        hidden.parentTaskId = other.id
        model.applyDoneMetadata(WorkDoneMetadata(references: [hidden]), productID: root.productID)
        XCTAssertTrue(model.activeRevisions(forParentID: root.id).isEmpty)
        XCTAssertEqual(model.activeRevisions(forParentID: other.id).map(\.id), [revision.id])

        model.applyDoneMetadata(WorkDoneMetadata(references: []), productID: root.productID)
        XCTAssertTrue(model.activeRevisions(forParentID: other.id).isEmpty)
    }

    func testProjectIndexReturnsRenamedProject() throws {
        let model = NavigatorTestFixture.model([])
        var project = try XCTUnwrap(model.project(withID: "alpha"))
        XCTAssertEqual(model.projectName(for: project.id), "alpha")

        project.name = "Renamed project"
        model.projectsByProductID[project.productID] = [project]

        XCTAssertEqual(model.project(withID: project.id)?.name, project.name)
        XCTAssertEqual(model.projectName(for: project.id), project.name)
    }

    func testUnchangedNavigatorSectionsKeepTheirRowBuffers() throws {
        let ready = NavigatorTestFixture.task("ready", section: "ready", project: "alpha")
        var working = NavigatorTestFixture.task("working", project: "alpha")
        let model = NavigatorTestFixture.model([ready, working])
        let before = model.navigatorSnapshot

        working.name = "Updated working row"
        model.applyIncrementalTaskUpdate(working, isChore: false)
        let after = model.navigatorSnapshot
        XCTAssertNotEqual(before.revision, after.revision)
        XCTAssertEqual(after.sections.first { $0.section == .working }?.rows.first?.task.name, working.name)

        let previousReady = try XCTUnwrap(before.sections.first { $0.section == .ready })
        let nextReady = try XCTUnwrap(after.sections.first { $0.section == .ready })
        _ = NavigatorWorkCounters.shared.drain()
        XCTAssertEqual(previousReady, nextReady)
        XCTAssertEqual(NavigatorWorkCounters.shared.drain()[.rowComparison, default: 0], 0,
                       "Unchanged sections compare without walking their rows")

        model.workSearchText = "Updated working"
        let filtered = model.navigatorSnapshot
        XCTAssertTrue(try XCTUnwrap(filtered.sections.first { $0.section == .ready }).rows.isEmpty)
        XCTAssertEqual(filtered.sections.first { $0.section == .ready }?.total, 1)
        XCTAssertEqual(filtered.sections.first { $0.section == .working }?.rows.first?.id, working.id)
    }

    func testWorkerTickUpdatesLivenessWithoutRescanningTheFamily() throws {
        var root = NavigatorTestFixture.task(section: "backlog")
        root.status = "todo"
        var revision = NavigatorTestFixture.task("revision", rootID: root.id)
        revision.parentTaskId = root.id
        // Not live on its own, so only the worker's state can make it read as live.
        revision.status = "in_review"
        let model = NavigatorTestFixture.model([root, revision])
        model.navigationMode = .work
        model.setWorkViewMode(.navigator)
        model.selectNavigatorRoot(root.id)
        model.navigator.tab = .activity
        model.taskRuntimesByID[revision.id] = WorkTaskRuntime(
            workItemID: revision.id, executionStatus: nil, runStatus: nil, executionID: "execution",
            dispatchRetryAt: nil, dispatchWaitReason: nil, dispatchWaitSince: nil)
        model.presentationUpdates.flush()
        let header = NavigatorDetailState(model: model)
        let activity = NavigatorTabState(model: model, root: root, slot: .activity)
        XCTAssertEqual(header.value.revisions.map(\.isLive), [false])
        _ = NavigatorWorkCounters.shared.drain()

        model.liveWorkerStates.update(states: [WorkerLiveState(
            slotId: 1, runId: "execution", model: "fixture", shellPid: 0, lastEventAt: nil,
            currentTool: nil, lastToolEndedAt: nil, activity: .working, liveStatus: nil,
            liveStatusAt: nil, recoveryStatus: nil, tmuxHosted: true
        )])
        model.presentationUpdates.flush()
        XCTAssertEqual(NavigatorWorkCounters.shared.drain()[.familyScan, default: 0], 0)
        XCTAssertEqual(header.value.revisions.map(\.isLive), [true])
        withExtendedLifetime(activity) {}
    }

    func testActivitySnapshotTracksLiveStateDraftsAndHiddenUpdates() throws {
        var root = NavigatorTestFixture.task(section: "backlog")
        root.status = "todo"
        let model = NavigatorTestFixture.model([root])
        model.navigationMode = .work
        model.setWorkViewMode(.navigator)
        model.selectNavigatorRoot(root.id)
        model.navigator.tab = .activity
        model.isConnected = true
        let state = NavigatorTabState(model: model, root: root, slot: .activity)
        model.beginNavigatorBriefEdit(root)
        model.setNavigatorBriefText(root.id, text: "Unsaved brief")
        model.presentationUpdates.flush()
        XCTAssertEqual(state.value.draft?.text, "Unsaved brief")
        XCTAssertFalse(state.value.readOnly)

        model.liveWorkerStates.update(states: [WorkerLiveState(
            slotId: 1, runId: "execution", model: "fixture", shellPid: 0, lastEventAt: nil,
            currentTool: nil, lastToolEndedAt: nil, activity: .terminated, liveStatus: nil,
            liveStatusAt: nil, recoveryStatus: nil, tmuxHosted: true
        )])
        model.presentationUpdates.flush()
        XCTAssertEqual(state.value.live["execution"]?.activity, .terminated)

        model.navigator.tab = .history
        model.presentationUpdates.flush()
        XCTAssertFalse(state.value.active)
        XCTAssertFalse(state.value.paneActive)
        var publications = 0
        let subscription = state.objectWillChange.sink { publications += 1 }
        root.description = "Updated brief from the engine"
        model.applyIncrementalTaskUpdate(root, isChore: false)
        model.isConnected = false
        model.presentationUpdates.flush()
        XCTAssertEqual(publications, 0, "Hidden Activity defers its rendering work")

        model.navigator.tab = .activity
        model.presentationUpdates.flush()
        XCTAssertEqual(state.value.root.description, root.description)
        XCTAssertEqual(state.value.draft?.text, "Unsaved brief")
        XCTAssertTrue(state.value.readOnly)
        XCTAssertTrue(state.value.active)
        XCTAssertEqual(publications, 1, "Activation catches up before rendering")
        withExtendedLifetime(subscription) {}
    }

    func testHiddenBoardCatchesUpWhenShownAgain() throws {
        var card = NavigatorTestFixture.task("card", section: "backlog", project: "alpha")
        card.status = "todo"
        let model = NavigatorTestFixture.model([card])
        let layout = WorkBoardView.layoutPresentation(model: model)
        let state = WorkCardRenderState(model: model, id: card.id, column: .backlog, style: .classic)
        model.selectWorkCard(card.id)
        model.presentationUpdates.flush()
        XCTAssertEqual(state.value?.snapshot.isSelected, true)

        model.setWorkViewMode(.navigator)
        model.presentationUpdates.flush()
        XCTAssertEqual(state.value?.snapshot.isSelected, false, "A hidden card must drop its popover")

        var added = NavigatorTestFixture.task("added", section: "backlog", project: "alpha")
        added.status = "todo"
        card.name = "Renamed while hidden"
        model.tasksByProjectID["alpha"] = [card, added]
        model.presentationUpdates.flush()
        XCTAssertEqual(layout.value.cardIDSets[.backlog]?.contains(added.id), false)
        XCTAssertNotEqual(state.value?.task.name, card.name)

        model.setWorkViewMode(.kanban)
        model.presentationUpdates.flush()
        XCTAssertEqual(layout.value.cardIDSets[.backlog]?.contains(added.id), true)
        XCTAssertEqual(state.value?.task.name, card.name)
    }
}
