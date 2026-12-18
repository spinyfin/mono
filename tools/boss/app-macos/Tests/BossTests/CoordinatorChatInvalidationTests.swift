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
        try scrollToEdge(scroll, in: host, probe: probe, top: true)
        XCTAssertLessThan(scroll.documentVisibleRect.minY, 20)
        XCTAssertGreaterThan(probe.messageEvaluations, 0)
        let editor = try XCTUnwrap(CoordinatorChatPerformanceFixture.textView(in: host))
        // Check at the expensive first card as well as after returning to the tail.
        for position in ["handoff", "tail"] {
            if position == "tail" {
                try scrollToEdge(scroll, in: host, probe: probe, top: false)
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

    private func scrollToEdge(_ scroll: NSScrollView, in host: NSView,
                              probe: CoordinatorChatRenderProbe, top: Bool) throws {
        let isFollowing = try XCTUnwrap(probe.isFollowing)
        let phasesBefore = probe.nonIdleScrollPhases
        // Large gestures can change lazy content size on every callback,
        // which correctly does not count as a change of follow intent.
        // Establish an actual unpin with modest, separately settled gestures.
        for _ in 0..<20 {
            let phases = probe.nonIdleScrollPhases
            try CoordinatorChatPerformanceFixture.scroll(scroll, delta: top ? 100 : -100)
            settleScroll(host, probe: probe, previousPhases: phases)
            if !top || !isFollowing() { break }
        }
        XCTAssertGreaterThan(probe.nonIdleScrollPhases, phasesBefore, "wheel gesture never left idle")
        if top { XCTAssertFalse(isFollowing(), "scroll setup must release follow latest") }
        let traversePhases = probe.nonIdleScrollPhases
        try traverse(scroll, in: host, delta: top ? 600 : -600)
        settleScroll(host, probe: probe, previousPhases: traversePhases)
        let deadline = Date().addingTimeInterval(15)
        repeat {
            // Keep using real gestures while lazy rows are measured. Repeating
            // the same programmatic SwiftUI edge request can be a no-op after
            // the content height changes, leaving the handoff offscreen.
            let phases = probe.nonIdleScrollPhases
            let distance = max(Int32(ceil(scroll.documentView?.frame.height ?? 0)), 10_000)
            try CoordinatorChatPerformanceFixture.scroll(scroll, delta: top ? distance : -distance)
            settleScroll(host, probe: probe, previousPhases: phases)
            // Revealing rows can change lazy layout, so remeasure after idle.
            let atEdge = top ? scroll.documentVisibleRect.minY < 20
                : scroll.documentVisibleRect.maxY >= (scroll.documentView?.frame.height ?? 0) - 20
            if atEdge { return }
        } while Date() < deadline
        XCTFail("Wheel gestures did not reach the transcript edge")
    }

    private func traverse(_ scroll: NSScrollView, in host: NSView, delta: Int32) throws {
        // Lazy rows change the document height as they are measured. Traverse
        // them with native wheel steps, as the performance capture does, so
        // one oversized event cannot stop at an obsolete estimated edge.
        for _ in 0..<100 {
            try CoordinatorChatPerformanceFixture.scroll(scroll, delta: delta)
            settle(host, delay: 0.01)
            // Stop traversing once the currently measured edge is visible.
            // The caller still waits for idle and stable lazy-row geometry,
            // then checks the edge again after any deferred measurements.
            let atEdge = delta > 0 ? scroll.documentVisibleRect.minY < 20
                : scroll.documentVisibleRect.maxY >= (scroll.documentView?.frame.height ?? 0) - 20
            if atEdge { return }
        }
    }

    private func settleScroll(_ host: NSView, probe: CoordinatorChatRenderProbe, previousPhases: Int) {
        // Native wheel gestures finish asynchronously. Their final idle phase
        // legitimately changes follow intent; finish it before measuring edits.
        // The probe starts at `.idle`, so wait for a non-idle callback first
        // or a vacuous pass would treat "never started" as "already settled".
        settle(host)
        let deadline = Date().addingTimeInterval(2)
        while probe.nonIdleScrollPhases == previousPhases, Date() < deadline {
            settle(host, delay: 0.01)
        }
        XCTAssertGreaterThan(probe.nonIdleScrollPhases, previousPhases, "wheel gesture never left idle")
        while probe.scrollPhase != .idle, Date() < deadline {
            settle(host, delay: 0.01)
        }
        XCTAssertEqual(probe.scrollPhase, .idle)
        let layoutDeadline = Date().addingTimeInterval(2)
        var previousEvaluations: Int?
        var previousOffset: CGFloat?
        var previousHeight: CGFloat?
        var stableTurns = 0
        let scroll = CoordinatorChatFollowFixture.findScroll(in: host)
        // Require quiet rendering as well as stable lazy-row geometry.
        while stableTurns < 10, Date() < layoutDeadline {
            settle(host, delay: 0.02)
            let offset = scroll?.documentVisibleRect.minY ?? 0
            let height = scroll?.documentView?.frame.height ?? 0
            let evaluations = probe.messageEvaluations
            if let previousOffset, let previousHeight,
               abs(previousOffset - offset) < 0.5, abs(previousHeight - height) < 0.5,
               previousEvaluations == evaluations {
                stableTurns += 1
            } else {
                stableTurns = 0
                previousOffset = offset
                previousHeight = height
                previousEvaluations = evaluations
            }
        }
        host.layoutSubtreeIfNeeded()
        XCTAssertEqual(stableTurns, 10, "transcript layout and rendering never settled")
    }

    func testMainThreadSampleCountsTreatRunLoopWaitAsIdle() throws {
        let dump = """
        Call graph:
            100 Thread_1   DispatchQueue_1: com.apple.main-thread  (serial)
              90 start
                90 __CFRunLoopRun
                  85 __CFRunLoopServiceMachPort
                  5  someBusyFrame
            12 Thread_2
              12 worker
                12 __CFRunLoopServiceMachPort
        """
        let counts = try XCTUnwrap(BossCoordinatorChatPerformanceCapture.mainThreadSample(from: dump))
        XCTAssertEqual(counts.total, 100)
        XCTAssertEqual(counts.idle, 85)
        XCTAssertEqual(counts.busyPercent, 15.0)
        XCTAssertNil(BossCoordinatorChatPerformanceCapture.mainThreadSample(from: "no graph"))
    }

    func testMainThreadSampleCountsReadSampleTreeAndMainThreadLabel() throws {
        let dump = """
        Call graph:
            6466 Thread_1: Main Thread   DispatchQueue_<multiple>
            + 6309 start
            + ! 6300 _CFRunLoopRunSpecificWithOptions
            + !                             : | 6074 __CFRunLoopServiceMachPort
            + !                             : 200 __CFRunLoopRun
            6466 Thread_2: com.apple.NSEventThread
            + 6466 __CFRunLoopServiceMachPort
        """
        let counts = try XCTUnwrap(BossCoordinatorChatPerformanceCapture.mainThreadSample(from: dump))
        XCTAssertEqual(counts.total, 6466)
        XCTAssertEqual(counts.idle, 6074)
        XCTAssertEqual(counts.busyPercent, 6.1)
    }

    private func settle(_ host: NSView, delay: TimeInterval = 0.2) {
        host.layoutSubtreeIfNeeded()
        RunLoop.current.run(until: Date().addingTimeInterval(delay))
        host.layoutSubtreeIfNeeded()
        // An offscreen hosting view can defer SwiftUI rendering past layout.
        // Drive a display pass just as the hosted code-block tests do.
        if let bitmap = host.bitmapImageRepForCachingDisplay(in: host.bounds) {
            host.cacheDisplay(in: host.bounds, to: bitmap)
        }
    }
}
