import AppKit
import SwiftUI
import XCTest
@testable import Boss

/// The work area as `ContentView` mounts it: the board stays mounted behind
/// the navigator.
private struct WorkAreaProbe: View {
    @ObservedObject var model: ChatViewModel
    var body: some View {
        ZStack {
            WorkBoardView(model: model, style: .classic).equatable()
                .opacity(model.navigator.mode == .kanban ? 1 : 0)
                .disabled(model.navigator.mode != .kanban)
            if model.navigator.mode == .navigator {
                WorkNavigatorView(model: model).equatable()
            }
        }
        .environmentObject(model)
    }
}

/// Counts the main-thread work each navigator interaction causes on a large
/// board hosted in a real window.
@MainActor
final class NavigatorPerformanceTests: XCTestCase {
    private static let projectCount = 40
    private static let rootsPerProject = 72
    private static let revisionsPerProject = 8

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

    private func largeBoard() -> ChatViewModel {
        let model = NavigatorTestFixture.model([])
        let product = NavigatorTestFixture.product
        let projects = (0..<Self.projectCount).map {
            WorkProject(id: "p\($0)", productID: product.id, name: "Project \($0)", slug: "p\($0)", description: "",
                        goal: "", status: "active", priority: "medium", createdAt: "", updatedAt: "")
        }
        let shapes = [("ready", "in_review"), ("working", "active"), ("needs_attention", "blocked"),
                      ("backlog", "todo"), ("backlog", "todo"), ("backlog", "todo"),
                      ("landed", "done"), ("landed", "done")]
        var tasks: [WorkTask] = []
        for project in projects {
            for index in 0..<Self.rootsPerProject {
                let (section, status) = shapes[index % shapes.count]
                var task = NavigatorTestFixture.task("\(project.id)-t\(index)", section: section,
                                                     order: String(format: "%04d", index), project: project.id)
                task.status = status
                tasks.append(task)
            }
            for index in 0..<Self.revisionsPerProject {
                let root = "\(project.id)-t\(index * shapes.count + 1)"
                var task = NavigatorTestFixture.task("\(project.id)-r\(index)", project: project.id, rootID: root)
                task.parentTaskId = root
                tasks.append(task)
            }
        }
        model.applyWorkTree(product: product, projects: projects, tasks: tasks, chores: [], taskRuntimes: [],
                            dependencies: [], ideas: [], attentionItems: [], attentionGroups: [], attentionMembers: [])
        return model
    }

    private func settle(_ model: ChatViewModel, _ host: NSView) async throws {
        for _ in 0..<3 {
            model.presentationUpdates.flush()
            try await Task.sleep(for: .milliseconds(20))
            host.layoutSubtreeIfNeeded()
        }
    }

    /// Runs `steps` one at a time and returns the largest count any one of
    /// them caused, per kind of work.
    private func measure(_ name: String, _ model: ChatViewModel, _ host: NSView,
                         _ steps: [() -> Void]) async throws -> [NavigatorWork: Int] {
        let started = ContinuousClock.now
        var worst: [NavigatorWork: Int] = [:]
        for step in steps {
            _ = NavigatorWorkCounters.shared.drain()
            step()
            try await settle(model, host)
            worst.merge(NavigatorWorkCounters.shared.drain(), uniquingKeysWith: max)
        }
        let line = NavigatorWork.allCases.map { "\($0)=\(worst[$0, default: 0])" }.joined(separator: " ")
        print("NAVIGATOR_PERF \(name) steps=\(steps.count) elapsed=\(started.duration(to: .now)) worst_per_step: \(line)")
        return worst
    }

    func testInteractionsOnALargeBoardStayBounded() async throws {
        let model = largeBoard()
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 1400, height: 900),
                              styleMask: [.titled], backing: .buffered, defer: false)
        let host = NSHostingView(rootView: WorkAreaProbe(model: model))
        window.contentView = host
        defer { window.contentView = nil }
        try await settle(model, host)
        model.setWorkViewMode(.navigator)
        try await settle(model, host)
        let mounted = NavigatorWorkCounters.shared.drain()
        XCTAssertGreaterThan(mounted[.rowBody, default: 0], 0, "The fixture must mount real rows")
        XCTAssertGreaterThan(mounted[.cardRefresh, default: 0], 0, "The fixture must mount real cards")

        let ids = Array(model.navigatorVisibleRows.prefix(6).map(\.id))
        let selection = try await measure("select_row", model, host, ids.map { id in
            { model.selectWorkCard(id); model.selectNavigatorRoot(id) }
        })
        assertNothingRescanned(selection, "select_row")
        XCTAssertEqual(selection[.sectionDerivation, default: 0], 0)
        XCTAssertEqual(selection[.taskIndexBuild, default: 0], 0)

        let toggle = try await measure("toggle_section", model, host, (0..<6).map { step in
            { model.setNavigatorSection(.ready, expanded: !step.isMultiple(of: 2)) }
        })
        assertNothingRescanned(toggle, "toggle_section")
        XCTAssertEqual(toggle[.sectionDerivation, default: 0], 0)
        XCTAssertEqual(toggle[.taskIndexBuild, default: 0], 0)

        // A keystroke derives the list and rebuilds the index once. A keystroke
        // that leaves the list as it was compares each row once to keep its
        // revision, on top of SwiftUI's diff of the mounted rows.
        let search = try await measure("search_keystroke", model, host, ["p", "p1", "p1-", "p1-t", "p1-t1"].map { query in
            { model.workSearchText = query }
        })
        assertNothingRescanned(search, "search_keystroke",
                               rowComparisons: Self.projectCount * Self.rootsPerProject + Self.mountedRowComparisons,
                               derivedIndexRebuilds: true)
        XCTAssertLessThanOrEqual(search[.sectionDerivation, default: 0], 1)
        XCTAssertLessThanOrEqual(search[.taskIndexBuild, default: 0], 1)
    }

    func testScrollingOnALargeBoardPublishesOnlyAfterSettling() async throws {
        let model = largeBoard()
        let probe = NavigatorScrollProbe()
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 1400, height: 900),
                              styleMask: [.titled], backing: .buffered, defer: false)
        let host = NSHostingView(rootView: WorkAreaProbe(model: model).environment(\.navigatorScrollProbe, probe))
        window.contentView = host
        defer { window.contentView = nil }
        model.setWorkViewMode(.navigator)
        try await settle(model, host)
        let mounted = NavigatorWorkCounters.shared.drain()
        XCTAssertGreaterThan(mounted[.rowBody, default: 0], 0)
        XCTAssertGreaterThan(mounted[.cardRefresh, default: 0], 0)
        let scope = model.navigatorScopeKey
        let anchor = try XCTUnwrap(probe.anchors[scope])
        let ids = Array(model.navigatorVisibleRows.prefix(12).map(\.id))
        XCTAssertEqual(ids.count, 12)
        let scrolling = try await measure("scroll_anchor", model, host, ids.map { id in
            { anchor.wrappedValue = id }
        })
        for kind: NavigatorWork in [.modelPublish, .presentationFlush, .chromeComparison,
                                    .sectionDerivation, .boardLayoutBuild, .cardRefresh] {
            XCTAssertEqual(scrolling[kind, default: 0], 0, "scroll_anchor: \(kind)")
        }

        try await Task.sleep(for: .milliseconds(450))
        try await settle(model, host)
        let settled = NavigatorWorkCounters.shared.drain()
        XCTAssertEqual(settled[.modelPublish, default: 0], 1)
        XCTAssertEqual(settled[.presentationFlush, default: 0], 1)
        XCTAssertEqual(model.navigator.scrollByScope[scope], ids.last)

        // A scope switch must save even before the debounce fires and must
        // restore that scope's own anchor when it is mounted again.
        anchor.wrappedValue = ids[2]
        model.changeNavigatorScope { model.selectedProjectFilterIDs = ["p0"] }
        try await settle(model, host)
        XCTAssertEqual(model.navigator.scrollByScope[scope], ids[2])
        let projectScope = model.navigatorScopeKey
        let projectAnchor = try XCTUnwrap(probe.anchors[projectScope])
        let projectID = try XCTUnwrap(model.navigatorVisibleRows.first?.id)
        projectAnchor.wrappedValue = projectID
        model.changeNavigatorScope { model.selectedProjectFilterIDs = [] }
        try await settle(model, host)
        XCTAssertEqual(model.navigator.scrollByScope[projectScope], projectID)
        XCTAssertEqual(try XCTUnwrap(probe.anchors[scope]).wrappedValue, ids[2])

        // Switching mode unmounts the navigator and flushes its last anchor.
        try XCTUnwrap(probe.anchors[scope]).wrappedValue = ids[4]
        model.setWorkViewMode(.kanban)
        try await settle(model, host)
        XCTAssertEqual(model.navigator.scrollByScope[scope], ids[4])
        model.setWorkViewMode(.navigator)
        try await settle(model, host)
        XCTAssertEqual(try XCTUnwrap(probe.anchors[scope]).wrappedValue, ids[4])
        try XCTUnwrap(probe.anchors[scope]).wrappedValue = ids[5]
        window.contentView = nil
        try await Task.sleep(for: .milliseconds(450))
        XCTAssertEqual(model.navigator.scrollByScope[scope], ids[5])
    }

    func testSelectedDetailIgnoresUnrelatedPublishesOnEveryTab() async throws {
        let model = largeBoard()
        model.navigationMode = .work
        model.setWorkViewMode(.navigator)
        let id = try XCTUnwrap(model.navigatorVisibleRows.first?.id)
        model.selectNavigatorRoot(id)
        model.navigator.tab = .activity
        model.navigator.tabs = Set(NavigatorDetailSlot.allCases)
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 1400, height: 900),
                              styleMask: [.titled], backing: .buffered, defer: false)
        let host = NSHostingView(rootView: WorkAreaProbe(model: model))
        window.contentView = host
        defer { window.contentView = nil }
        try await settle(model, host)
        let mounted = NavigatorWorkCounters.shared.drain()
        XCTAssertGreaterThan(mounted[.detailBody, default: 0], 0)
        XCTAssertGreaterThan(mounted[.activityBody, default: 0], 0)
        for kind: NavigatorWork in [.agentBody, .attentionBody, .reviewBody, .historyBody] {
            XCTAssertEqual(mounted[kind, default: 0], 0, "Unvisited tabs must not be built")
        }
        for tab in NavigatorDetailSlot.allCases {
            model.navigator.tab = tab
            try await settle(model, host)
            let unrelated = try await measure("detail_unrelated_\(tab)", model, host, (0..<5).map { step in
                {
                    model.workErrorMessage = "Unrelated notice \(step)"
                    model.executionsByTaskID["unrelated"] = []
                    model.liveWorkerStates.update(states: [WorkerLiveState(
                        slotId: 1, runId: "unrelated", model: "fixture", shellPid: 0, lastEventAt: nil,
                        currentTool: nil, lastToolEndedAt: nil, activity: .working, liveStatus: "tick \(step)",
                        liveStatusAt: nil, recoveryStatus: nil, tmuxHosted: true
                    )])
                    model.openingReviewTerminalIDs.insert("unrelated-\(step)")
                    var other = model.task(withID: "p39-t71")!
                    other.name = "Unrelated task \(step)"
                    model.applyIncrementalTaskUpdate(other, isChore: false)
                }
            })
            for kind: NavigatorWork in [.detailBody, .activityBody, .agentBody, .attentionBody, .reviewBody, .historyBody, .detailComponentBody] {
                XCTAssertEqual(unrelated[kind, default: 0], 0, "\(tab): \(kind)")
            }
        }
        var selected = try XCTUnwrap(model.task(withID: id))
        selected.name = "Updated selected detail"
        let relevant = try await measure("detail_selected_update", model, host, [{
            model.applyIncrementalTaskUpdate(selected, isChore: false)
        }])
        XCTAssertGreaterThan(relevant[.detailBody, default: 0], 0)
        XCTAssertGreaterThan(relevant[.historyBody, default: 0], 0)
        XCTAssertEqual(relevant[.activityBody, default: 0], 0, "Hidden Activity waits until activation")
        model.navigator.tab = .activity
        try await settle(model, host)
        XCTAssertGreaterThan(NavigatorWorkCounters.shared.drain()[.activityBody, default: 0], 0)
        XCTAssertEqual(relevant[.agentBody, default: 0], 0, "Hidden Agent waits until activation")
        model.navigator.tab = .agent
        try await settle(model, host)
        XCTAssertGreaterThan(NavigatorWorkCounters.shared.drain()[.agentBody, default: 0], 0)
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

    /// Allows SwiftUI to diff the rows it has mounted, far below one pass over
    /// the 2,880 on the board.
    private nonisolated static let mountedRowComparisons = 200

    /// Bounds shared by every navigator interaction. Row comparisons are the
    /// deep `WorkTask` compares.
    private func assertNothingRescanned(_ work: [NavigatorWork: Int], _ name: String,
                                        rowComparisons: Int = mountedRowComparisons,
                                        derivedIndexRebuilds: Bool = false,
                                        file: StaticString = #filePath, line: UInt = #line) {
        XCTAssertLessThanOrEqual(work[.rowComparison, default: 0], rowComparisons, name, file: file, line: line)
        XCTAssertLessThanOrEqual(work[.chromeComparison, default: 0], 100, name, file: file, line: line)
        XCTAssertLessThanOrEqual(work[.navigatorBody, default: 0], 2, name, file: file, line: line)
        // The deferred-scope index derives from the task index, so a step that
        // may rebuild the task index (see `derivedIndexRebuilds`) rebuilds it too.
        var rescans: [NavigatorWork] = [.projectScanStep, .revisionScanStep, .boardLayoutBuild, .cardRefresh]
        if derivedIndexRebuilds {
            XCTAssertLessThanOrEqual(work[.deferredIndexBuild, default: 0], 1, name, file: file, line: line)
        } else {
            rescans.append(.deferredIndexBuild)
        }
        for kind in rescans {
            XCTAssertEqual(work[kind, default: 0], 0, "\(name): \(kind)", file: file, line: line)
        }
    }

    func testLargeBoardWithRedStateRowsStaysBounded() async throws {
        let model = largeBoardWithRedStateRows()
        let probe = NavigatorScrollProbe()
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 1400, height: 900),
                              styleMask: [.titled], backing: .buffered, defer: false)
        let host = NSHostingView(rootView: WorkAreaProbe(model: model).environment(\.navigatorScrollProbe, probe))
        window.contentView = host
        defer { window.contentView = nil }
        try await settle(model, host)
        model.setWorkViewMode(.navigator)
        // Expand Needs attention and collapse Ready/Working so red-state rows are mounted in viewport.
        model.setNavigatorSection(.ready, expanded: false)
        model.setNavigatorSection(.working, expanded: false)
        model.setNavigatorSection(.needsAttention, expanded: true)
        try await settle(model, host)
        let mounted = NavigatorWorkCounters.shared.drain()
        XCTAssertGreaterThan(mounted[.rowBody, default: 0], 0, "Red-state rows must be mounted")

        let redRows = model.navigatorSections.first(where: { $0.section == .needsAttention })?.rows ?? []
        XCTAssertFalse(redRows.isEmpty)
        let sampleRed = try XCTUnwrap(redRows.first)
        XCTAssertFalse(
            model.workCardStatuses(for: sampleRed.task).filter(\.needsHumanAttention).isEmpty,
            "Fixture needs_attention rows must carry red attention statuses"
        )

        let ids = Array(redRows.prefix(6).map(\.id))
        let selection = try await measure("red_rows_select", model, host, ids.map { id in
            { model.selectWorkCard(id); model.selectNavigatorRoot(id) }
        })
        assertNothingRescanned(selection, "red_rows_select")
        XCTAssertEqual(selection[.sectionDerivation, default: 0], 0)
        XCTAssertEqual(selection[.taskIndexBuild, default: 0], 0)

        let scope = model.navigatorScopeKey
        let anchor = try XCTUnwrap(probe.anchors[scope])
        let scrollIDs = Array(redRows.prefix(12).map(\.id))
        let scrolling = try await measure("red_rows_scroll", model, host, scrollIDs.map { id in
            { anchor.wrappedValue = id }
        })
        for kind: NavigatorWork in [.modelPublish, .presentationFlush, .chromeComparison,
                                    .sectionDerivation, .boardLayoutBuild, .cardRefresh] {
            XCTAssertEqual(scrolling[kind, default: 0], 0, "red_rows_scroll: \(kind)")
        }

        // Unrelated worker live ticks must not re-render mounted red-state rows or detail header.
        let ticks = try await measure("red_rows_unrelated_ticks", model, host, (0..<5).map { step in
            {
                model.liveWorkerStates.update(states: (0..<10).map { idx in
                    WorkerLiveState(
                        slotId: idx + 1, runId: "unrelated-\(idx)", model: "fixture", shellPid: 0,
                        lastEventAt: nil, currentTool: nil, lastToolEndedAt: nil, activity: .working,
                        liveStatus: "tick \(step)", liveStatusAt: nil, recoveryStatus: nil, tmuxHosted: true
                    )
                })
            }
        })
        for kind: NavigatorWork in [.rowBody, .detailBody, .navigatorBody] {
            XCTAssertEqual(ticks[kind, default: 0], 0, "red_rows_unrelated_ticks: \(kind)")
        }

        // The first tick can legitimately publish chrome (a worker appears), so the
        // detail-value rebuild bound is asserted in steady state, with the Review
        // tab selected: later ticks must not rebuild the detail value at all.
        _ = try await measure("red_rows_warmup", model, host, [{ model.liveWorkerStates.update(states: []) }])
        let selected = try XCTUnwrap(redRows.first)
        model.selectWorkCard(selected.id)
        model.selectNavigatorRoot(selected.id)
        model.navigator.tab = .review
        try await settle(model, host)
        let reviewTicks = try await measure("red_rows_unrelated_ticks_review", model, host, (0..<5).map { step in
            {
                model.liveWorkerStates.update(states: [WorkerLiveState(
                    slotId: 1, runId: "unrelated-review", model: "fixture", shellPid: 0,
                    lastEventAt: nil, currentTool: nil, lastToolEndedAt: nil, activity: .working,
                    liveStatus: "tick \(step)", liveStatusAt: nil, recoveryStatus: nil, tmuxHosted: true
                )])
            }
        })
        XCTAssertEqual(reviewTicks[.detailValueBuild, default: 0], 0, "review tab ticks rebuilt the detail value")
    }

    private func largeBoardWithRedStateRows() -> ChatViewModel {
        let model = largeBoard()
        for (projectID, var tasks) in model.tasksByProjectID {
            for index in tasks.indices where tasks[index].navigator?.root?.knownSection == .needsAttention {
                // Match the engine projection for unanswered owner questions.
                tasks[index].status = "blocked"
                tasks[index].blockedReason = "awaiting_operator_answer"
                tasks[index].reviewSection = .needsAttention
                tasks[index].operatorQuestion = OperatorQuestion(
                    id: "question_\(tasks[index].id)", text: "Proceed with this change?",
                    answerType: .yesNo, explanation: "Review the proposed change.",
                    askedAt: "1791158400", executionID: "exec_\(tasks[index].id)"
                )
                tasks[index].shortID = 1000 + index
                switch index % 3 {
                case 0:
                    tasks[index].ciRequiredState = "fail"
                case 1:
                    tasks[index].prMergeableState = "conflicting"
                default:
                    tasks[index].aiReviewState = "not_reviewed"
                    tasks[index].reviewBlockedCategory = "review_gave_up"
                }
            }
            model.tasksByProjectID[projectID] = tasks
        }
        model.invalidateWorkCache()
        model.presentationUpdates.flush()
        return model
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
