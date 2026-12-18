import AppKit
import SwiftUI
import XCTest
@testable import Boss

@MainActor
final class NavigatorPerformanceDetailTests: NavigatorPerformanceFixture {
    func testSelectedDetailIgnoresUnrelatedPublishesOnEveryTab() async throws {
        let environment = ProcessInfo.processInfo.environment
        let partitionCount = try XCTUnwrap(Int(environment["NAVIGATOR_PERFORMANCE_PARTITION_COUNT"] ?? "")
            .flatMap { $0 > 0 ? $0 : nil })
        let partitionIndex = try XCTUnwrap(Int(environment["NAVIGATOR_PERFORMANCE_PARTITION_INDEX"] ?? "")
            .flatMap { (0..<partitionCount).contains($0) ? $0 : nil })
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
        for (index, tab) in NavigatorDetailSlot.allCases.enumerated() {
            model.navigator.tab = tab
            try await settle(model, host)
            // Every partition visits every tab, preserving the retained hidden
            // tab state before the selected update below. Only the unrelated
            // publish probes are divided across independent timeout budgets.
            guard index % partitionCount == partitionIndex else { continue }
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
}
