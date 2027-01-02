import AppKit
import SwiftUI
import Textual
import XCTest
@testable import Boss

/// Following the tail moves every mounted row. Text that is off screen must not
/// be laid out again for it, and must still be selectable once it is on screen.
@MainActor
final class CoordinatorChatTextTrackingTests: XCTestCase {
    private typealias Fixture = CoordinatorChatGrowingRowsFixture

    /// Counts text layouts read instead of timing them, so the result does not
    /// depend on how busy the machine is.
    func testStreamedReplyCostDoesNotGrowWithTranscript() throws {
        let short = try layoutsReadWhileStreaming(historyItems: 12)
        let long = try layoutsReadWhileStreaming(historyItems: 72)
        print("Text layouts read while streaming: \(short) after 12 rows, \(long) after 72 rows")
        XCTAssertGreaterThan(short, 0, "The streamed reply on screen must be read")
        XCTAssertLessThan(Double(long), Double(short) * 1.5)
    }

    func testRowsBecomeSelectableWhenScrolledIntoView() throws {
        let chat = try HostedTranscript(historyItems: 40)
        defer { chat.close() }
        let atTail = chat.selectableText()
        XCTAssertTrue(atTail.contains { $0.contains("Row 39 section 3") }, "\(atTail)")
        if atTail.contains(where: { $0.contains("Row 35 section 1") }) {
            print(chat.staleTrackingDiagnostic(row: 35))
        }
        XCTAssertFalse(atTail.contains { $0.contains("Row 35 section 1") }, "Row 35 is off screen")

        try chat.scroll(until: "Row 35 section 1")

        XCTAssertTrue(chat.selectableText().contains { $0.contains("Row 35 section 1") })
    }

    /// The first layout can show a row and then move it off screen. This drives
    /// that order by scrolling, so it does not depend on how the first layout went.
    func testRowStopsBeingSelectableWhenScrolledOutOfView() throws {
        let chat = try HostedTranscript(historyItems: 40)
        defer { chat.close() }
        for _ in 0..<10 where !chat.isOnScreen(row: 35) { try chat.scroll(by: 400) }
        XCTAssertTrue(chat.selectableText().contains { $0.contains("Row 35 section 1") })

        for _ in 0..<10 where chat.isOnScreen(row: 35) { try chat.scroll(by: -400) }
        XCTAssertFalse(chat.isOnScreen(row: 35))

        let stale = chat.selectableText().contains { $0.contains("Row 35 section 1") }
        if stale { print(chat.staleTrackingDiagnostic(row: 35)) }
        XCTAssertFalse(stale, "Row 35 is off screen")
    }

    func testSelectionSurvivesScrollingOffScreenAndBack() throws {
        let chat = try HostedTranscript(historyItems: 40)
        defer { chat.close() }
        let selected = try XCTUnwrap(chat.hosts.first { host in
            host.selectAll(nil)
            defer { host.clearSelection() }
            return host.selectedPlainText?.contains("Row 39 section 3") == true
        })
        chat.window.makeFirstResponder(selected)
        selected.selectAll(nil)
        let text = try XCTUnwrap(selected.selectedPlainText)
        chat.settle()

        for _ in 0..<6 { try chat.scroll(by: 400) }
        XCTAssertEqual(chat.hosts.compactMap(\.selectedPlainText), [text], "Off screen")

        for _ in 0..<8 { try chat.scroll(by: -400) }
        XCTAssertEqual(chat.hosts.compactMap(\.selectedPlainText), [text], "Back on screen")
    }

    private func layoutsReadWhileStreaming(historyItems: Int) throws -> Int {
        let chat = try HostedTranscript(historyItems: historyItems)
        defer { chat.close() }
        var reads = 0
        TextLayoutReads.onRead = { reads += 1 }
        defer { TextLayoutReads.onRead = nil }
        for step in Fixture.liveSteps(turns: 1) where step.isDelta {
            step.apply(chat.model)
            chat.settle()
        }
        return reads
    }
}

@MainActor
private struct HostedTranscript {
    let model: CoordinatorChatModel
    let host: NSView
    let window: NSWindow
    let scrollView: NSScrollView
    let probe = CoordinatorChatRenderProbe()

    init(historyItems: Int) throws {
        model = CoordinatorChatGrowingRowsFixture.model(historyItems: historyItems)
        let host = NSHostingView(
            rootView: CoordinatorChatPanel(model: model).environment(\.coordinatorChatRenderProbe, probe))
        host.sizingOptions = []
        window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 460, height: 640),
                          styleMask: [.titled, .resizable], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.contentView = host
        self.host = host
        for _ in 0..<5 { Self.settle(host) }
        scrollView = try XCTUnwrap(CoordinatorChatFollowFixture.findScroll(in: host))
    }

    var hosts: [any TextualSelectionHost] {
        CoordinatorChatSelectionQuoteView.descendants(of: host, as: (any TextualSelectionHost).self)
    }

    /// What the user could select in each block that is ready for selection.
    func selectableText() -> [String] {
        hosts.compactMap { host in
            host.selectAll(nil)
            defer { host.clearSelection() }
            return host.selectedPlainText
        }
    }

    func scroll(by delta: Int32) throws {
        try CoordinatorChatPerformanceFixture.scroll(scrollView, delta: delta)
        settle()
    }

    func scroll(until text: String) throws {
        for _ in 0..<30 where !selectableText().contains(where: { $0.contains(text) }) {
            try scroll(by: 200)
        }
    }

    func settle() { Self.settle(host) }

    private static func entryID(row: Int) -> String {
        "gen:\(CoordinatorChatGrowingRowsFixture.generation):row-\(row)"
    }

    private func frame(row: Int) -> CGRect? {
        scrollView.documentView.flatMap { probe.nativeRowFrame(Self.entryID(row: row), in: $0) }
    }

    func isOnScreen(row: Int) -> Bool {
        frame(row: row)?.intersects(scrollView.contentView.bounds) ?? false
    }

    /// One line describing why a row that should be off screen may still be selectable.
    func staleTrackingDiagnostic(row: Int) -> String {
        let id = Self.entryID(row: row)
        let document = scrollView.documentView
        let viewport = scrollView.contentView.bounds
        let frame = frame(row: row)
        let atTail = viewport.maxY >= (document?.bounds.height ?? .infinity) - 1
        let describe = { (rect: CGRect) in "y \(Int(rect.minY))-\(Int(rect.maxY))" }
        return "CHAT_TEXT_TRACKING_STALE row=\(row) frame=\(frame.map(describe) ?? "none") "
            + "viewport=\(describe(viewport)) atTail=\(atTail) following=\(probe.isFollowing?() ?? false) "
            + "reports=[\(probe.rowTextVisibility[id, default: []].joined(separator: ", "))] "
            + "mounted=\(probe.nativeRows.view(id)?.window != nil)"
    }

    private static func settle(_ host: NSView) {
        for _ in 0..<10 {
            RunLoop.current.run(until: Date().addingTimeInterval(0.02))
            host.layoutSubtreeIfNeeded()
        }
    }

    func close() {
        window.contentView = nil
        window.close()
    }
}
