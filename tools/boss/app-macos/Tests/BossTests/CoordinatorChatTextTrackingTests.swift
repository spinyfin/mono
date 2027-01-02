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
        // The tail keeps the last `mountedRunLimit` (16) rows built. Row 26 is
        // still in that suffix, so this checks tracking rather than lazy
        // unmount, and it sits far enough above a 640pt viewport that a few
        // shorter font metrics cannot bring it on screen. Row 35 is only four
        // rows above the tail and can peek into view.
        XCTAssertFalse(atTail.contains { $0.contains("Row 26 section 1") }, "Row 26 is off screen")

        try chat.scroll(until: "Row 26 section 1")

        XCTAssertTrue(chat.selectableText().contains { $0.contains("Row 26 section 1") })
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

    init(historyItems: Int) throws {
        model = CoordinatorChatGrowingRowsFixture.model(historyItems: historyItems)
        let host = NSHostingView(rootView: CoordinatorChatPanel(model: model))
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
