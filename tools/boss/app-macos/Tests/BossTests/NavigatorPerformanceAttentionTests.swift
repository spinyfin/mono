import AppKit
import SwiftUI
import XCTest
@testable import Boss

@MainActor
final class NavigatorPerformanceAttentionTests: NavigatorPerformanceFixture {
    func testLargeBoardWithRedStateRowsStaysBounded() async throws {
        let model = largeBoardWithRedStateRows()
        let probe = NavigatorScrollProbe()
        let settler = ManualNavigatorScrollSettler()
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 1400, height: 900),
                              styleMask: [.titled], backing: .buffered, defer: false)
        let host = NSHostingView(rootView: WorkAreaProbe(model: model)
            .environment(\.navigatorScrollProbe, probe)
            .environment(\.navigatorScrollSettler, settler.settler))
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
}
