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
        var worst: [NavigatorWork: Int] = [:]
        for step in steps {
            _ = NavigatorWorkCounters.shared.drain()
            step()
            try await settle(model, host)
            worst.merge(NavigatorWorkCounters.shared.drain(), uniquingKeysWith: max)
        }
        let line = NavigatorWork.allCases.map { "\($0)=\(worst[$0, default: 0])" }.joined(separator: " ")
        print("NAVIGATOR_PERF \(name) steps=\(steps.count) worst_per_step: \(line)")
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
                               rowComparisons: Self.projectCount * Self.rootsPerProject + Self.mountedRowComparisons)
        XCTAssertLessThanOrEqual(search[.sectionDerivation, default: 0], 1)
        XCTAssertLessThanOrEqual(search[.taskIndexBuild, default: 0], 1)
    }

    /// Allows SwiftUI to diff the rows it has mounted, far below one pass over
    /// the 2,880 on the board.
    private nonisolated static let mountedRowComparisons = 200

    /// Bounds shared by every navigator interaction. Row comparisons are the
    /// deep `WorkTask` compares.
    private func assertNothingRescanned(_ work: [NavigatorWork: Int], _ name: String,
                                        rowComparisons: Int = mountedRowComparisons,
                                        file: StaticString = #filePath, line: UInt = #line) {
        XCTAssertLessThanOrEqual(work[.rowComparison, default: 0], rowComparisons, name, file: file, line: line)
        XCTAssertLessThanOrEqual(work[.chromeComparison, default: 0], 100, name, file: file, line: line)
        XCTAssertLessThanOrEqual(work[.navigatorBody, default: 0], 2, name, file: file, line: line)
        for kind: NavigatorWork in [.deferredIndexBuild, .projectScanStep, .revisionScanStep,
                                    .boardLayoutBuild, .cardRefresh] {
            XCTAssertEqual(work[kind, default: 0], 0, "\(name): \(kind)", file: file, line: line)
        }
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
