import AppKit
import SwiftUI
import XCTest
@testable import Boss

@MainActor
final class NavigatorPerformanceInteractionsTests: NavigatorPerformanceFixture {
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
}
