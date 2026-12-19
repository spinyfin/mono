import AppKit
import SwiftUI
import XCTest
@testable import Boss

@MainActor
final class NavigatorPerformanceScrollTests: NavigatorPerformanceFixture {
    func testScrollingOnALargeBoardPublishesOnlyAfterSettling() async throws {
        let model = largeBoard()
        let probe = NavigatorScrollProbe()
        let settler = ManualNavigatorScrollSettler()
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 1400, height: 900),
                              styleMask: [.titled], backing: .buffered, defer: false)
        let host = NSHostingView(rootView: WorkAreaProbe(model: model)
            .environment(\.navigatorScrollProbe, probe)
            .environment(\.navigatorScrollSettler, settler.settler))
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
        // Persist is held until `settler.fire()` so a slow layout of one step
        // cannot look like a mid-scroll model publish.
        let scrolling = try await measure("scroll_anchor", model, host, ids.map { id in
            { anchor.wrappedValue = id }
        })
        for kind: NavigatorWork in [.modelPublish, .presentationFlush, .chromeComparison,
                                    .sectionDerivation, .boardLayoutBuild, .cardRefresh] {
            XCTAssertEqual(scrolling[kind, default: 0], 0, "scroll_anchor: \(kind)")
        }

        await settler.fire()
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
        XCTAssertEqual(model.navigator.scrollByScope[scope], ids[5])
    }

    func testImmediateScrollPersistStillFailsTheDuringScrollBudget() async throws {
        let model = largeBoard()
        let probe = NavigatorScrollProbe()
        let immediate = NavigatorScrollSettler(delay: .zero, sleep: { try await Task.sleep(for: $0) })
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 1400, height: 900),
                              styleMask: [.titled], backing: .buffered, defer: false)
        let host = NSHostingView(rootView: WorkAreaProbe(model: model)
            .environment(\.navigatorScrollProbe, probe)
            .environment(\.navigatorScrollSettler, immediate))
        window.contentView = host
        defer { window.contentView = nil }
        model.setWorkViewMode(.navigator)
        try await settle(model, host)
        let scope = model.navigatorScopeKey
        let anchor = try XCTUnwrap(probe.anchors[scope])
        let ids = Array(model.navigatorVisibleRows.prefix(12).map(\.id))
        XCTAssertEqual(ids.count, 12)
        let scrolling = try await measure("scroll_anchor_immediate", model, host, ids.map { id in
            { anchor.wrappedValue = id }
        })
        XCTAssertGreaterThan(scrolling[.modelPublish, default: 0], 0, "scroll_anchor_immediate: modelPublish")
        XCTAssertGreaterThan(scrolling[.presentationFlush, default: 0], 0, "scroll_anchor_immediate: presentationFlush")
        XCTAssertGreaterThan(scrolling[.chromeComparison, default: 0], 0, "scroll_anchor_immediate: chromeComparison")
    }
}
