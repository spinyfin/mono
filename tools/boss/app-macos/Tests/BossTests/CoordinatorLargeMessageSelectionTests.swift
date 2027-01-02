import AppKit
import SwiftUI
import Textual
import XCTest
@testable import Boss
@testable import BossTestsLargeMessageRenderSupport

@MainActor
final class CoordinatorLargeMessageSelectionTests: XCTestCase {
    private typealias Support = CoordinatorLargeMessageRenderTestSupport
    private var settleDiagnostics: [String] = []

    // Ink alone does not prove that lazy markdown was fully realized. This
    // fails without either the real message target or the measured anchors.
    func testRealizedReplyRemainsSelectableWhenScrollingBackWithoutResize() throws {
        try checkRealizedReply(delayedGrowth: false)
    }

    func testRealizedReplyRemainsSelectableAfterGrowthFollowingTailScroll() throws {
        try checkRealizedReply(delayedGrowth: true)
    }

    private func checkRealizedReply(delayedGrowth: Bool) throws {
        defer {
            if (testRun?.failureCount ?? 0) > 0 {
                for diagnostic in settleDiagnostics { fputs(diagnostic + "\n", stderr) }
            }
        }
        var timing = LargeMessageRenderPhaseTimer(self)
        let model = CoordinatorChatGrowingRowsFixture.model(historyItems: 40)
        let host = NSHostingView(rootView: CoordinatorChatPanel(model: model).preferredColorScheme(.light))
        host.sizingOptions = []
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 460, height: 640),
                              styleMask: [.titled, .resizable], backing: .buffered, defer: false)
        window.contentView = host
        defer { window.contentView = nil }
        let originalFrame = window.frame
        if delayedGrowth {
            // Deliver taller content only after the first tail placement. This
            // orders measurement after scrolling without depending on CPU load.
            let initial = try Support.waitForTranscript(
                in: host, model: model, changedFrom: 0, timeout: 10,
                timing: timing, settleDiagnostics: &settleDiagnostics)
            let before = initial.documentView?.frame.height ?? 0
            CoordinatorChatGrowingRowsFixture.growTail(model)
            _ = try Support.waitForTranscript(
                in: host, model: model, changedFrom: before,
                timing: timing, settleDiagnostics: &settleDiagnostics)
        }
        let scroll = try Support.waitForTranscript(
            in: host, model: model, changedFrom: 0, timeout: 10,
            timing: timing, settleDiagnostics: &settleDiagnostics)
        timing.end("mount")
        func selectableText() -> [String] {
            CoordinatorChatSelectionQuoteView.descendants(of: host, as: (any TextualSelectionHost).self)
                .compactMap { textHost in
                    textHost.selectAll(nil)
                    defer { textHost.clearSelection() }
                    return textHost.selectedPlainText
                }
        }
        XCTAssertTrue(selectableText().contains { $0.contains("Row 39 section 3") })
        for step in 0..<30 {
            // The growth case must exercise scrollback even when the closed
            // run already keeps the target row measured and selectable.
            if (step > 0 || !delayedGrowth),
               selectableText().contains(where: { $0.contains("Row 35 section 1") }) { break }
            try CoordinatorChatPerformanceFixture.scroll(scroll, delta: 200)
            _ = try Support.waitForTranscript(
                in: host, model: model, changedFrom: 0, atTail: false,
                timing: timing, settleDiagnostics: &settleDiagnostics)
        }
        XCTAssertEqual(window.frame, originalFrame)
        XCTAssertGreaterThan(try Support.visibleInk(in: host, scroll: scroll), 100)
        let selected = selectableText()
        if !selected.contains(where: { $0.contains("Row 35 section 1") }) {
            let frames = model.followState.rowFrames.filter {
                $0.key.contains("row-35") || $0.key.contains("row-39")
            }
            fputs("LARGE_MESSAGE_SETTLE_DIAG wait=scrollback-selection reason=target-not-selectable "
                + "visible=\(scroll.documentVisibleRect) frames=\(frames) "
                + "selected=\(selected.map { String($0.prefix(80)) })\n", stderr)
        }
        XCTAssertTrue(selected.contains { $0.contains("Row 35 section 1") },
                      "Scrolling back must realize selectable markdown rows")
        timing.end("scrollback")
    }
}
