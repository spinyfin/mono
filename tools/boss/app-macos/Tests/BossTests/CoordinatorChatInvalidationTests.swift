import AppKit
import SwiftUI
import XCTest
@testable import Boss

@MainActor
final class CoordinatorChatInvalidationTests: XCTestCase {
    func testTypingAfterVisitingHandoffDoesNotEvaluateTranscript() throws {
        let model = CoordinatorChatPerformanceFixture.model()
        XCTAssertGreaterThan(CoordinatorChatPerformanceFixture.brief.utf8.count, 25_000)
        XCTAssertLessThan(CoordinatorChatPerformanceFixture.brief.utf8.count, 30_000)
        let probe = CoordinatorChatRenderProbe()
        let host = NSHostingView(rootView: CoordinatorChatPanel(model: model)
            .environment(\.coordinatorChatRenderProbe, probe).frame(width: 480, height: 720))
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 480, height: 720),
                              styleMask: [.titled], backing: .buffered, defer: false)
        window.contentView = host
        defer { window.contentView = nil }
        settle(host)
        let scroll = try XCTUnwrap(CoordinatorChatFollowFixture.findScroll(in: host))
        try CoordinatorChatPerformanceFixture.scroll(scroll, delta: 100_000)
        settleScroll(host, probe: probe)
        XCTAssertLessThan(scroll.documentVisibleRect.minY, 20)
        XCTAssertGreaterThan(probe.messageEvaluations, 0)
        let editor = try XCTUnwrap(CoordinatorChatPerformanceFixture.textView(in: host))
        // Check at the expensive first card as well as after returning to the tail.
        for position in ["handoff", "tail"] {
            if position == "tail" {
                try CoordinatorChatPerformanceFixture.scroll(scroll, delta: -100_000)
                settleScroll(host, probe: probe)
                XCTAssertGreaterThanOrEqual(scroll.documentVisibleRect.maxY,
                    (scroll.documentView?.frame.height ?? 0) - 20)
            }
            let messages = probe.messageEvaluations
            let panels = probe.panelEvaluations
            for _ in 0..<50 {
                editor.insertText("x", replacementRange: NSRange(location: NSNotFound, length: 0))
                settle(host, delay: 0.01)
            }
            XCTAssertEqual(probe.messageEvaluations, messages, "Typing at \(position) re-evaluated message views")
            XCTAssertEqual(probe.panelEvaluations, panels, "Typing at \(position) dirtied the transcript owner")
        }
        XCTAssertEqual(model.draft, String(repeating: "x", count: 100))
        // A real transcript update must still be delivered through the boundary.
        let messages = probe.messageEvaluations
        model.loadFixture(items: [CoordinatorChatItem(id: "new", seq: 1, updatedSeq: 1, tsMs: 0,
            kind: .message(CoordinatorChatMessageItem(role: .engine, text: "Updated handoff",
                clientMessageId: nil, messageId: nil, sender: nil)))])
        settle(host)
        XCTAssertGreaterThan(probe.messageEvaluations, messages)
    }

    private func settleScroll(_ host: NSView, probe: CoordinatorChatRenderProbe) {
        // Native wheel gestures finish asynchronously. Their final idle phase
        // legitimately changes follow intent; finish it before measuring edits.
        settle(host)
        let deadline = Date().addingTimeInterval(2)
        while probe.scrollPhase != .idle, Date() < deadline {
            settle(host, delay: 0.01)
        }
        XCTAssertEqual(probe.scrollPhase, .idle)
        host.layoutSubtreeIfNeeded()
    }

    private func settle(_ host: NSView, delay: TimeInterval = 0.2) {
        host.layoutSubtreeIfNeeded()
        RunLoop.current.run(until: Date().addingTimeInterval(delay))
        host.layoutSubtreeIfNeeded()
    }
}
