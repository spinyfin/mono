import AppKit
import SwiftUI
import XCTest
@testable import Boss
@testable import BossTestsLargeMessageRenderSupport

@MainActor
final class CoordinatorLargeMessageAppendTests: XCTestCase {
    private typealias Support = CoordinatorLargeMessageRenderTestSupport
    private var settleDiagnostics: [String] = []

    func testAppendedMarkdownRepliesRemainVisibleWithoutResize() throws {
        // The measured anchor rows introduced in mono#5380 now prevent the
        // lazy run's estimates from stranding the viewport at an empty marker.
        var timing = LargeMessageRenderPhaseTimer(self)
        let model = CoordinatorChatPerformanceFixture.model(historyItems: 500)
        let host = NSHostingView(rootView: HostedCoordinatorChatPanel(model: model)
            .preferredColorScheme(.light).frame(width: 320, height: 500))
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 320, height: 500),
                              styleMask: [.titled], backing: .buffered, defer: false)
        window.contentView = host
        window.appearance = NSAppearance(named: .aqua)
        defer { window.contentView = nil }
        host.sizingOptions = []
        let originalFrame = window.frame
        let paragraph = "The coordinator has checked the current project state and can explain the next steps. The conversation should remain readable as each completed reply arrives."
        let ordinary = paragraph + "\n\n" + (1...5).map {
            "- **Check \($0):** Review the implementation and its evidence, preserve the reader's position, and report the result clearly."
        }.joined(separator: "\n") + "\n\n" + paragraph + "\n\n" + paragraph
        let scroll = try Support.waitForTranscript(
            in: host, model: model, changedFrom: 0, timeout: 10,
            timing: timing, settleDiagnostics: &settleDiagnostics)
        timing.end("mount")
        func documentHeight() -> CGFloat { scroll.documentView?.frame.height ?? 0 }
        for index in 0..<12 {
            let text = index == 11 ? String(repeating: ordinary + "\n\n", count: 8) : ordinary
            var previousHeight = documentHeight()
            model.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1", update: .delta(
                CoordinatorChatMessageDelta(itemId: "appended-\(index)", seq: UInt64(1000 + index * 2),
                    offset: 0, text: text))))
            _ = try Support.waitForTranscript(
                in: host, model: model, changedFrom: previousHeight,
                requiredRowID: "streaming-appended-\(index)",
                timing: timing, settleDiagnostics: &settleDiagnostics)
            timing.end("reply_\(index)_stream_wait")
            XCTAssertGreaterThan(try Support.visibleInk(in: host, scroll: scroll), 100, "Streaming reply blank")
            timing.end("reply_\(index)_stream_capture")
            previousHeight = documentHeight()
            model.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1", update: .item(
                Support.message(id: "appended-\(index)", seq: UInt64(1001 + index * 2), text: text))))
            _ = try Support.waitForTranscript(
                in: host, model: model, changedFrom: previousHeight,
                requiredRowID: "gen:fixture-gen-1:appended-\(index)",
                timing: timing, settleDiagnostics: &settleDiagnostics)
            timing.end("reply_\(index)_commit_wait")
            print("APPEND \(index) visible=\(scroll.documentVisibleRect) document=\(String(describing: scroll.documentView?.frame))")
            if let output = ProcessInfo.processInfo.environment["TEST_UNDECLARED_OUTPUTS_DIR"],
               index == 0 || index == 11 {
                let frame = try XCTUnwrap(host.superview)
                let bitmap = try XCTUnwrap(frame.bitmapImageRepForCachingDisplay(in: frame.bounds))
                frame.cacheDisplay(in: frame.bounds, to: bitmap)
                try XCTUnwrap(bitmap.representation(using: .png, properties: [:]))
                    .write(to: URL(fileURLWithPath: output).appendingPathComponent("append-\(index).png"))
            }
            XCTAssertEqual(window.frame, originalFrame)
            XCTAssertGreaterThan(try Support.visibleInk(in: host, scroll: scroll), 100,
                                 "Transcript blank after appended markdown reply \(index)")
            timing.end("reply_\(index)_commit_capture")
        }
    }

    func testLazyRepliesAcrossAnchorsAndHistoryPrependRemainVisibleWithoutResize() throws {
        var timing = LargeMessageRenderPhaseTimer(self)
        for historical in [false, true] {
            let model = CoordinatorChatModel(publishInterval: .zero)
            let seed = (100..<180).map {
                Support.message(id: "seed-\($0)", seq: UInt64($0), text: "Short reply \($0).")
            }
            func archived(_ items: [CoordinatorChatItem]) -> [CoordinatorChatHistoricalItem] {
                items.map { item in
                    CoordinatorChatHistoricalItem(itemUid: "previous:\(item.id)", sessionId: "previous",
                        turnUid: "previous:turn:\(item.seq)", compactionBefore: false,
                        createdAtMs: item.seq * 100, item: item, itemSeq: item.seq)
                }
            }
            model.loadCrossSessionFixture(historyItems: historical ? archived(seed) : [],
                sessionDividers: [], nextCursor: "older", liveGeneration: "fixture-gen-1",
                liveItems: historical ? [] : seed)
            model.fetchHistory = { _, _, _ in "older-page" }
            // An empty active generation adds a session divider after history.
            let seedSegment = model.timelineSegments.first {
                if case .lazy = $0 { return true }
                return false
            }
            guard case let .lazy(_, anchorAtEnd, _)? = seedSegment else {
                return XCTFail("Expected a lazy seed segment")
            }
            XCTAssertEqual(anchorAtEnd, historical)
            let host = NSHostingView(rootView: HostedCoordinatorChatPanel(model: model)
                .preferredColorScheme(.light).frame(width: 320, height: 500))
            host.sizingOptions = []
            let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 320, height: 500),
                                  styleMask: [.titled], backing: .buffered, defer: false)
            window.contentView = host
            window.appearance = NSAppearance(named: .aqua)
            defer { window.contentView = nil }
            let originalFrame = window.frame
            let scroll = try Support.waitForTranscript(
                in: host, model: model, changedFrom: 0, timeout: 10,
                timing: timing, settleDiagnostics: &settleDiagnostics)
            func height() -> CGFloat { scroll.documentView?.frame.height ?? 0 }
            func append(_ index: Int, text: String) {
                model.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1", update: .item(
                    Support.message(id: "matrix-\(index)", seq: UInt64(1000 + index * 2), text: text))))
            }
            func assertInk(_ phase: String) throws {
                XCTAssertEqual(window.frame, originalFrame)
                XCTAssertGreaterThan(try Support.visibleInk(in: host, scroll: scroll), 100,
                                     "Blank \(phase), historical=\(historical)")
                timing.end("historical_\(historical)_\(phase)")
            }
            // A tall reply below both mounted-message thresholds must be
            // realized even when the previous rows are uniformly short.
            var before = height()
            append(0, text: String(repeating: "An ordinary reply must remain visible. ", count: 60))
            _ = try Support.waitForTranscript(
                in: host, model: model, changedFrom: before,
                requiredRowID: "gen:fixture-gen-1:matrix-0",
                timing: timing, settleDiagnostics: &settleDiagnostics)
            try assertInk("direct_tall_reply")
            before = height()
            let count = CoordinatorChatTimelineSegment.mountedRunLimit + 4
            for index in 1...count { append(index, text: "Short reply \(index).") }
            _ = try Support.waitForTranscript(
                in: host, model: model, changedFrom: before,
                requiredRowID: "gen:fixture-gen-1:matrix-\(count)",
                timing: timing, settleDiagnostics: &settleDiagnostics)
            try assertInk("beyond_mounted_limit")
            before = height()
            let streamedIndex = count + 1
            model.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1", update: .delta(
                CoordinatorChatMessageDelta(itemId: "matrix-\(streamedIndex)",
                    seq: UInt64(999 + streamedIndex * 2), offset: 0, text: "A short streaming reply."))))
            _ = try Support.waitForTranscript(
                in: host, model: model, changedFrom: before,
                requiredRowID: "streaming-matrix-\(streamedIndex)",
                timing: timing, settleDiagnostics: &settleDiagnostics)
            try assertInk("streaming")
            // A completed item can include the final bytes after the last delta.
            append(streamedIndex, text: "A short streaming reply, now complete and ready to read.")
            _ = try Support.waitForTranscript(
                in: host, model: model, changedFrom: 0,
                requiredRowID: "gen:fixture-gen-1:matrix-\(streamedIndex)",
                timing: timing, settleDiagnostics: &settleDiagnostics)
            try assertInk("committed")

            for _ in 0..<3 {
                try CoordinatorChatPerformanceFixture.scroll(scroll, delta: 250)
                _ = try Support.waitForTranscript(
                    in: host, model: model, changedFrom: 0, atTail: false,
                    timing: timing, settleDiagnostics: &settleDiagnostics)
            }
            XCTAssertLessThan(scroll.documentVisibleRect.maxY, height() - 100)
            before = height()
            XCTAssertTrue(model.loadOlderHistoryIfNeeded())
            let older = (1..<81).map {
                Support.message(id: "older-\($0)", seq: UInt64($0), text: "Earlier short reply \($0).")
            }
            model.apply(.history(CoordinatorChatHistoryPage(items: archived(older),
                sessionDividers: [], nextCursor: nil)), requestId: "older-page")
            _ = try Support.waitForTranscript(
                in: host, model: model, changedFrom: before, atTail: false,
                timing: timing, settleDiagnostics: &settleDiagnostics)
            try assertInk("history_prepended")
            let readingOffset = scroll.documentVisibleRect.minY
            model.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1", update: .delta(
                CoordinatorChatMessageDelta(itemId: "matrix-\(streamedIndex + 1)",
                    seq: UInt64(1001 + streamedIndex * 2), offset: 0,
                    text: "Another reply while reading history."))))
            _ = try Support.waitForTranscript(
                in: host, model: model, changedFrom: 0, atTail: false,
                timing: timing, settleDiagnostics: &settleDiagnostics)
            XCTAssertEqual(scroll.documentVisibleRect.minY, readingOffset, accuracy: 1)
            try assertInk("reply_while_reading")
            try AccessibilityTestHelpers.withAccessibilityTree {
                let jump = try XCTUnwrap(AccessibilityTestHelpers.findIdentifier(
                    "coordinator-chat-jump-to-latest", in: host))
                XCTAssertTrue(AccessibilityTestHelpers.performPress(jump))
            }
            _ = try Support.waitForTranscript(
                in: host, model: model, changedFrom: 0,
                timing: timing, settleDiagnostics: &settleDiagnostics)
            try assertInk("jump_to_latest")
        }
    }

    func testSettleWaitDistinguishesLateLayoutProgressFromAStall() {
        var progress = LargeMessageTranscriptSettleProgress()
        let viewport = NSRect(x: 0, y: 0, width: 443, height: 550)
        XCTAssertTrue(progress.record(visible: viewport, height: 16216, at: 2.57))
        XCTAssertTrue(progress.record(visible: viewport.offsetBy(dx: 0, dy: 15622), height: 18203, at: 3.40))
        XCTAssertFalse(progress.hasStalled(at: 3.40, timeout: 3), "Late layout is progress, not a stalled transcript")
        XCTAssertFalse(progress.isQuiet(at: 3.40))
        XCTAssertTrue(progress.record(visible: viewport.offsetBy(dx: 0, dy: 17653), height: 18203, at: 3.50))
        XCTAssertFalse(progress.record(visible: viewport.offsetBy(dx: 0, dy: 17653), height: 18203, at: 3.76))
        XCTAssertTrue(progress.isQuiet(at: 3.76))
        XCTAssertTrue(progress.record(visible: viewport.offsetBy(dx: 0, dy: 17000), height: 18203, at: 3.90))
        XCTAssertTrue(progress.hasStalled(at: 6.91, timeout: 3), "Unchanged off-tail geometry must still time out")
    }

    func testContinuousGeometryChangesStillReachAbsoluteDeadline() {
        var progress = LargeMessageTranscriptSettleProgress()
        for second in 0..<30 {
            _ = progress.record(visible: .zero, height: CGFloat(1000 + second % 2), at: Double(second))
            XCTAssertNil(progress.failureReason(at: Double(second), timeout: 3))
        }
        XCTAssertEqual(progress.failureReason(at: 30, timeout: 3), "absolute-deadline")
    }
}
